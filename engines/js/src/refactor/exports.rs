//! Default export to named export and back, with every import of it. After TypeScript 6
//! (`services/refactors/convertExport.ts`), which leaves out unnamed default exports.

use super::extract::begins_line;
use super::fixes::at;
use super::moving::{clause_of, imported_name, module_of, resolves_to, specifiers, without};
use super::scope;
use super::{Edit, File, Refactoring, Refusal, bytes, changes, with_file};
use crate::{Answer, Engine, failure, text};
use serde_json::{Value, json};
use std::ops::Range;
use std::path::{Path, PathBuf};
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node};
use tsrs_core::P;

pub const ID: &str = "export-form";

/// An export that can take the other form.
struct Export {
    statement: P<Node>,
    default: bool,
    /// `None` for `export default () => 1`.
    name: Option<&'static str>,
}

pub fn offered(f: &mut File, range: &Range<usize>, name: Option<&str>) -> Option<Refactoring> {
    let export = selected(f, range)?;
    let made = export.name.is_none().then(|| name.map_or_else(|| super::convert::module_name(Path::new(f.file.file_name()).file_stem().and_then(|s| s.to_str()).unwrap_or("")), str::to_owned));
    Some(Refactoring {
        title: if export.default { "Convert default export to named export" } else { "Convert named export to default export" }.into(),
        kind: if export.default { "refactor.rewrite.export.named" } else { "refactor.rewrite.export.default" },
        id: ID.into(),
        outcome: own_edits(f, &export, made.as_deref()).map(|_| Vec::new()),
        new_name: made,
    })
}

/// The export whose head or name is at a place.
fn selected(f: &mut File, range: &Range<usize>) -> Option<Export> {
    let n = at(f, range)?;
    let statement = ast::find_ancestor(n, |n| n.parent() == Some(f.file.as_node()))?;
    let flags = statement.modifier_flags();
    let in_head = |f: &File, end: usize| range.end <= end || (range.start == f.start(statement) && range.end == f.end(statement));
    if statement.kind() == Kind::ExportAssignment {
        let value = statement.expression()?;
        let is_name = value.kind() == Kind::Identifier;
        if !f.slice(statement).trim_start_matches("export").trim_start().starts_with("default") || !in_head(f, if is_name { f.end(value) } else { f.start(value) }) {
            return None;
        }
        return Some(Export { statement, default: true, name: is_name.then(|| value.text()) });
    }
    if !flags.intersects(ModifierFlags::Export) {
        return None;
    }
    let default = flags.intersects(ModifierFlags::Default);
    let name = match statement.kind() {
        Kind::FunctionDeclaration | Kind::ClassDeclaration | Kind::InterfaceDeclaration | Kind::EnumDeclaration => statement.name(),
        Kind::VariableStatement => match statement.as_variable_statement().declaration_list.as_variable_declaration_list().declarations.nodes() {
            [one] if ast::is_var_const(*one) => Some(one.name().filter(|n| n.kind() == Kind::Identifier)?),
            _ => return None,
        },
        _ => return None,
    };
    if name.is_none() && !default {
        return None;
    }
    let end = name.map_or_else(|| f.start(statement) + f.slice(statement).find(['(', '{']).unwrap_or(0), |n| f.end(n));
    in_head(f, end).then_some(Export { statement, default, name: name.map(|n| n.text()) })
}

fn word(f: &File, from: usize, word: &str) -> Option<Range<usize>> {
    let at = from + f.text[from..].find(word)?;
    Some(at..at + word.len())
}

fn exports(f: &mut File, name: &str) -> bool {
    let module = f.file.as_node().symbol();
    module.is_some_and(|m| f.checker.get_exports_of_module_exported(m).iter().any(|s| s.name() == name))
}

