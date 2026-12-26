//! Symbols by name, of the project and of installed packages, and the outline of a file.

use crate::text;
use rayon::prelude::*;
use ruff_db::files::File;
use ruff_db::parsed::parsed_module;
use ruff_db::source::source_text;
use ruff_python_ast::name::Name;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body};
use ruff_python_ast::{self as ast, AnyNodeRef};
use ruff_text_size::{Ranged, TextRange, TextSize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use ty_ide::{QueryPattern, SymbolId, SymbolInfo, SymbolKind, all_symbols, symbols_for_file};
use ty_module_resolver::{ResolverFile, file_to_module};
use ty_project::parallel::ParallelIteratorExt;
use ty_python_core::ProgramFile;
use ty_project::{Db, ProjectDatabase, SemanticDb as _};

const MOST: usize = 2000;

fn number(kind: SymbolKind) -> u32 {
    match kind {
        SymbolKind::Module => 2,
        SymbolKind::Class => 5,
        SymbolKind::Method => 6,
        SymbolKind::Property => 7,
        SymbolKind::Field => 8,
        SymbolKind::Constructor => 9,
        SymbolKind::Function => 12,
        SymbolKind::Variable | SymbolKind::Parameter | SymbolKind::Import => 13,
        SymbolKind::Constant => 14,
        SymbolKind::TypeParameter => 26,
    }
}

/// The name a file is imported by. One that isn't on the search path has its own name.
pub fn module_name(db: &dyn Db, file: File) -> String {
    let program = db.program_file(file);
    if let Some(module) = file_to_module(db, ResolverFile::new(db, file, program.resolver_environment(db))) {
        return module.name(db).as_str().to_string();
    }
    text::disk_path(db, file).and_then(|p| p.file_stem()).unwrap_or("").to_string()
}

/// A part of the name, or the first letters of its words.
fn is_match(query: &str, name: &str) -> bool {
    let (q, n) = (query.to_lowercase(), name.to_lowercase());
    if n.contains(&q) {
        return true;
    }
    let mut initials = String::new();
    let mut before = '_';
    for c in name.chars() {
        if c != '_' && (before == '_' || (c.is_uppercase() && !before.is_uppercase())) {
            initials.extend(c.to_lowercase());
        }
        before = c;
    }
    q.len() > 1 && initials.contains(&q)
}

/// `workspace/symbol`.
pub fn search(projects: &[ProjectDatabase], query: &str) -> Value {
    let mut out: Vec<Value> = Vec::new();
    if query.is_empty() {
        return json!(out);
    }
    for db in projects {
        let files: Vec<File> = db.project().files(db).iter().collect();
        let found: Vec<Vec<Value>> = files.into_par_iter().map_with_db(db, |db, file| of_file(db, file, query)).collect();
        out.extend(found.into_iter().flatten());
    }
    out.sort_by_key(|s| s["name"] != query);
    out.truncate(MOST);
    if !out.iter().any(|s| s["name"] == query) {
        for db in projects {
            out.extend(of_libraries(db, query));
        }
    }
    json!(out)
}

fn of_file(db: &dyn Db, file: File, query: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(uri) = text::disk_path(db, file).map(text::uri_of) else { return out };
    let module = module_name(db, file);
    let (package, last) = module.rsplit_once('.').unwrap_or(("", &module));
    if is_match(query, last) {
        let start = text::range(db, file, Default::default());
        out.push(json!({"name": last, "kind": 2, "containerName": package, "location": {"uri": uri, "range": start}}));
    }
    let mut around: Vec<SymbolInfo> = Vec::new();
    for (_, s) in symbols_for_file(db, db.program_file(file)).iter() {
        around.retain(|a| a.full_range.contains_range(s.full_range) && a.full_range != s.full_range);
        if s.imported_from.is_none() && s.kind != SymbolKind::Import && is_match(query, &s.name) {
            let mut container = module.clone();
            for a in &around {
                container = container + "." + &a.name;
            }
            let location = json!({"uri": uri, "range": text::range(db, file, s.name_range)});
            out.push(json!({"name": s.name, "kind": number(s.kind), "containerName": container, "location": location}));
        }
        if matches!(s.kind, SymbolKind::Class | SymbolKind::Function | SymbolKind::Method | SymbolKind::Constructor) {
            around.push(s);
        }
    }
    for f in fields(db, db.program_file(file)).iter().filter(|f| is_match(query, &f.name)) {
        let location = json!({"uri": uri, "range": text::range(db, file, f.range)});
        out.push(json!({"name": f.name, "kind": 8, "containerName": format!("{module}.{}", f.class), "location": location}));
    }
    out
}

/// An attribute that a method gives to `self`, where the first one does.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Field {
    name: Name,
    range: TextRange,
    /// With the classes around it.
    class: String,
    class_name: TextSize,
}

