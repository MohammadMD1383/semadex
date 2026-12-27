//! Whether a change makes files need each other while they load. `class Box extends Thing` with an
//! import of `Thing` fails when the file with `Thing` is still waiting for the one with `Box`.

use crate::graph::{self, Graph, SOURCES, Wanted, When, parse};
use crate::{Engine, text};
use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{ImportDeclarationSpecifier, Statement};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The files as they are, and as they will be.
struct Files<'a> {
    e: &'a Engine,
    graph: Graph,
    /// The new text of those that change.
    changed: BTreeMap<PathBuf, String>,
    known: HashMap<PathBuf, Vec<PathBuf>>,
}

impl Files<'_> {
    fn exists(&self, p: &Path) -> bool {
        self.graph.at(p).is_some() || self.changed.contains_key(p)
    }

    fn target(&self, file: &Path, from: &str) -> Option<PathBuf> {
        let dir = file.parent()?;
        if !from.starts_with('.') {
            return graph::resolve(self.e.root(), dir, from).filter(|p| self.exists(p));
        }
        let base = super::moving::normal(&dir.join(from));
        let shown = base.display().to_string();
        let bare = [".js", ".jsx", ".mjs", ".cjs"].iter().find_map(|x| shown.strip_suffix(x));
        let named = SOURCES.iter().flat_map(|x| [Some(format!("{shown}.{x}")), bare.map(|b| format!("{b}.{x}")), bare.map(|b| format!("{b}.{}", x.replace("ts", "mts")))]).flatten().map(PathBuf::from);
        let inside = SOURCES.iter().map(|x| base.join(format!("index.{x}")));
        [base.clone()].into_iter().chain(named).chain(inside).find(|p| self.exists(p))
    }

    fn text(&self, file: &Path) -> Option<String> {
        self.changed.get(file).cloned().or_else(|| self.e.text(&text::uri(file)))
    }

    /// What a text loads before it runs, in order.
    fn loads_of(&self, file: &Path, text: &str) -> Vec<PathBuf> {
        let p = parse::parse(file, text);
        let imports = p.imports.iter().filter(|i| i.when == When::First).map(|i| (i.line, &i.from));
        let passed = p.passed.iter().filter(|p| p.at_load).map(|p| (p.line, &p.from));
        let mut all: Vec<_> = imports.chain(passed).collect();
        all.sort_by_key(|(line, _)| *line);
        all.into_iter().filter_map(|(_, f)| self.target(file, f)).collect()
    }

    fn before(&self, file: &Path) -> Vec<PathBuf> {
        let Some(i) = self.graph.at(file) else { return Vec::new() };
        let mut all: Vec<_> = self.graph.loads(i).collect();
        all.sort_by_key(|(_, line)| *line);
        all.into_iter().map(|(t, _)| self.graph.files[t].path.clone()).collect()
    }

    fn after(&mut self, file: &Path) -> Vec<PathBuf> {
        if let Some(k) = self.known.get(file) {
            return k.clone();
        }
        let found = match self.changed.get(file) {
            Some(t) => self.loads_of(file, t),
            None => self.before(file),
        };
        self.known.insert(file.to_owned(), found.clone());
        found
    }

    fn reached(&mut self, from: &Path, after: bool) -> HashSet<PathBuf> {
        let mut seen = HashSet::from([from.to_owned()]);
        let mut open = vec![from.to_owned()];
        while let Some(f) = open.pop() {
            let next = if after { self.after(&f) } else { self.before(&f) };
            open.extend(next.into_iter().filter(|n| seen.insert(n.clone())));
        }
        seen
    }

    /// The files of a circle in the order they run in, when `first` is asked for first.
    fn order(&mut self, first: &Path, members: &HashSet<PathBuf>) -> Vec<PathBuf> {
        let mut seen = HashSet::from([first.to_owned()]);
        let mut open = vec![(first.to_owned(), self.after(first).into_iter())];
        let mut out = Vec::new();
        while let Some((f, next)) = open.last_mut() {
            match next.next() {
                Some(n) if members.contains(&n) && seen.insert(n.clone()) => {
                    let its = self.after(&n).into_iter();
                    open.push((n, its));
                }
                Some(_) => {}
                None => {
                    out.push(f.clone());
                    open.pop();
                }
            }
        }
        out
    }

    /// The files of a circle that others ask for first. One that nobody loaded is where a program starts.
    fn entries(&mut self, members: &HashSet<PathBuf>) -> HashSet<PathBuf> {
        let all: HashSet<PathBuf> = self.graph.files.iter().map(|f| f.path.clone()).chain(self.changed.keys().cloned()).collect();
        let mut alone: HashSet<PathBuf> = members.iter().filter(|m| self.graph.at(m).is_some()).cloned().collect();
        let mut out = HashSet::new();
        for f in all {
            for n in self.before(&f) {
                alone.remove(&n);
            }
            if !members.contains(&f) {
                out.extend(self.after(&f).into_iter().find(|n| members.contains(n)));
            }
        }
        out.extend(alone);
        if out.is_empty() { members.clone() } else { out }
    }

    /// Whether a name that a file exports has no value until the file has run.
    fn is_late(&self, file: &Path, name: &str, deep: u8) -> bool {
        let Some(t) = self.text(file) else { return false };
        let p = parse::parse(file, &t);
        if let Some(x) = p.exports.iter().find(|x| x.name == name) {
            return x.kind == "class" || matches!(x.kind, "constant" | "variable" | "enum") || x.kind == "function" && !is_hoisted(&t, name);
        }
        deep < 5
            && p.passed.iter().any(|p| {
                let of = match (&p.name, &p.wanted) {
                    (Some(n), Wanted::Name(w)) if n == name => w,
                    (None, _) => name,
                    _ => return false,
                };
                self.target(file, &p.from).is_some_and(|f| self.is_late(&f, of, deep + 1))
            })
    }
}

