//! Usages of what a module exports, in files that never import it. `Object.assign(C.prototype,
//! Css)` with `interface C extends CssType {}` and `type CssType = typeof Css` gives every `C` the
//! functions of the module `Css`. TypeScript only looks for usages in the files that import a
//! module, so it misses `new C().css()` elsewhere.

use crate::refactor::scope::walk;
use crate::refactor::{File, node_at, with_file};
use crate::{Engine, text};
use serde_json::{Value, json};
use crate::graph::SOURCES;
use crate::graph::parse::{self, Wanted};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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

/// Whether a mention stands in the braces of `import { .. }` or `export { .. }`.
fn is_specifier(source: &str, at: usize) -> bool {
    let Some(open) = source[..at].rfind('{') else { return false };
    let before = source[..open].trim_end().trim_end_matches(',');
    !source[open..at].contains(['}', ';', '(', '=', ':']) && ["import", "export", "type"].iter().any(|w| before.ends_with(w)) || before.rfind('\n').map_or(before, |i| &before[i + 1..]).starts_with("import ")
}

/// The file that a relative import means for a tool which is not strict about endings.
fn beside(file: &Path, from: &str) -> Option<PathBuf> {
    let base = crate::refactor::normal(&file.parent()?.join(from));
    let shown = base.display().to_string();
    let bare = [".js", ".jsx", ".mjs", ".cjs"].iter().find_map(|x| shown.strip_suffix(x)).unwrap_or(&shown).to_owned();
    let with = SOURCES.iter().map(|x| PathBuf::from(format!("{bare}.{x}")));
    let inside = SOURCES.iter().map(|x| base.join(format!("index.{x}")));
    [base.clone()].into_iter().chain(with).chain(inside).find(|p| p.is_file())
}

/// Whether a relative import gives a name of one of the `homes`, and whether that is the file it names.
fn leads(e: &Engine, file: &Path, from: &str, name: &str, homes: &[Key], deep: u8) -> Option<bool> {
    let to = beside(file, from).filter(|_| from.starts_with('.'))?;
    if homes.iter().any(|(h, _)| Path::new(h) == to) {
        return Some(true);
    }
    let t = e.text(&text::uri(&to)).filter(|_| deep < 5)?;
    let passed = parse::parse(&to, &t).passed;
    let on = passed.iter().filter(|p| p.name.as_deref().is_none_or(|n| n == name)).any(|p| match &p.wanted {
        Wanted::Name(w) => leads(e, &to, &p.from, w, homes, deep + 1).is_some(),
        Wanted::All => p.name.is_none() && leads(e, &to, &p.from, name, homes, deep + 1).is_some(),
        Wanted::Nothing => false,
    });
    on.then_some(false)
}

