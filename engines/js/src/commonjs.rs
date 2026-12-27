//! Usages of CommonJS exports. TypeScript 7 follows `b.one` from `const b = require("./b")` to
//! `exports.one = ...`, but not back: usages and renames asked for at the export miss other files.
//! Here every mention of the name in a JavaScript file is resolved, and those that lead to the
//! same declaration are added.

use crate::{Answer, Engine, text};
use crate::refactor::{File, node_at, scope, with_file};
use oxc_allocator::Allocator;
use oxc_ast::ast::{AssignmentTargetPropertyIdentifier, BindingProperty};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use serde_json::{Value, json};
use std::path::Path;
use tsrs_ast::{self as ast, Kind, Node};
use tsrs_core::P;

pub fn is_js(uri: &str) -> bool {
    matches!(Path::new(uri).extension().and_then(|e| e.to_str()), Some("js" | "cjs" | "mjs" | "jsx"))
}

fn list(v: Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a,
        Value::Null => Vec::new(),
        v => vec![v],
    }
}

pub fn definitions(e: &Engine, uri: &str, position: &Value) -> Result<Vec<Value>, Value> {
    Ok(list(e.ask("textDocument/definition", json!({"textDocument": {"uri": uri}, "position": position}))?))
}

pub fn same(a: &Value, b: &Value) -> bool {
    a["uri"] == b["uri"] && a["range"]["start"] == b["range"]["start"]
}

/// The name at a position and where it is declared, when that is a JavaScript file.
fn declared_in_js(e: &Engine, p: &Value) -> Result<Option<(String, Vec<Value>)>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let Some(source) = e.text(uri) else { return Ok(None) };
    let word = text::word_at(&source, text::offset(&source, &p["position"])).to_owned();
    let mut declared = definitions(e, uri, &p["position"])?;
    // `exports.name = function name() {}`: other files can lead to either.
    let mut twins = Vec::new();
    for d in declared.iter().filter(|d| d["uri"].as_str().is_some_and(is_js)) {
        let uri = d["uri"].as_str().unwrap_or("");
        let source = e.text(uri).unwrap_or_default();
        let at = text::offset(&source, &d["range"]["start"]);
        let twin = crate::untyped::pairs(uri, &source, Some(&word)).into_iter().find(|(left, _)| *left == at);
        twins.extend(twin.map(|(_, name)| json!({"uri": uri, "range": text::range(&source, name, name + word.len())})));
    }
    declared.extend(twins);
    // From other files, a class leads to its name in `module.exports = { A }`.
    let mut files: Vec<String> = declared.iter().filter_map(|d| d["uri"].as_str()).filter(|u| is_js(u)).map(str::to_owned).collect();
    files.sort();
    files.dedup();
    for uri in files {
        for (name, value) in offered(e, &uri, &word)? {
            let l = json!({"uri": uri, "range": name});
            if !declared.iter().any(|d| same(d, &l)) && definitions(e, &uri, &value)?.iter().any(|d| declared.iter().any(|k| same(k, d))) {
                declared.push(l);
            }
        }
    }
    let ours = |u: &&str| !u.contains("/node_modules/");
    let mut asked = declared.iter().filter_map(|d| d["uri"].as_str()).filter(|u| is_js(u));
    let js = !word.is_empty() && asked.any(|u| e.text(u).is_some_and(|t| t.contains("exports") || !crate::untyped::pairs(u, &t, Some(&word)).is_empty()));
    // What ECMAScript modules export, TypeScript finds by itself, though not all that `require` takes.
    let module = !js && !word.is_empty() && declared.iter().filter_map(|d| d["uri"].as_str()).filter(ours).any(|u| {
        e.text(u).is_some_and(|t| text::mentions(&t, &word).any(|at| is_exported(&t, at)))
    });
    if module {
        declared.iter_mut().for_each(|d| d["module"] = json!(true));
    }
    let js = js || module;
    Ok(js.then_some((word, declared)))
}

/// Whether a mention is what `export function a` or `export { a }` names.
fn is_exported(t: &str, at: usize) -> bool {
    let line = t[..at].rfind('\n').map_or(0, |i| i + 1);
    t[line..at].starts_with("export ") || t[..at].rfind('{').is_some_and(|i| t[..i].trim_end().ends_with("export") && !t[i..at].contains('}'))
}