/// The change where the export is. `made` names what has no name.
fn own_edits(f: &mut File, x: &Export, made: Option<&str>) -> Result<Vec<Edit>, Refusal> {
    let s = x.statement;
    let start = f.start(s);
    let odd = || "the export is written in an unusual way".to_owned();
    if !x.default {
        if exports(f, "default") || exports(f, "export=") {
            return Err("the file already has a default export".into());
        }
        let name = x.name.ok_or_else(odd)?;
        let symbol = declared(f, s).ok_or_else(odd)?;
        if symbol.declarations().len() > 1 {
            return Err(format!("`{name}` is declared more than once"));
        }
        if s.modifier_flags().intersects(ModifierFlags::Ambient) {
            return Err("it is only declared here, with `declare`".into());
        }
        let keyword = s.modifiers().and_then(|m| m.nodes().iter().copied().find(|m| m.kind() == Kind::ExportKeyword)).ok_or_else(odd)?;
        if matches!(s.kind(), Kind::VariableStatement | Kind::EnumDeclaration) {
            let next = f.end(keyword) + f.text[f.end(keyword)..].len() - f.text[f.end(keyword)..].trim_start().len();
            // Without semicolons, the one of `;(a).b()` below belongs to this statement.
            let own = f.text[..f.end(s)].trim_end_matches(';').trim_end().len();
            let end = if f.text[own..f.end(s)].contains('\n') { own } else { f.end(s) };
            let added = format!("\nexport default {name}{}", f.semi);
            return Ok(vec![Edit { at: f.start(keyword)..next, text: String::new() }, Edit { at: end..end, text: added }]);
        }
        return Ok(vec![Edit { at: f.end(keyword)..f.end(keyword), text: " default".into() }]);
    }
    if let Some(n) = made {
        if !super::is_identifier(n) {
            return Err(format!("`{n}` can't be a name"));
        }
        if f.file.has_identifier(n) {
            return Err(format!("`{n}` is used in the file already"));
        }
    }
    let default = word(f, start, "default").ok_or_else(odd)?;
    if s.kind() == Kind::ExportAssignment {
        let value = s.expression().ok_or_else(odd)?;
        return match (x.name, made) {
            (Some(name), _) => {
                if exports(f, name) {
                    // `export const a = 1; export default a` only loses its second line.
                    let from = if begins_line(f, start) { f.line_start(start) } else { start };
                    let to = f.text[f.end(s)..].find('\n').map_or(f.text.len(), |i| f.end(s) + i + 1);
                    let to = if f.text[f.end(s)..to].trim().is_empty() { to } else { f.end(s) };
                    return Ok(vec![Edit { at: from..to, text: String::new() }]);
                }
                Ok(vec![Edit { at: default.start..f.end(value), text: format!("{{ {name} }}") }])
            }
            (None, Some(name)) => Ok(vec![Edit { at: default.start..f.start(value), text: format!("const {name} = ") }]),
            _ => Err(odd()),
        };
    }
    let next = default.end + f.text[default.end..].len() - f.text[default.end..].trim_start().len();
    let mut out = vec![Edit { at: default.start..next, text: String::new() }];
    if let Some(name) = made {
        let keyword = if s.kind() == Kind::ClassDeclaration { "class" } else { "function" };
        let mut end = word(f, next, keyword).ok_or_else(odd)?.end;
        if f.text[end..].starts_with('*') || f.text[end..].trim_start().starts_with('*') {
            end = word(f, end, "*").ok_or_else(odd)?.end;
        }
        out.push(Edit { at: end..end, text: format!(" {name}") });
        return Ok(out);
    }
    // Overloads each say `export default`.
    let others: Vec<_> = declared(f, s).map_or_else(Vec::new, |y| scope::declarations(f, y).filter(|d| *d != s && d.parent() == Some(f.file.as_node())).collect());
    for d in others {
        if d.modifier_flags().intersects(ModifierFlags::Default) {
            let at = word(f, f.start(d), "default").ok_or_else(odd)?;
            let next = at.end + f.text[at.end..].len() - f.text[at.end..].trim_start().len();
            out.push(Edit { at: at.start..next, text: String::new() });
        } else {
            return Err(format!("line {} declares the same name", f.line(f.start(d))));
        }
    }
    Ok(out)
}

fn declared(f: &mut File, s: P<Node>) -> Option<P<ast::Symbol>> {
    let name = match s.kind() {
        Kind::VariableStatement => s.as_variable_statement().declaration_list.as_variable_declaration_list().declarations.nodes().first()?.name()?,
        _ => s.name()?,
    };
    f.checker.get_symbol_at_location_exported(name)
}

