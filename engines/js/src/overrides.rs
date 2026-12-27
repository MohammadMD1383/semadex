//! Static members that another class of the same line has as well. `this.make()` in a static method
//! runs the one of the class that it was called on, so they belong together as methods of objects
//! do. tsrs takes each for a name of its own.

use crate::refactor::{File, node_at, with_file};
use crate::{Engine, heritage, text};
use serde_json::{Value, json};
use tsrs_ast::{self as ast, Kind, Node};
use tsrs_core::P;

/// More classes than this are not looked at.
const MOST: usize = 300;

fn is_static(n: P<Node>) -> bool {
    n.parent().is_some_and(|m| m.name() == Some(n) && ast::is_static(m) && m.parent().is_some_and(ast::is_class_like))
}

/// The static member at a position, and the name of its class: where both are.
fn asked(e: &Engine, p: &Value) -> Option<(String, Value)> {
    let uri = p["textDocument"]["uri"].as_str()?;
    let (word, file, at) = with_file(e, uri, |f| {
        let at = text::offset(f.text, &p["position"]);
        let n = node_at(f, &(at..at)).filter(|n| n.kind() == Kind::Identifier)?;
        let d = f.checker.get_symbol_at_location_exported(n)?.declarations().iter().copied().find(|d| d.name().is_some_and(is_static))?;
        let class = d.parent()?;
        // `const A = class { .. }`
        let name = class.name().or_else(|| class.parent().filter(|v| v.kind() == Kind::VariableDeclaration).and_then(|v| v.name()))?;
        let end = name.end().expect_source("a node of the file") as usize;
        Some((n.text().to_owned(), ast::get_source_file_of_node(d)?.file_name().to_owned(), end - name.text().len()))
    }).ok()??;
    let uri = text::uri(std::path::Path::new(&file));
    let position = text::position(&e.text(&uri)?, at);
    Some((word, json!({"uri": uri, "selectionRange": {"start": position}})))
}

/// Where a class has a static member of this name.
fn member(e: &Engine, class: &Value, word: &str) -> Vec<Value> {
    let uri = class["uri"].as_str().unwrap_or("");
    let found = with_file(e, uri, |f: &mut File| {
        let at = text::offset(f.text, &class["selectionRange"]["start"]);
        let mut n = node_at(f, &(at..at))?;
        if n.parent().is_some_and(|v| v.kind() == Kind::VariableDeclaration) {
            n = n.parent()?.initializer()?;
        }
        let class = ast::find_ancestor(n, ast::is_class_like)?;
        let names = class.members().iter().filter_map(|m| m.name()).filter(|n| n.kind() == Kind::Identifier && n.text() == word && is_static(*n));
        Some(names.map(|n| json!({"uri": uri, "range": text::range(f.text, f.start(n), f.end(n))})).collect())
    });
    found.ok().flatten().unwrap_or_default()
}

/// The members that override the one at a position, or, with `all`, those that it overrides and
/// their others too. Each by the place of its name, the one asked about first.
pub fn of(e: &Engine, p: &Value, all: bool) -> Vec<Value> {
    let Some((word, class)) = asked(e, p) else { return Vec::new() };
    // Most have no second one anywhere.
    let mut declared = 0;
    for file in e.files_mentioning(&word) {
        let Some(t) = e.text(&text::uri(&file)) else { continue };
        declared += text::mentions(&t, &word).filter(|at| t[t[..*at].rfind(['\n', '{', ';']).map_or(0, |i| i + 1)..*at].contains("static")).count();
    }
    let own = member(e, &class, &word);
    if declared <= own.len() {
        return own;
    }
    let mut top = class.clone();
    if all {
        let mut at = class;
        for _ in 0..50 {
            let above = heritage::supertypes(e, &at).ok().and_then(|a| a.as_array().and_then(|a| a.iter().find(|t| t["kind"] == heritage::CLASS).cloned()));
            let Some(above) = above else { break };
            if !member(e, &above, &word).is_empty() {
                top = above.clone();
            }
            at = above;
        }
    }
    let mut seen = vec![top];
    let mut out = own;
    let mut i = 0;
    while i < seen.len() && seen.len() < MOST {
        let class = seen[i].clone();
        for l in member(e, &class, &word) {
            if !out.contains(&l) {
                out.push(l);
            }
        }
        for below in heritage::subtypes(e, &class).ok().and_then(|b| b.as_array().cloned()).unwrap_or_default() {
            if !seen.iter().any(|s| s["uri"] == below["uri"] && s["selectionRange"]["start"] == below["selectionRange"]["start"]) {
                seen.push(below);
            }
        }
        i += 1;
    }
    out
}
