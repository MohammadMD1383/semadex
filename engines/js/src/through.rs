//! Usages of what a module exports, in files that never import it. `Object.assign(C.prototype,
//! Css)` with `interface C extends CssType {}` and `type CssType = typeof Css` gives every `C` the
//! functions of the module `Css`. TypeScript only looks for usages in the files that import a
//! module, so it misses `new C().css()` elsewhere.

use crate::refactor::scope::walk;
use crate::refactor::{File, node_at, with_file};
use crate::{Engine, text};
use serde_json::{Value, json};
use std::collections::HashSet;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, Symbol};
use tsrs_core::P;

/// A file and a place in it.
pub type Key = (String, usize);

pub fn keys(s: P<Symbol>) -> Vec<Key> {
    s.declarations().iter().filter_map(|d| Some((ast::get_source_file_of_node(*d)?.file_name().to_owned(), d.end().expect_source("a node of the file") as usize))).collect()
}

/// The statement of a name that a module exports.
fn is_exported(d: P<Node>) -> bool {
    let statement = ast::find_ancestor(d, |n| n.parent().is_some_and(|p| p.kind() == Kind::SourceFile));
    let direct = statement == Some(d) || d.kind() == Kind::VariableDeclaration && statement.is_some_and(|s| s.kind() == Kind::VariableStatement);
    direct && statement.is_some_and(|s| s.modifier_flags().intersects(ModifierFlags::Export))
}

/// Whether some file takes the module as one value or type, and not only names out of it.
pub fn is_taken_whole(f: &File, file: &str) -> bool {
    let mut giving: HashSet<String> = HashSet::from([file.to_owned()]);
    loop {
        let before = giving.len();
        for &s in f.program.source_files() {
            for &m in s.imports() {
                let passes_on = m.parent().is_some_and(|p| p.kind() == Kind::ExportDeclaration);
                let from = || f.program.get_resolved_module_from_module_specifier(s, m).map(|r| r.resolved_file_name.to_string());
                if passes_on && !giving.contains(s.file_name()) && from().is_some_and(|r| giving.contains(&r)) {
                    giving.insert(s.file_name().to_owned());
                }
            }
        }
        if giving.len() == before {
            break;
        }
    }
    f.program.source_files().iter().any(|s| {
        s.imports().iter().any(|m| {
            let Some(parent) = m.parent() else { return false };
            let name = match parent.kind() {
                Kind::ImportDeclaration => {
                    let bindings = parent.import_clause().and_then(|c| c.as_import_clause().named_bindings);
                    match bindings.filter(|b| b.kind() == Kind::NamespaceImport).and_then(|b| b.name()) {
                        Some(n) => Some(n.text()),
                        None => return false,
                    }
                }
                Kind::ExportDeclaration if parent.as_export_declaration().export_clause.is_none_or(|c| c.kind() != Kind::NamespaceExport) => return false,
                // `import("./a")`, `typeof import("./a")` and `export * as a`.
                _ => None,
            };
            let here = f.program.get_resolved_module_from_module_specifier(*s, *m).is_some_and(|r| giving.contains(r.resolved_file_name));
            here && name.is_none_or(|name| {
                let mut whole = false;
                walk(s.as_node(), &mut |n| {
                    if n.kind() == Kind::Identifier && n.text() == name && !whole {
                        whole = n.parent().is_some_and(|p| match p.kind() {
                            Kind::NamespaceImport => false,
                            Kind::PropertyAccessExpression => p.name() == Some(n),
                            Kind::QualifiedName => p.as_qualified_name().left != n,
                            _ => true,
                        });
                    }
                    !whole && n.kind() != Kind::ImportDeclaration
                });
                whole
            })
        })
    })
}

/// Places that use the name at a position and are not `known`.
pub fn missing(e: &Engine, p: &Value, known: &[Value]) -> Result<Vec<Value>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let asked = with_file(e, uri, |f| {
        let at = text::offset(f.text, &p["position"]);
        let n = node_at(f, &(at..at)).filter(|n| n.kind() == Kind::Identifier)?;
        let symbol = f.checker.get_symbol_at_location_exported(n).map(|s| f.checker.skip_alias(s))?;
        let first = symbol.declarations().first().copied().filter(|d| is_exported(*d))?;
        let source = ast::get_source_file_of_node(first)?;
        let file = source.file_name();
        (n.text() == symbol.name() && !file.contains("/node_modules/") && is_taken_whole(f, file)).then(|| (symbol.name().to_owned(), keys(symbol)))
    })?;
    let Some((word, declared)) = asked else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for file in e.files_mentioning(&word) {
        let uri = text::uri(&file);
        let Some(source) = e.text(&uri) else { continue };
        let places = text::mentions(&source, &word).map(|at| (at, json!({"uri": uri, "range": text::range(&source, at, at + word.len())})));
        let places: Vec<(usize, Value)> = places.filter(|(_, l)| !known.iter().any(|k| crate::commonjs::same(k, l))).collect();
        if places.is_empty() {
            continue;
        }
        let found = with_file(e, &uri, |f| {
            let is_it = |f: &mut File, at: usize| {
                let n = node_at(f, &(at..at + word.len()))?;
                let parent = n.parent()?;
                let member = match parent.kind() {
                    Kind::PropertyAccessExpression => parent.name() == Some(n),
                    Kind::QualifiedName => parent.as_qualified_name().left != n,
                    Kind::BindingElement => parent.property_name().or(parent.name()) == Some(n),
                    _ => false,
                };
                if !member {
                    return None;
                }
                let symbol = if parent.kind() == Kind::BindingElement {
                    let of = f.checker.get_type_at_location(parent.parent()?);
                    f.checker.get_property_of_type_exported(of, n.text())?
                } else {
                    f.checker.get_symbol_at_location_exported(n)?
                };
                keys(symbol).iter().any(|k| declared.contains(k)).then_some(())
            };
            places.into_iter().filter(|(at, _)| is_it(f, *at).is_some()).map(|(_, l)| l).collect::<Vec<_>>()
        });
        out.extend(found.unwrap_or_default());
    }
    Ok(out)
}
