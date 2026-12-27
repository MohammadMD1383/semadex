//! What one file takes from others and gives to them, read from its syntax alone.

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use std::collections::{BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::Path;

/// What is used of a module.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Wanted {
    Name(String),
    /// Everything it exports, or it can't be told what.
    All,
    /// It only has to run.
    Nothing,
}

/// When a file needs another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum When {
    /// Before it runs itself.
    First,
    /// While it runs.
    Later,
    /// Only for its types, which are gone at run time.
    Never,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    pub from: String,
    pub wanted: Vec<Wanted>,
    pub line: usize,
    pub when: When,
    pub require: bool,
    /// The `a` of `const a = require(..)`.
    pub local: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Export {
    pub name: String,
    pub kind: &'static str,
    pub line: usize,
    /// Its own file uses it as well.
    pub used_here: bool,
    /// The function whose call gives the value: calling it may be what counts.
    pub made_by: Option<String>,
    /// Its comment has the tag `@public`.
    pub public: bool,
}

impl Export {
    pub fn is_at(&self, line: usize, name: &str) -> bool {
        self.line == line && (self.name == name || self.name == "default")
    }
}

/// `export { from as name } from "module"`. Without a name: `export * from "module"`.
#[derive(Debug, PartialEq)]
pub struct Passed {
    pub name: Option<String>,
    pub wanted: Wanted,
    pub from: String,
    pub line: usize,
    pub at_load: bool,
}

/// Something of another file that a unit uses.
#[derive(Debug, Clone, PartialEq)]
pub struct Need {
    pub from: String,
    pub wanted: Wanted,
    pub require: bool,
    /// Only as a type.
    pub types: bool,
}

/// A declaration at the top of a file, or everything else there, which runs when it is loaded.
#[derive(Debug, Default)]
pub struct Unit {
    /// None for what runs when the file is loaded.
    pub name: String,
    pub exports: Vec<String>,
    /// The lines that it begins and ends on.
    pub lines: (usize, usize),
    /// The code without comments.
    pub hash: u64,
    /// Other units of the file, and whether only as types.
    pub here: Vec<(usize, bool)>,
    pub needs: Vec<Need>,
    /// As in `Parsed::strings`.
    pub strings: Vec<(String, bool)>,
}

#[derive(Default, Debug)]
pub struct Parsed {
    /// The first is what runs when the file is loaded.
    pub units: Vec<Unit>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
    pub passed: Vec<Passed>,
    /// Strings that may name files, with whether the file is only replaced by a mock.
    pub strings: Vec<(String, bool)>,
    /// Calls `test(..)` or the like at the top.
    pub tests: bool,
    /// Has imports or exports.
    pub module: bool,
    /// Assigns to `exports` or `module.exports` in ways that are understood.
    pub common: bool,
    /// Has JSX, with the package that `@jsxImportSource` names for it.
    pub jsx: Option<String>,
}

pub const TESTS: [&str; 7] = ["describe", "it", "test", "suite", "context", "specify", "Deno"];
/// Files with other languages around their scripts.
pub const MIXED: [&str; 4] = ["vue", "svelte", "astro", "mdx"];

/// How a name of an import is used in the file.
#[derive(Default, Clone)]
struct Uses {
    /// Only `ns.member`, with these members.
    members: BTreeSet<String>,
    whole: bool,
    /// Used other than as a type.
    value: bool,
}

#[derive(Default)]
struct Visitor {
    names: HashMap<String, Uses>,
    imports: Vec<Import>,
    strings: Vec<(String, bool)>,
    lines: Vec<usize>,
    in_type: usize,
    jsx: bool,
}

/// A string without a half of a surrogate pair, which no file is named after.
fn value<'b>(s: &'b StringLiteral) -> &'b str {
    s.value.as_str().unwrap_or("")
}

fn line_of(lines: &[usize], at: u32) -> usize {
    lines.partition_point(|&l| l <= at as usize)
}

/// The names taken by `{ a, b: c }`, or `None` with a rest or a computed key.
fn taken(pattern: &BindingPattern) -> Option<Vec<Wanted>> {
    let BindingPattern::ObjectPattern(o) = pattern else { return None };
    if o.rest.is_some() {
        return None;
    }
    o.properties.iter().map(|p| p.key.static_name().and_then(|n| Some(Wanted::Name(n.as_str()?.to_owned())))).collect()
}

/// `require("x")` or `import("x")`, awaited or not, and whether it is the first.
fn loads<'b>(e: &'b Expression) -> Option<(&'b str, u32, bool)> {
    match e.get_inner_expression() {
        Expression::AwaitExpression(a) => loads(&a.argument),
        Expression::ImportExpression(i) => match i.source.get_inner_expression() {
            Expression::StringLiteral(s) => Some((value(s), i.span.start, false)),
            _ => None,
        },
        Expression::CallExpression(c) => c.common_js_require().map(|s| (value(s), c.span.start, true)),
        _ => None,
    }
}

impl Visitor {
    fn import(&mut self, (from, at, require): (&str, u32, bool), wanted: Vec<Wanted>) {
        let when = if require { When::First } else { When::Later };
        self.imports.push(Import { from: from.into(), wanted, line: line_of(&self.lines, at), when, require, local: None });
    }

    fn string(&mut self, s: &str, mocked: bool) {
        // Paths and globs. Everything else that has a dot or a slash is not found on the disk later.
        if s.len() < 300 && s.contains(['.', '/']) && !s.contains(char::is_whitespace) && !s.contains("://") {
            self.strings.push((s.to_owned(), mocked));
        }
    }

    fn member(&mut self, name: &str, member: &str) {
        let value = self.in_type == 0;
        let uses = self.names.entry(name.to_owned()).or_default();
        uses.members.insert(member.to_owned());
        uses.value |= value;
    }
}

