//! Turn a JavaScript file into TypeScript: types from JSDoc comments become real ones, properties
//! that a constructor sets are declared, and `require` becomes `import`.
//!
//! tsrs puts what a comment says into the tree, on nodes marked as `Reparsed` that keep their place
//! in the comment. So the work is to write each of them where TypeScript wants it.

use super::extract::import_edit;
use super::fixes::{insert, written};
use super::{Edit, File, modules, offset, with_file};
use crate::{Engine, text};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::path::Path;
use tsrs_ast::{self as ast, Kind, Node, NodeFlags};
use tsrs_checker::TypeFlags;
use tsrs_core::{P, TextPos};

fn from_comment(n: P<Node>) -> bool {
    n.flags().intersects(NodeFlags::Reparsed)
}

fn has_jsx(f: &File) -> bool {
    let mut jsx = false;
    super::scope::walk(f.file.as_node(), &mut |n| {
        jsx |= matches!(n.kind(), Kind::JsxElement | Kind::JsxSelfClosingElement | Kind::JsxFragment);
        !jsx
    });
    jsx
}

/// The ending a JavaScript file gets.
pub fn extension(f: &File) -> &'static str {
    match Path::new(f.file.file_name()).extension().and_then(|x| x.to_str()) {
        Some("mjs") => "mts",
        Some("cjs") => "cts",
        Some("jsx") => "tsx",
        _ if has_jsx(f) => "tsx",
        _ => "ts",
    }
}

/// Adds the edits to those of a file that moves from `old` to `new`.
pub fn convert(e: &Engine, old: &Path, new: &Path, edit: &mut Value) {
    let uri = text::uri(old);
    let own = |d: &Value| d["textDocument"]["uri"] == uri.as_str() && d["edits"].is_array();
    let paths: Vec<Value> = edit["documentChanges"].as_array().into_iter().flatten().filter(|d| own(d)).flat_map(|d| d["edits"].as_array().cloned().unwrap_or_default()).collect();
    let x = new.extension().and_then(|x| x.to_str()).unwrap_or("").to_owned();
    if let Some(orig) = e.orig_text(&uri)
        && crate::flow::classify(old, &orig, e.root()) != crate::flow::FlowKind::None
    {
        let jsx = with_file(e, &uri, |f| has_jsx(f)).unwrap_or(false);
        if jsx && x != "tsx" {
            return e.note("only the name changes, because the file has JSX, which TypeScript allows in `.tsx` files only");
        }
        let mut patched = orig.clone();
        let mut path_edits: Vec<Edit> = paths.iter().map(|p| Edit { at: super::bytes(&orig, &p["range"]), text: p["newText"].as_str().unwrap_or("").to_owned() }).collect();
        path_edits.sort_by_key(|ed| std::cmp::Reverse(ed.at.start));
        for ed in path_edits {
            if ed.at.start <= ed.at.end && ed.at.end <= patched.len() {
                patched.replace_range(ed.at, &ed.text);
            }
        }
        let converted = crate::flow::translate::translate(&patched, crate::flow::translate::Mode::ToTypeScript);
        if !converted.remaining_flow_types.is_empty() {
            e.note(&format!("Flow utility types stayed as written and may need TypeScript equivalents: {}", converted.remaining_flow_types.join(", ")));
        }
        let Some(docs) = edit["documentChanges"].as_array_mut() else { return };
        docs.retain(|d| !own(d));
        let full = json!({"range": text::range(&orig, 0, orig.len()), "newText": converted.text});
        docs.push(json!({"textDocument": {"uri": uri, "version": null}, "edits": [full]}));
        return;
    }
    let made = with_file(e, &uri, |f| {
        let paths = paths.iter().map(|p| Edit { at: super::bytes(f.text, &p["range"]), text: p["newText"].as_str().unwrap_or("").to_owned() }).collect();
        let text = f.text;
        Conversion { f, paths, edits: Vec::new(), used: BTreeSet::new(), aliases: Vec::new(), after: Vec::new(), imports: Vec::new(), notes: Vec::new(), optional: BTreeSet::new(), given: HashMap::new() }.run(old, &x).map(|(edits, notes, list)| (text, edits, notes, list))
    });
    let (text, mut edits, notes, list) = match made {
        Ok(Ok(made)) => made,
        Ok(Err(why)) => return e.note(&format!("only the name changes, because {why}")),
        Err(_) => return,
    };
    for n in notes {
        e.note(&n);
    }
    let Some(docs) = edit["documentChanges"].as_array_mut() else { return };
    docs.retain(|d| !own(d));
    edits.sort_by_key(|e| (e.at.start, e.at.end));
    // Two lines that go one after the other may both take the empty line between them.
    edits.dedup_by(|b, a| {
        let both = a.text.is_empty() && b.text.is_empty() && b.at.start < a.at.end;
        if both {
            a.at.end = a.at.end.max(b.at.end);
        }
        both
    });
    if let Some(w) = edits.windows(2).find(|w| w[1].at.start < w[0].at.end) {
        let line = text[..w[1].at.start].matches('\n').count() + 1;
        return e.note(&format!("only the name changes, because two changes in line {line} go against each other"));
    }
    let crlf = text.contains("\r\n");
    let lines = |t: &str| if crlf { t.replace("\r\n", "\n").replace('\n', "\r\n") } else { t.to_owned() };
    // One of each at a place: the same `(` twice would count as one.
    edits.dedup_by(|b, a| {
        let same = a.at == b.at && a.at.is_empty();
        if same {
            a.text += &b.text;
        }
        same
    });
    let edits: Vec<Value> = edits.iter().map(|x| json!({"range": text::range(text, x.at.start, x.at.end), "newText": lines(&x.text)})).collect();
    docs.push(json!({"textDocument": {"uri": uri, "version": null}, "edits": edits}));
    if list {
        modules::follow(e, old, edit);
    }
}

/// A type that a comment declares.
pub struct Alias {
    pub name: String,
    /// Where the comment is.
    comment: Range<usize>,
    /// At the top of the file, where other files see it.
    top: bool,
    /// `\u{1}` is where `export` goes.
    text: String,
    /// It only repeats an import, which says the same.
    dropped: bool,
}

struct Conversion<'a, 'b> {
    f: &'a mut File<'b>,
    /// Imports that change because the file moves.
    paths: Vec<Edit>,
    edits: Vec<Edit>,
    /// Places in comments that the code says now.
    used: BTreeSet<usize>,
    aliases: Vec<Alias>,
    /// What comes after everything inside the node that is looked at.
    after: Vec<(usize, String)>,
    /// Types that properties have, which comments did not have to name.
    imports: Vec<(String, String)>,
    notes: Vec<String>,
    /// Parameters that some calls leave out, by their place.
    optional: BTreeSet<usize>,
    /// Types of parameters that no comment gives, from what calls pass.
    given: HashMap<usize, String>,
}

/// The edits, notes for the user, and whether names are exported now that were one object before.
type Done = (Vec<Edit>, Vec<String>, bool);

impl Conversion<'_, '_> {
    fn run(mut self, old: &Path, extension: &str) -> Result<Done, String> {
        let file = self.f.file.as_node();
        if has_jsx(self.f) && extension != "tsx" {
            return Err("the file has JSX, which TypeScript allows in `.tsx` files only".into());
        }
        let common = self.f.file.common_js_module_indicator().is_some() && self.f.file.external_module_indicator().is_none();
        self.left_out();
        for c in file.iter_children() {
            self.visit(c);
        }
        let mut notes = std::mem::take(&mut self.notes);
        // Types that comments declare at the top are known to other files.
        let module = common || self.f.file.external_module_indicator().is_some();
        let typed = self.aliases.iter().any(|a| a.top && !a.name.is_empty());
        let common = if common { modules::Imports::of(self.f, old, &self.paths, !typed) } else { Ok(None) };
        let (common, exported) = match common {
            Ok(Some(c)) => (Some(c), true),
            Ok(None) => (None, module),
            Err(why) => {
                notes.push(format!("`require` and `module.exports` stay, because {why}"));
                (None, false)
            }
        };
        let config = std::path::PathBuf::from(&self.f.program.options().config_file_path);
        let patterns = std::fs::read_to_string(&config).unwrap_or_default();
        if patterns.contains("*.js\"") && !patterns.contains("*.ts\"") {
            notes.push(format!("{} includes `*.js` but no `*.ts`, so nothing checks the new file until that is added", config.file_name().and_then(|n| n.to_str()).unwrap_or("tsconfig.json")));
        }
        self.edits.extend(import_edit(self.f, &self.imports));
        let list = common.as_ref().is_some_and(|c| c.list);
        if let Some(c) = common {
            for a in &mut self.aliases {
                a.dropped = a.top && c.names.contains(&a.name);
            }
            let types: Vec<(String, bool)> = self.aliases.iter().filter(|a| a.top && !a.name.is_empty()).map(|a| (a.name.clone(), a.dropped)).collect();
            let single = c.single;
            self.edits.extend(c.finish(&types));
            self.comments(exported && !single);
        } else {
            self.comments(exported);
        }
        let taken: Vec<Range<usize>> = self.edits.iter().map(|e| e.at.clone()).collect();
        self.edits.extend(self.paths.into_iter().filter(|p| !taken.iter().any(|t| t.start < p.at.end && p.at.start < t.end)));
        Ok((self.edits, notes, list))
    }

