//! Imports for a name that is not known, taken from how the other files of the project import it.
//! tsrs lists every module that exports the name and can't tell which one is meant here. It also
//! misses packages whose types are installed further up than the package itself.

use super::moving::{canonical, clause_of, has_package, module_of, package, specifier, specifiers, style};
use super::{Edit, File, bytes, fixes};
use crate::text;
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
    let statements = f.statements();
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

/// Takes out what can't be right for the place it is offered at, and brings in names through their
/// module where a file may only `import x = require(..)`.
pub fn right(f: &mut File, uri: &str, problems: &Value, offered: &mut Vec<Value>) {
    let place = |f: &File, a: &Value| {
        let d = a["diagnostics"].as_array().and_then(|l| l.first()).or_else(|| problems.as_array()?.first())?;
        fixes::at(f, &bytes(f.text, &d["range"])).filter(|n| n.kind() == Kind::Identifier)
    };
    let whole = |a: &Value, name: &str| new_texts(a).any(|t| t.contains(&format!("import {name} = require(")));
    let mut through = false;
    let found = std::mem::take(offered);
    for a in found {
        let title = a["title"].as_str().unwrap_or("");
        let importing = title.starts_with("Add import from ") || title.starts_with("Update import from ");
        let Some(n) = place(f, &a) else {
            offered.push(a);
            continue;
        };
        let name = n.text();
        if importing && ast::is_write_access(n) {
            continue;
        }
        let module = title.split('"').nth(1).unwrap_or("");
        if !importing || !whole(&a, name) || alias(module) == name {
            offered.push(a);
            continue;
        }
        through = true;
        if n.parent().is_some_and(|p| p.kind() == Kind::ShorthandPropertyAssignment) {
            continue;
        }
        let known = f.statements().into_iter().find(|s| {
            let of = |s: &P<Node>| Some(s.as_import_equals_declaration().module_reference).filter(|r| r.kind() == Kind::ExternalModuleReference)?.expression();
            s.kind() == Kind::ImportEqualsDeclaration && of(s).is_some_and(|m| m.text() == module)
        });
        let known = known.and_then(|s| s.name()).map(|n| n.text().to_owned());
        let mut b = json!({"title": format!("Use `{}.{name}`", known.clone().unwrap_or_else(|| alias(module))), "kind": "quickfix", "diagnostics": a["diagnostics"]});
        let mut edits = vec![Edit { at: f.start(n)..f.start(n), text: format!("{}.", known.clone().unwrap_or_else(|| alias(module))) }];
        if known.is_none() {
            if text::mentions(f.text, &alias(module)).any(|i| !f.text[..i].ends_with(['/', '\'', '"'])) {
                continue;
            }
            b["title"] = json!(format!("Add import from \"{module}\" and use `{}.{name}`", alias(module)));
            let line = new_texts(&a).next().unwrap_or("").replace(&format!("import {name} ="), &format!("import {} =", alias(module)));
            let at = a["edit"]["changes"][uri][0]["range"].clone();
            let at = bytes(f.text, &at);
            edits.insert(0, Edit { at, text: line });
        }
        b["edit"] = super::changes(f, uri, edits);
        let first = if known.is_some() { 0 } else { offered.len() };
        offered.insert(first, b);
    }
    if through {
        offered.retain(|a| a["title"] != "Add all missing imports");
    }
}

/// tsrs writes imports with `;` and four spaces, whatever the file has. It also takes
/// `import type {} from ".."` for unused, which brings in what a package declares for all.
pub fn as_written_here(f: &File, uri: &str, actions: &mut [Value]) {
    for a in actions {
        let organizing = a["kind"].as_str().is_some_and(|k| k.starts_with("source.organizeImports"));
        if !organizing && !a["title"].as_str().is_some_and(|t| t.contains(" import from ") || t.contains(" missing imports")) {
            continue;
        }
        let Some(edits) = a["edit"]["changes"][uri].as_array_mut() else { continue };
        for e in edits.iter_mut() {
            let Some(text) = e["newText"].as_str() else { continue };
            let line = |l: &str| {
                let l = match l.strip_prefix("    ") {
                    Some(rest) if !rest.starts_with(' ') => format!("{}{rest}", f.unit),
                    _ => l.to_owned(),
                };
                let ends = l.trim_end().strip_suffix(';').filter(|b| f.semi.is_empty() && b.ends_with(['"', '\'', ')', '}']) && l.trim_start().starts_with(['i', 'e', '}']));
                ends.map_or(l.clone(), |b| format!("{b}{}", &l[l.trim_end().len()..]))
            };
            let text: Vec<String> = text.split('\n').map(line).collect();
            e["newText"] = json!(text.join("\n"));
        }
        if !organizing {
            continue;
        }
        // Nobody asked for another order of what the file exports.
        let exports: Vec<_> = f.statements().iter().filter(|s| s.kind() == Kind::ExportDeclaration).map(|s| f.start(*s)..f.end(*s)).collect();
        edits.retain(|e| {
            let at = bytes(f.text, &e["range"]);
            !exports.iter().any(|x| at.contains(&x.start) || x.contains(&at.start))
        });
        let empty = |s: &P<Node>| {
            let clause = clause_of(*s)?;
            let bindings = clause.as_import_clause().named_bindings.filter(|b| b.kind() == Kind::NamedImports)?;
            (clause.name().is_none() && bindings.as_named_imports().elements.nodes().is_empty()).then_some(*s)
        };
        for s in f.statements().iter().filter_map(empty) {
            let Some(i) = edits.iter().position(|e| bytes(f.text, &e["range"]).contains(&f.start(s))) else { continue };
            match edits[i]["newText"].as_str() {
                None | Some("") => _ = edits.remove(i),
                Some(text) => edits[i]["newText"] = json!(format!("{}\n{text}", f.slice(s))),
            }
        }
    }
}

fn new_texts(a: &Value) -> impl Iterator<Item = &str> {
    let files = a["edit"]["changes"].as_object().into_iter().flat_map(|c| c.values());
    files.filter_map(Value::as_array).flatten().filter_map(|e| e["newText"].as_str())
}

/// What to call a module: `reactRedux` for `react-redux`.
fn alias(module: &str) -> String {
    match module {
        "react" => return "React".into(),
        "react-dom" => return "ReactDOM".into(),
        _ => {}
    }
    let last = module.trim_end_matches("/index.js").rsplit('/').next().unwrap_or(module);
    let last = [".js", ".cjs", ".ts", ".cts", ".json"].iter().find_map(|e| last.strip_suffix(e)).unwrap_or(last);
    let last = last.rsplit(':').next().unwrap_or(last);
    let mut out = String::new();
    for word in last.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$').filter(|w| !w.is_empty()) {
        let mut letters = word.chars();
        match letters.next() {
            Some(first) if !out.is_empty() => out.extend(first.to_uppercase().chain(letters)),
            _ => out.push_str(word),
        }
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) { format!("_{out}") } else { out }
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
        let whole = f.statements().iter().any(|s| s.kind() == Kind::ImportEqualsDeclaration && s.as_import_equals_declaration().module_reference.kind() == Kind::ExternalModuleReference);
        if f.js && f.file.common_js_module_indicator().is_some() || whole {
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