/// Places in other files that import a name in a way that TypeScript doesn't follow back: a
/// declaration file exports all that it declares without saying so, and `export =` gives a
/// namespace with names of other files in it. `rename` says what to write there, if that has to change.
fn imported(e: &Engine, p: &Value, known: &[Value]) -> Result<Vec<Value>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    if !e.text(uri).is_some_and(|t| t.contains("import") || t.contains("export")) {
        return Ok(Vec::new());
    }
    let asked = with_file(e, uri, |f| {
        let at = text::offset(f.text, &p["position"]);
        let n = node_at(f, &(at..at)).filter(|n| n.kind() == Kind::Identifier)?;
        let symbol = f.checker.get_symbol_at_location_exported(n).map(|s| f.checker.skip_alias(s))?;
        let first = symbol.declarations().first().copied().filter(|d| d.parent().is_some_and(|p| p.kind() == Kind::SourceFile || p.kind() == Kind::VariableDeclarationList))?;
        (!ast::get_source_file_of_node(first)?.file_name().contains("/node_modules/")).then(|| (symbol.name().to_owned(), keys(symbol)))
    })?;
    let Some((word, declared)) = asked else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for file in e.files_mentioning(&word) {
        let uri = text::uri(&file);
        let Some(source) = e.text(&uri) else { continue };
        let places: Vec<(usize, Value)> = text::mentions(&source, &word).map(|at| (at, json!({"uri": uri, "range": text::range(&source, at, at + word.len())}))).filter(|(_, l)| !known.iter().any(|k| crate::commonjs::same(k, l))).collect();
        if !places.iter().any(|(at, _)| is_specifier(&source, *at)) {
            continue;
        }
        // `import { a } from "./a"` where the options of TypeScript want `./a.js`, but not what runs it.
        let parsed = parse::parse(&file, &source);
        let asks = |w: &Wanted| *w == Wanted::Name(word.clone());
        let modules = parsed.imports.iter().filter(|i| i.wanted.iter().any(asks)).map(|i| &i.from).chain(parsed.passed.iter().filter(|p| asks(&p.wanted)).map(|p| &p.from));
        let given: HashMap<&str, bool> = modules.filter_map(|m| Some((m.as_str(), leads(e, &file, m, &word, &declared, 0)?))).collect();
        let found = with_file(e, &uri, |f| {
            let mut found = Vec::new();
            for (at, mut l) in places {
                let Some(n) = node_at(f, &(at..at + word.len())).filter(|n| n.kind() == Kind::Identifier) else { continue };
                let own = f.checker.get_symbol_at_location_exported(n);
                let passed_on = own.is_some_and(|s| s.declarations().iter().any(|d| d.kind() == Kind::ExportSpecifier));
                let symbol = own.map(|s| f.checker.skip_alias(s));
                let guessed = own.and_then(|s| s.declarations().first().copied()).filter(|d| matches!(d.kind(), Kind::ImportSpecifier | Kind::ExportSpecifier)).and_then(|d| {
                    let m = ast::find_ancestor(d, |n| matches!(n.kind(), Kind::ImportDeclaration | Kind::ExportDeclaration)).and_then(crate::refactor::module_of)?;
                    let lost = f.program.get_resolved_module_from_module_specifier(f.file, m).is_none_or(|r| r.resolved_file_name.is_empty()) || symbol.is_none_or(|s| s.declarations().is_empty());
                    given.get(m.text()).copied().filter(|_| lost)
                });
                if guessed.is_none() && !symbol.is_some_and(|s| keys(s).iter().any(|k| declared.contains(k))) {
                    continue;
                }
                // As TypeScript does, an import counts as a declaration.
                if p["context"]["includeDeclaration"] == false && n.parent().is_some_and(|p| p.kind() == Kind::ImportSpecifier || ast::is_declaration(p) && p.name() == Some(n) && p.symbol().is_some_and(|s| keys(s).iter().any(|k| declared.contains(k)))) {
                    continue;
                }
                // Asked of a file that passes the name on, it keeps the one that is offered there.
                let module = ast::find_ancestor(n, |n| matches!(n.kind(), Kind::ImportDeclaration | Kind::ExportDeclaration)).and_then(crate::refactor::module_of);
                let direct = guessed == Some(true) || module.is_none_or(|m| f.program.get_resolved_module_from_module_specifier(f.file, m).is_some_and(|r| declared.iter().any(|(file, _)| *file == *r.resolved_file_name)));
                l["rename"] = match n.parent().filter(|_| direct) {
                    Some(p) if p.kind() == Kind::ImportSpecifier || p.kind() == Kind::ExportSpecifier && p.parent().and_then(|c| c.parent()).is_some_and(|d| d.as_export_declaration().module_specifier.is_some()) => match p.property_name() {
                        None => json!("both"),
                        Some(first) if first == n => json!("name"),
                        Some(_) => json!("no"),
                    },
                    Some(p) if p.kind() == Kind::QualifiedName && p.as_qualified_name().left != n || p.kind() == Kind::ImportType => if passed_on { json!("no") } else { json!("name") },
                    _ => json!("no"),
                };
                found.push(l);
            }
            found
        });
        out.extend(found.unwrap_or_default());
    }
    Ok(out)
}

/// Places that use the name at a position and are not `known`.
pub fn missing(e: &Engine, p: &Value, known: &[Value]) -> Result<Vec<Value>, Value> {
    let quiet = imported(e, p, known)?;
    if !quiet.is_empty() {
        return Ok(quiet);
    }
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