    /// JavaScript lets calls leave out any argument, TypeScript only those that are optional.
    fn left_out(&mut self) {
        let mut own: HashMap<String, Vec<P<Node>>> = HashMap::new();
        super::scope::walk(self.f.file.as_node(), &mut |n| {
            let untyped = |p: &P<Node>| !from_comment(*p) && p.type_node().is_none() && p.name().is_some_and(|n| n.kind() == Kind::Identifier);
            if n.function_like_data().is_some() && !from_comment(n) && n.body().is_some() && n.parameters().iter().any(untyped) {
                let named = if n.kind() == Kind::Constructor { n.parent() } else { Some(n) };
                let name = named.and_then(|n| n.name()).or_else(|| n.parent().and_then(|p| match p.kind() {
                    Kind::VariableDeclaration | Kind::PropertyAssignment | Kind::PropertyDeclaration => p.name(),
                    Kind::BinaryExpression => p.as_binary_expression().left.name(),
                    _ => None,
                }));
                if let Some(name) = name.filter(|n| matches!(n.kind(), Kind::Identifier | Kind::StringLiteral)) {
                    own.entry(name.text().to_owned()).or_default().push(n);
                }
            }
            true
        });
        if own.is_empty() {
            return;
        }
        let constructors: Vec<P<Node>> = own.values().flatten().copied().filter(|n| n.kind() == Kind::Constructor).collect();
        let (checker, optional) = (&mut *self.f.checker, &mut self.optional);
        let mut passed: HashMap<usize, (P<Node>, Vec<P<tsrs_checker::Type>>)> = HashMap::new();
        for &file in self.f.program.source_files().iter().filter(|s| !s.is_declaration_file() && !s.file_name().contains("/node_modules/")) {
            if !own.keys().any(|k| file.text().contains(k.as_str())) {
                continue;
            }
            super::scope::walk(file.as_node(), &mut |n| {
                if !matches!(n.kind(), Kind::CallExpression | Kind::NewExpression) || from_comment(n) {
                    return true;
                }
                let args = n.arguments();
                let callee = if n.kind() == Kind::NewExpression { n.as_new_expression().expression } else { n.as_call_expression().expression };
                let name = if callee.kind() == Kind::Identifier { Some(callee) } else { callee.name() };
                // A class can have another name where it is made.
                let new = n.kind() == Kind::NewExpression || callee.kind() == Kind::SuperKeyword;
                let all = name.and_then(|n| own.get(n.text())).unwrap_or(&constructors);
                if !new && name.is_none_or(|n| !own.contains_key(n.text())) || args.iter().any(|a| a.kind() == Kind::SpreadElement) {
                    return true;
                }
                let Some(f) = checker.get_resolved_signature_exported(n).declaration().filter(|d| all.contains(d)) else { return true };
                let real: Vec<P<Node>> = f.parameters().iter().copied().filter(|p| !from_comment(*p)).collect();
                for (p, a) in real.iter().zip(args).filter(|(p, _)| p.type_node().is_none()) {
                    let t = checker.get_type_at_location(*a);
                    passed.entry(offset(p.pos())).or_insert((*p, Vec::new())).1.push(t);
                }
                let rest = real.get(args.len()..).unwrap_or_default();
                let can = |p: &P<Node>| {
                    let d = p.as_parameter_declaration();
                    d.initializer().is_some() || d.dot_dot_dot_token().is_some() || d.question_token.get().is_some() || p.type_node().is_none() && d.name.kind() == Kind::Identifier
                };
                if rest.iter().all(can) {
                    optional.extend(rest.iter().filter(|p| p.type_node().is_none()).map(|p| offset(p.pos())));
                }
                true
            });
        }
        for (at, (p, types)) in passed {
            if let Some(t) = self.passed_type(p, types) {
                self.given.insert(at, t);
            }
        }
    }

    /// The type of a parameter by what calls pass, if they agree and its function can do with it.
    fn passed_type(&mut self, p: P<Node>, types: Vec<P<tsrs_checker::Type>>) -> Option<String> {
        let d = p.as_parameter_declaration();
        if d.name.kind() != Kind::Identifier || d.initializer().is_some() || d.dot_dot_dot_token().is_some() {
            return None;
        }
        let mut all: Vec<(P<tsrs_checker::Type>, String)> = Vec::new();
        for t in types {
            let t = self.f.checker.get_base_type_of_literal_type(t);
            let t = self.f.checker.get_widened_literal_type_exported(t);
            if t.flags().intersects(TypeFlags::Undefined) {
                self.optional.insert(offset(p.pos()));
                continue;
            }
            let text = self.f.checker.type_to_string_exported(t);
            if !all.iter().any(|(_, o)| *o == text) {
                all.push((t, text));
            }
        }
        let vague = |(t, text): &(P<tsrs_checker::Type>, String)| t.flags().intersects(TypeFlags::Any | TypeFlags::Unknown | TypeFlags::Never | TypeFlags::TypeParameter | TypeFlags::Null) || text.len() > 60 || text::mentions(text, "any").next().is_some() || text.contains("never") || text == "{}";
        if all.is_empty() || all.len() > 3 || all.iter().any(vague) {
            return None;
        }
        let symbol = self.f.checker.get_symbol_at_location_exported(d.name)?;
        for u in self.f.checker.get_references_to_symbol_in_file(self.f.file, symbol).into_iter().filter(|u| *u != d.name) {
            let up = u.parent()?;
            let fits = match up.kind() {
                Kind::PropertyAccessExpression if up.expression() == Some(u) => {
                    let member = up.name()?.text();
                    !ast::is_write_access(up) && all.iter().all(|(t, _)| self.f.checker.get_property_of_type_exported(*t, member).is_some())
                }
                // It is tested for other types, or gets another value.
                Kind::TypeOfExpression => false,
                Kind::BinaryExpression => !matches!(up.as_binary_expression().operator_token.kind(), Kind::InstanceOfKeyword | Kind::InKeyword | Kind::EqualsEqualsEqualsToken | Kind::EqualsEqualsToken),
                Kind::ElementAccessExpression => up.expression() != Some(u),
                Kind::CallExpression | Kind::NewExpression if up.expression() == Some(u) => all.iter().all(|(_, text)| text.contains("=>")),
                _ => true,
            };
            if !fits || ast::is_write_access(u) {
                return None;
            }
        }
        let mut texts = Vec::new();
        for (t, text) in &all {
            let one = written(self.f, *t, p, &mut self.imports)?;
            texts.push(if all.len() > 1 && text.contains("=>") { format!("({one})") } else { one });
        }
        Some(texts.join(" | "))
    }

    /// Where a node from a comment starts, after space and the stars of lines.
    fn start(&self, n: P<Node>) -> usize {
        let from = offset(n.pos());
        let rest = &self.f.text[from..];
        let mut skipped = rest.trim_start_matches(|c: char| c.is_whitespace());
        if rest.starts_with(char::is_whitespace) {
            while let Some(r) = skipped.strip_prefix('*').filter(|r| !r.starts_with('/')) {
                skipped = r.trim_start();
            }
        }
        from + rest.len() - skipped.len()
    }

    /// Code of the file as it is after the move, with some parts replaced.
    fn piece(&self, at: Range<usize>, mut parts: Vec<Edit>) -> String {
        let here = |e: &&Edit| at.start <= e.at.start && e.at.end <= at.end;
        let more: Vec<Edit> = self.paths.iter().filter(here).filter(|p| !parts.iter().any(|t| t.at.start < p.at.end && p.at.start < t.at.end)).map(|p| Edit { at: p.at.clone(), text: p.text.clone() }).collect();
        parts.extend(more);
        parts.sort_by_key(|e| e.at.start);
        let mut out = String::new();
        let mut from = at.start;
        for p in parts {
            out += &self.f.text[from..p.at.start];
            out += &p.text;
            from = p.at.end;
        }
        out += &self.f.text[from..at.end];
        out
    }