impl<'a> Visit<'a> for Visitor {
    fn visit_import_declaration(&mut self, _: &ImportDeclaration<'a>) {}
    fn visit_export_from_declaration(&mut self, _: &ExportFromDeclaration<'a>) {}
    fn visit_export_all_declaration(&mut self, _: &ExportAllDeclaration<'a>) {}

    fn visit_export_named_declaration(&mut self, d: &ExportNamedDeclaration<'a>) {
        // Exporting a name is no use of it, but an imported module goes on to others whole.
        for s in &d.specifiers {
            let uses = self.names.entry(s.local.name().to_string()).or_default();
            uses.whole = true;
            uses.value |= !d.export_kind.is_type() && !s.export_kind.is_type();
        }
    }

    fn visit_identifier_reference(&mut self, i: &IdentifierReference<'a>) {
        let value = self.in_type == 0;
        let uses = self.names.entry(i.name.to_string()).or_default();
        uses.whole = true;
        uses.value |= value;
    }

    fn visit_ts_type_name(&mut self, n: &TSTypeName<'a>) {
        self.in_type += 1;
        walk::walk_ts_type_name(self, n);
        self.in_type -= 1;
    }

    fn visit_ts_qualified_name(&mut self, q: &TSQualifiedName<'a>) {
        match &q.left {
            TSTypeName::IdentifierReference(i) => self.member(&i.name, &q.right.name),
            _ => walk::walk_ts_qualified_name(self, q),
        }
    }

    fn visit_jsx_element(&mut self, e: &JSXElement<'a>) {
        self.jsx = true;
        walk::walk_jsx_element(self, e);
    }

    fn visit_jsx_fragment(&mut self, f: &JSXFragment<'a>) {
        self.jsx = true;
        walk::walk_jsx_fragment(self, f);
    }

    fn visit_jsx_member_expression(&mut self, m: &JSXMemberExpression<'a>) {
        match &m.object {
            JSXMemberExpressionObject::IdentifierReference(i) => self.member(&i.name, &m.property.name),
            _ => walk::walk_jsx_member_expression(self, m),
        }
    }

    fn visit_static_member_expression(&mut self, m: &StaticMemberExpression<'a>) {
        if let Expression::Identifier(i) = m.object.get_inner_expression() {
            self.member(&i.name, &m.property.name);
        } else if let Some(load) = loads(&m.object) {
            self.import(load, vec![Wanted::Name(m.property.name.to_string())]);
        } else {
            walk::walk_static_member_expression(self, m);
        }
    }

    fn visit_variable_declarator(&mut self, d: &VariableDeclarator<'a>) {
        if let Some((load, names)) = d.init.as_ref().and_then(loads).zip(taken(&d.id)) {
            self.import(load, names);
        } else if let (BindingPattern::BindingIdentifier(i), Some(load @ (.., true))) = (&d.id, d.init.as_ref().and_then(loads)) {
            self.import(load, vec![Wanted::All]);
            self.imports.last_mut().expect("just added").local = Some(i.name.to_string());
        } else {
            walk::walk_variable_declarator(self, d);
        }
    }

    fn visit_import_expression(&mut self, i: &ImportExpression<'a>) {
        if let Expression::StringLiteral(s) = i.source.get_inner_expression() {
            self.import((value(s), i.span.start, false), vec![Wanted::All]);
        } else {
            walk::walk_import_expression(self, i);
        }
    }

    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        if let Some(s) = c.common_js_require() {
            return self.import((value(s), c.span.start, true), vec![Wanted::All]);
        }
        if let Expression::StaticMemberExpression(m) = &c.callee {
            // `import("x").then((m) => m.name)`, `.then(({ name }) => ..)`
            if let Some(load) = loads(&m.object).filter(|_| m.property.name == "then")
                && let Some(Argument::ArrowFunctionExpression(f)) = c.arguments.first()
                && let Some(p) = f.params.items.first()
            {
                let only = || {
                    let BindingPattern::BindingIdentifier(p) = &p.pattern else { return None };
                    let mut inside = Visitor::default();
                    inside.visit_arrow_function_body(&f.body);
                    let uses = inside.names.remove(p.name.as_str())?;
                    (!uses.whole).then(|| uses.members.into_iter().map(Wanted::Name).collect())
                };
                self.import(load, taken(&p.pattern).or_else(only).unwrap_or_else(|| vec![Wanted::All]));
                return self.visit_arguments(&c.arguments);
            }
            if matches!(m.property.name.as_str(), "mock" | "unmock" | "doMock" | "dontMock" | "unstable_mockModule")
                && let Some(Argument::StringLiteral(s)) = c.arguments.first()
            {
                self.string(value(s), true);
                self.visit_expression(&c.callee);
                return c.arguments.iter().skip(1).for_each(|a| self.visit_argument(a));
            }
        }
        walk::walk_call_expression(self, c);
    }

    fn visit_ts_import_type(&mut self, t: &TSImportType<'a>) {
        let mut q = t.qualifier.as_ref();
        while let Some(TSImportTypeQualifier::QualifiedName(n)) = q {
            q = Some(&n.left);
        }
        let wanted = match q {
            Some(TSImportTypeQualifier::Identifier(i)) => Wanted::Name(i.name.to_string()),
            _ => Wanted::All,
        };
        self.import((value(&t.source), t.span.start, false), vec![wanted]);
        self.imports.last_mut().expect("just added").when = When::Never;
        if let Some(a) = &t.type_arguments {
            self.visit_ts_type_parameter_instantiation(a);
        }
    }

    fn visit_string_literal(&mut self, s: &StringLiteral<'a>) {
        self.string(value(s), false);
    }

    fn visit_template_element(&mut self, t: &TemplateElement<'a>) {
        if let Some(s) = t.value.cooked.as_ref().and_then(|s| s.as_str()) {
            self.string(s, false);
        }
    }
}

fn declared<'b>(d: &'b Declaration, out: &mut Vec<(&'b str, &'static str, u32)>) {
    fn bound<'b>(p: &'b BindingPattern, kind: &'static str, out: &mut Vec<(&'b str, &'static str, u32)>) {
        match p {
            BindingPattern::BindingIdentifier(i) => out.push((i.name.as_str(), kind, i.span.start)),
            BindingPattern::ObjectPattern(o) => {
                o.properties.iter().for_each(|p| bound(&p.value, kind, out));
                o.rest.iter().for_each(|r| bound(&r.argument, kind, out));
            }
            BindingPattern::ArrayPattern(a) => {
                a.elements.iter().filter_map(|e| e.as_binding_pattern()).for_each(|p| bound(p, kind, out));
                a.rest.iter().for_each(|r| bound(&r.argument, kind, out));
            }
            BindingPattern::AssignmentPattern(a) => bound(&a.left, kind, out),
        }
    }
    let mut one = |i: &'b BindingIdentifier, kind| out.push((i.name.as_str(), kind, i.span.start));
    match d {
        Declaration::VariableDeclaration(v) => {
            for d in &v.declarations {
                let function = d.init.as_ref().is_some_and(|i| {
                    matches!(i.get_inner_expression(), Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_))
                });
                bound(&d.id, if function { "function" } else if v.kind.is_const() { "constant" } else { "variable" }, out);
            }
        }
        Declaration::FunctionDeclaration(f) => f.id.iter().for_each(|i| one(i, "function")),
        Declaration::ClassDeclaration(c) => c.id.iter().for_each(|i| one(i, "class")),
        Declaration::TSTypeAliasDeclaration(t) => one(&t.id, "type"),
        Declaration::TSInterfaceDeclaration(i) => one(&i.id, "interface"),
        Declaration::TSEnumDeclaration(e) => one(&e.id, "enum"),
        Declaration::TSImportEqualsDeclaration(i) => one(&i.id, "import"),
        Declaration::TSNamespaceDeclaration(n) => {
            // `namespace a.b` declares `a`.
            let name = n.id.span();
            out.push(("", "namespace", name.start));
        }
        _ => {}
    }
}