/// `function f() {}` has its value from the start, `const f = () => {}` has not.
fn is_hoisted(text: &str, name: &str) -> bool {
    text::mentions(text, name).any(|at| {
        let before = text[..at].trim_end().trim_end_matches('*').trim_end();
        before.ends_with("function") || before.ends_with("default")
    })
}

/// The names of other files that a text uses while it loads, by the module they come from.
fn used_early(file: &Path, text: &str) -> Vec<(String, String)> {
    let allocator = Allocator::default();
    let kind = if crate::flow::is_translated(text) { SourceType::tsx() } else { let Ok(k) = SourceType::from_path(file) else { return Vec::new() }; k };
    let parsed = Parser::new(&allocator, text, kind).parse();
    let semantic = SemanticBuilder::new().with_build_nodes(true).build(&parsed.program).semantic;
    let (scoping, nodes) = (semantic.scoping(), semantic.nodes());
    let mut out = Vec::new();
    for s in &parsed.program.body {
        let Statement::ImportDeclaration(i) = s else { continue };
        if i.import_kind.is_type() {
            continue;
        }
        for s in i.specifiers.iter().flatten() {
            let (name, local) = match s {
                ImportDeclarationSpecifier::ImportSpecifier(s) if !s.import_kind.is_type() => (Some(s.imported.name().to_string()), &s.local),
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => (Some("default".to_owned()), &s.local),
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (None, &s.local),
                ImportDeclarationSpecifier::ImportSpecifier(_) => continue,
            };
            let Some(symbol) = local.symbol_id.get() else { continue };
            for r in scoping.get_resolved_references(symbol).filter(|r| r.is_value()) {
                let id = r.node_id();
                // A function runs when it is called, and the values of an object's own properties when it is made.
                let mut inner = id;
                let lazy = nodes.ancestors(id).any(|n| {
                    let waits = match n.kind() {
                        AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) | AstKind::ExportSpecifier(_) | AstKind::TSTypeQuery(_) => true,
                        AstKind::PropertyDefinition(p) => !p.r#static && p.value.as_ref().is_some_and(|v| v.span().contains_inclusive(nodes.get_node(inner).kind().span())),
                        _ => false,
                    };
                    inner = n.id();
                    waits
                });
                if lazy {
                    continue;
                }
                let member = || match nodes.parent_kind(id) {
                    AstKind::StaticMemberExpression(m) => Some(m.property.name.to_string()),
                    _ => None,
                };
                if let Some(n) = name.clone().or_else(member) {
                    out.push((String::from_utf8_lossy(i.source.value.as_bytes()).into_owned(), n));
                }
            }
        }
    }
    out
}