    /// The text of a type in a comment, as TypeScript writes it.
    fn ty(&mut self, n: P<Node>) -> String {
        if matches!(n.pos(), TextPos::Synthetic) {
            // A `@callback` that says nothing of its result.
            return "any".into();
        }
        self.used.insert(offset(n.pos()));
        let loose = |t: &str, k: Kind| if matches!(k, Kind::FunctionType | Kind::ConstructorType | Kind::ConditionalType | Kind::UnionType | Kind::IntersectionType | Kind::TypeOperator | Kind::InferType | Kind::JSDocNullableType) { format!("({t})") } else { t.to_owned() };
        let inner = |n: P<Node>| n.iter_children().into_iter().find(|c| ast::is_type_node(*c) || matches!(c.kind(), Kind::JSDocNullableType | Kind::JSDocNonNullableType | Kind::JSDocOptionalType | Kind::JSDocVariadicType | Kind::JSDocAllType));
        match n.kind() {
            Kind::JSDocAllType => return "any".into(),
            Kind::JSDocNullableType => {
                let Some(t) = inner(n) else { return "any".into() };
                let k = t.kind();
                let t = self.ty(t);
                return format!("{} | null", if k == Kind::UnionType { t } else { loose(&t, k) });
            }
            Kind::JSDocNonNullableType | Kind::JSDocOptionalType => return inner(n).map_or("any".into(), |t| self.ty(t)),
            Kind::JSDocVariadicType => {
                let Some(t) = inner(n) else { return "any[]".into() };
                let k = t.kind();
                return format!("{}[]", loose(&self.ty(t), k));
            }
            Kind::TypeLiteral if self.is_made(n) => return self.literal(n),
            Kind::ArrayType if self.is_made(n) => return self.ty(n.as_array_type_node().element_type) + "[]",
            Kind::FunctionType if self.is_made(n) => return self.signature(n, " => "),
            Kind::TypeReference if self.old(n).is_some() => return self.old(n).unwrap_or_default(),
            // Comments need brackets for a type of several lines.
            Kind::ParenthesizedType if self.f.text[self.start(n) + 1..].starts_with(char::is_whitespace) => {
                if let Some(t) = inner(n) {
                    let k = t.kind();
                    let all = self.ty(t);
                    let one = if all.contains("//") || all.contains("/*") || all.contains('{') { all } else { all.split_whitespace().collect::<Vec<_>>().join(" ").replace("< ", "<").replace(" >", ">").replace(", >", ">") };
                    return if k == Kind::UnionType { one.strip_prefix("| ").unwrap_or(&one).to_owned() } else { loose(&one, k) };
                }
            }
            Kind::TypeReference if n.type_arguments().is_empty() => {
                let text = self.f.text[self.start(n)..offset(n.end())].to_owned();
                let (before, after) = self.around(n);
                return format!("{before}{text}{after}");
            }
            _ => {}
        }
        let mut parts = Vec::new();
        self.inside(n, &mut parts);
        let at = self.start(n)..offset(n.end());
        let mut out = String::new();
        for (i, l) in self.piece(at, parts).split('\n').enumerate() {
            // Lines in comments begin with a star.
            let l = l.trim_end_matches('\r');
            let bare = l.trim_start();
            match bare.strip_prefix('*').filter(|_| i > 0) {
                Some(l) => out += &format!("\n{}", l.strip_prefix(' ').unwrap_or(l)),
                None if i > 0 => out += &format!("\n{l}"),
                None => out += l,
            }
        }
        out.replace(".<", "<")
    }

    /// What names mean in comments of JavaScript only: `{String}` is a string, `{Object}` anything.
    fn old(&mut self, n: P<Node>) -> Option<String> {
        let name = n.as_type_reference_node().type_name;
        if name.kind() != Kind::Identifier {
            return None;
        }
        let list = n.type_arguments();
        let to = match (name.text(), list.len()) {
            ("String", 0) => "string",
            ("Number", 0) => "number",
            ("Boolean", 0) => "boolean",
            ("array" | "Array", 0) => "any[]",
            ("promise", 0) => "Promise<any>",
            ("function", 0) => "Function",
            ("Object", 0) if !self.f.program.options().get_strict_option_value(self.f.program.options().no_implicit_any) => "any",
            ("Object", 2) => "Record",
            _ => return None,
        };
        let symbol = self.f.checker.get_symbol_at_location_exported(name);
        if symbol.is_some_and(|s| s.declarations().iter().any(|d| ast::get_source_file_of_node(*d).is_some_and(|f| !f.is_declaration_file()))) {
            return None;
        }
        self.used.insert(offset(n.pos()));
        if to == "Record" {
            return Some(format!("Record<{}, {}>", self.ty(list[0]), self.ty(list[1])));
        }
        Some(to.into())
    }

    /// Whether tsrs put it together from several tags.
    fn is_made(&self, n: P<Node>) -> bool {
        match n.kind() {
            Kind::TypeLiteral => n.as_type_literal_node().members.nodes().iter().any(|m| self.f.text[self.start(*m)..].starts_with('@')),
            Kind::ArrayType => {
                let e = n.as_array_type_node().element_type;
                e.kind() == Kind::TypeLiteral && self.is_made(e)
            }
            _ => !self.f.text[self.start(n)..].starts_with(['(', '<']) || self.f.text[self.start(n)..].starts_with("@"),
        }
    }

    fn inside(&mut self, n: P<Node>, parts: &mut Vec<Edit>) {
        for c in n.iter_children() {
            let k = c.kind();
            let own = matches!(k, Kind::JSDocNullableType | Kind::JSDocNonNullableType | Kind::JSDocOptionalType | Kind::JSDocVariadicType | Kind::JSDocAllType);
            if own || k == Kind::TypeReference && (c.type_arguments().is_empty() || self.old(c).is_some()) {
                let mut text = self.ty(c);
                let joined = matches!(n.kind(), Kind::ArrayType | Kind::IntersectionType | Kind::TypeOperator);
                if k == Kind::JSDocNullableType && joined {
                    text = format!("({text})");
                }
                parts.push(Edit { at: self.start(c)..offset(c.end()), text });
            } else {
                self.inside(c, parts);
            }
        }
    }

    /// `<any>` for `Array` and the like, and `typeof` for a value, which only JavaScript may leave
    /// out.
    fn around(&mut self, n: P<Node>) -> (&'static str, String) {
        let name = n.as_type_reference_node().type_name;
        // What it is no type of has a symbol without declarations.
        let symbol = self.f.checker.get_symbol_at_location_exported(name).filter(|s| !s.declarations().is_empty()).or_else(|| {
            let kinds = ast::SymbolFlags::Type | ast::SymbolFlags::Value | ast::SymbolFlags::Alias;
            (name.kind() == Kind::Identifier).then(|| self.f.checker.resolve_name_exported(name.text(), n, kinds, false)).flatten()
        });
        let Some(mut symbol) = symbol else { return Default::default() };
        if symbol.flags().intersects(ast::SymbolFlags::Alias) {
            symbol = self.f.checker.skip_alias(symbol);
        }
        if symbol.flags().intersects(ast::SymbolFlags::Value) && !symbol.flags().intersects(ast::SymbolFlags::Type) {
            let statement = symbol.declarations().first().and_then(|d| ast::find_ancestor(*d, |p| p.kind() == Kind::VariableStatement));
            if statement.is_some_and(|s| self.enum_of(s).is_some()) {
                return Default::default();
            }
            return ("typeof ", String::new());
        }
        // A default of `unknown` is `any` too in JavaScript.
        let loose = |t: &P<Node>| t.kind() == Kind::TypeParameter && t.as_type_parameter_declaration().default_type.is_none_or(|d| d.kind() == Kind::UnknownKeyword);
        let needed = |d: &P<Node>| d.type_parameters().iter().rposition(loose).map_or(0, |i| i + 1);
        let generic = |d: &&P<Node>| matches!(d.kind(), Kind::InterfaceDeclaration | Kind::ClassDeclaration | Kind::ClassExpression | Kind::TypeAliasDeclaration | Kind::JSTypeAliasDeclaration);
        let count = symbol.declarations().iter().filter(generic).map(needed).max().unwrap_or(0);
        ("", if count == 0 { String::new() } else { format!("<{}>", vec!["any"; count].join(", ")) })
    }

    /// The words after `{type} name` in a tag.
    fn about(&self, at: usize, name: bool) -> String {
        let text = &self.f.text[at..];
        let end = tags(text).get(1).copied().unwrap_or(text.len()).min(text.find("*/").unwrap_or(text.len()));
        let (_, _, rest) = parts(&text[..end], name);
        plain(rest)
    }

    fn literal(&mut self, n: P<Node>) -> String {
        let mut out = String::from("{\n");
        for &m in n.as_type_literal_node().members.nodes() {
            let at = self.start(m);
            self.used.insert(at);
            let about = self.about(at, true);
            if !about.is_empty() {
                out += &format!("{}{}\n", self.f.unit, comment(&about).replace('\n', &format!("\n{}", self.f.unit)));
            }
            let name = m.name().map_or("", |n| n.text());
            let name = if super::is_identifier(name) { name.to_owned() } else { format!("{name:?}") };
            let p = m.as_property_signature_declaration().type_.get();
            let p = p.map_or("any".into(), |t| self.ty(t)).replace('\n', &format!("\n{}", self.f.unit));
            out += &format!("{}{name}{}: {p}{}\n", self.f.unit, if m.question_token().is_some() { "?" } else { "" }, if self.f.semi.is_empty() { "" } else { ";" });
        }
        out + "}"
    }