/// Changes the imports of one file. A refusal names the line that can't be changed.
fn importer(f: &mut File, module: &Path, from: &str, to: &str) -> Result<Vec<Edit>, Refusal> {
    let mut edits = Vec::new();
    for &m in f.file.imports() {
        if !resolves_to(f, m, module) {
            continue;
        }
        let line = f.line(f.start(m));
        let whole = || format!("line {line} uses the module as a whole");
        if let Some(i) = ast::find_ancestor(m, |n| n.kind() == Kind::ImportType) {
            let Some(q) = i.as_import_type_node().qualifier else { return Err(whole()) };
            let mut first = q;
            while first.kind() == Kind::QualifiedName {
                first = first.as_qualified_name().left;
            }
            if first.text() == from {
                edits.push(Edit { at: f.start(first)..f.end(first), text: to.into() });
            }
            continue;
        }
        let Some(s) = ast::find_ancestor(m, |n| n.parent() == Some(f.file.as_node())).filter(|s| module_of(*s) == Some(m)) else { return Err(whole()) };
        let clause = clause_of(s);
        let namespace = clause.and_then(|c| c.as_import_clause().named_bindings).filter(|b| b.kind() == Kind::NamespaceImport);
        if let Some(n) = namespace.and_then(|n| n.name()) {
            let symbol = f.checker.get_symbol_at_location_exported(n).ok_or_else(whole)?;
            for u in f.checker.get_references_to_symbol_in_file(f.file, symbol).into_iter().filter(|u| *u != n) {
                let p = u.parent().unwrap_or(u);
                let member = match p.kind() {
                    Kind::PropertyAccessExpression if p.expression() == Some(u) => p.name(),
                    Kind::QualifiedName if p.as_qualified_name().left == u => Some(p.as_qualified_name().right),
                    _ => None,
                };
                let member = member.ok_or_else(|| format!("line {} uses the module as a whole", f.line(f.start(u))))?;
                if member.text() == from {
                    edits.push(Edit { at: f.start(member)..f.end(member), text: to.into() });
                }
            }
        }
        if s.kind() == Kind::ExportDeclaration {
            match s.as_export_declaration().export_clause {
                // `export *` has all but the default.
                None if from == "default" => {}
                None => return Err(format!("line {line} exports it with `export *`, which leaves out the default")),
                Some(c) if c.kind() != Kind::NamedExports => return Err(whole()),
                Some(_) => {}
            }
        }
        if from == "default" {
            edits.extend(to_named(f, s, to));
        } else {
            edits.extend(to_default(f, s, from));
        }
    }
    Ok(edits)
}

fn renamed(f: &File, e: P<Node>, to: &str) -> Edit {
    let local = e.name().map_or("", |n| n.text());
    let only = if f.slice(e).starts_with("type ") && !f.slice(e).starts_with("type as ") { "type " } else { "" };
    let text = if local == to { format!("{only}{to}") } else { format!("{only}{to} as {local}") };
    Edit { at: f.start(e)..f.end(e), text }
}

fn to_named(f: &File, s: P<Node>, to: &str) -> Vec<Edit> {
    let mut out: Vec<Edit> = specifiers(s).iter().filter(|e| imported_name(**e) == "default").map(|e| renamed(f, *e, to)).collect();
    let Some((clause, name)) = clause_of(s).and_then(|c| Some((c, c.name()?))) else { return out };
    let local = f.slice(name);
    let specifier = if local == to { to.to_owned() } else { format!("{to} as {local}") };
    match clause.as_import_clause().named_bindings {
        None => out.push(Edit { at: f.start(name)..f.end(name), text: format!("{{ {specifier} }}") }),
        Some(b) if b.kind() == Kind::NamespaceImport => {
            let module = module_of(s).map_or("", |m| &f.text[f.start(m)..f.end(s)]);
            out.push(Edit { at: f.start(name)..f.start(b), text: String::new() });
            out.push(Edit { at: f.end(s)..f.end(s), text: format!("\nimport {{ {specifier} }} from {module}") });
        }
        Some(b) => {
            let open = f.start(b) + 1;
            let first = b.elements().first().copied();
            let text = first.map_or_else(|| format!("{{ {specifier}"), |_| format!("{{ {specifier}, "));
            // `import a, { b }`: the names keep their lines.
            let end = match first {
                Some(e) if f.line(f.start(e)) == f.line(open) => f.start(e),
                _ => open,
            };
            let text = if end == open { text.trim_end().to_owned() } else { text };
            out.push(Edit { at: f.start(name)..end, text });
        }
    }
    out
}

