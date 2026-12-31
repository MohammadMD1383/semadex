//! What a package exports, from its declarations. Answers what its documentation would be read for.

use crate::graph::resolve;
use crate::refactor::{self, File};
use crate::{Answer, Engine, failure, tasks, text, untyped};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tsrs_ast::{SymbolTable, Kind, Node, Symbol, SymbolFlags, get_source_file_of_node};
use tsrs_core::P;

/// How many exports a list shows.
const SHOWN: usize = 150;
/// How long the text of one declaration can be.
const LINES: usize = 250;

struct Entry {
    name: String,
    kind: &'static str,
    /// On one line, without its body.
    signature: String,
    about: String,
    /// Of a value, when it was asked for.
    of_type: String,
    declarations: Vec<Value>,
}

/// `rxjs/operators` is in the package `rxjs`, `@a/b/c` in `@a/b`.
pub fn package(name: &str) -> &str {
    let slashes = if name.starts_with('@') { 2 } else { 1 };
    name.match_indices('/').nth(slashes - 1).map_or(name, |(i, _)| &name[..i])
}

/// The packages below a folder that list this one. It can be installed for them alone.
pub fn users(dir: &Path, name: &str) -> Vec<PathBuf> {
    let walk = ignore::WalkBuilder::new(dir).require_git(false).filter_entry(|e| e.file_name() != "node_modules").build();
    let lists = |p: &Path| p.ends_with("package.json") && std::fs::read_to_string(p).is_ok_and(|t| t.contains(&format!("\"{name}\":")));
    let mut out: Vec<PathBuf> = walk.flatten().map(ignore::DirEntry::into_path).filter(|p| lists(p)).filter_map(|p| p.parent().map(Path::to_owned)).collect();
    out.sort();
    out
}

pub fn run(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let Some((&from, names)) = args.split_first() else { return Err(failure("which package? `package-api rxjs`, `package-api rxjs mergeMap`")) };
    let from = from.strip_prefix("node:").unwrap_or(from);
    let file = resolve(e.root(), cwd, from).or_else(|| users(cwd, package(from)).iter().find_map(|d| resolve(e.root(), d, from))).ok_or_else(|| {
        failure(format!("`{from}` is not installed in {}, or has no entry of this name", cwd.display()))
    })?;
    let uri = text::uri(&file);
    let opened = e.docs.lock().unwrap().keep_open(&uri, &file).map(|open| e.to_server(&open)).is_some();
    let found = refactor::with_file(e, &uri, |f| read(f, from, names));
    if opened && let Some(close) = e.docs.lock().unwrap().release(&uri) {
        e.to_server(&close);
    }
    let mut found = found?.map_err(failure)?;
    found.sort_by_cached_key(|x| (order(x.kind), x.name.to_lowercase(), x.name.clone()));
    // `export =` gives the same as exports and as properties of the value.
    found.dedup_by(|a, b| a.name == b.name && a.kind == b.kind);
    let mut info = manifest(&file, package(from));
    if info["name"] == "@types/node" {
        info = json!({"description": "part of Node.js", "types": format!("@types/node {}", info["version"].as_str().unwrap_or(""))});
    }
    info["file"] = json!(file.strip_prefix(e.root()).unwrap_or(&file));
    if names.is_empty() { list(from, &info, &found, "") } else { details(e, from, &info, found, names) }
}

pub fn order(kind: &str) -> usize {
    ["function", "class", "constant", "variable", "namespace", "enum", "interface", "type"].iter().position(|k| *k == kind).unwrap_or(2)
}

/// The package.json that a declaration file belongs to, or the one of the package it is about.
fn manifest(file: &Path, name: &str) -> Value {
    let read = |d: &Path| serde_json::from_slice::<Value>(&std::fs::read(d.join("package.json")).ok()?).ok();
    let own = file.ancestors().skip(1).filter_map(read).find(|j| j["name"].is_string()).unwrap_or_default();
    if own["name"].as_str().is_none_or(|n| !n.starts_with("@types/")) {
        return own;
    }
    let modules = file.ancestors().find(|a| a.ends_with("node_modules"));
    let mut of = modules.and_then(|m| read(&m.join(name))).unwrap_or_else(|| own.clone());
    of["types"] = json!(format!("{} {}", own["name"].as_str().unwrap_or(""), own["version"].as_str().unwrap_or("")));
    of
}