    /// `<T>(a: string) => void` of a function that only a comment describes.
    fn signature(&mut self, n: P<Node>, arrow: &str) -> String {
        let generic = self.generic(n.type_parameters());
        let mut texts: Vec<String> = Vec::new();
        let list = n.parameters();
        for (i, &p) in list.iter().enumerate() {
            self.used.insert(self.start(p));
            let d = p.as_parameter_declaration();
            let dots = if d.dot_dot_dot_token().is_some() { "..." } else { "" };
            let t = d.type_.get();
            if let Some(t) = t.filter(|t| t.kind() == Kind::JSDocVariadicType)
                && let Some(one) = t.iter_children().into_iter().next()
                && let (own, all) = (self.f.checker.get_type_at_location(one), self.f.checker.get_type_at_location(d.name))
                && self.f.checker.type_to_string_exported(own) == self.f.checker.type_to_string_exported(all)
            {
                let one = self.ty(one);
                texts.push(format!("...{}: {one}", d.name.text()));
                continue;
            }
            let t = t.map_or("any".into(), |t| self.ty(t));
            let t = if dots.is_empty() || t.ends_with("[]") && !t.contains(' ') { t } else { format!("{}[]", if t.contains(' ') { format!("({t})") } else { t }) };
            let optional = d.question_token.get().is_some();
            // Nothing that is needed may follow.
            let last = list[i + 1..].iter().all(|p| p.question_token().is_some() || p.as_parameter_declaration().dot_dot_dot_token().is_some());
            let name = d.name.text();
            texts.push(match (optional, last) {
                (true, true) => format!("{name}?: {t}"),
                (true, false) => format!("{name}: {t} | undefined"),
                _ => format!("{dots}{name}: {t}"),
            });
        }
        let result = n.type_node().map_or("any".into(), |t| self.ty(t));
        format!("{generic}({}){arrow}{result}", texts.join(", "))
    }

    fn generic(&mut self, list: &[P<Node>]) -> String {
        if list.is_empty() {
            return String::new();
        }
        let mut all = Vec::new();
        for &t in list {
            self.used.insert(offset(t.pos()));
            let d = t.as_type_parameter_declaration();
            let mut text = if t.modifier_nodes().iter().any(|m| m.kind() == Kind::ConstKeyword) { "const ".to_owned() } else { String::new() };
            text += d.name.text();
            if let Some(c) = d.constraint {
                text += &format!(" extends {}", self.ty(c));
            }
            if let Some(c) = d.default_type {
                text += &format!(" = {}", self.ty(c));
            }
            all.push(text);
        }
        format!("<{}>", all.join(", "))
    }

    fn add(&mut self, at: usize, text: impl Into<String>) {
        self.edits.push(insert(at, text.into()));
    }

    fn visit(&mut self, n: P<Node>) {
        let mark = self.after.len();
        self.look(n);
        while self.after.len() > mark {
            let (at, text) = self.after.pop().expect("counted");
            self.add(at, text);
        }
    }

    fn look(&mut self, n: P<Node>) {
        match n.kind() {
            Kind::AsExpression if from_comment(n.as_as_expression().type_) => {
                let x = n.as_as_expression();
                return self.cast(x.expression, x.type_, "as");
            }
            Kind::SatisfiesExpression if from_comment(n.as_satisfies_expression().type_) => {
                let x = n.as_satisfies_expression();
                return self.cast(x.expression, x.type_, "satisfies");
            }
            _ => {}
        }
        if from_comment(n) {
            match n.kind() {
                Kind::JSTypeAliasDeclaration | Kind::JSImportDeclaration | Kind::FunctionDeclaration | Kind::MethodDeclaration | Kind::Constructor | Kind::ModuleDeclaration => self.declared(n),
                _ => {}
            }
            return;
        }
        match n.kind() {
            Kind::Parameter => self.parameter(n),
            Kind::VariableDeclaration | Kind::PropertyDeclaration => {
                if let (Some(t), Some(name)) = (n.type_node().filter(|t| from_comment(*t)), n.name()) {
                    let t = self.ty(t);
                    self.add(self.f.end(name), format!(": {t}"));
                } else if n.kind() == Kind::VariableDeclaration && n.type_node().is_none() && let (Some(name), Some(o)) = (n.name(), n.initializer()) {
                    // JavaScript lets anybody add to an object.
                    if o.kind() == Kind::ObjectLiteralExpression && o.as_object_literal_expression().properties.nodes().is_empty() && name.kind() == Kind::Identifier && self.is_opened(name.text()) {
                        self.add(self.f.end(name), ": Record<string, any>");
                    }
                }
            }
            Kind::PropertyAssignment => {
                let p = n.as_property_assignment();
                if let Some(t) = p.type_().filter(|t| from_comment(*t)) {
                    self.held(p.initializer.get(), t);
                }
            }
            Kind::ShorthandPropertyAssignment => {
                let p = n.as_shorthand_property_assignment();
                if let (Some(t), Some(name)) = (p.type_().filter(|t| from_comment(*t)), n.name()) {
                    let t = self.ty(t);
                    self.add(self.f.end(name), format!(": {} as {t}", name.text()));
                }
            }
            Kind::ExportAssignment => {
                if let (Some(t), Some(e)) = (n.type_node().filter(|t| from_comment(*t)), n.expression()) {
                    self.held(e, t);
                }
            }
            Kind::BinaryExpression => self.assignment(n),
            Kind::NewExpression => self.made(n),
            Kind::CallExpression => self.called(n),
            Kind::VariableStatement => self.listed(n),
            Kind::VariableDeclarationList => self.fixed(n),
            _ => {}
        }
        if n.class_like_data().is_some() {
            self.class(n);
        }
        if n.function_like_data().is_some() {
            self.function(n);
        }
        let member = matches!(n.kind(), Kind::MethodDeclaration | Kind::PropertyDeclaration | Kind::GetAccessor | Kind::SetAccessor | Kind::Constructor);
        if member {
            let words = self.modifiers(n);
            let keyword = n.modifier_nodes().iter().copied().find(|m| !from_comment(*m) && matches!(m.kind(), Kind::StaticKeyword));
            let start = self.f.start(n);
            for w in words {
                let visible = matches!(w, "private" | "protected" | "public");
                match keyword.filter(|_| !visible) {
                    Some(k) => self.add(self.f.end(k), format!(" {w}")),
                    None => self.add(start, format!("{w} ")),
                }
            }
        }
        for c in n.iter_children() {
            self.visit(c);
        }
    }