/// Where `module.exports = { word }` or `{ word: word }` offers a name, and where its value starts.
fn offered(e: &Engine, uri: &str, word: &str) -> Result<Vec<(Value, Value)>, Value> {
    if word.is_empty() || e.text(uri).is_none_or(|t| !t.contains("exports") && !t.contains("export {")) {
        return Ok(Vec::new());
    }
    with_file(e, uri, |f| {
        let text = f.text;
        let places = text::mentions(text, word).filter_map(|at| {
            let n = node_at(f, &(at..at + word.len()))?;
            let p = n.parent().filter(|p| p.name() == Some(n))?;
            if p.kind() == Kind::ExportSpecifier {
                // `export { word }`, which `require` may ask for too.
                let from = p.parent().and_then(|c| c.parent()).and_then(|d| d.as_export_declaration().module_specifier);
                let at = text::range(text, at, at + word.len());
                return (from.is_none() && p.property_name().is_none()).then(|| (at.clone(), at["start"].clone()));
            }
            if p.kind() == Kind::PropertyAccessExpression {
                // `exports.word = word`.
                let of = p.expression().is_some_and(|o| matches!(f.slice(o), "module.exports" | "exports"));
                let to = p.parent().filter(|b| of && b.kind() == Kind::BinaryExpression)?.as_binary_expression();
                let value = Some(to.right.get()).filter(|v| to.left == p && v.kind() == Kind::Identifier && v.text() == word)?;
                return Some((text::range(text, at, at + word.len()), text::position(text, f.start(value))));
            }
            let value = match p.kind() {
                Kind::ShorthandPropertyAssignment => n,
                Kind::PropertyAssignment => p.initializer().filter(|v| v.kind() == Kind::Identifier && v.text() == word)?,
                _ => return None,
            };
            let to = p.parent()?.parent().filter(|b| b.kind() == Kind::BinaryExpression)?;
            matches!(f.slice(to.as_binary_expression().left), "module.exports" | "exports").then(|| (text::range(text, at, at + word.len()), text::position(text, f.start(value))))
        });
        places.collect()
    })
}

/// Mentions of `word` in JavaScript files that resolve to one of `declared` and are not `known`.
fn missing(e: &Engine, word: &str, declared: &[Value], known: &[Value]) -> Result<Vec<Value>, Value> {
    let mut out = Vec::new();
    // Asking for each mention in, say, the test data of a formatter would take minutes.
    let mut files = e.files_connected(word);
    files.extend(declared.iter().filter_map(|d| text::path_of(d["uri"].as_str()?)));
    files.sort();
    files.dedup();
    let module = declared.iter().any(|d| d["module"] == true);
    for file in files {
        let uri = text::uri(&file);
        // What `import` asks for, TypeScript finds.
        let Some(source) = e.text(&uri).filter(|t| is_js(&uri) && (!module || t.contains("require("))) else { continue };
        for at in text::mentions(&source, word) {
            let l = json!({"uri": uri, "range": text::range(&source, at, at + word.len())});
            if known.iter().chain(declared).any(|k| same(k, &l)) {
                continue;
            }
            if definitions(e, &uri, &l["range"]["start"])?.iter().any(|d| declared.iter().any(|k| same(k, d))) {
                out.push(l);
            }
        }
    }
    Ok(out)
}

pub fn references(e: &Engine, p: &Value) -> Answer {
    let mut found = list(e.ask("textDocument/references", p.clone())?);
    if let Some((word, declared)) = declared_in_js(e, p)? {
        let more = missing(e, &word, &declared, &found)?;
        found.extend(more);
    }
    let mut more = crate::through::missing(e, p, &found)?;
    for l in more.iter_mut().filter_map(Value::as_object_mut) {
        l.remove("rename");
    }
    found.extend(more);
    let more = taken_out(e, &found);
    found.extend(more);
    for l in constructed(e, p)? {
        if !found.iter().any(|k| same(k, &l)) {
            found.push(l);
        }
    }
    Ok(Value::Array(found))
}