pub fn module(f: &mut File, from: &str) -> Option<P<Symbol>> {
    if let Some(s) = f.file.as_node().symbol() {
        return Some(s);
    }
    // `declare module "fs" { .. }`
    let is_it = |n: &P<Node>| {
        n.kind() == Kind::ModuleDeclaration && n.name().is_some_and(|s| s.kind() == Kind::StringLiteral && s.text().strip_prefix("node:").unwrap_or(s.text()) == from)
    };
    f.file.statements().nodes().iter().copied().filter(is_it).find_map(|n| n.symbol())
}

fn read(f: &mut File, from: &str, names: &[&str]) -> Result<Vec<Entry>, String> {
    let module = module(f, from).ok_or_else(|| format!("`{from}` only declares global names; `outline` shows them: {}", f.file.file_name()))?;
    let mut out = Vec::new();
    // The package itself, when it can be called or created.
    let itself = module.exports().and_then(|x| SymbolTable::get(&x, "export=")).map(|s| f.checker.skip_alias(s));
    let own = from.rsplit(['/', '\\']).next().unwrap_or(from);
    if (names.is_empty() || names.contains(&own)) && let Some(mut x) = itself.and_then(|s| entry(own, s)) {
        if !x.signature.contains(" = ") {
            x.signature = format!("export = {}", x.signature);
        }
        out.push(x);
    }
    for s in f.checker.get_exports_and_properties_of_module(module) {
        let name = s.name();
        if name.starts_with("__") || name == "prototype" {
            continue;
        }
        let wanted = |n: &&str| n.split('.').next() == Some(name) || (!n.contains('.') && name.to_lowercase().contains(&n.to_lowercase()));
        if !names.is_empty() && !names.iter().any(wanted) {
            continue;
        }
        let target = f.checker.skip_alias(s);
        let Some(mut found) = entry(name, target) else { continue };
        if names.contains(&name) {
            add_type(f, target, &mut found);
        }
        out.push(found);
        // A member that was asked for, also an inherited one.
        for path in names.iter().filter_map(|n| n.strip_prefix(name)?.strip_prefix('.')) {
            let mut at = target;
            let found = path.split('.').all(|part| {
                let next = member(f, at, part);
                at = next.unwrap_or(at);
                next.is_some()
            });
            if let Some(mut e) = entry(&format!("{name}.{path}"), at).filter(|_| found) {
                add_type(f, at, &mut e);
                out.push(e);
            }
        }
    }
    Ok(out)
}

/// `const expect: Chai.ExpectStatic` says little without the declaration of its type, and
/// `const get = make(..)` without its type.
fn add_type(f: &mut File, s: P<Symbol>, x: &mut Entry) {
    if !matches!(x.kind, "constant" | "property") || s.flags().intersects(SymbolFlags::EnumMember) {
        return;
    }
    let t = f.checker.get_type_of_symbol_exported(s);
    x.of_type = f.checker.type_to_string_exported(t);
    let named = t.symbol().filter(|s| s.flags().intersects(SymbolFlags::Interface | SymbolFlags::Class));
    // What everybody knows needs no text.
    let known = |d: &Value| d["file"].as_str().is_some_and(|f| f.contains("typescript-lib-") || f.starts_with("bundled:"));
    if let Some(e) = named.and_then(|s| entry(s.name(), s)) {
        x.declarations.extend(e.declarations.into_iter().filter(|d| !known(d)));
    }
}

fn member(f: &mut File, of: P<Symbol>, name: &str) -> Option<P<Symbol>> {
    let mut types = Vec::new();
    if of.flags().intersects(SymbolFlags::Type) {
        types.push(f.checker.get_declared_type_of_symbol_exported(of));
    }
    if of.flags().intersects(SymbolFlags::Value) {
        types.push(f.checker.get_type_of_symbol_exported(of));
    }
    types.into_iter().find_map(|t| f.checker.get_property_of_type_exported(t, name))
}

pub fn kind(n: P<Node>) -> Option<&'static str> {
    Some(match n.kind() {
        // `module.exports = ..`, `exports.a = ..`
        Kind::BinaryExpression => assigned(n).and_then(kind).filter(|k| matches!(*k, "function" | "class")).unwrap_or("constant"),
        Kind::FunctionDeclaration | Kind::FunctionExpression | Kind::ArrowFunction => "function",
        Kind::ClassDeclaration | Kind::ClassExpression => "class",
        Kind::InterfaceDeclaration => "interface",
        Kind::TypeAliasDeclaration => "type",
        Kind::EnumDeclaration => "enum",
        Kind::ModuleDeclaration => "namespace",
        Kind::VariableDeclaration | Kind::BindingElement => "constant",
        Kind::MethodDeclaration | Kind::MethodSignature => "method",
        Kind::PropertyDeclaration | Kind::PropertySignature | Kind::GetAccessor | Kind::SetAccessor | Kind::PropertyAssignment | Kind::ShorthandPropertyAssignment | Kind::Parameter => "property",
        Kind::EnumMember => "constant",
        Kind::SourceFile => "module",
        _ => return None,
    })
}