/// Why an edit would make files fail when they are loaded.
pub fn new_circle(e: &Engine, edit: &Value) -> Option<String> {
    let docs = edit["documentChanges"].as_array().into_iter().flatten().filter_map(|d| Some((d["textDocument"]["uri"].as_str()?, d["edits"].as_array()?)));
    let lists: Vec<_> = docs.chain(edit["changes"].as_object().into_iter().flatten().filter_map(|(uri, t)| Some((uri.as_str(), t.as_array()?)))).collect();
    // Without a new import nothing loads anything else than before.
    if !lists.iter().any(|(_, edits)| edits.iter().any(|t| t["newText"].as_str().is_some_and(|t| t.contains("from ") && (t.contains("import") || t.contains("export"))))) {
        return None;
    }
    let mut changed = BTreeMap::new();
    for (uri, edits) in lists {
        let Some(path) = text::path_of(uri) else { continue };
        let now = changed.remove(&path).or_else(|| e.text(&text::uri(&path))).unwrap_or_default();
        changed.insert(path, applied(&now, edits));
    }
    let graph = e.graph();
    let mut files = Files { e, graph, changed, known: HashMap::new() };
    let paths: Vec<PathBuf> = files.changed.keys().cloned().collect();
    let mut looked = HashSet::new();
    for from in &paths {
        let before = files.before(from);
        for to in files.after(from) {
            if before.contains(&to) {
                continue;
            }
            let reached = files.reached(&to, true);
            if !reached.contains(from) {
                continue;
            }
            // All that is in the circle: what the other file reaches, and what of that leads back here.
            let mut leads: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
            for f in &reached {
                for t in files.after(f) {
                    leads.entry(t).or_default().push(f.clone());
                }
            }
            let mut members = HashSet::from([from.clone()]);
            let mut open = vec![from.clone()];
            while let Some(f) = open.pop() {
                open.extend(leads.remove(&f).into_iter().flatten().filter(|n| members.insert(n.clone())));
            }
            let orders: Vec<Vec<PathBuf>> = files.entries(&members).iter().map(|f| files.order(f, &members)).collect();
            let runs_before = |a: &Path, b: &Path| orders.iter().any(|o| o.iter().position(|x| x == a) < o.iter().position(|x| x == b));
            for m in &members {
                if !looked.insert(m.clone()) {
                    continue;
                }
                let Some(t) = files.text(m) else { continue };
                for (module, name) in used_early(m, &t) {
                    let Some(home) = files.target(m, &module).filter(|h| h != m && members.contains(h)) else { continue };
                    if runs_before(m, &home) && files.is_late(&home, &name, 0) && !(files.reached(&home, false).contains(m) && files.reached(m, false).contains(&home)) {
                        let show = |p: &Path| p.strip_prefix(e.root()).unwrap_or(p).display().to_string();
                        return Some(format!("files would need each other while they load: `{}` needs `{name}` of `{}`, which would load `{}` first", show(m), show(&home), show(m)));
                    }
                }
            }
        }
    }
    None
}

/// Of files that load each other, the one asked for first finds the others ready. Two files, where
/// the first would now ask for another of them first than before, or for one it did not need.
pub fn other_order(e: &Engine, changed: &[(PathBuf, String)]) -> Option<(PathBuf, PathBuf)> {
    let texts: HashMap<&Path, &str> = changed.iter().map(|(p, t)| (p.as_path(), t.as_str())).collect();
    let mut known: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let mut loads = |file: &Path, new: bool| -> Vec<PathBuf> {
        let of = |t: &str| {
            let all = parse::parse(file, t).imports;
            let first = all.iter().filter(|i| i.when == When::First && i.from.starts_with('.'));
            first.filter_map(|i| {
                let to = super::moving::normal(&file.parent()?.join(&i.from));
                let made = [to.clone(), PathBuf::from(format!("{}.js", to.display()))].into_iter().find(|p| texts.contains_key(p.as_path()));
                made.filter(|_| new).or_else(|| graph::resolve(e.root(), file.parent()?, &i.from))
            }).collect::<Vec<_>>()
        };
        match texts.get(file).filter(|_| new) {
            Some(t) => of(t),
            None => known.entry(file.to_owned()).or_insert_with(|| e.text(&text::uri(file)).map_or(Vec::new(), |t| of(&t))).clone(),
        }
    };
    let mut visit = |from: &Path, new: bool| {
        let mut order: Vec<PathBuf> = Vec::new();
        let mut edges: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        let mut open = vec![from.to_owned()];
        while let Some(f) = open.pop() {
            if edges.contains_key(&f) {
                continue;
            }
            let next = loads(&f, new);
            open.extend(next.iter().rev().cloned());
            edges.insert(f.clone(), next);
            order.push(f);
        }
        (order, edges)
    };
    for (from, _) in changed {
        let (before, _) = visit(from, false);
        let (after, edges) = visit(from, true);
        if before == after {
            continue;
        }
        let reached = |a: &PathBuf| {
            let mut seen: HashSet<&PathBuf> = HashSet::new();
            let mut open: Vec<&PathBuf> = edges.get(a).into_iter().flatten().collect();
            while let Some(f) = open.pop() {
                if seen.insert(f) {
                    open.extend(edges.get(f).into_iter().flatten());
                }
            }
            seen
        };
        let mut done: HashSet<PathBuf> = HashSet::new();
        for first in &after {
            if done.contains(first) {
                continue;
            }
            let ahead = reached(first);
            if !ahead.contains(first) {
                continue;
            }
            let circle: HashSet<&PathBuf> = ahead.into_iter().filter(|m| reached(m).contains(first)).collect();
            if !circle.contains(from) && before.iter().find(|b| circle.contains(b)) != Some(first) {
                return Some((from.clone(), first.clone()));
            }
            done.extend(circle.into_iter().cloned());
        }
    }
    None
}

pub fn applied(source: &str, edits: &[Value]) -> String {
    let index = text::Index::new(source);
    let mut all: Vec<_> = edits.iter().map(|t| (index.offset(&t["range"]["start"]), index.offset(&t["range"]["end"]), t["newText"].as_str().unwrap_or(""))).collect();
    all.sort_by_key(|(a, b, _)| (*a, *b));
    let mut out = source.to_owned();
    for (a, b, t) in all.into_iter().rev() {
        out.replace_range(a..b, t);
    }
    out
}