    fn modifiers(&mut self, n: P<Node>) -> Vec<&'static str> {
        let mut out = Vec::new();
        for &m in n.modifier_nodes().iter().filter(|m| from_comment(**m)) {
            self.used.insert(self.start(m));
            out.push(match m.kind() {
                Kind::PrivateKeyword => "private",
                Kind::ProtectedKeyword => "protected",
                Kind::PublicKeyword => "public",
                Kind::OverrideKeyword => "override",
                _ => "readonly",
            });
        }
        // In the order that TypeScript wants.
        out.sort_by_key(|w| ["public", "protected", "private", "override", "readonly"].iter().position(|x| x == w));
        out.dedup();
        out
    }

    /// `new Set()` holds anything in JavaScript, and nothing known in TypeScript.
    fn made(&mut self, n: P<Node>) {
        let typed = |p: P<Node>| match p.kind() {
            Kind::VariableDeclaration | Kind::PropertyDeclaration | Kind::Parameter => p.type_node().is_some(),
            Kind::BinaryExpression => p.as_binary_expression().type_.get().is_some(),
            Kind::ParenthesizedExpression | Kind::AsExpression | Kind::PropertyAssignment | Kind::ReturnStatement => true,
            _ => false,
        };
        let e = n.as_new_expression();
        if e.type_arguments().is_some() || n.parent().is_none_or(typed) || e.expression.kind() != Kind::Identifier {
            return;
        }
        let t = self.f.checker.get_type_at_location(n);
        let text = self.f.checker.type_to_string_exported(t);
        if let Some(given) = text.strip_prefix(e.expression.text()).filter(|g| g.starts_with("<any")) {
            self.add(self.f.end(e.expression), given);
        }
    }

    /// Calls whose type only JavaScript finds: a `require` inside a function, and generic functions
    /// that get no argument to tell their types, such as `Promise.withResolvers()`.
    fn called(&mut self, n: P<Node>) {
        let c = n.as_call_expression();
        let list = n.arguments();
        if c.expression.kind() == Kind::Identifier && c.expression.text() == "require" && list.len() == 1 && list[0].kind() == Kind::StringLiteral {
            let t = self.f.checker.get_type_at_location(n);
            let known = self.f.checker.type_to_string_exported(t) != "any";
            let inside = ast::find_ancestor(n, |p| p.function_like_data().is_some()).is_some();
            if inside && known && n.parent().is_some_and(|p| p.kind() != Kind::ExpressionStatement) {
                let module = self.piece(self.f.start(list[0])..self.f.end(list[0]), Vec::new());
                let bare = n.parent().is_some_and(|p| p.kind() == Kind::VariableDeclaration);
                if !bare {
                    self.add(self.f.start(n), "(");
                }
                self.after.push((self.f.end(n), format!(" as typeof import({module}){}", if bare { "" } else { ")" })));
            }
            return;
        }
        if !list.is_empty() || !n.type_arguments().is_empty() || !n.parent().is_some_and(|p| p.kind() == Kind::VariableDeclaration && p.type_node().is_none()) {
            return;
        }
        let name = c.expression.name().unwrap_or(c.expression);
        let Some(symbol) = self.f.checker.get_symbol_at_location_exported(name) else { return };
        let mut count = 0;
        for d in symbol.declarations() {
            let list = d.function_like_data().and_then(|f| f.type_parameters()).map_or(&[][..], |t| t.nodes());
            let free = |t: &P<Node>| t.kind() == Kind::TypeParameter && !from_comment(*t) && { let t = t.as_type_parameter_declaration(); t.default_type.is_none() && t.constraint.is_none() };
            if list.iter().all(free) {
                count = count.max(list.len());
            }
        }
        let t = self.f.checker.get_type_at_location(n);
        if count > 0 && self.f.checker.type_to_string_exported(t).contains("any") {
            self.add(self.f.end(c.expression), format!("<{}>", vec!["any"; count].join(", ")));
        }
    }

    /// `@enum {number}` gives a type the name of the object.
    fn listed(&mut self, n: P<Node>) {
        let Some((at, t)) = self.enum_of(n) else { return };
        let list = n.as_variable_statement().declaration_list.as_variable_declaration_list().declarations.nodes();
        let [d] = list else { return };
        let (open, close) = self.comment_at(at);
        self.used.insert(at);
        let Some(name) = d.name().filter(|n| n.kind() == Kind::Identifier).map(|n| n.text()) else { return };
        let export = if self.f.text[self.f.start(n)..].starts_with("export ") { "export " } else { "" };
        let text = format!("{export}type {name} = {t}{}", self.f.semi);
        self.aliases.push(Alias { name: String::new(), comment: open..close, top: false, text, dropped: false });
    }

    /// Where `@enum` is in the comment before a statement, and its type.
    fn enum_of(&self, n: P<Node>) -> Option<(usize, String)> {
        let source = ast::get_source_file_of_node(n)?;
        let text = source.text();
        let from = offset(n.pos());
        let before = &text[from..];
        // Nothing but comments may come before the statement.
        let open = before.find("/**").filter(|i| before[..*i].trim().is_empty() || before[..*i].trim_start().starts_with('/'))?;
        let comment = &before[open..][..before[open..].find("*/")?];
        let at = comment.find("@enum")?;
        let t = comment[at..].split_once('{')?.1.split_once('}')?.0.trim();
        let own = before[open + comment.len() + 2..].trim_start();
        ["const ", "export const ", "let ", "var "].iter().any(|w| own.starts_with(w)).then(|| (from + open + at, t.to_owned()))
    }

    /// Whether code asks for something in the object of this name.
    fn is_opened(&self, name: &str) -> bool {
        let mut found = false;
        super::scope::walk(self.f.file.as_node(), &mut |n| {
            found |= matches!(n.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression) && n.expression().is_some_and(|e| e.kind() == Kind::Identifier && e.text() == name);
            !found
        });
        found
    }

    /// Functions that get properties of their own have to be constants for TypeScript.
    fn fixed(&mut self, n: P<Node>) {
        let list = n.as_variable_declaration_list().declarations.nodes();
        let text = self.f.text;
        let start = self.f.start(n);
        let [d] = list else { return };
        let Some(word) = ["var ", "let "].iter().find(|w| text[start..].starts_with(**w)) else { return };
        if !d.initializer().is_some_and(|i| matches!(i.kind(), Kind::ArrowFunction | Kind::FunctionExpression)) || d.type_node().is_some() {
            return;
        }
        let Some(name) = d.name().filter(|n| n.kind() == Kind::Identifier).map(|n| n.text()) else { return };
        let (mut given, mut changes) = (false, false);
        super::scope::walk(self.f.file.as_node(), &mut |n| {
            if n.kind() == Kind::BinaryExpression && ast::is_assignment_expression(n, false) {
                let left = n.as_binary_expression().left;
                let is = |n: P<Node>| n.kind() == Kind::Identifier && n.text() == name;
                changes |= is(left);
                given |= left.kind() == Kind::PropertyAccessExpression && left.expression().is_some_and(is);
            }
            true
        });
        if given && !changes {
            self.edits.push(Edit { at: start..start + word.len() - 1, text: "const".into() });
        }
    }

    fn cast(&mut self, e: P<Node>, t: P<Node>, word: &str) {
        let t = self.ty(t);
        let low = matches!(e.kind(), Kind::ArrowFunction | Kind::ConditionalExpression | Kind::YieldExpression | Kind::FunctionExpression)
            || e.kind() == Kind::BinaryExpression && !matches!(e.as_binary_expression().operator_token.kind(), Kind::PlusToken | Kind::MinusToken | Kind::AsteriskToken | Kind::SlashToken);
        let (start, end) = (self.f.start(e), self.f.end(e));
        if low {
            self.add(start, "(");
        }
        self.visit(e);
        self.add(end, format!("{} {word} {t}", if low { ")" } else { "" }));
    }

    /// A value whose place has a type.
    fn held(&mut self, e: P<Node>, t: P<Node>) {
        let word = if matches!(e.kind(), Kind::ArrowFunction | Kind::FunctionExpression) { "satisfies" } else { "as" };
        let t = self.ty(t);
        let low = matches!(e.kind(), Kind::ArrowFunction | Kind::ConditionalExpression | Kind::FunctionExpression | Kind::YieldExpression | Kind::BinaryExpression);
        if low {
            self.add(self.f.start(e), "(");
        }
        self.after.push((self.f.end(e), format!("{} {word} {t}", if low { ")" } else { "" })));
    }

    fn parameter(&mut self, p: P<Node>) {
        let d = p.as_parameter_declaration();
        let t = d.type_.get().filter(|t| from_comment(*t));
        let question = (d.question_token.get().is_some_and(from_comment) || self.optional.contains(&offset(p.pos()))) && d.initializer().is_none() && d.dot_dot_dot_token().is_none();
        let given = if t.is_none() { self.given.get(&offset(p.pos())).cloned() } else { None };
        if t.is_none() && !question && given.is_none() {
            return;
        }
        let rest = d.dot_dot_dot_token().is_some();
        let mut text = match t {
            Some(t) => self.ty(t),
            None => given.unwrap_or("any".into()),
        };
        let each = |c: &mut tsrs_checker::Checker, t: P<Node>| {
            let (own, all) = (c.get_type_at_location(t), c.get_type_at_location(d.name));
            c.type_to_string_exported(own) != c.type_to_string_exported(all)
        };
        if rest && t.is_some_and(|t| t.kind() != Kind::JSDocVariadicType && each(self.f.checker, t)) && !(text.ends_with(']') || text.contains("Array<") || text == "any") {
            // `@param {string} rest` of `...rest` means each of them.
            text = if text.contains(' ') { format!("({text})[]") } else { format!("{text}[]") };
        }
        let all: &[P<Node>] = p.parent().map_or(&[], |f| f.parameters());
        let after = all.iter().skip_while(|o| **o != p).skip(1);
        let last = after.clone().all(|o| {
            let o = o.as_parameter_declaration();
            o.question_token.get().is_some() || o.initializer().is_some() || o.dot_dot_dot_token().is_some()
        });
        let end = self.f.end(d.name);
        match (question, last) {
            (true, true) => self.add(end, format!("?: {text}")),
            (true, false) => self.add(end, format!(": {text}{}", if text == "any" { "" } else { " | undefined" })),
            _ => self.add(end, format!(": {text}")),
        }
    }

    fn function(&mut self, n: P<Node>) {
        let data = n.function_like_data().expect("asked before");
        let list: Vec<P<Node>> = n.parameters().to_vec();
        let real: Vec<P<Node>> = list.iter().copied().filter(|p| !from_comment(*p)).collect();
        let start = self.f.start(n);
        let from = n.name().map_or(start, |m| self.f.end(m));
        let body = n.body().map_or(self.f.end(n), |b| self.f.start(b));
        // The bracket before the first parameter, or the first one that is not in a comment.
        let open = match real.first() {
            Some(p) => {
                let p = self.f.start(*p);
                let before = self.f.text[..p].trim_end();
                if before.ends_with('(') { Some(before.len() - 1) } else { self.token(from..p, '(') }
            }
            None => self.token(from..body, '('),
        };
        let close = self.token(real.last().map_or(open.map_or(from, |o| o + 1), |p| self.f.end(*p))..body, ')');
        let result = n.type_node().filter(|t| from_comment(*t)).filter(|_| !matches!(n.kind(), Kind::Constructor | Kind::SetAccessor));
        let mut generic: Vec<P<Node>> = data.type_parameters().map_or(Vec::new(), |t| t.nodes().to_vec());
        generic.retain(|t| from_comment(*t));
        let typed = result.is_some() || !generic.is_empty() || real.iter().any(|p| p.type_node().is_some_and(from_comment) || p.question_token().is_some_and(from_comment) || self.optional.contains(&offset(p.pos())) || self.given.contains_key(&offset(p.pos())));
        let bare = open.is_none() && n.kind() == Kind::ArrowFunction;
        if bare && typed {
            // `x => x`
            self.add(self.f.start(real[0]), "(");
        }
        if !generic.is_empty() && let Some(open) = open {
            let mut text = self.generic(&generic);
            if n.kind() == Kind::ArrowFunction && self.f.text.contains("</") && !text.contains([',', ' ']) {
                // Else it would be a tag in a `.tsx` file.
                text = text.replace('>', ",>");
            }
            self.add(open, text);
        }
        if let (Some(this), Some(open)) = (list.first().filter(|p| from_comment(**p)), open) {
            self.used.insert(offset(this.pos()));
            if let Some(t) = this.type_node() {
                let t = self.ty(t);
                self.add(open + 1, format!("this: {t}{}", if real.is_empty() { "" } else { ", " }));
            }
        }
        let builds = n.kind() == Kind::FunctionDeclaration || n.kind() == Kind::FunctionExpression && n.parent().is_some_and(|p| p.kind() == Kind::VariableDeclaration);
        if builds && !list.first().is_some_and(|p| p.name().is_some_and(|n| n.kind() == Kind::Identifier && n.text() == "this")) && data.full_signature.get().is_none() && n.body().is_some_and(uses_this) && let Some(open) = open {
            // Nothing says what it is.
            self.add(open + 1, if real.is_empty() { "this: any" } else { "this: any, " });
            let name = n.name().or_else(|| n.parent().and_then(|p| p.name())).filter(|n| !word(*n).is_empty());
            if let Some(name) = name.filter(|_| n.body().is_some_and(|b| { let mut all = Vec::new(); assigned(b, &mut all); !all.is_empty() })) {
                self.notes.push(format!("`{}` builds objects without being a class: TypeScript knows `new` for classes only. `semadex fixes` at its name says whether it can be made one", name.text()));
            }
        }
        let result = match result {
            Some(t) => {
                let mut t = self.ty(t);
                let is_async = n.modifier_nodes().iter().any(|m| m.kind() == Kind::AsyncKeyword);
                let steps = n.body_data().is_some_and(|b| b.asterisk_token.is_some());
                if is_async && !steps && !t.starts_with("Promise<") && !t.contains("Promise") && t != "any" {
                    t = format!("Promise<{t}>");
                }
                format!(": {t}")
            }
            None => String::new(),
        };
        let end = close.map(|c| c + 1);
        match (bare && typed, end) {
            (true, _) => self.after.push((self.f.end(real[0]), format!("){result}"))),
            (_, Some(at)) if !result.is_empty() => self.add(at, result),
            _ => {}
        }
        if let Some(t) = data.full_signature.get().filter(|t| from_comment(*t)) {
            let function = matches!(n.kind(), Kind::ArrowFunction | Kind::FunctionExpression);
            let t = self.ty(t);
            if function {
                self.add(start, "(");
                self.after.push((self.f.end(n), format!(" satisfies {t})")));
            } else {
                if let Some(open) = open.filter(|_| n.body().is_some_and(uses_this)) {
                    self.add(open + 1, format!("this: ThisParameterType<{t}>{}", if real.is_empty() { "" } else { ", " }));
                }
                for (i, p) in real.iter().enumerate() {
                    let at = self.f.end(p.as_parameter_declaration().name);
                    self.add(at, format!(": Parameters<{t}>[{i}]"));
                }
                if let Some(at) = end {
                    self.add(at, format!(": ReturnType<{t}>"));
                }
            }
        }
    }

    /// The first such sign outside of comments and strings.
    fn token(&self, range: Range<usize>, sign: char) -> Option<usize> {
        let text = self.f.text;
        let mut at = range.start;
        while at < range.end {
            let rest = &text[at..range.end];
            if rest.starts_with("/*") {
                at += rest.find("*/").map_or(rest.len(), |i| i + 2);
            } else if rest.starts_with("//") {
                at += rest.find('\n').unwrap_or(rest.len());
            } else {
                let c = rest.chars().next()?;
                if c == sign {
                    return Some(at);
                }
                at += c.len_utf8();
            }
        }
        None
    }

    fn class(&mut self, n: P<Node>) {
        let data = n.class_like_data().expect("asked before");
        let real: Vec<P<Node>> = data.heritage_clauses.get().map_or(Vec::new(), |h| h.nodes().to_vec());
        let extends = real.iter().copied().find(|h| !from_comment(*h));
        let name_end = n.name().map_or_else(|| self.token(self.f.start(n)..self.f.end(n), 'c').map_or(0, |c| c + 5), |m| self.f.end(m));
        let generic: Vec<P<Node>> = data.type_parameters.get().map_or(Vec::new(), |t| t.nodes().iter().copied().filter(|t| from_comment(*t)).collect());
        if !generic.is_empty() {
            let text = self.generic(&generic);
            self.add(name_end, text);
        }
        if let Some(e) = extends {
            let target = e.as_heritage_clause().types.get().nodes()[0];
            let given: Vec<P<Node>> = target.type_arguments().iter().copied().filter(|t| from_comment(*t)).collect();
            if !given.is_empty() {
                let list: Vec<String> = given.iter().map(|t| self.ty(*t)).collect();
                self.add(self.f.end(target.as_expression_with_type_arguments().expression), format!("<{}>", list.join(", ")));
            }
        }
        let implements: Vec<P<Node>> = real.iter().copied().filter(|h| from_comment(*h)).flat_map(|h| h.as_heritage_clause().types.get().nodes().to_vec()).collect();
        if !implements.is_empty() {
            let list: Vec<String> = implements.iter().map(|t| self.ty(*t)).collect();
            self.add(extends.map_or(name_end, |e| self.f.end(e)), format!(" implements {}", list.join(", ")));
        }
        self.properties(n);
    }

    /// Declares what methods set on `this`.
    fn properties(&mut self, class: P<Node>) {
        let mut set: Vec<P<Node>> = Vec::new();
        for m in class.members().iter().copied().filter(|m| !from_comment(*m) && !m.modifier_nodes().iter().any(|m| m.kind() == Kind::StaticKeyword)) {
            if m.kind() == Kind::PropertyDeclaration {
                continue;
            }
            for c in m.iter_children() {
                assigned(c, &mut set);
            }
        }
        // The constructor tells the most.
        set.sort_by_key(|a| !ast::find_ancestor(*a, |p| matches!(p.kind(), Kind::Constructor | Kind::MethodDeclaration)).is_some_and(|p| p.kind() == Kind::Constructor));
        let Some(symbol) = class.symbol() else { return };
        let own = self.f.checker.get_declared_type_of_symbol_exported(symbol);
        let bases = self.f.checker.get_base_types_exported(own);
        let mut lines: Vec<String> = Vec::new();
        let mut seen: Vec<String> = class.members().iter().filter(|m| m.kind() != Kind::Constructor).filter_map(|m| m.name().map(|n| self.f.slice(n).to_owned())).collect();
        let named: Vec<(P<Node>, String)> = set.iter().map(|a| (*a, a.as_binary_expression().left.name().map_or(String::new(), |n| n.text().to_owned()))).collect();
        for (a, name) in &named {
            if name.is_empty() || name.starts_with('#') || seen.contains(name) || bases.iter().any(|b| self.f.checker.get_property_of_type_exported(*b, name).is_some()) {
                continue;
            }
            seen.push(name.clone());
            // Where one of them has a type, that is it.
            let a = named.iter().find(|(o, n)| n == name && o.as_binary_expression().type_.get().is_some_and(from_comment)).map_or(*a, |(o, _)| *o);
            let mut words = self.modifiers(a);
            let mut about = String::new();
            let t = match a.as_binary_expression().type_.get().filter(|t| from_comment(*t)) {
                Some(t) => {
                    let (open, close) = self.comment_at(offset(t.pos()));
                    about = plain(rest_of(&self.f.text[open..close]));
                    Some(self.ty(t))
                }
                None => {
                    let p = self.f.checker.get_property_of_type_exported(own, name);
                    p.and_then(|p| {
                        let t = self.f.checker.get_type_of_symbol_exported(p);
                        written(self.f, t, class, &mut self.imports)
                    })
                }
            };
            if !words.is_empty() {
                words.push("");
            }
            let t = t.map_or(String::new(), |t| format!(": {t}"));
            let about = if about.is_empty() { String::new() } else { comment(&about) + "\n" };
            lines.push(format!("{about}{}{name}{t}{}", words.join(" "), self.f.semi));
        }
        self.added(class, bases, &mut seen, &mut lines);
        if lines.is_empty() {
            return;
        }
        let members = class.members();
        let outer = self.f.indent(self.f.start(class)).to_owned();
        let indent = members.first().map_or(format!("{outer}{}", self.f.unit), |m| self.f.indent(self.f.start(*m)).to_owned());
        let from = class.name().map_or(self.f.start(class), |n| self.f.end(n));
        let from = class.class_like_data().and_then(|c| c.heritage_clauses.get()).and_then(|h| h.nodes().iter().rfind(|h| !from_comment(**h)).copied()).map_or(from, |h| self.f.end(h));
        let Some(open) = self.token(from..self.f.end(class), '{') else { return };
        let text = lines.iter().map(|l| format!("\n{indent}{}", l.replace('\n', &format!("\n{indent}")))).collect::<String>();
        self.add(open + 1, text + "\n");
    }

    /// `A.b = c`, `A.prototype.b = c` and `Object.defineProperty(A, "b", c)` of a class `A`.
    fn added(&mut self, class: P<Node>, bases: &[P<tsrs_checker::Type>], seen: &mut Vec<String>, lines: &mut Vec<String>) {
        let Some(name) = class.name().map(|n| n.text()) else { return };
        // Whether it is of the class itself, or of its objects.
        let side = |n: P<Node>| match n.kind() {
            Kind::Identifier if n.text() == name => Some(true),
            Kind::PropertyAccessExpression if n.name().is_some_and(|m| m.text() == "prototype") && n.expression().is_some_and(|e| e.kind() == Kind::Identifier && e.text() == name) => Some(false),
            _ => None,
        };
        let mut found: Vec<(bool, String, Option<P<Node>>)> = Vec::new();
        super::scope::walk(self.f.file.as_node(), &mut |n| {
            if n.kind() == Kind::BinaryExpression && n.as_binary_expression().operator_token.kind() == Kind::EqualsToken {
                let b = n.as_binary_expression();
                if b.left.kind() == Kind::PropertyAccessExpression && let (Some(on), Some(m)) = (b.left.expression().and_then(side), b.left.name()) {
                    found.push((on, m.text().to_owned(), Some(b.right.get())));
                }
            } else if n.kind() == Kind::CallExpression && let [on, m, how] = n.arguments() && n.as_call_expression().expression.name().is_some_and(|n| n.text() == "defineProperty") && m.kind() == Kind::StringLiteral && let Some(on) = side(*on) {
                let value = (how.kind() == Kind::ObjectLiteralExpression).then(|| how.as_object_literal_expression().properties.nodes()).and_then(|p| p.iter().find(|p| p.kind() == Kind::PropertyAssignment && p.name().is_some_and(|n| word(n) == "value")));
                found.push((on, m.text().to_owned(), value.map(|p| p.as_property_assignment().initializer.get())));
            }
            true
        });
        for (on, member, value) in found {
            let key = if on { format!("static {member}") } else { member.clone() };
            let known = class.members().iter().any(|m| ast::is_static(*m) == on && m.name().is_some_and(|n| word(n) == member));
            if known || member == "prototype" || !super::is_identifier(&member) || seen.contains(&key) || !on && bases.iter().any(|b| self.f.checker.get_property_of_type_exported(*b, &member).is_some()) {
                continue;
            }
            let t = value.and_then(|v| {
                let t = self.f.checker.get_type_at_location(v);
                let t = self.f.checker.get_base_type_of_literal_type(t);
                written(self.f, t, class, &mut self.imports)
            });
            lines.push(format!("declare {}{member}: {}{}", if on { "static " } else { "" }, t.unwrap_or("any".into()), self.f.semi));
            seen.push(key);
        }
    }

    fn comment_at(&self, at: usize) -> (usize, usize) {
        let open = self.f.text[..at].rfind("/**").unwrap_or(at);
        (open, self.f.text[at..].find("*/").map_or(self.f.text.len(), |i| at + i + 2))
    }

    /// `this.a = b` and `exports.a = b` with a type.
    fn assignment(&mut self, n: P<Node>) {
        let b = n.as_binary_expression();
        let Some(t) = b.type_.get().filter(|t| from_comment(*t)) else { return };
        // The declaration may have it, and TypeScript reads none on `a[b] = c`.
        if self.used.contains(&offset(t.pos())) || b.left.kind() != Kind::PropertyAccessExpression {
            return;
        }
        self.held(b.right.get(), t);
    }

    /// `@typedef`, `@callback`, `@import` and `@overload`.
    fn declared(&mut self, n: P<Node>) {
        let at = self.start(n);
        let (open, close) = self.comment_at(at);
        self.used.insert(at);
        let top = n.parent().is_none_or(|p| p.kind() == Kind::SourceFile);
        let semi = self.f.semi;
        match n.kind() {
            Kind::JSTypeAliasDeclaration => {
                let d = n.as_type_alias_declaration();
                let name = d.name().text().to_owned();
                let generic = d.type_parameters.get().map_or(String::new(), |t| self.generic(t.nodes()));
                let t = d.type_.get().map_or("any".into(), |t| self.ty(t));
                let mut about = self.about(at, true);
                if about.is_empty() && !self.aliases.iter().any(|a| a.comment.start == open) {
                    about = plain(&self.f.text[open + 3..open + 3 + tags(&self.f.text[open + 3..close]).first().copied().unwrap_or(0)]);
                }
                let about = if about.is_empty() { String::new() } else { comment(&about) + "\n" };
                let text = format!("{about}\u{1}type {name}{generic} = {t}{semi}");
                self.aliases.push(Alias { name, comment: open..close, top, text, dropped: false });
            }
            Kind::JSImportDeclaration => {
                let d = n.as_import_declaration();
                let (Some(clause), module) = (d.import_clause, d.module_specifier) else { return };
                let clause = plain(&self.piece(self.start(clause)..offset(clause.end()), Vec::new())).replace('\n', " ");
                let module = self.piece(self.start(module)..offset(module.end()), Vec::new());
                // `import type a, { b }` is not allowed.
                let clauses = match clause.split_once(',') {
                    Some((one, more)) if !one.contains('{') => vec![one.trim(), more.trim()],
                    _ => vec![clause.as_str()],
                };
                let text = clauses.iter().map(|c| format!("import type {c} from {module}{semi}")).collect::<Vec<_>>().join("\n");
                self.aliases.push(Alias { name: String::new(), comment: open..close, top, text, dropped: false });
            }
            Kind::FunctionDeclaration | Kind::MethodDeclaration | Kind::Constructor => {
                let head = self.signature(n, ": ");
                let mut host = close;
                loop {
                    host += self.f.text[host..].len() - self.f.text[host..].trim_start().len();
                    match self.f.text[host..].strip_prefix("/*").and_then(|t| t.find("*/")) {
                        Some(i) => host += i + 4,
                        None => break,
                    }
                }
                let last = self.f.text[close..host].trim().is_empty();
                let line = &self.f.text[host..];
                let before = line.split(['(']).next().unwrap_or("").replace("async ", "").replace("get ", "");
                let head = if n.kind() == Kind::Constructor { head.split("): ").next().unwrap_or(&head).to_owned() + ")" } else { head };
                let indent = self.f.indent(host).to_owned();
                // Below its own comment.
                if last {
                    self.add(host, format!("{}{head}{semi}\n{indent}", before.trim_end()));
                } else {
                    let below = (self.f.line_end(close) + 1).min(host);
                    self.add(below, format!("{indent}{}{head}{semi}\n", before.trim_end()));
                }
                // All that is in the comment of an overload is said by its head.
                let inside = &self.f.text[at..close];
                let own = tags(inside);
                let next = own.iter().skip(1).copied().find(|i| inside[*i..].starts_with("@overload"));
                for i in own.iter().copied().filter(|i| next.is_none_or(|n| *i < n)) {
                    self.used.insert(at + i);
                }
            }
            _ => {}
        }
    }

    /// Takes out of the comments what the code says now, and puts the types there that they declare.
    fn comments(&mut self, exported: bool) {
        let mut done: Vec<Range<usize>> = Vec::new();
        for &u in &self.used.clone() {
            let (open, close) = self.comment_at(u);
            if done.iter().any(|d| d.start == open) || !self.f.text[open..].starts_with("/**") {
                continue;
            }
            done.push(open..close);
            let own: Vec<&Alias> = self.aliases.iter().filter(|a| a.comment.start == open).collect();
            let indent = self.f.indent(open).to_owned();
            let used: Vec<usize> = self.used.range(open..close).map(|u| u - open).collect();
            // A property has the words of its comment now.
            let moved = own.is_empty() && self.is_of_property(close);
            let left = if moved { None } else { without(&self.f.text[open..close], &used, !own.is_empty()) };
            let mut types: Vec<String> = Vec::new();
            for a in own.iter().filter(|a| !a.dropped) {
                let export = if exported && a.top && !a.name.is_empty() { "export " } else { "" };
                types.push(a.text.replace('\u{1}', export).replace('\n', &format!("\n{indent}")));
            }
            let text = types.into_iter().chain(left).collect::<Vec<_>>().join(&format!("\n{indent}"));
            if text.is_empty() {
                let line = self.f.line_start(open);
                let end = self.f.line_end(close);
                let alone = self.f.text[line..open].trim().is_empty();
                let at = if alone && self.f.text[close..end].trim().is_empty() {
                    line..(end + 1 + usize::from(self.f.text[end..].starts_with('\r'))).min(self.f.text.len())
                } else {
                    let space = self.f.text[close..].len() - self.f.text[close..].trim_start_matches(' ').len();
                    open..close + space
                };
                self.edits.push(Edit { at, text });
            } else if text != self.f.text[open..close] {
                self.edits.push(Edit { at: open..close, text });
            }
        }
    }

    fn is_of_property(&self, close: usize) -> bool {
        let rest = self.f.text[close..].trim_start();
        let (name, value) = rest.split_once('=').unwrap_or((rest, ""));
        let name = name.trim_end().trim_end_matches(';');
        !value.is_empty() && name.strip_prefix("this.").is_some_and(super::is_identifier)
    }
}