/// Uses of the variables in `const { a } = require("./b")` and `const { a } = await import("./b")`,
/// for those of the usages that are such an `a`. TypeScript follows them only to CommonJS files.
fn taken_out(e: &Engine, found: &[Value]) -> Vec<Value> {
    let mut files: Vec<&str> = found.iter().filter_map(|l| l["uri"].as_str()).collect();
    files.sort();
    files.dedup();
    let mut out = Vec::new();
    for uri in files.into_iter().filter(|u| e.text(u).is_some_and(|t| t.contains("require(") || t.contains("import("))) {
        let here: Vec<&Value> = found.iter().filter(|l| l["uri"] == uri).collect();
        let more = with_file(e, uri, |f| {
            let mut more = Vec::new();
            for l in &here {
                let range = text::offset(f.text, &l["range"]["start"])..text::offset(f.text, &l["range"]["end"]);
                let Some(b) = node_at(f, &range).and_then(|n| n.parent()).filter(|b| b.kind() == Kind::BindingElement) else { continue };
                let Some(d) = b.parent().and_then(|p| p.parent()).filter(|d| d.kind() == Kind::VariableDeclaration) else { continue };
                let loads = |i: P<Node>| {
                    let i = if i.kind() == Kind::AwaitExpression { i.expression().unwrap_or(i) } else { i };
                    i.kind() == Kind::CallExpression && i.expression().is_some_and(|c| c.kind() == Kind::ImportKeyword || c.kind() == Kind::Identifier && c.text() == "require")
                };
                let Some(name) = b.name().filter(|n| n.kind() == Kind::Identifier && d.initializer().is_some_and(loads)) else { continue };
                let Some(symbol) = f.checker.get_symbol_at_location_exported(name) else { continue };
                for u in f.checker.get_references_to_symbol_in_file(f.file, symbol) {
                    more.push(json!({"uri": uri, "range": text::range(f.text, f.start(u), f.end(u))}));
                }
            }
            more
        });
        for l in more.unwrap_or_default() {
            if !here.iter().any(|k| same(k, &l)) && !out.iter().any(|k| same(k, &l)) {
                out.push(l);
            }
        }
    }
    out
}

/// What runs the constructor at a position: `new A()` and `super()`, where files take the class
/// with `require`. TypeScript finds only those in files that import it.
fn constructed(e: &Engine, p: &Value) -> Result<Vec<Value>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let named = |f: &File, class: P<Node>| {
        let name = class.name().or_else(|| class.parent().filter(|p| p.kind() == Kind::VariableDeclaration).and_then(|p| p.name()))?;
        Some(text::position(f.text, f.start(name)))
    };
    if !is_js(uri) || e.text(uri).is_none_or(|t| text::word_at(&t, text::offset(&t, &p["position"])) != "constructor") {
        return Ok(Vec::new());
    }
    let first = with_file(e, uri, |f| {
        let at = text::offset(f.text, &p["position"]);
        let n = ast::find_ancestor(node_at(f, &(at..at))?, |n| n.kind() == Kind::Constructor)?;
        named(f, n.parent()?)
    })?;
    let mut classes: Vec<(String, Value)> = first.map(|at| (uri.to_owned(), at)).into_iter().collect();
    let (mut out, mut next) = (Vec::new(), 0);
    while let Some((uri, at)) = classes.get(next).cloned() {
        next += 1;
        let of = references(e, &json!({"textDocument": {"uri": uri}, "position": at, "context": {"includeDeclaration": false}}))?;
        for l in list(of) {
            let uri = l["uri"].as_str().unwrap_or("").to_owned();
            if !is_js(&uri) {
                continue;
            }
            let (calls, below) = with_file(e, &uri, |f| {
                let range = text::offset(f.text, &l["range"]["start"])..text::offset(f.text, &l["range"]["end"]);
                let Some(name) = node_at(f, &range) else { return (Vec::new(), None) };
                let whole = name.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(name)).unwrap_or(name);
                let Some(user) = whole.parent() else { return (Vec::new(), None) };
                match user.kind() {
                    Kind::NewExpression if user.expression() == Some(whole) => (vec![l["range"].clone()], None),
                    Kind::ExpressionWithTypeArguments => {
                        let Some(class) = ast::find_ancestor(user, |n| matches!(n.kind(), Kind::ClassDeclaration | Kind::ClassExpression)) else { return (Vec::new(), None) };
                        if !class.members().iter().any(|m| m.kind() == Kind::Constructor) {
                            return (Vec::new(), named(f, class));
                        }
                        let mut supers = Vec::new();
                        scope::walk(class, &mut |n| {
                            if n.kind() == Kind::CallExpression && n.expression().is_some_and(|c| c.kind() == Kind::SuperKeyword) {
                                let start = f.start(n);
                                supers.push(text::range(f.text, start, start + "super".len()));
                            }
                            // Those of a class within it are its own.
                            n == class || !matches!(n.kind(), Kind::ClassDeclaration | Kind::ClassExpression)
                        });
                        (supers, None)
                    }
                    _ => (Vec::new(), None),
                }
            })?;
            out.extend(calls.into_iter().map(|r| json!({"uri": uri, "range": r})));
            if let Some(at) = below.map(|at| (uri.clone(), at)).filter(|c| !classes.contains(c)) {
                classes.push(at);
            }
        }
    }
    Ok(out)
}

