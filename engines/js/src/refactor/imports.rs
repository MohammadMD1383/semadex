//! Imports for a name that is not known, taken from how the other files of the project import it.
//! tsrs lists every module that exports the name and can't tell which one is meant here. It also
//! misses packages whose types are installed further up than the package itself.

use super::moving::{canonical, clause_of, has_package, module_of, package, specifier, specifiers, style};
use super::{Edit, File, bytes, fixes};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tsrs_ast::{self as ast, Kind, Node};
use tsrs_core::P;

#[derive(Clone, PartialEq)]
pub enum Form {
    Default,
    Namespace,
    /// The name it has in its module.
    Named(String),
}

pub struct Way {
    module: String,
    form: Form,
    /// How often other files do it, and how often only for the type.
    count: usize,
    types: usize,
}

/// The codes of names that are not known.
fn is_unknown(code: &Value) -> bool {
    [2304, 2503, 2552, 2686, 18004].iter().any(|c| *code == *c)
}

fn directory(file: &Path) -> &Path {
    file.parent().unwrap_or(file)
}

/// The folder of the nearest `package.json`.
fn own_package(file: &Path) -> Option<&Path> {
    file.ancestors().skip(1).find(|d| d.join("package.json").exists())
}

/// How an import statement brings in `name`.
fn form_of(s: P<Node>, name: &str) -> Option<(Form, bool)> {
    let clause = clause_of(s)?;
    let is = |n: Option<P<Node>>| n.is_some_and(|n| n.text() == name);
    let types = ast::is_type_only_import_declaration(clause);
    if is(clause.name()) {
        return Some((Form::Default, types));
    }
    let bindings = clause.as_import_clause().named_bindings;
    if is(bindings.filter(|b| b.kind() == Kind::NamespaceImport).and_then(|b| b.name())) {
        return Some((Form::Namespace, types));
    }
    let one = specifiers(s).iter().copied().find(|e| is(e.name()))?;
    Some((Form::Named(super::moving::imported_name(one).to_owned()), types || one.is_type_only()))
}

/// The way most other files import a name.
pub fn usual(f: &File, name: &str) -> Option<Way> {
    let here = PathBuf::from(f.file.file_name());
    // A package does not import itself by its name.
    let own_name = own_package(&here).and_then(|d| std::fs::read(d.join("package.json")).ok());
    let own_name = own_name.and_then(|t| serde_json::from_slice::<Value>(&t).ok()).and_then(|v| v["name"].as_str().map(str::to_owned));
    let mut ways: Vec<Way> = Vec::new();
    for &s in f.program.source_files().iter() {
        if s == f.file || s.is_declaration_file() || s.file_name().contains("/node_modules/") || !s.text().contains(name) {
            continue;
        }
        for &m in s.imports() {
            let Some((form, types)) = m.parent().filter(|p| p.kind() == Kind::ImportDeclaration).and_then(|i| form_of(i, name)) else { continue };
            let found = f.program.get_resolved_module_from_module_specifier(s, m).map_or("", |r| r.resolved_file_name);
            let found = Path::new(found);
            let module = if m.text().starts_with('.') {
                if found.as_os_str().is_empty() || found == here {
                    continue;
                }
                // An index above this file imports it in turn.
                if found.file_stem().is_some_and(|n| n == "index") && here.starts_with(directory(found)) {
                    continue;
                }
                // Another package is not entered by its files.
                if own_package(found) != own_package(&here) {
                    continue;
                }
                specifier(&here, found, style(f))
            } else {
                let there = Path::new(s.file_name());
                let missing = package(m.text()).is_some_and(|p| has_package(there, p) && !has_package(&here, p));
                if missing || package(m.text()).is_some_and(|p| Some(p) == own_name.as_deref()) {
                    continue;
                }
                m.text().to_owned()
            };
            match ways.iter_mut().find(|w| w.module == module && w.form == form) {
                Some(w) => {
                    w.count += 1;
                    w.types += usize::from(types);
                }
                None => ways.push(Way { module, form, count: 1, types: usize::from(types) }),
            }
        }
    }
    ways.into_iter().rev().max_by_key(|w| w.count)
}