fn assigned(n: P<Node>) -> Option<P<Node>> {
    (n.kind() == Kind::BinaryExpression).then(|| n.as_binary_expression().right.get())
}

/// What stands for a declaration: the whole statement of a variable, or `module.exports = ..`.
fn whole(n: P<Node>) -> P<Node> {
    let mut at = n;
    if n.kind() == Kind::VariableDeclaration {
        for _ in 0..2 {
            at = at.parent().filter(|p| matches!(p.kind(), Kind::VariableDeclarationList | Kind::VariableStatement)).unwrap_or(at);
        }
    } else if n.kind() == Kind::BinaryExpression {
        at = n.parent().filter(|p| p.kind() == Kind::ExpressionStatement).unwrap_or(n);
    }
    at
}

fn entry(name: &str, s: P<Symbol>) -> Option<Entry> {
    let mut kinds: Vec<&'static str> = Vec::new();
    let mut declarations = Vec::new();
    let (mut signature, mut about) = (String::new(), String::new());
    for &d in s.declarations() {
        let Some(kind) = kind(d) else { continue };
        let file = get_source_file_of_node(d)?;
        let source = file.text();
        let n = whole(d);
        let start = tsrs_astnav::get_start_of_node(n, file, false) as usize;
        let mut end = n.end().expect_source("a node of a file") as usize;
        // Of code that is no declaration file only the head says how to use it.
        if let Some(b) = matches!(kind, "function" | "method").then(|| assigned(d).unwrap_or(d).body()).flatten() {
            end = tsrs_astnav::get_start_of_node(b, file, false) as usize;
        }
        let code = if kind == "module" { "" } else { source[start..end].trim_end() };
        let comment = untyped::comment_before(source, start);
        if about.is_empty() {
            about.clone_from(&comment);
        }
        if signature.is_empty() {
            signature = short(code);
        }
        kinds.push(kind);
        let line = source[..start].matches('\n').count() + 1;
        declarations.push(json!({"file": file.file_name(), "line": line, "kind": kind, "code": code, "comment": comment}));
    }
    // An interface and a constant of one name are used as the constant most of the time.
    let kind = kinds.iter().copied().min_by_key(|k| order(k))?;
    if kinds.len() > 1 && kinds.iter().all(|k| matches!(*k, "function" | "method")) {
        signature += &format!("  (+{} overloads)", kinds.len() - 1);
    }
    Some(Entry { name: name.to_owned(), kind, signature, about, of_type: String::new(), declarations })
}

/// One line of a declaration, without the words that every one has.
fn short(code: &str) -> String {
    let head = match code.find('{') {
        // The members of a class or an interface, and not a type that is written with braces.
        Some(i) if ["class ", "interface ", "namespace ", "enum ", "module "].iter().any(|k| code[..i].contains(k)) => &code[..i],
        _ => code,
    };
    // Comments inside a declaration are for its full text.
    let mut plain = String::new();
    let mut rest = head;
    while let Some(i) = rest.find("/*") {
        plain += &rest[..i];
        rest = rest[i..].find("*/").map_or("", |j| &rest[i + j + 2..]);
    }
    plain += rest;
    let mut line = plain.lines().map(|l| l.split(" // ").next().unwrap_or(l)).filter(|l| !l.trim_start().starts_with("//")).flat_map(str::split_whitespace).collect::<Vec<_>>().join(" ");
    for (from, to) in [("( ", "("), (", )", ")"), ("< ", "<"), (", >", ">"), (" )", ")")] {
        line = line.replace(from, to);
    }
    for word in ["export ", "default ", "declare "] {
        if let Some(l) = line.strip_prefix(word) {
            line = l.to_owned();
        }
    }
    if line.chars().count() > 200 {
        line = line.chars().take(200).collect::<String>() + "…";
    }
    line.trim_end_matches([';', ' ']).to_owned()
}

/// The first sentence of a comment.
fn sentence(about: &str) -> String {
    let text = about.split("\n\n").next().unwrap_or("").split("\n@").next().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if text.starts_with('@') {
        return String::new();
    }
    let end = text.find(". ").map_or(text.len(), |i| i + 1);
    let s: String = text[..end].chars().take(120).collect();
    if s.len() < end { s + "…" } else { s }
}

fn squeezed(s: &str) -> String {
    s.split_whitespace().collect()
}