/// Where a rename edits a file, whichever of the two forms of `WorkspaceEdit` it uses.
pub fn edited(edit: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut add = |uri: &Value, edits: &Value| {
        out.extend(edits.as_array().into_iter().flatten().map(|t| json!({"uri": uri, "range": t["range"]})));
    };
    for (uri, edits) in edit["changes"].as_object().into_iter().flatten() {
        add(&json!(uri), edits);
    }
    for d in edit["documentChanges"].as_array().into_iter().flatten() {
        add(&d["textDocument"]["uri"], &d["edits"]);
    }
    out
}

#[derive(Default)]
struct Shorthands(Vec<usize>);

impl<'a> Visit<'a> for Shorthands {
    fn visit_binding_property(&mut self, b: &BindingProperty<'a>) {
        if b.shorthand {
            self.0.push(b.key.span().start as usize);
        }
        walk::walk_binding_property(self, b);
    }

    fn visit_assignment_target_property_identifier(&mut self, a: &AssignmentTargetPropertyIdentifier<'a>) {
        self.0.push(a.binding.span.start as usize);
        walk::walk_assignment_target_property_identifier(self, a);
    }
}

/// Offsets of the names in patterns such as `{ a, b = 1 }`, which name a property and a variable.
fn shorthand_bindings(uri: &str, source: &str) -> Vec<usize> {
    let kind = if crate::flow::is_translated(source) { SourceType::tsx() } else { SourceType::from_path(uri).unwrap_or_else(|_| SourceType::cjs()) };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, kind).parse();
    let mut found = Shorthands::default();
    found.visit_program(&parsed.program);
    found.0
}

pub fn add_edit(edit: &mut Value, uri: &str, change: Value) {
    if let Some(docs) = edit.get_mut("documentChanges").and_then(Value::as_array_mut) {
        match docs.iter_mut().find(|d| d["textDocument"]["uri"] == uri) {
            Some(d) => d["edits"].as_array_mut().expect("an edit list").push(change),
            None => docs.push(json!({"textDocument": {"uri": uri, "version": null}, "edits": [change]})),
        }
    } else {
        match edit["changes"][uri].as_array_mut() {
            Some(a) => a.push(change),
            None => edit["changes"][uri] = json!([change]),
        }
    }
}

pub fn rename(e: &Engine, p: &Value) -> Answer {
    let declared = crate::properties::declared(e, p);
    let p = declared.as_ref().unwrap_or(p);
    let mut edit = renamed(e, p).map_err(|why| crate::untyped::no_rename(e, p).unwrap_or(why))?;
    crate::components::rename(e, p, &mut edit)?;
    if !edit.is_null() {
        for l in crate::overrides::of(e, p, true).iter().skip(1) {
            let of = json!({"textDocument": {"uri": l["uri"]}, "position": l["range"]["start"], "newName": p["newName"]});
            for (uri, more) in lists(&renamed(e, &of)?) {
                let known = edited(&edit);
                for t in more.into_iter().filter(|t| !known.iter().any(|k| same(k, &json!({"uri": uri, "range": t["range"]})))) {
                    add_edit(&mut edit, &uri, t);
                }
            }
        }
        let more = if crate::properties::is_short(e, p) { Vec::new() } else { crate::properties::missing(e, p, &edited(&edit))? };
        for l in more {
            let uri = l["uri"].as_str().unwrap_or("");
            let mut new = p["newName"].as_str().unwrap_or("").to_owned();
            if l["short"] == true {
                let source = e.text(uri).unwrap_or_default();
                new = format!("{new}: {}", text::word_at(&source, text::offset(&source, &l["range"]["start"])));
            }
            add_edit(&mut edit, uri, json!({"range": l["range"], "newText": new}));
        }
        for l in crate::keyed::missing(e, p, &edited(&edit))? {
            add_edit(&mut edit, l["uri"].as_str().unwrap_or(""), json!({"range": l["range"], "newText": p["newName"]}));
        }
    }
    crate::untyped::left_alone(e, p, &edited(&edit))?;
    Ok(edit)
}