fn to_default(f: &File, s: P<Node>, from: &str) -> Vec<Edit> {
    let found: Vec<P<Node>> = specifiers(s).iter().copied().filter(|e| imported_name(*e) == from).collect();
    if s.kind() == Kind::ExportDeclaration {
        return found.into_iter().map(|e| renamed(f, e, "default")).collect();
    }
    if found.is_empty() {
        return Vec::new();
    }
    let module = module_of(s).map_or("", |m| &f.text[f.start(m)..f.end(s)]);
    let clause_types = f.slice(s)["import".len()..].trim_start().starts_with("type ");
    let is_type = |e: &P<Node>| clause_types || (f.slice(*e).starts_with("type ") && !f.slice(*e).starts_with("type as "));
    let rest = without(f, s, &found);
    let mut lines: Vec<String> = Vec::new();
    // `import a, { b }` can hold one plain default.
    let merge = rest.as_ref().is_some_and(|r| r.starts_with("import {")) && found.len() == 1 && !is_type(&found[0]);
    let local = |e: &P<Node>| e.name().map_or("", |n| n.text());
    if merge {
        lines.extend(rest.map(|r| r.replacen("import ", &format!("import {}, ", local(&found[0])), 1)));
    } else {
        lines.extend(found.iter().map(|e| format!("import {}{} from {module}", if is_type(e) { "type " } else { "" }, local(e))));
        lines.extend(rest);
    }
    vec![Edit { at: f.start(s)..f.end(s), text: lines.join("\n") }]
}

/// Files that can import a module: those that mention its file or folder, or `name`.
fn candidates(e: &Engine, uri: &str, module: &Path, name: Option<&str>) -> Result<Vec<PathBuf>, Value> {
    let stem = module.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let folder = module.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()).unwrap_or("");
    let mut out: Vec<PathBuf> = Vec::new();
    // The words of `date-time`; the rarest would do, but any is right.
    let last = |s: &str| s.rsplit(|c| !text::is_name_char(c)).next().unwrap_or("").to_owned();
    let words = [last(stem.split('.').next().unwrap_or(stem)), if stem == "index" { last(folder) } else { String::new() }, name.unwrap_or("").to_owned()];
    for word in words.iter().filter(|w| !w.is_empty()) {
        e.load_projects_with(word, true);
        for file in e.files_mentioning(word) {
            let source = file.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"));
            if source && !out.contains(&file) {
                out.push(file);
            }
        }
    }
    // Through a package's name or an alias, which need not mention the file.
    let more = with_file(e, uri, |f| {
        let program = f.program;
        let imports = |s: &P<ast::SourceFile>| s.imports().iter().any(|m| program.get_resolved_module_from_module_specifier(*s, *m).is_some_and(|r| Path::new(r.resolved_file_name) == module));
        program.source_files().iter().filter(|s| imports(s)).map(|s| PathBuf::from(s.file_name())).collect::<Vec<_>>()
    })?;
    out.extend(more.into_iter().filter(|m| !out.contains(m)).collect::<Vec<_>>());
    Ok(out)
}

pub fn resolve(e: &Engine, action: &Value) -> Answer {
    let data = &action["data"];
    let uri = data["uri"].as_str().unwrap_or("");
    let module = text::path_of(uri).ok_or_else(|| failure("not a file"))?;
    let made = data["newName"].as_str();
    let (default, name, own) = with_file(e, uri, |f| {
        let export = selected(f, &bytes(f.text, &data["range"])).ok_or_else(|| failure("the code has changed since this was offered"))?;
        let made = if export.name.is_none() { made } else { None };
        let edits = own_edits(f, &export, made).map_err(failure)?;
        let name = export.name.or(made).unwrap_or("").to_owned();
        Ok::<_, Value>((export.default, name, changes(f, uri, edits)["changes"][uri].take()))
    })??;
    let (from, to) = if default { ("default", name.as_str()) } else { (name.as_str(), "default") };
    let mut out = serde_json::Map::new();
    for file in candidates(e, uri, &module, (!default).then_some(name.as_str()))? {
        if file == module {
            continue;
        }
        let there = text::uri(&file);
        let edits = with_file(e, &there, |f| {
            let edits = importer(f, &module, from, to)?;
            Ok::<_, Refusal>(if edits.is_empty() { Value::Null } else { changes(f, &there, edits)["changes"][&there].take() })
        });
        // A file outside of every project imports nothing that is known here.
        let Ok(edits) = edits else { continue };
        let edits = edits.map_err(|why| failure(format!("in {}: {why}", file.strip_prefix(e.root()).unwrap_or(&file).display())))?;
        if !edits.is_null() {
            out.insert(there, edits);
        }
    }
    if out.is_empty() {
        return Err(failure("no file here imports it, so what does can't be seen: a framework, a tool, or users of the package"));
    }
    out.insert(uri.to_owned(), own);
    let mut action = action.clone();
    action["edit"] = json!({"changes": out});
    Ok(action)
}