/// The text of a name, or nothing for `[a]` and `{ a }`.
fn word(n: P<Node>) -> &'static str {
    if matches!(n.kind(), Kind::Identifier | Kind::StringLiteral | Kind::PrivateIdentifier | Kind::NumericLiteral) { n.text() } else { "" }
}

fn uses_this(n: P<Node>) -> bool {
    if n.kind() == Kind::ThisKeyword {
        return true;
    }
    let own = matches!(n.kind(), Kind::FunctionExpression | Kind::FunctionDeclaration | Kind::MethodDeclaration | Kind::GetAccessor | Kind::SetAccessor) || n.class_like_data().is_some();
    !own && !from_comment(n) && n.iter_children().into_iter().any(uses_this)
}

/// Assignments to properties of the same `this`.
fn assigned(n: P<Node>, out: &mut Vec<P<Node>>) {
    if from_comment(n) && !matches!(n.kind(), Kind::AsExpression | Kind::SatisfiesExpression) || matches!(n.kind(), Kind::FunctionExpression | Kind::FunctionDeclaration) || n.class_like_data().is_some() {
        return;
    }
    if n.kind() == Kind::BinaryExpression {
        let b = n.as_binary_expression();
        let left = b.left;
        if b.operator_token.kind() == Kind::EqualsToken && left.kind() == Kind::PropertyAccessExpression && left.expression().is_some_and(|e| e.kind() == Kind::ThisKeyword) {
            out.push(n);
        }
    }
    for c in n.iter_children() {
        assigned(c, out);
    }
}