/// `export { name } from "./a"` goes on offering `name`, so what asks that module for it keeps the
/// name: `ns.name`, `const { name } = await import(..)`. TypeScript only keeps it in imports.
fn keep_offered(e: &Engine, p: &Value, edit: &mut Value) -> Result<(), Value> {
    let new = p["newName"].as_str().unwrap_or("");
    let stays = format!("{new} as ");
    let all = lists(edit);
    if new.is_empty() || !all.iter().any(|(_, edits)| edits.iter().any(|t| t["newText"].as_str().is_some_and(|t| t.starts_with(&stays)))) {
        return Ok(());
    }
    for (uri, edits) in all {
        // Which exports give a name on, by the file and the place of the specifier.
        let kept = with_file(e, &uri, |f| {
            let asks = |f: &mut File, t: &Value| -> bool {
                let range = text::offset(f.text, &t["range"]["start"])..text::offset(f.text, &t["range"]["end"]);
                let Some(n) = node_at(f, &range) else { return false };
                let Some(p) = n.parent() else { return false };
                let symbol = match p.kind() {
                    Kind::PropertyAccessExpression | Kind::QualifiedName | Kind::ElementAccessExpression => f.checker.get_symbol_at_location_exported(n),
                    Kind::BindingElement => {
                        let Some(pattern) = p.parent() else { return false };
                        let t = f.checker.get_type_at_location(pattern);
                        f.checker.get_property_of_type_exported(t, n.text())
                    }
                    _ => return false,
                };
                symbol.is_some_and(|s| s.declarations().iter().any(|d| d.kind() == Kind::ExportSpecifier))
            };
            edits.iter().map(|t| asks(f, t)).collect::<Vec<bool>>()
        });
        let Ok(kept) = kept else { continue };
        let left: Vec<Value> = edits.into_iter().zip(kept).filter(|(_, k)| !k).map(|(t, _)| t).collect();
        if let Some(docs) = edit.get_mut("documentChanges").and_then(Value::as_array_mut) {
            docs.iter_mut().filter(|d| d["textDocument"]["uri"] == uri.as_str()).for_each(|d| d["edits"] = json!(left));
        } else {
            edit["changes"][&uri] = json!(left);
        }
    }
    Ok(())
}

/// The edits of each file.
fn lists(edit: &Value) -> Vec<(String, Vec<Value>)> {
    let changes = edit["changes"].as_object().into_iter().flatten().map(|(uri, t)| (uri.clone(), t));
    let docs = edit["documentChanges"].as_array().into_iter().flatten().map(|d| (d["textDocument"]["uri"].as_str().unwrap_or("").to_owned(), &d["edits"]));
    changes.chain(docs).map(|(uri, t)| (uri, t.as_array().cloned().unwrap_or_default())).collect()
}

fn renamed(e: &Engine, p: &Value) -> Answer {
    let mut edit = e.ask("textDocument/rename", p.clone())?;
    if edit.is_null() {
        return Ok(edit);
    }
    keep_offered(e, p, &mut edit)?;
    // `import { a }` renamed at one of its uses is `import { a as b }`: only this file changes.
    let first = edited(&edit);
    let at = definitions(e, p["textDocument"]["uri"].as_str().unwrap_or(""), &p["position"])?;
    let mut more = if at.iter().any(|d| first.iter().any(|n| same(n, d))) { crate::through::missing(e, p, &first)? } else { Vec::new() };
    let (word, declared) = declared_in_js(e, p)?.unwrap_or_default();
    // Only `exports.name = ...`. For `module.exports = { name }` tsrs keeps the exported name.
    // And not for a variable that takes the name out of the module, which is renamed alone.
    let now = edited(&edit);
    let exported = declared.iter().filter(|d| now.iter().any(|n| same(n, d))).any(|d| {
        let source = d["uri"].as_str().and_then(|u| e.text(u)).unwrap_or_default();
        source[..text::offset(&source, &d["range"]["start"])].ends_with("exports.")
    });
    if exported || declared.iter().any(|d| d["module"] == true) {
        let known: Vec<Value> = now.iter().chain(&more).cloned().collect();
        more.extend(missing(e, &word, &declared, &known)?);
    }
    for l in more {
        let uri = l["uri"].as_str().unwrap_or("");
        let source = e.text(uri).unwrap_or_default();
        let at = text::offset(&source, &l["range"]["start"]);
        let word = text::word_at(&source, at);
        let after = source[at + word.len()..].trim_start();
        let new = p["newName"].as_str().unwrap_or("");
        let text = if let Some(how) = l["rename"].as_str() {
            match how {
                "both" => format!("{new} as {word}"),
                "name" => new.to_owned(),
                _ => continue,
            }
        } else if source[..at].ends_with('.') || after.starts_with(':') {
            new.to_owned()
        } else if shorthand_bindings(uri, &source).contains(&at) {
            // `const { name } = require(...)`: the variable keeps its name.
            format!("{new}: {word}")
        } else {
            continue; // such a variable, which keeps its name
        };
        add_edit(&mut edit, uri, json!({"range": l["range"], "newText": text}));
    }
    Ok(edit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_patterns_count_as_shorthand_bindings() {
        let s = "const { a, b = 1, c: d } = x; ({ e } = x); f({ g });";
        let at = |n: &str| s.find(n).unwrap();
        assert_eq!(shorthand_bindings("x.js", s), [at("a,"), at("b ="), at("e }")]);
    }
}
