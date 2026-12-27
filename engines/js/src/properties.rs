//! Usages of a property that TypeScript resolves when asked there, but doesn't list. In
//! `const all: Node[] = ids.map(id => ({ id }))` the literal gets its type from what `map` is to
//! give back, which `references` and `rename` don't look at.

use crate::commonjs::same;
use crate::refactor::{File, node_at, with_file};
use crate::through::{Key, keys};
use crate::{Engine, text};
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use tsrs_ast::{Kind, Node, Symbol};
use tsrs_checker::ContextFlags;
use tsrs_core::P;

/// The entry of an object literal that a name is the key of.
fn entry_of(n: P<Node>) -> Option<P<Node>> {
    let entry = n.parent()?;
    let kinds = [Kind::PropertyAssignment, Kind::ShorthandPropertyAssignment, Kind::MethodDeclaration, Kind::GetAccessor, Kind::SetAccessor];
    (kinds.contains(&entry.kind()) && entry.name() == Some(n) && entry.parent()?.kind() == Kind::ObjectLiteralExpression).then_some(entry)
}

/// The properties that such an entry gives a value to, by the type that is wanted there.
fn wanted(f: &mut File, entry: P<Node>) -> Vec<P<Symbol>> {
    let mut found = wanted_by(f, entry, ContextFlags::None);
    found.extend(wanted_by(f, entry, ContextFlags::IgnoreNodeInferences));
    found
}

fn wanted_by(f: &mut File, entry: P<Node>, flags: ContextFlags) -> Vec<P<Symbol>> {
    let Some(t) = entry.parent().and_then(|l| f.checker.get_contextual_type_exported(l, flags)) else { return Vec::new() };
    let mut found = f.checker.get_property_symbols_from_contextual_type(entry, t, true);
    // What was made up from this very literal, or another one in the same call, says nothing.
    let mut call = entry;
    while let Some(outer) = call.parent().and_then(|p| tsrs_ast::find_ancestor(p, tsrs_ast::is_call_like_expression)) {
        call = outer;
    }
    found.retain(|s| !s.declarations().is_empty() && s.declarations().iter().all(|d| !call.contains(Some(*d))));
    found
}

/// Whether a position is at `{ id }`, where a rename is one of the variable.
pub fn is_short(e: &Engine, p: &Value) -> bool {
    let found = with_file(e, p["textDocument"]["uri"].as_str().unwrap_or(""), |f| {
        let at = text::offset(f.text, &p["position"]);
        node_at(f, &(at..at)).and_then(|n| n.parent()).is_some_and(|p| p.kind() == Kind::ShorthandPropertyAssignment)
    });
    found.unwrap_or(false)
}

/// The declaration of the property, when a position is at the key of a literal that TypeScript
/// doesn't tie to it.
pub fn declared(e: &Engine, p: &Value) -> Option<Value> {
    let uri = p["textDocument"]["uri"].as_str()?;
    let source = e.text(uri)?;
    let at = text::offset(&source, &p["position"]);
    let found = catch_unwind(AssertUnwindSafe(|| with_file(e, uri, |f| {
        let n = node_at(f, &(at..at)).filter(|n| n.kind() == Kind::Identifier)?;
        let entry = entry_of(n).filter(|e| e.kind() != Kind::ShorthandPropertyAssignment)?;
        if !wanted_by(f, entry, ContextFlags::None).is_empty() {
            return None;
        }
        let property = wanted(f, entry).into_iter().next()?;
        let d = *property.declarations().first()?;
        let file = tsrs_ast::get_source_file_of_node(d)?;
        let start = d.name()?.end().expect_source("a node of the file") as usize - n.text().len();
        Some((file.file_name().to_owned(), start))
    }))).ok()?.ok()??;
    let uri = text::uri(std::path::Path::new(&found.0));
    let position = text::position(&e.text(&uri)?, found.1);
    let mut p = p.clone();
    p["textDocument"]["uri"] = json!(uri);
    p["position"] = position;
    Some(p)
}

/// Usages of the property at a position that are not `known`. `short` is on those that name a
/// variable as well, as in `{ id }`.
pub fn missing(e: &Engine, p: &Value, known: &[Value]) -> Result<Vec<Value>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let asked = with_file(e, uri, |f| crate::keyed::property_at(f, text::offset(f.text, &p["position"])))?;
    let Some((word, declared)) = asked.filter(|(w, _)| !w.is_empty()) else { return Ok(Vec::new()) };
    let is_one = |s: P<Symbol>| keys(s).iter().any(|k: &Key| declared.contains(k));
    let mut out = Vec::new();
    for file in e.files_mentioning(&word) {
        let uri = text::uri(&file);
        let Some(source) = e.text(&uri) else { continue };
        let places: Vec<(usize, Value)> = text::mentions(&source, &word)
            .map(|at| (at, json!({"uri": uri, "range": text::range(&source, at, at + word.len())})))
            .filter(|(_, l)| !known.iter().any(|k| same(k, l)))
            .collect();
        if places.is_empty() {
            continue;
        }
        // Nothing here is worth losing the other usages for.
        let found = catch_unwind(AssertUnwindSafe(|| with_file(e, &uri, |f| {
            let mut found = Vec::new();
            for (at, mut l) in places {
                let Some(n) = node_at(f, &(at..at + word.len())).filter(|n| n.kind() == Kind::Identifier && n.text() == word) else { continue };
                if let Some(entry) = entry_of(n) {
                    if wanted(f, entry).into_iter().any(is_one) {
                        l["short"] = json!(entry.kind() == Kind::ShorthandPropertyAssignment);
                        found.push(l);
                    }
                } else if n.parent().is_some_and(|m| m.kind() == Kind::PropertyAccessExpression && m.name() == Some(n))
                    && f.checker.get_symbol_at_location_exported(n).is_some_and(is_one)
                {
                    found.push(l);
                }
            }
            found
        })));
        out.extend(found.ok().and_then(Result::ok).unwrap_or_default());
    }
    Ok(out)
}