/// Where the tags of a comment begin.
pub fn tags(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let (mut depth, mut code) = (0i32, false);
    let mut last = ' ';
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = (depth - 1).max(0),
            '`' => code = !code,
            '\n' => code = false,
            '@' if depth == 0 && !code && (last.is_whitespace() || last == '*') && text[i + 1..].starts_with(|c: char| c.is_ascii_alphabetic()) => {
                // In the middle of a sentence it is none.
                let line = text[..i].rfind('\n').map_or(0, |l| l + 1);
                let before = text[line..i].trim_start().trim_start_matches(['/', '*']).trim();
                if before.is_empty() || before.starts_with('@') {
                    out.push(i);
                }
            }
            _ => {}
        }
        last = c;
    }
    out
}

/// A tag's word with its `{type}`, its name, and the words after them.
fn parts(tag: &str, named: bool) -> (&str, &str, &str) {
    let word = tag[1..].find(|c: char| !c.is_ascii_alphanumeric()).map_or(tag.len(), |i| i + 1);
    let mut at = word;
    let skip = |at: usize| tag.len() - tag[at..].trim_start_matches([' ', '\t']).len();
    if tag[skip(at)..].starts_with('{') {
        at = skip(at);
        let mut depth = 0;
        for (i, c) in tag[at..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                at += i + 1;
                break;
            }
        }
    }
    let start = skip(at);
    let mut end = start;
    if named {
        end = if tag[start..].starts_with('[') {
            let mut depth = 0;
            tag[start..].char_indices().find(|(_, c)| {
                depth += match c { '[' => 1, ']' => -1, _ => 0 };
                depth == 0
            }).map_or(tag.len(), |(i, _)| start + i + 1)
        } else {
            tag[start..].find(char::is_whitespace).map_or(tag.len(), |i| start + i)
        };
    }
    (&tag[..word], &tag[start..end], &tag[end..])
}