/// `register` for the `a` of `const a = register(..)`.
fn maker(d: &Declaration, name: &str) -> Option<String> {
    let Declaration::VariableDeclaration(v) = d else { return None };
    let is_it = |p: &BindingPattern| matches!(p, BindingPattern::BindingIdentifier(i) if i.name == name);
    match v.declarations.iter().find(|d| is_it(&d.id))?.init.as_ref()?.get_inner_expression() {
        Expression::CallExpression(c) => match &c.callee {
            Expression::Identifier(i) => Some(i.name.to_string()),
            Expression::StaticMemberExpression(m) => Some(m.property.name.to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// Where the scripts of a file in another language are.
pub fn script_ranges(file: &Path, text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    match file.extension().and_then(|e| e.to_str()) {
        Some("mdx") => {
            // Samples of code between fences are only shown.
            let (mut at, mut shown) = (0, false);
            for l in text.split_inclusive('\n') {
                shown ^= l.trim_start().starts_with("```");
                if !shown && (l.starts_with("import ") || l.starts_with("export ")) {
                    out.push(at..at + l.len());
                }
                at += l.len();
            }
            return out;
        }
        Some("astro") => {
            if let Some((code, _)) = text.strip_prefix("---").and_then(|t| t.split_once("\n---")) {
                out.push(3..3 + code.len());
            }
        }
        _ => {}
    }
    let mut at = out.first().map_or(0, |r| r.end);
    while let Some(open) = text[at..].find("<script").map(|i| at + i) {
        // An attribute can hold `>`: `generics="T extends Set<string>"`.
        let mut quote = None;
        let close = text[open..].find(|c| match quote {
            Some(q) => {
                quote = quote.filter(|_| c != q);
                false
            }
            None => {
                quote = Some(c).filter(|c| matches!(c, '"' | '\''));
                c == '>'
            }
        });
        let Some(begin) = close.map(|j| open + j + 1) else { break };
        let end = text[begin..].find("</script").map_or(text.len(), |j| begin + j);
        out.push(begin..end);
        at = end;
    }
    out
}

/// The scripts of a file in another language, with new lines before them, so that lines stay.
fn scripts(file: &Path, text: &str) -> Vec<String> {
    let blank = |upto: usize| "\n".repeat(text[..upto].matches('\n').count());
    let mut out = Vec::new();
    for r in script_ranges(file, text) {
        let open = text[..r.start].rfind("<script").unwrap_or(r.start);
        if let Some(src) = text[open..r.start].split_once("src=").map(|(_, s)| s.trim_matches(['"', '\'', '>', '/', ' '])) {
            out.push(format!("{}import {src:?}", blank(open)));
        }
        out.push(blank(r.start) + &text[r]);
    }
    out
}

pub fn is_mixed(file: &Path) -> bool {
    file.extension().and_then(|e| e.to_str()).is_some_and(|e| MIXED.contains(&e))
}

pub fn parse(file: &Path, text: &str) -> Parsed {
    if is_mixed(file) {
        let mut all = Parsed::default();
        for s in scripts(file, text) {
            // The markup uses what is imported, so nothing is known about how.
            let one = script(&s, SourceType::tsx(), true);
            all.imports.extend(one.imports);
            all.passed.extend(one.passed);
            all.strings.extend(one.strings);
        }
        all.units = vec![whole(&all, text)];
        return all;
    }
    if let Some((ts, _)) = crate::flow::for_syntax(file, text) {
        return script(&ts, SourceType::tsx(), false);
    }
    let kind = SourceType::from_path(file).unwrap_or_default();
    // Plain .js files can hold JSX.
    script(text, if kind.is_typescript() { kind } else { kind.with_jsx(true) }, false)
}

fn script(text: &str, kind: SourceType, markup: bool) -> Parsed {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, kind).parse();
    let lines: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
    let mut v = Visitor { lines, ..Default::default() };
    let mut pieces: Vec<Piece> = Vec::with_capacity(parsed.program.body.len());
    let mut all = Piece::default();
    // What JSX means when it is compiled in the old way.
    let pragma = |tag: &str| parsed.program.comments.iter().find_map(|c| c.content_span().source_text(text).split_once(tag)?.1.split_whitespace().next()).map(|n| n.split('.').next().unwrap_or(n));
    let for_jsx: Vec<&str> = pragma("@jsx ").into_iter().chain(pragma("@jsxFrag ")).chain(["React"]).collect();
    let mut jsx = false;
    for s in &parsed.program.body {
        v.visit_statement(s);
        if std::mem::take(&mut v.jsx) {
            jsx = true;
            for n in &for_jsx {
                let uses = v.names.entry((*n).to_owned()).or_default();
                (uses.whole, uses.value) = (true, true);
            }
        }
        let piece = Piece { names: std::mem::take(&mut v.names), imports: std::mem::take(&mut v.imports), strings: std::mem::take(&mut v.strings) };
        all.add(&piece);
        pieces.push(piece);
    }
    (v.names, v.imports, v.strings) = (all.names, all.imports, all.strings);
    if !markup {
        for i in &mut v.imports {
            // Another variable of the same name only adds to what counts as used.
            let Some(uses) = i.local.take().map(|n| v.names.get(&n).cloned().unwrap_or_default()).filter(|u| !u.whole) else { continue };
            i.wanted = if uses.members.is_empty() { vec![Wanted::Nothing] } else { uses.members.into_iter().map(Wanted::Name).collect() };
        }
    }
    let mut out = Parsed { imports: v.imports, strings: v.strings, jsx: jsx.then(|| pragma("@jsxImportSource ").unwrap_or("").to_owned()), ..Default::default() };
    let line = |at: u32| line_of(&v.lines, at);
    // `/// <reference path="..." />`
    for l in text.lines().take_while(|l| l.starts_with("//") || l.trim().is_empty()) {
        if let Some(p) = l.strip_prefix("///").and_then(|l| l.split_once("path=")).and_then(|(_, p)| p.split(['"', '\'']).nth(1)) {
            let from = if p.starts_with('.') { p.to_owned() } else { format!("./{p}") };
            out.imports.push(Import { from, wanted: vec![Wanted::All], line: 1, when: When::Never, require: false, local: None });
        }
    }
    let mut imported: HashMap<&str, (&str, Wanted, usize)> = HashMap::new();
    let mut declared_at: HashMap<&str, (&'static str, u32)> = HashMap::new();
    for s in &parsed.program.body {
        if let Some(d) = s.as_declaration() {
            let mut names = Vec::new();
            declared(d, &mut names);
            names.into_iter().for_each(|(n, k, at)| _ = declared_at.entry(n).or_insert((k, at)));
        }
    }
    let export = |name: &str, local: Option<&str>, kind: &'static str, at: u32, statement: u32| {
        let before = text[..statement as usize].trim_end();
        let comment = before.ends_with("*/").then(|| before.rfind("/**").map(|i| &before[i..])).flatten();
        Export {
            name: name.into(),
            kind,
            line: line(at),
            used_here: local.is_some_and(|l| v.names.contains_key(l)),
            made_by: None,
            public: comment.is_some_and(|c| c.contains("@public")),
        }
    };
    for s in &parsed.program.body {
        match s {
            Statement::ImportDeclaration(d) => {
                let types = d.import_kind.is_type();
                let from = value(&d.source);
                let (mut wanted, mut value) = (Vec::new(), d.specifiers.is_none());
                for s in d.specifiers.iter().flatten() {
                    let (local, want, types) = match s {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => {
                            (&s.local, Wanted::Name(s.imported.name().to_string()), types || s.import_kind.is_type())
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => (&s.local, Wanted::Name("default".into()), types),
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (&s.local, Wanted::All, types),
                    };
                    let name = local.name.as_str();
                    let uses = v.names.get(name);
                    value |= !types && (markup || uses.is_some_and(|u| u.value));
                    imported.insert(name, (from, want.clone(), line(d.span.start)));
                    match uses {
                        Some(u) if want == Wanted::All && !u.whole && !markup => {
                            wanted.extend(u.members.iter().cloned().map(Wanted::Name));
                        }
                        _ => wanted.push(want),
                    }
                }
                if wanted.is_empty() {
                    wanted.push(Wanted::Nothing);
                }
                out.imports.push(Import { from: from.into(), wanted, line: line(d.span.start), when: if value { When::First } else { When::Never }, require: false, local: None });
            }
            Statement::TSImportEqualsDeclaration(d) => {
                if let TSModuleReference::ExternalModuleReference(r) = &d.module_reference {
                    let when = if d.import_kind.is_type() { When::Never } else { When::First };
                    out.imports.push(Import {
                        from: value(&r.expression).to_owned(),
                        wanted: vec![Wanted::All],
                        line: line(d.span.start),
                        when,
                        require: true,
                        local: None,
                    });
                }
            }
            Statement::ExportAllDeclaration(d) => out.passed.push(Passed {
                name: d.exported.as_ref().map(|n| n.name().to_string()),
                wanted: Wanted::All,
                from: value(&d.source).to_owned(),
                line: line(d.span.start),
                at_load: !d.export_kind.is_type(),
            }),
            Statement::ExportFromDeclaration(d) => {
                for s in &d.specifiers {
                    out.passed.push(Passed {
                        name: Some(s.exported.name().to_string()),
                        wanted: Wanted::Name(s.local.name().to_string()),
                        from: value(&d.source).to_owned(),
                        line: line(s.span.start),
                        at_load: !d.export_kind.is_type() && !s.export_kind.is_type(),
                    });
                }
            }
            _ => {}
        }
    }
    for s in &parsed.program.body {
        match s {
            Statement::ExportDeclaration(d) => {
                let mut names = Vec::new();
                declared(&d.declaration, &mut names);
                for (name, kind, at) in names {
                    let name = if kind == "namespace" { crate::text::word_at(text, at as usize) } else { name };
                    // Overloads and merged declarations are one export.
                    if !out.exports.iter().any(|e| e.name == name) {
                        out.exports.push(Export { made_by: maker(&d.declaration, name), ..export(name, Some(name), kind, at, d.span.start) });
                    }
                }
            }
            Statement::ExportNamedDeclaration(d) => {
                for s in &d.specifiers {
                    let (local, name) = (s.local.name(), s.exported.name());
                    if let Some((from, wanted, _)) = imported.get(local.as_str()) {
                        let at_load = !d.export_kind.is_type() && !s.export_kind.is_type();
                        let (from, wanted) = ((*from).to_owned(), wanted.clone());
                        out.passed.push(Passed { name: Some(name.to_string()), wanted, from, line: line(s.span.start), at_load });
                    } else {
                        let (kind, at) = declared_at.get(local.as_str()).copied().unwrap_or(("name", s.span.start));
                        // Every exported name counts as used, so the file is searched for a second one.
                        let mut e = export(&name, None, kind, at, d.span.start);
                        e.used_here = crate::text::mentions(text, &local).count() > 2;
                        out.exports.push(e);
                    }
                }
            }
            Statement::ExportDefaultDeclaration(d) => {
                let (kind, local) = match &d.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => ("function", f.id.as_ref().map(|i| i.name.as_str())),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => ("class", c.id.as_ref().map(|i| i.name.as_str())),
                    ExportDefaultDeclarationKind::TSInterfaceDeclaration(i) => ("interface", Some(i.id.name.as_str())),
                    _ => ("value", None),
                };
                out.exports.push(export("default", local, kind, d.span.start, d.span.start));
            }
            Statement::TSExportAssignment(d) => out.exports.push(export("export =", None, "value", d.span.start, d.span.start)),
            Statement::ExpressionStatement(e) => {
                let mut callee = match &e.expression {
                    Expression::CallExpression(c) => &c.callee,
                    _ => continue,
                };
                // `test.each(..)(..)`, `describe.only(..)`
                loop {
                    callee = match callee {
                        Expression::CallExpression(c) => &c.callee,
                        Expression::StaticMemberExpression(m) => &m.object,
                        Expression::TaggedTemplateExpression(t) => &t.tag,
                        _ => break,
                    };
                }
                out.tests |= matches!(callee, Expression::Identifier(i) if TESTS.contains(&i.name.as_str()));
            }
            _ => {}
        }
    }
    let common = Common::of(&parsed.program);
    out.common = common.is_known;
    for (name, local, value, at, statement) in common.exports {
        let (kind, declared) = match local.and_then(|l| declared_at.get(l)) {
            Some((k, _)) => (*k, 1),
            None => (value, 0),
        };
        if out.exports.iter().any(|e| e.name == name) {
            continue;
        }
        // Where it is exported, and where it is declared. `this.name` is a use, too.
        let own = 1 + declared + usize::from(local.is_some_and(|l| l == name && !text[at as usize..].trim_start_matches(name).starts_with([',', ' ', '}', '\n', '\r'])));
        let mut e = export(name, None, kind, at, statement);
        e.used_here = crate::text::mentions(text, name).count() > own || local.is_some_and(|l| l != name && crate::text::mentions(text, l).count() > 2);
        out.exports.push(e);
    }
    out.module = parsed.program.body.iter().any(|s| s.as_module_declaration().is_some());
    let common = ["module", "exports", "require"].iter().any(|n| v.names.get(*n).is_some_and(|u| u.value));
    out.units = if markup || common || !out.module || !parsed.diagnostics.is_empty() { vec![whole(&out, &bare(text, 0..text.len(), &parsed.program.comments))] } else { units(text, &parsed.program, pieces, &v.lines) };
    out
}

/// What a CommonJS file exports by name.
#[derive(Default)]
struct Common<'b> {
    /// The name, the variable that it stands for, what kind of value, and where it and its statement begin.
    exports: Vec<(&'b str, Option<&'b str>, &'static str, u32, u32)>,
    is_known: bool,
}

/// How often `module.exports` or `exports` is used other than for one of its members.
#[derive(Default)]
struct Whole(usize);

impl<'a> Visit<'a> for Whole {
    fn visit_static_member_expression(&mut self, m: &StaticMemberExpression<'a>) {
        let is_module = matches!(m.object.get_inner_expression(), Expression::Identifier(i) if i.name == "module");
        if is_module && m.property.name == "exports" {
            self.0 += 1;
        } else if !is_module && !is_exports(&m.object) {
            walk::walk_static_member_expression(self, m);
        }
    }

    fn visit_identifier_reference(&mut self, i: &IdentifierReference<'a>) {
        self.0 += usize::from(matches!(i.name.as_str(), "module" | "exports"));
    }
}

/// `exports` or `module.exports`
fn is_exports(e: &Expression) -> bool {
    match e.get_inner_expression() {
        Expression::Identifier(i) => i.name == "exports",
        Expression::StaticMemberExpression(m) => m.property.name == "exports" && matches!(m.object.get_inner_expression(), Expression::Identifier(i) if i.name == "module"),
        _ => false,
    }
}

impl<'b> Common<'b> {
    fn of(program: &'b Program) -> Common<'b> {
        let mut out = Common::default();
        let mut whole = Whole::default();
        whole.visit_program(program);
        let mut assigned = 0;
        for s in &program.body {
            match s {
                Statement::ExpressionStatement(e) => assigned += out.assigned(&e.expression, s.span().start),
                Statement::VariableDeclaration(v) => assigned += v.declarations.iter().filter_map(|d| d.init.as_ref()).map(|i| out.assigned(i, s.span().start)).sum::<usize>(),
                _ => {}
            }
        }
        // Whoever gets the whole object can use any of it.
        if whole.0 > assigned {
            return Common::default();
        }
        out.is_known = assigned > 0 || !out.exports.is_empty();
        out
    }

    /// Reads `exports.a = exports.b = ..` and gives how often the whole object was assigned.
    fn assigned(&mut self, e: &'b Expression, statement: u32) -> usize {
        let mut names = Vec::new();
        let (mut e, mut count, mut all) = (e.get_inner_expression(), 0, false);
        while let Expression::AssignmentExpression(a) = e {
            match &a.left {
                AssignmentTarget::StaticMemberExpression(m) if is_exports(&m.object) => names.push((m.property.name.as_str(), m.property.span.start)),
                AssignmentTarget::StaticMemberExpression(m) if m.property.name == "exports" && matches!(&m.object, Expression::Identifier(i) if i.name == "module") => (count, all) = (count + 1, true),
                AssignmentTarget::AssignmentTargetIdentifier(i) if i.name == "exports" => count += 1,
                _ => {}
            }
            e = a.right.get_inner_expression();
        }
        let of = |e: &'b Expression| match e.get_inner_expression() {
            Expression::Identifier(i) => (Some(i.name.as_str()), "value"),
            Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => (None, "function"),
            Expression::ClassExpression(_) => (None, "class"),
            _ => (None, "value"),
        };
        let (local, kind) = of(e);
        self.exports.extend(names.into_iter().filter(|(n, _)| *n != "__esModule").map(|(n, at)| (n, local, kind, at, statement)));
        if let Expression::ObjectExpression(o) = e
            && all
        {
            for p in &o.properties {
                match p {
                    ObjectPropertyKind::ObjectProperty(p) => {
                        let PropertyKey::StaticIdentifier(k) = &p.key else { continue };
                        let (local, kind) = of(&p.value);
                        if k.name != "__esModule" {
                            self.exports.push((k.name.as_str(), local, kind, k.span.start, p.span.start));
                        }
                    }
                    ObjectPropertyKind::MethodProperty(m) => {
                        let PropertyKey::StaticIdentifier(k) = &m.key else { continue };
                        self.exports.push((k.name.as_str(), None, "function", k.span.start, m.span.start));
                    }
                    ObjectPropertyKind::SpreadProperty(_) => {}
                }
            }
        }
        count
    }
}

/// What one statement uses.
#[derive(Default)]
struct Piece {
    names: HashMap<String, Uses>,
    imports: Vec<Import>,
    strings: Vec<(String, bool)>,
}

impl Piece {
    fn add(&mut self, other: &Piece) {
        for (n, u) in &other.names {
            let uses = self.names.entry(n.clone()).or_default();
            uses.members.extend(u.members.iter().cloned());
            uses.whole |= u.whole;
            uses.value |= u.value;
        }
        self.imports.extend(other.imports.iter().cloned());
        self.strings.extend(other.strings.iter().cloned());
    }
}

fn hash(text: &str) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Code without its comments.
fn bare(text: &str, range: Range<usize>, comments: &[Comment]) -> String {
    let mut out = String::with_capacity(range.len());
    let mut at = range.start;
    let first = comments.partition_point(|c| (c.span.end as usize) <= range.start);
    for c in comments[first..].iter().take_while(|c| (c.span.start as usize) < range.end) {
        out.push_str(text[at..(c.span.start as usize).max(at)].trim_end());
        at = c.span.end as usize;
    }
    out.push_str(&text[at.min(range.end)..range.end]);
    out
}

/// A file that can't be told apart into units.
fn whole(p: &Parsed, code: &str) -> Unit {
    let needs = p.imports.iter().flat_map(|i| i.wanted.iter().map(|w| Need { from: i.from.clone(), wanted: w.clone(), require: i.require, types: i.when == When::Never })).collect();
    Unit { hash: hash(code), needs, strings: p.strings.clone(), ..Default::default() }
}

/// Whether evaluating this does nothing else than giving a value, and can't fail.
fn inert(e: &Expression) -> bool {
    match e.get_inner_expression() {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::Identifier(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::FunctionExpression(_) => true,
        Expression::TemplateLiteral(t) => t.expressions.iter().all(inert),
        Expression::UnaryExpression(u) => inert(&u.argument),
        Expression::BinaryExpression(b) => inert(&b.left) && inert(&b.right),
        Expression::LogicalExpression(b) => inert(&b.left) && inert(&b.right),
        Expression::ConditionalExpression(c) => inert(&c.test) && inert(&c.consequent) && inert(&c.alternate),
        Expression::ArrayExpression(a) => a.elements.iter().all(|e| matches!(e, ArrayExpressionElement::Elision(_)) || e.as_expression().is_some_and(inert)),
        Expression::ObjectExpression(o) => o.properties.iter().all(|p| matches!(p, ObjectPropertyKind::ObjectProperty(p) if is_plain(&p.key) && inert(&p.value))),
        _ => false,
    }
}

fn is_plain(k: &PropertyKey) -> bool {
    matches!(k, PropertyKey::StaticIdentifier(_) | PropertyKey::PrivateIdentifier(_) | PropertyKey::StaticStringLiteral(_) | PropertyKey::StaticNumericLiteral(_) | PropertyKey::StringLiteral(_) | PropertyKey::NumericLiteral(_))
}

fn inert_class(c: &Class) -> bool {
    let base = c.heritage.as_ref().is_none_or(|h| inert(&h.expression));
    let member = |m: &ClassElement| match m {
        ClassElement::StaticBlock(_) => false,
        ClassElement::MethodDefinition(m) => m.decorators.is_empty() && is_plain(&m.key) && m.value.params.items.iter().all(|p| p.decorators.is_empty()),
        ClassElement::PropertyDefinition(p) => p.decorators.is_empty() && is_plain(&p.key) && (!p.r#static || p.value.as_ref().is_none_or(inert)),
        ClassElement::AccessorProperty(p) => p.decorators.is_empty() && is_plain(&p.key) && !p.r#static,
        ClassElement::TSIndexSignature(_) => true,
    };
    c.decorators.is_empty() && base && c.body.body.iter().all(member)
}

fn inert_declaration(d: &Declaration) -> bool {
    match d {
        Declaration::VariableDeclaration(v) => v.declarations.iter().all(|d| matches!(d.id, BindingPattern::BindingIdentifier(_)) && d.init.as_ref().is_none_or(inert)),
        Declaration::ClassDeclaration(c) => inert_class(c),
        Declaration::TSNamespaceDeclaration(n) => n.declare,
        Declaration::TSImportEqualsDeclaration(_) => false,
        _ => true,
    }
}

fn units(text: &str, program: &Program, pieces: Vec<Piece>, lines: &[usize]) -> Vec<Unit> {
    let mut units = vec![Unit::default()];
    // The unit of each statement, and the one that declares each name.
    let mut of: Vec<usize> = Vec::new();
    let mut declares: HashMap<String, Vec<usize>> = HashMap::new();
    let mut imported: HashMap<&str, (&str, Wanted, bool)> = HashMap::new();
    let mut load = String::new();
    let mut listed: Vec<(String, String)> = Vec::new();
    for s in &program.body {
        let span = s.span();
        let code = bare(text, span.start as usize..span.end as usize, &program.comments);
        let mut names: Vec<String> = Vec::new();
        let (mut exported, mut runs) = (false, false);
        let mut of_declaration = |d: &Declaration, names: &mut Vec<String>| {
            let mut found = Vec::new();
            declared(d, &mut found);
            names.extend(found.into_iter().map(|(n, k, at)| if k == "namespace" { crate::text::word_at(text, at as usize).to_owned() } else { n.to_owned() }));
            runs = !inert_declaration(d);
        };
        match s {
            Statement::ExportDeclaration(d) => {
                of_declaration(&d.declaration, &mut names);
                exported = true;
            }
            Statement::ExportDefaultDeclaration(d) => {
                let (name, inert) = match &d.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => (f.id.as_ref().map(|i| i.name.as_str()), true),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => (c.id.as_ref().map(|i| i.name.as_str()), inert_class(c)),
                    ExportDefaultDeclarationKind::TSInterfaceDeclaration(i) => (Some(i.id.name.as_str()), true),
                    e => (None, e.as_expression().is_some_and(inert)),
                };
                names.push(name.unwrap_or("default").to_owned());
                listed.push((names[0].clone(), "default".into()));
                runs = !inert;
            }
            Statement::ImportDeclaration(d) => {
                for s in d.specifiers.iter().flatten() {
                    let types = d.import_kind.is_type();
                    let (local, wanted, types) = match s {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => (&s.local, Wanted::Name(s.imported.name().to_string()), types || s.import_kind.is_type()),
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => (&s.local, Wanted::Name("default".into()), types),
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (&s.local, Wanted::All, types),
                    };
                    imported.insert(local.name.as_str(), (value(&d.source), wanted, types));
                }
            }
            Statement::ExportNamedDeclaration(d) => listed.extend(d.specifiers.iter().map(|s| (s.local.name().to_string(), s.exported.name().to_string()))),
            s => {
                if let Some(d) = s.as_declaration() {
                    of_declaration(d, &mut names);
                }
            }
        }
        if names.is_empty() {
            load += &code;
            load.push('\n');
            of.push(0);
            continue;
        }
        // Overloads and declarations that merge are one.
        let known = declares.get(&names[0]).and_then(|u| u.first()).copied();
        let u = known.unwrap_or(units.len());
        if known.is_none() {
            units.push(Unit { name: names.join(", "), ..Default::default() });
        }
        let (first, last) = (line_of(lines, span.start), line_of(lines, span.end.saturating_sub(1)));
        let unit = &mut units[u];
        unit.lines = if known.is_some() { (unit.lines.0.min(first), unit.lines.1.max(last)) } else { (first, last) };
        unit.hash = unit.hash.rotate_left(1) ^ hash(&code);
        if exported {
            unit.exports.extend(names.iter().cloned());
        }
        if runs && !units[0].here.contains(&(u, false)) {
            units[0].here.push((u, false));
        }
        names.into_iter().for_each(|n| declares.entry(n).or_default().push(u));
        of.push(u);
    }
    units[0].hash = hash(&load);
    for (local, name) in listed {
        for &u in declares.get(&local).into_iter().flatten() {
            units[u].exports.push(name.clone());
        }
    }
    for ((s, piece), u) in program.body.iter().zip(pieces).zip(of) {
        // An import or export says what there is, and uses nothing itself.
        if matches!(s, Statement::ExportNamedDeclaration(_)) {
            continue;
        }
        let unit = &mut units[u];
        for (n, uses) in &piece.names {
            for &d in declares.get(n).into_iter().flatten().filter(|d| **d != u) {
                unit.here.push((d, !uses.value));
            }
            if let Some((from, wanted, types)) = imported.get(n.as_str()) {
                let types = *types || !uses.value;
                let need = |wanted: Wanted| Need { from: (*from).to_owned(), wanted, require: false, types };
                if *wanted == Wanted::All && !uses.whole {
                    unit.needs.extend(uses.members.iter().map(|m| need(Wanted::Name(m.clone()))));
                } else {
                    unit.needs.push(need(wanted.clone()));
                }
            }
        }
        unit.needs.extend(piece.imports.into_iter().flat_map(|i| {
            let Import { from, wanted, when, require, .. } = i;
            wanted.into_iter().map(move |wanted| Need { from: from.clone(), wanted, require, types: when == When::Never })
        }));
        unit.strings.extend(piece.strings);
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(text: &str) -> Parsed {
        parse(Path::new("/a.tsx"), text)
    }

    fn wanted(text: &str) -> Vec<Vec<Wanted>> {
        of(text).imports.into_iter().map(|i| i.wanted).collect()
    }

    fn names(names: &[&str]) -> Vec<Wanted> {
        names.iter().map(|n| Wanted::Name((*n).to_owned())).collect()
    }

    #[test]
    fn only_what_is_used_of_a_module_is_wanted() {
        assert_eq!(wanted("import a, { b as c } from 'x'"), [names(&["default", "b"])]);
        assert_eq!(wanted("import * as n from 'x'; n.a(); let v: n.B; <n.C />"), [names(&["B", "C", "a"])]);
        assert_eq!(wanted("import * as n from 'x'; n.a(n)"), [[Wanted::All]]);
        assert_eq!(wanted("import 'x'"), [[Wanted::Nothing]]);
        assert_eq!(wanted("const { a, b: c } = require('x'); require('y').d"), [names(&["a", "b"]), names(&["d"])]);
        assert_eq!(wanted("import('x').then((m) => m.a); import('x').then(({ b }) => b)"), [names(&["a"]), names(&["b"])]);
        assert_eq!(wanted("let a: import('x').B.C; let b: typeof import('x')"), [names(&["B"]), vec![Wanted::All]]);
    }

    #[test]
    fn imports_of_types_are_gone_at_run_time() {
        let when = |t: &str| of(t).imports[0].when;
        assert!(["import { A } from 'x'; let a: A", "import type { A } from 'x'", "let a: import('x').A"].iter().all(|t| when(t) == When::Never));
        assert!(["import { A } from 'x'; new A()", "import 'x'", "require('x')"].iter().all(|t| when(t) == When::First));
        assert_eq!(when("import('x')"), When::Later);
    }

    #[test]
    fn exports_know_what_they_are_and_whether_their_file_uses_them() {
        let p = of("export const a = 1, b = () => a\n/** @public */\nexport class C {}\nfunction d() {}\nexport { d as e }\nexport namespace N.M {}");
        let e: Vec<_> = p.exports.iter().map(|e| (e.name.as_str(), e.kind, e.line, e.used_here, e.public)).collect();
        let expected = [
            ("a", "constant", 1, true, false),
            ("b", "function", 1, false, false),
            ("C", "class", 3, false, true),
            ("N", "namespace", 6, false, false),
        ];
        assert_eq!(e.iter().filter(|e| e.0 != "e").copied().collect::<Vec<_>>(), expected);
        assert!(e.contains(&("e", "function", 4, false, false)));
    }

    #[test]
    fn exports_that_are_passed_on() {
        let p = of("import { a } from 'x'; export { a as b }; export * from 'y'; export { default as c } from 'z'");
        let e: Vec<_> = p.passed.iter().map(|p| (p.name.as_deref(), p.wanted.clone(), p.from.as_str())).collect();
        let name = |n: &str| Wanted::Name(n.into());
        assert_eq!(e, [(None, Wanted::All, "y"), (Some("c"), name("default"), "z"), (Some("b"), name("a"), "x")]);
    }

    #[test]
    fn scripts_in_other_languages_keep_their_lines() {
        let p = parse(Path::new("/a.vue"), "<template/>\n<script setup lang=\"ts\">\nimport B from './b.vue'\n</script>\n<script src=\"./c.ts\"></script>");
        let i: Vec<_> = p.imports.iter().map(|i| (i.from.as_str(), i.line)).collect();
        assert_eq!(i, [("./b.vue", 3), ("./c.ts", 5)]);
        let p = parse(Path::new("/a.svelte"), "<script generics=\"T extends A<B>\">import A from './a'</script>");
        assert_eq!(p.imports.len(), 1);
        let p = parse(Path::new("/a.mdx"), "import A from './a'\n```ts\nimport B from './b'\n```\nimport C from './c'\n");
        assert_eq!(p.imports.iter().map(|i| (i.from.as_str(), i.line)).collect::<Vec<_>>(), [("./a", 1), ("./c", 5)]);
    }

    #[test]
    fn tests_are_told_by_their_calls() {
        assert!(of("describe.each([1])('x', () => {})").tests && of("test('x', () => {})").tests);
        assert!(!of("const it = 1; run('x')").tests);
    }
}