pub fn edit(f: &File, name: &str, way: &Way, types: bool) -> Edit {
    let statements = f.file.statements().nodes();
    let imports: Vec<P<Node>> = statements.iter().copied().filter(|s| clause_of(*s).is_some()).collect();
    let same = |s: &&P<Node>| module_of(**s).is_some_and(|m| m.text() == way.module);
    let only_types = |s: P<Node>| clause_of(s).is_some_and(ast::is_type_only_import_declaration);
    let short = |word: &str| match &way.form {
        Form::Named(n) if n != name => format!("{word}{n} as {name}"),
        _ => format!("{word}{name}"),
    };
    if let Form::Named(_) = way.form {
        let fits = |s: &&P<Node>| same(s) && !specifiers(**s).is_empty() && (types || !only_types(**s));
        // Among types, if there is such a line.
        let place = imports.iter().filter(fits).max_by_key(|s| only_types(**s) == types);
        if let Some(&last) = place.and_then(|s| specifiers(*s).last()) {
            let marked = types && !place.is_some_and(|s| only_types(*s));
            let at = f.end(last);
            let own_line = super::extract::begins_line(f, f.start(last));
            let gap = if own_line { format!("\n{}", f.indent(f.start(last))) } else { " ".into() };
            return Edit { at: at..at, text: format!(",{gap}{}", short(if marked { "type " } else { "" })) };
        }
    }
    if way.form == Form::Default
        && let Some(first) = imports.iter().find(|s| same(s) && !only_types(**s) && !specifiers(**s).is_empty() && clause_of(**s).is_some_and(|c| c.name().is_none()))
    {
        let at = clause_of(*first).map_or(f.start(*first), |c| f.start(c));
        return Edit { at: at..at, text: format!("{name}, ") };
    }
    let what = match way.form {
        Form::Default => name.to_owned(),
        Form::Namespace => format!("* as {name}"),
        Form::Named(_) => format!("{{ {} }}", short("")),
    };
    let quote = if f.text.matches('\'').count() > f.text.matches('"').count() { '\'' } else { '"' };
    let line = format!("import {}{what} from {quote}{}{quote}{}", if types { "type " } else { "" }, way.module, f.semi);
    match statements.iter().rfind(|s| s.kind() == Kind::ImportDeclaration) {
        Some(&last) => Edit { at: f.end(last)..f.end(last), text: format!("\n{line}") },
        None => {
            let first = statements.iter().copied().find(|s| !ast::is_prologue_directive(*s));
            let at = first.map_or(0, |s| super::extract::above(f, s));
            Edit { at: at..at, text: format!("{line}\n\n") }
        }
    }
}

/// Puts the usual import of each unknown name in front of what tsrs offers.
pub fn first(f: &mut File, uri: &str, problems: &Value, offered: &mut Vec<Value>) {
    let here = PathBuf::from(f.file.file_name());
    let mut best: Vec<Value> = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    for d in problems.as_array().into_iter().flatten().filter(|d| is_unknown(&d["code"])) {
        let Some(n) = fixes::at(f, &bytes(f.text, &d["range"])).filter(|n| n.kind() == Kind::Identifier) else { continue };
        let name = n.text();
        if names.contains(&name) {
            continue;
        }
        names.push(name);
        let Some(way) = usual(f, name) else { continue };
        let meant = |title: &str| {
            let module = title.split('"').nth(1).filter(|_| title.starts_with("Add import") || title.starts_with("Update import"));
            module.is_some_and(|m| m == way.module || m.starts_with('.') && way.module.starts_with('.') && canonical(directory(&here), m) == canonical(directory(&here), &way.module))
        };
        let about = |a: &Value| a["diagnostics"].as_array().is_none_or(|l| l.is_empty() || l.iter().any(|o| o["range"] == d["range"]));
        if let Some(i) = offered.iter().position(|a| meant(a["title"].as_str().unwrap_or("")) && about(a)) {
            best.push(offered.remove(i));
            continue;
        }
        // Old modules use `require`.
        if f.js && f.file.common_js_module_indicator().is_some() {
            continue;
        }
        let in_type = ast::is_part_of_type_node(n) || n.parent().is_some_and(|p| matches!(p.kind(), Kind::TypeReference | Kind::QualifiedName | Kind::ExpressionWithTypeArguments));
        if way.types == way.count && !in_type {
            continue;
        }
        let edit = edit(f, name, &way, in_type && way.types * 2 > way.count);
        best.push(json!({"title": format!("Add import from \"{}\"", way.module), "kind": "quickfix", "diagnostics": [d], "edit": super::changes(f, uri, vec![edit])}));
    }
    offered.splice(0..0, best);
}
