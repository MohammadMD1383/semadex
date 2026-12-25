//! tsrs takes every method that overrides the same one for the same name, which is right for a
//! rename. Who asks for the usages of `Cat#speak` does not want those of `Dog#speak`, but does
//! want those of `Animal#speak`, which can be a cat.

use crate::refactor::{File, with_file};
use crate::{Engine, text};
use serde_json::Value;
use std::collections::HashMap;
use tsrs_ast::{self as ast, Kind, Node, Symbol};
use tsrs_core::P;

/// A class or interface: its file and where it begins.
type Key = (String, usize);

fn key(n: P<Node>) -> Key {
    let file = ast::get_source_file_of_node(Some(n)).map_or_else(String::new, |f| f.file_name().to_owned());
    (file, n.pos().expect_source("a node of the file") as usize)
}

fn is_type(n: P<Node>) -> bool {
    matches!(n.kind(), Kind::ClassDeclaration | Kind::ClassExpression | Kind::InterfaceDeclaration)
}

/// The classes and interfaces that declare a member. `None` when something else does.
fn owners(s: P<Symbol>) -> Option<Vec<P<Node>>> {
    let all: Vec<_> = s.declarations().iter().map(|d| d.parent().filter(|p| is_type(*p))).collect::<Option<_>>()?;
    (!all.is_empty()).then_some(all)
}

#[derive(Default)]
struct Ancestors(HashMap<Key, Vec<Key>>);

impl Ancestors {
    /// A class or interface with everything above it.
    fn of(&mut self, f: &mut File, n: P<Node>) -> Vec<Key> {
        let own = key(n);
        if let Some(known) = self.0.get(&own) {
            return known.clone();
        }
        // A type that extends itself is an error, and must not go on for ever.
        self.0.insert(own.clone(), vec![own.clone()]);
        let mut out = vec![own.clone()];
        let parents = [ast::get_extends_heritage_clause_elements(n), ast::get_implements_heritage_clause_elements(n)];
        for parent in parents.into_iter().flatten() {
            let t = f.checker.get_type_at_location(*parent);
            for d in t.symbol().into_iter().flat_map(|s| s.declarations().to_vec()).filter(|d| is_type(*d)) {
                out.extend(self.of(f, d));
            }
        }
        out.sort();
        out.dedup();
        self.0.insert(own, out.clone());
        out
    }
}

/// Takes the places out of `found` that belong to a class beside the one asked about.
/// `place` gives the file and range of one of them.
pub fn retain<T>(e: &Engine, p: &Value, found: &mut Vec<T>, place: impl Fn(&T) -> (String, Value)) {
    let asked = with_file(e, p["textDocument"]["uri"].as_str().unwrap_or(""), |f| {
        let at = text::offset(f.text, &p["position"]);
        let n = crate::refactor::node_at(f, &(at..at))?;
        let mut above = Ancestors::default();
        let owners = owners(f.checker.get_symbol_at_location_exported(n)?)?;
        Some(owners.into_iter().map(|o| (key(o), above.of(f, o))).collect::<Vec<_>>())
    });
    let Ok(Some(asked)) = asked else { return };
    let places: Vec<(String, Value)> = found.iter().map(place).collect();
    let mut keep = vec![true; found.len()];
    let mut files: Vec<&str> = places.iter().map(|p| p.0.as_str()).collect();
    files.sort_unstable();
    files.dedup();
    for file in files {
        let _ = with_file(e, file, |f| {
            let mut above = Ancestors::default();
            for (i, (_, range)) in places.iter().enumerate().filter(|(_, p)| p.0 == file) {
                let r = text::offset(f.text, &range["start"])..text::offset(f.text, &range["end"]);
                let here = crate::refactor::node_at(f, &r).and_then(|n| f.checker.get_symbol_at_location_exported(n)).and_then(owners);
                let Some(here) = here else { continue };
                keep[i] = here.into_iter().any(|o| {
                    let (own, up) = (key(o), above.of(f, o));
                    asked.iter().any(|(a, above)| above.contains(&own) || up.contains(a))
                });
            }
        });
    }
    let mut keep = keep.into_iter();
    found.retain(|_| keep.next().unwrap_or(true));
}