/// The words of a comment without its stars.
fn plain(text: &str) -> String {
    let text = text.trim_start_matches("/**").trim_end_matches("*/");
    let lines: Vec<&str> = text.lines().enumerate().map(|(i, l)| if i == 0 { l } else { l.trim_start().strip_prefix('*').unwrap_or(l) }).map(|l| l.strip_prefix(' ').unwrap_or(l).trim_end()).collect();
    let all = lines.join("\n");
    let all = all.trim();
    all.strip_prefix("- ").unwrap_or(all).trim().to_owned()
}

fn comment(text: &str) -> String {
    if text.contains('\n') { format!("/**\n * {}\n */", text.replace('\n', "\n * ").replace("* \n", "*\n")) } else { format!("/** {text} */") }
}

/// The words of a comment that belong to no type.
fn rest_of(text: &str) -> &str {
    let first = tags(text).first().copied().unwrap_or(text.len());
    if !text[3..first.max(3)].trim_matches(|c: char| c.is_whitespace() || c == '*').is_empty() {
        return &text[..first];
    }
    // `@type {A} what it is`
    let all = tags(text);
    let typed = all.iter().enumerate().find(|(_, i)| text[**i..].starts_with("@type"));
    typed.map_or("", |(n, i)| parts(&text[*i..all.get(n + 1).copied().unwrap_or(text.len())], false).2)
}

/// A comment without what the code says now. `None` when nothing is left. With `declares`, the
/// words before the first tag went to the type.
fn without(text: &str, used: &[usize], declares: bool) -> Option<String> {
    let all = tags(text);
    let mut out = String::new();
    let first = all.first().copied().unwrap_or(text.len());
    let ends = |t: &str| t.trim_end_matches("*/").trim_end_matches([' ', '\t']).to_owned();
    if !declares {
        out += &text[..first];
    } else {
        out += "/**";
        out += text[..first].rfind('\n').map_or(" ", |i| &text[i..first]);
    }
    for (n, &at) in all.iter().enumerate() {
        let end = all.get(n + 1).copied().unwrap_or(text.len());
        let tag = &text[at..end];
        if !used.iter().any(|u| (at..end).contains(u)) {
            out += tag;
            continue;
        }
        let word = tag[1..].split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("");
        let named = !matches!(word, "returns" | "return" | "yields" | "type");
        let keeps = matches!(word, "param" | "arg" | "argument" | "returns" | "return" | "template");
        let (head, name, rest) = parts(tag, named);
        let words = plain(rest);
        if keeps && !words.is_empty() && !declares {
            let name = name.trim_start_matches('[').trim_end_matches(']').split('=').next().unwrap_or("").trim();
            out += head;
            if !name.is_empty() {
                out += &format!(" {name}");
            }
            if !rest.starts_with(char::is_whitespace) {
                out.push(' ');
            }
            out += rest;
        } else if word == "type" && !words.is_empty() {
            out += rest.trim_start_matches([' ', '\t']).trim_start_matches("- ");
        } else if let Some(i) = rest.rfind('\n').filter(|_| end < text.len()) {
            // The start of the next tag's line stays, and this tag's goes.
            let line = out.rfind('\n').unwrap_or(out.len());
            if out[line..].trim_matches(|c: char| c.is_whitespace() || c == '*').is_empty() && line < out.len() {
                out.truncate(line);
                out += &rest[i..];
            }
        }
    }
    let out = ends(&out);
    // Without empty lines where tags were.
    let mut lines: Vec<&str> = out.lines().collect();
    let empty = |l: &str| l.trim().trim_start_matches('/').trim_matches('*').trim().is_empty();
    while lines.len() > 1 && empty(lines[lines.len() - 1]) {
        lines.pop();
    }
    while lines.len() > 1 && lines[0].trim() == "/**" && empty(lines[1]) {
        lines.remove(1);
    }
    if lines.iter().all(|l| empty(l)) {
        return None;
    }
    let several = text.contains('\n');
    if !several || lines.len() == 1 {
        return Some(format!("{} */", lines.join("\n").trim_end()));
    }
    let indent = &lines[1][..lines[1].len() - lines[1].trim_start().len()];
    Some(format!("{}\n{indent}*/", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_lose_what_the_code_says() {
        let all = |t: &str| without(t, &tags(t), false);
        assert_eq!(all("/** @type {string} */"), None);
        assert_eq!(all("/**\n * Adds.\n * @param {string} a the first\n * @param {number=} b\n * @returns {void}\n */").unwrap(), "/**\n * Adds.\n * @param a the first\n */");
        assert_eq!(all("/**\n * @param {string} [a=1] - x\n * @returns {{ a: b }} y\n */").unwrap(), "/**\n * @param a - x\n * @returns y\n */");
        let t = "/**\n * Adds.\n *\n * @private\n * @returns {void}\n * @deprecated no\n */";
        assert_eq!(without(t, &[t.find("@returns").unwrap()], false).unwrap(), "/**\n * Adds.\n *\n * @private\n * @deprecated no\n */");
        assert_eq!(all("/** @type {string} the name */").unwrap(), "/** the name */");
        assert_eq!(comment("a\n\nb"), "/**\n * a\n *\n * b\n */");
    }
}