/// Attributes of objects that only methods mention, which are no symbols for ty.
#[salsa::tracked(returns(ref))]
fn fields(db: &dyn Db, file: ProgramFile<'_>) -> Vec<Field> {
    let parsed = parsed_module(db, file.python_file(db)).load_then_clear_on_drop(db);
    let mut finder = Fields { classes: vec![], receiver: vec![], known: HashSet::new(), out: vec![] };
    walk_body(&mut finder, &parsed.syntax().body);
    finder.out
}

struct Fields<'a> {
    classes: Vec<&'a ast::StmtClassDef>,
    /// What each function around it calls `self`.
    receiver: Vec<Option<&'a str>>,
    known: HashSet<(TextSize, Name)>,
    out: Vec<Field>,
}

impl<'a> SourceOrderVisitor<'a> for Fields<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            AnyNodeRef::StmtClassDef(c) => {
                self.classes.push(c);
                self.receiver.push(None);
                for s in &c.body {
                    let name = match s {
                        ast::Stmt::FunctionDef(f) => Some(&f.name.id),
                        ast::Stmt::AnnAssign(a) => a.target.as_name_expr().map(|n| &n.id),
                        ast::Stmt::Assign(a) => a.targets[0].as_name_expr().map(|n| &n.id),
                        _ => None,
                    };
                    self.known.extend(name.map(|n| (c.name.start(), n.clone())));
                }
            }
            AnyNodeRef::StmtFunctionDef(f) => {
                let is_method = self.classes.last().is_some_and(|c| c.body.iter().any(|s| s.range() == f.range()));
                let is_static = f.decorator_list.iter().any(|d| d.expression.as_name_expr().is_some_and(|n| n.id == "staticmethod"));
                let first = f.parameters.iter_non_variadic_params().next().map(|p| p.name().as_str());
                // A function inside a method still sees its `self`.
                let around = self.receiver.last().copied().flatten();
                self.receiver.push(if is_method && !is_static { first } else { around });
            }
            AnyNodeRef::ExprAttribute(a) if a.ctx.is_store() => {
                if let (Some(Some(receiver)), Some(class), Some(on)) = (self.receiver.last(), self.classes.last(), a.value.as_name_expr())
                    && on.id == *receiver
                    && self.known.insert((class.name.start(), a.attr.id.clone()))
                {
                    let names: Vec<&str> = self.classes.iter().map(|c| c.name.as_str()).collect();
                    self.out.push(Field { name: a.attr.id.clone(), range: a.attr.range(), class: names.join("."), class_name: class.name.start() });
                }
            }
            _ => {}
        }
        TraversalSignal::Traverse
    }

    fn leave_node(&mut self, node: AnyNodeRef<'a>) {
        match node {
            AnyNodeRef::StmtClassDef(_) => {
                self.classes.pop();
                self.receiver.pop();
            }
            AnyNodeRef::StmtFunctionDef(_) => _ = self.receiver.pop(),
            _ => {}
        }
    }
}

/// What packages and the standard library have by exactly this name, without a place in the file.
fn of_libraries(db: &ProjectDatabase, name: &str) -> Vec<Value> {
    let Some(any) = db.project().files(db).iter().next() else { return vec![] };
    let mut out: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    for s in salsa::attach(db, || all_symbols(db, db.program_file(any), &QueryPattern::exactly(name))) {
        let file = s.file();
        let own = s.module().search_path(db).is_some_and(|p| p.is_first_party());
        if own || matches!(s.kind(), SymbolKind::Import) {
            continue;
        }
        let path = match file.path(db) {
            ruff_db::files::FilePath::Vendored(p) => ty_ide::cached_vendored_path(db, p),
            _ => text::disk_path(db, file).map(|p| p.to_path_buf()),
        };
        let Some(path) = path else { continue };
        // Type checkers carry copies of the stubs for the standard library.
        let is_copy = path.components().any(|c| c.as_str() == "site-packages" || c.as_str() == "dist-packages") && path.as_str().contains("/typeshed/");
        if is_copy || s.name_range().is_some_and(|r| is_import(source_text(db, file).as_str(), r, name)) {
            continue;
        }
        let (container, name) = match s.name_in_file() {
            Some(n) => (s.module().name(db).as_str(), n),
            None => s.qualified().rsplit_once('.').unwrap_or(("", s.qualified())),
        };
        let container = match container.split_once('.').unwrap_or((container, "")) {
            // How everyone names it.
            ("posixpath", "") => "os.path",
            _ => container,
        };
        if !seen.insert((container.to_string(), name.to_string())) {
            continue;
        }
        let at = s.name_range().map_or(0, |r| r.start().to_u32());
        out.push(json!({"name": name, "kind": number(s.kind()), "containerName": container, "location": {"uri": text::uri_of(&path)}, "data": {"at": at}}));
    }
    out
}