fn heading(from: &str, info: &Value) -> String {
    let mut out = format!("{from} {}", info["version"].as_str().unwrap_or("")).trim_end().to_owned();
    if let Some(t) = info["types"].as_str().filter(|t| t.starts_with("@types/")) {
        out += &format!(" (declared by {t})");
    }
    out
}

/// The other names that the package can be imported by.
fn entries(from: &str, info: &Value) -> Vec<String> {
    let name = info["name"].as_str().unwrap_or("");
    let keys = info["exports"].as_object().into_iter().flatten().map(|(k, _)| k);
    let import = |k: &String| Some(format!("{name}{}", k.strip_prefix('.')?));
    keys.filter_map(import).filter(|i| i != from && !i.ends_with(".json") && !i.contains("/internal")).collect()
}

fn list(from: &str, info: &Value, found: &[Entry], like: &str) -> Answer {
    let mut text = heading(from, info);
    if let Some(d) = info["description"].as_str() {
        text += &format!(": {d}");
    }
    text += &format!("\n{} exports{like}\n", found.len());
    for x in found.iter().take(SHOWN) {
        let known = x.signature.contains(&x.name);
        text += "  ";
        if !known {
            text += &format!("{}: ", x.name);
        }
        text += &x.signature;
        let about = sentence(&x.about);
        if !about.is_empty() {
            text += &format!("  // {about}");
        }
        text.push('\n');
    }
    if found.is_empty() {
        text += "  It only runs, or declares global names; `outline` shows them:\n";
        text += &format!("  {}\n", info["file"].as_str().unwrap_or(""));
    }
    if found.len() > SHOWN {
        text += &format!("  and {} more; name a part of what you look for\n", found.len() - SHOWN);
    }
    let more = entries(from, info);
    if !more.is_empty() {
        text += &format!("Also: {}{}\n", more[..more.len().min(30)].join(", "), if more.len() > 30 { ", .." } else { "" });
    }
    let items: Vec<Value> = found.iter().map(|x| json!({"name": x.name, "kind": x.kind, "signature": x.signature, "about": sentence(&x.about)})).collect();
    tasks::answer(text, json!({"package": from, "version": info["version"], "exports": items, "entries": more}))
}

fn details(e: &Engine, from: &str, info: &Value, found: Vec<Entry>, names: &[&str]) -> Answer {
    let exact: Vec<&Entry> = names.iter().flat_map(|n| found.iter().filter(move |x| x.name == *n)).collect();
    let missing: Vec<&str> = names.iter().copied().filter(|n| !exact.iter().any(|x| x.name == *n)).collect();
    if exact.is_empty() {
        if found.is_empty() {
            return Err(failure(format!("`{from}` exports nothing like {}; `package-api {from}` lists what it does", names.join(", "))));
        }
        return list(from, info, &found, &format!(" like {}", names.join(", ")));
    }
    let mut text = heading(from, info) + "\n";
    let mut data = Vec::new();
    for x in exact {
        for (i, d) in x.declarations.iter().enumerate() {
            let file = PathBuf::from(d["file"].as_str().unwrap_or(""));
            let file = file.strip_prefix(e.root()).unwrap_or(&file).display().to_string();
            text += &format!("\n{}:{}\n", file, d["line"]);
            let comment = d["comment"].as_str().unwrap_or("");
            comment.lines().for_each(|l| {
                text += format!("// {l}").trim_end();
                text.push('\n');
            });
            let code = d["code"].as_str().unwrap_or("");
            let all = code.lines().count();
            code.lines().take(LINES).for_each(|l| text += &format!("{l}\n"));
            // Written out only where the declaration does not say it.
            if i == 0 && !x.of_type.is_empty() && !squeezed(code).contains(&squeezed(&x.of_type)) {
                text += &format!("// type: {}\n", x.of_type);
            }
            if all > LINES {
                text += &format!("… {} more lines; `package-api {from} {}.MEMBER` shows one member\n", all - LINES, x.name);
            }
        }
        data.push(json!({"name": x.name, "kind": x.kind, "type": x.of_type, "declarations": x.declarations}));
    }
    if !missing.is_empty() {
        text += &format!("\nNot found: {}\n", missing.join(", "));
        let near: Vec<&str> = found.iter().filter(|x| !names.contains(&x.name.as_str())).map(|x| x.name.as_str()).take(20).collect();
        if !near.is_empty() {
            text += &format!("Alike: {}\n", near.join(", "));
        }
    }
    tasks::answer(text, json!({"package": from, "version": info["version"], "found": data, "missing": missing}))
}