/// Whether a name only comes in there, as from `from typing import *`.
fn is_import(source: &str, at: TextRange, name: &str) -> bool {
    let line = source[..at.start().to_usize()].lines().next_back().unwrap_or("");
    &source[at] != name || line.starts_with("from ") || line.starts_with("import ")
}

/// `workspaceSymbol/resolve`: where a library's symbol is, in its code rather than in a stub.
pub fn resolve(projects: &[ProjectDatabase], mut symbol: Value) -> Value {
    let uri = symbol["location"]["uri"].as_str().unwrap_or("").to_string();
    let Some((db, file)) = text::find(projects, &uri) else { return symbol };
    let at = TextSize::new(symbol["data"]["at"].as_u64().unwrap_or(0) as u32);
    let own = json!({"uri": uri, "range": text::range(db, file, TextRange::empty(at))});
    let real = salsa::attach(db, || ty_ide::goto_definition(db, db.program_file(text::vendored(db, file)), at));
    let real = real.into_iter().flat_map(|found| found.value).find_map(|t| {
        let path = text::disk_path(db, t.file())?;
        let is_code = path.extension() == Some("py");
        is_code.then(|| json!({"uri": text::uri_of(path), "range": text::range(db, t.file(), t.focus_range())}))
    });
    symbol["location"] = real.unwrap_or(own);
    symbol
}

/// `textDocument/documentSymbol`, with parameters and result types.
pub fn outline(db: &ProjectDatabase, file: File) -> Value {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let mut functions = Functions(HashMap::new());
    walk_body(&mut functions, &parsed.syntax().body);
    let source = source_text(db, file);
    let all = symbols_for_file(db, program).to_hierarchical();
    let list = all.iter().filter_map(|(id, s)| entry(db, file, source.as_str(), &functions, &all, id, &s)).collect::<Vec<_>>();
    json!(list)
}

struct Functions<'a>(HashMap<TextSize, &'a ast::StmtFunctionDef>);

impl<'a> SourceOrderVisitor<'a> for Functions<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        if let AnyNodeRef::StmtFunctionDef(f) = node {
            self.0.insert(f.name.start(), f);
        }
        if node.is_expression() { TraversalSignal::Skip } else { TraversalSignal::Traverse }
    }
}

fn entry(
    db: &ProjectDatabase,
    file: File,
    source: &str,
    functions: &Functions,
    all: &ty_ide::HierarchicalSymbols,
    id: SymbolId,
    s: &SymbolInfo,
) -> Option<Value> {
    if s.imported_from.is_some() || s.kind == SymbolKind::Import {
        return None;
    }
    let mut children: Vec<Value> = all.children(id).filter_map(|(id, s)| entry(db, file, source, functions, all, id, &s)).collect();
    if s.kind == SymbolKind::Class {
        for f in fields(db, db.program_file(file)).iter().filter(|f| f.class_name == s.name_range.start()) {
            let range = text::range(db, file, f.range);
            children.push(json!({"name": f.name, "kind": 8, "range": range, "selectionRange": range, "children": []}));
        }
        children.sort_by_key(|c| (c["selectionRange"]["start"]["line"].as_u64(), c["selectionRange"]["start"]["character"].as_u64()));
    }
    let mut o = json!({
        "name": s.name, "kind": number(s.kind), "children": children,
        "range": text::range(db, file, s.full_range), "selectionRange": text::range(db, file, s.name_range),
    });
    if let Some(f) = functions.0.get(&s.name_range.start()) {
        let to = f.returns.as_ref().map_or(f.parameters.end(), |r| r.end());
        o["detail"] = json!(source[f.parameters.start().to_usize()..to.to_usize()].split_whitespace().collect::<Vec<_>>().join(" "));
    }
    if s.deprecated {
        o["tags"] = json!([1]);
    }
    Some(o)
}

#[cfg(test)]
mod tests {
    use super::is_match;

    #[test]
    fn matches_parts_and_initials() {
        assert!(is_match("cart", "ShoppingCart"));
        assert!(is_match("sc", "ShoppingCart"));
        assert!(is_match("gup", "get_user_profile"));
        assert!(!is_match("run", "RouterNumber"));
    }
}
