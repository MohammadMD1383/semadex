//! What uses what in a project, for questions about all of it: code that nothing uses, and tests that a change can
//! break. The items are functions, classes, their members and the variables of modules; what a name or an attribute
//! means comes from ty. Built anew for each question.

mod affected;
mod packages;
mod tests;
mod unused;

pub use affected::tests_for;
pub use unused::NOT_OFFERED;
pub use tests::is_test_file;

use crate::imports::{self, ProjectFiles, Source, absolute, package_of};
use crate::moving::{is_init, module_at, roots};
use crate::packages::Modules;
use crate::{members, scopes, signature, text};
use ruff_db::files::File;
use ruff_db::parsed::parsed_module;
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::types::certainty;
use ty_python_semantic::types::ide_support::definitions_for_callable;
use ty_python_semantic::{ImportAliasResolution, ResolvedDefinition, definitions_for_attribute, definitions_for_imported_symbol, definitions_for_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// What a module does itself while it loads.
    Body,
    Function,
    Class,
    Method,
    Variable,
    Attribute,
}

impl Kind {
    fn title(self) -> &'static str {
        match self {
            Kind::Body => "module",
            Kind::Function => "function",
            Kind::Class => "class",
            Kind::Method => "method",
            Kind::Variable => "variable",
            Kind::Attribute => "attribute",
        }
    }
}

pub struct Node {
    file: usize,
    /// Such as `Cart.add`, below its module.
    name: String,
    kind: Kind,
    range: TextRange,
    at: TextRange,
    line: usize,
    last_line: usize,
    /// The class that it is in.
    parent: Option<usize>,
    /// The names of its decorators, as written.
    decorators: Vec<String>,
    fixture: Option<Fixture>,
    is_test: bool,
    parameters: Vec<String>,
}

/// A fixture of pytest.
struct Fixture {
    name: String,
    is_automatic: bool,
}

pub struct Module {
    file: File,
    path: SystemPathBuf,
    /// As it is imported.
    name: Option<String>,
    is_init: bool,
    is_test: bool,
    nodes: Vec<usize>,
    /// Full names of all modules that it imports anywhere, with the line.
    imports: Vec<(String, usize)>,
    /// Runs as a program: `if __name__ == "__main__"` or `#!`.
    is_program: bool,
    /// Looks up its own names by strings.
    reads_globals: bool,
    exported: Vec<String>,
}

/// What a class has above it.
#[derive(Default, Clone)]
struct Above {
    ours: Vec<usize>,
    /// Members of classes from elsewhere.
    outside: FxHashSet<String>,
    /// Classes from elsewhere that may do something with their subclasses.
    names: Vec<String>,
    is_unknown: bool,
}

pub struct Graph {
    pub modules: Vec<Module>,
    pub nodes: Vec<Node>,
    /// From an item to those that it uses.
    uses: Vec<BTreeSet<usize>>,
    /// Used only when the module runs as a program, or when a variable gets its value.
    loads: Vec<BTreeSet<usize>>,
    /// Attributes of something unknown.
    maybe: Vec<BTreeSet<String>>,
    /// Identifiers and dotted names in strings.
    strings: Vec<BTreeSet<String>>,
    /// What code from elsewhere may call.
    given: Vec<BTreeSet<usize>>,
    /// Those of `uses` that only may happen: `__eq__` by way of `==`, and overrides.
    unsure: FxHashSet<(usize, usize)>,
    above: Vec<Above>,
    by_name: FxHashMap<String, Vec<usize>>,
    by_module: Modules,
    /// Beginnings of names that are put together, as in `getattr(self, f"visit_{name}")`.
    beginnings: BTreeSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    Reads,
    Stores,
    Imports,
    /// In an annotation that nothing but a type checker reads.
    Types,
}

struct Link {
    at: TextSize,
    file: File,
    range: TextRange,
    how: How,
}

/// What one file says before anything is linked.
#[derive(Default)]
struct Found {
    links: Vec<Link>,
    modules: Vec<(TextSize, String, bool)>,
    maybe: Vec<(TextSize, String)>,
    strings: Vec<(TextSize, String)>,
    beginnings: Vec<String>,
    /// Classes whose objects go to code from elsewhere.
    given: Vec<(TextSize, File, TextRange)>,
}

fn line_of(db: &ProjectDatabase, file: File, at: TextSize) -> usize {
    text::line(db, file, at)
}

fn is_main_check(e: &Expr) -> bool {
    matches!(e, Expr::Compare(c) if c.operands.iter().any(|o| matches!(o, Expr::Name(n) if n.id == "__name__")))
}

/// Modules of the standard library that call next to nothing on what they are given.
const QUIET: &[&str] = &["typing", "warnings", "functools", "contextvars", "dataclasses", "inspect", "copy", "weakref", "types", "typing_extensions"];

fn is_named(db: &ProjectDatabase, file: File, names: &[&str]) -> bool {
    let raw = file.path(db).as_str().replace('\\', "/");
    let path = raw.trim_end_matches(".pyi").trim_end_matches("/__init__");
    names.contains(&path.rsplit('/').next().unwrap_or("")) || path.contains("/logging")
}

/// Whether objects of a class of the project are handled by code from elsewhere.
fn has_foreign_base(db: &ProjectDatabase, file: File, at: TextRange) -> bool {
    let s = Source::new(db, file);
    let is_foreign = |p: &signature::Place| !is_named(db, p.file, &["builtins", "typing", "abc", "collections", "enum"]) && text::disk_path(db, p.file).is_none_or(|p| p.components().any(|c| matches!(c.as_str(), "site-packages" | "dist-packages")));
    members::class_at(&s, at).is_some_and(|c| c.name.range() == at)
        && members::above(db, &signature::Place { file, name: at }).iter().any(|(n, p)| !PLAIN_BASES.contains(&n.as_str()) && is_foreign(p))
}

/// Decorators as they are written, without their arguments.
fn decorators(list: &[ast::Decorator], text: &str) -> Vec<String> {
    list.iter().map(|d| if let Expr::Call(c) = &d.expression { c.func.range() } else { d.expression.range() }).map(|r| text[r].to_string()).collect()
}

fn fixture_of(f: &ast::StmtFunctionDef, text: &str) -> Option<Fixture> {
    let (n, d) = decorators(&f.decorator_list, text).into_iter().zip(&f.decorator_list).find(|(n, _)| imports::last(n) == "fixture")?;
    let _ = n;
    let given = |name: &str| d.expression.as_call_expr()?.arguments.find_keyword(name).map(|k| &k.value);
    let name = given("name").and_then(|v| v.as_string_literal_expr()).map_or_else(|| f.name.to_string(), |s| s.value.to_str().to_string());
    Some(Fixture { name, is_automatic: given("autouse").is_some_and(|v| matches!(v, Expr::BooleanLiteral(b) if b.value)) })
}

struct Items<'a> {
    s: &'a Source<'a>,
    file: usize,
    is_test: bool,
    out: Vec<Node>,
}

impl Items<'_> {
    fn add(&mut self, name: &str, kind: Kind, range: TextRange, at: TextRange, parent: Option<usize>) -> &mut Node {
        let name = parent.map_or_else(|| name.to_string(), |p| format!("{}.{name}", self.out[p].name));
        let (line, last_line) = (line_of(self.s.db, self.s.file, at.start()), line_of(self.s.db, self.s.file, range.end()));
        self.out.push(Node { file: self.file, name, kind, range, at, line, last_line, parent, decorators: vec![], fixture: None, is_test: false, parameters: vec![] });
        self.out.last_mut().expect("was just added")
    }

    fn all(&mut self, body: &[Stmt], parent: Option<usize>) {
        let text = self.s.text.as_str();
        for b in body {
            match b {
                Stmt::FunctionDef(f) => {
                    let kind = if parent.is_some() { Kind::Method } else { Kind::Function };
                    let in_test_class = parent.is_none_or(|p| self.out[p].is_test);
                    let is_test = self.is_test && in_test_class && f.name.starts_with("test");
                    let n = self.add(&f.name, kind, f.range(), f.name.range(), parent);
                    n.decorators = decorators(&f.decorator_list, text);
                    n.fixture = fixture_of(f, text);
                    n.is_test = is_test && n.fixture.is_none();
                    n.parameters = f.parameters.iter().map(|p| p.name().to_string()).collect();
                }
                Stmt::ClassDef(c) => {
                    let bases = c.arguments.iter().flat_map(|a| &a.args).any(|b| text[b.range()].contains("Test"));
                    let is_test = self.is_test && (c.name.starts_with("Test") || bases);
                    let n = self.add(&c.name, Kind::Class, c.range(), c.name.range(), parent);
                    n.decorators = decorators(&c.decorator_list, text);
                    n.is_test = is_test;
                    let own = self.out.len() - 1;
                    self.all(&c.body, Some(own));
                }
                Stmt::Assign(a) => a.targets.iter().for_each(|t| self.names(t, b.range(), parent)),
                Stmt::AnnAssign(a) => self.names(&a.target, b.range(), parent),
                Stmt::TypeAlias(a) => self.names(&a.name, b.range(), parent),
                Stmt::If(i) => {
                    if !is_main_check(&i.test) {
                        self.all(&i.body, parent);
                    }
                    i.elif_else_clauses.iter().for_each(|c| self.all(&c.body, parent));
                }
                Stmt::Try(t) => {
                    self.all(&t.body, parent);
                    for ast::ExceptHandler::ExceptHandler(h) in &t.handlers {
                        self.all(&h.body, parent);
                    }
                    self.all(&t.orelse, parent);
                    self.all(&t.finalbody, parent);
                }
                Stmt::With(w) => self.all(&w.body, parent),
                _ => {}
            }
        }
    }

    fn names(&mut self, target: &Expr, range: TextRange, parent: Option<usize>) {
        match target {
            Expr::Name(n) => {
                self.add(&n.id, if parent.is_some() { Kind::Attribute } else { Kind::Variable }, range, n.range(), parent);
            }
            Expr::Tuple(t) => t.elts.iter().for_each(|e| self.names(e, range, parent)),
            Expr::List(t) => t.elts.iter().for_each(|e| self.names(e, range, parent)),
            _ => {}
        }
    }
}

struct Reader<'a, 'db> {
    s: &'a Source<'db>,
    package: &'a str,
    names: &'a FxHashSet<String>,
    has_star: bool,
    /// Annotations, and imports for type checkers.
    types: Vec<TextRange>,
    out: Found,
}

impl Reader<'_, '_> {
    /// `serializer(MyJson())` lets a library call whatever `MyJson` has.
    fn given_away(&mut self, c: &ast::ExprCall) {
        let db = self.s.db;
        let to = match &*c.func {
            Expr::Name(n) => definitions_for_name(&self.s.model, &n.id, n.into(), ImportAliasResolution::ResolveAliases),
            Expr::Attribute(a) => definitions_for_attribute(&self.s.model, a),
            _ => vec![],
        };
        let is_from_elsewhere = |d: &ResolvedDefinition| {
            let file = d.focus_range(db).file();
            match text::disk_path(db, file) {
                Some(p) if p.components().any(|c| matches!(c.as_str(), "site-packages" | "dist-packages")) => true,
                Some(_) => d.definition().is_some_and(|d| has_foreign_base(db, file, d.focus_range(db, &parsed_module(db, d.python_file(db)).load(db)).range())),
                None if is_named(db, file, &["builtins"]) => matches!(&*c.func, Expr::Name(n) if n.id == "print"),
                None => !is_named(db, file, QUIET),
            }
        };
        // Of a package that isn't installed, or a method of an unknown object.
        if to.iter().any(is_from_elsewhere) || certainty::is_unknown(&self.s.model, &c.func) {
            c.arguments.iter_source_order().for_each(|a| self.hands_over(a.value()));
        }
    }

    /// Others can use all that this value has.
    fn hands_over(&mut self, value: &Expr) {
        let db = self.s.db;
        let at = match value {
            Expr::Name(n) => n.start(),
            Expr::Call(c) => match &*c.func {
                Expr::Name(n) => n.start(),
                Expr::Attribute(a) => a.attr.start(),
                _ => return,
            },
            Expr::Attribute(a) => a.attr.start(),
            _ => return,
        };
        for t in ty_ide::goto_type_definition(db, db.program_file(self.s.file), at).into_iter().flat_map(|t| t.value) {
            self.out.given.push((at, t.file(), t.focus_range()));
        }
        // `config=Config`, the class itself.
        if let Some((file, class, true)) = certainty::owner(&self.s.model, value) {
            self.out.given.push((at, file, class));
        }
    }

    fn link(&mut self, at: TextSize, all: Vec<ResolvedDefinition<'_>>, how: How) {
        let how = if self.is_type(at) { How::Types } else { how };
        for d in all {
            let to = d.focus_range(self.s.db);
            self.out.links.push(Link { at, file: to.file(), range: to.range(), how });
        }
    }

    fn is_type(&self, at: TextSize) -> bool {
        self.types.iter().any(|r| r.contains_inclusive(at))
    }

    /// What decorates a function, or handles the class, may read its annotations.
    fn annotations(&mut self, node: AnyNodeRef<'_>) {
        let text = self.s.text.as_str();
        match node {
            AnyNodeRef::StmtFunctionDef(f) if f.decorator_list.is_empty() => {
                let all = f.parameters.iter().filter_map(|p| p.annotation()).chain(f.returns.as_deref());
                self.types.extend(all.map(|a| a.range()).filter(|r| !text[*r].contains("Annotated[")));
            }
            AnyNodeRef::StmtIf(i) if text[i.test.range()].ends_with("TYPE_CHECKING") => self.types.extend(i.body.iter().map(|b| b.range())),
            _ => {}
        }
    }
}

impl<'n> SourceOrderVisitor<'n> for Reader<'_, '_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        self.annotations(node);
        match node {
            AnyNodeRef::ExprName(n) if n.ctx.is_load() && (self.has_star || self.names.contains(n.id.as_str())) => {
                let all = definitions_for_name(&self.s.model, &n.id, node, ImportAliasResolution::ResolveAliases);
                self.link(n.start(), all, How::Reads);
            }
            AnyNodeRef::ExprAttribute(a) => {
                let all = definitions_for_attribute(&self.s.model, a);
                if all.is_empty() && !a.ctx.is_store() {
                    self.out.maybe.push((a.start(), a.attr.to_string()));
                }
                self.link(a.start(), all, if a.ctx.is_store() { How::Stores } else { How::Reads });
            }
            AnyNodeRef::StmtImport(i) if !self.is_type(i.start()) => {
                for a in &i.names {
                    self.out.modules.push((i.start(), a.name.to_string(), false));
                }
            }
            AnyNodeRef::StmtImportFrom(i) => {
                if let Some(module) = absolute(i.level, i.module.as_ref().map(|m| m.as_str()), self.package).filter(|_| !self.is_type(i.start())) {
                    for a in &i.names {
                        self.out.modules.push((i.start(), format!("{module}.{}", a.name), true));
                    }
                    self.out.modules.push((i.start(), module, false));
                }
                for a in i.names.iter().filter(|a| a.name.as_str() != "*") {
                    let all = definitions_for_imported_symbol(&self.s.model, i, &a.name, ImportAliasResolution::ResolveAliases);
                    self.link(i.start(), all, How::Imports);
                }
            }
            // `edge.view = Viewer()`
            AnyNodeRef::StmtAssign(a) if a.targets.iter().any(|t| matches!(t, Expr::Attribute(t) if certainty::is_unknown(&self.s.model, &t.value))) => self.hands_over(&a.value),
            AnyNodeRef::ExprCall(c) => {
                let all = definitions_for_callable(&self.s.model, c);
                self.link(c.start(), all, How::Reads);
                if !c.arguments.is_empty() {
                    self.given_away(c);
                }
                let name = match &*c.func {
                    Expr::Name(n) => n.id.as_str(),
                    Expr::Attribute(a) => a.attr.as_str(),
                    _ => "",
                };
                if matches!(name, "getattr" | "setattr" | "attrgetter" | "methodcaller" | "LocalProxy" | "object" | "delattr") {
                    for l in c.arguments.args.iter().filter_map(|a| a.as_string_literal_expr()) {
                        self.out.maybe.push((c.start(), l.value.to_str().to_string()));
                    }
                }
            }
            AnyNodeRef::ExprStringLiteral(l) => {
                let text = l.value.to_str();
                let is_code = text.len() < 300 && text.chars().all(|c| c.is_alphanumeric() || "_.:[], |'\"/-%".contains(c)) && text.matches(' ').count() < 8;
                // A template.
                if is_code && !text.is_empty() || text.contains("{{") || text.contains("{%") {
                    self.out.strings.push((l.start(), text.to_string()));
                }
            }
            AnyNodeRef::ExprFString(f) => {
                if let Some(ast::InterpolatedStringElement::Literal(l)) = f.value.elements().next()
                    && l.value.len() > 1
                    && l.value.chars().all(|c| c == '_' || c.is_alphanumeric())
                {
                    self.out.beginnings.push(l.value.to_string());
                }
            }
            AnyNodeRef::ExprBinOp(b) if matches!(b.op, ast::Operator::Add | ast::Operator::Mod) => {
                if let Expr::StringLiteral(l) = &*b.left {
                    let start = l.value.to_str().split('%').next().unwrap_or("");
                    if start.len() > 1 && start.chars().all(|c| c == '_' || c.is_alphanumeric()) {
                        self.out.beginnings.push(start.to_string());
                    }
                }
            }
            _ => {}
        }
        TraversalSignal::Traverse
    }
}

fn read_items(db: &ProjectDatabase, file: File, n: usize) -> Option<(Module, Vec<Node>)> {
    let path = text::disk_path(db, file).filter(|p| p.extension() == Some("py"))?.to_path_buf();
    let s = Source::new(db, file);
    let name = module_at(&roots(db, file), &path);
    let is_test = tests::is_test_file(&path, s.text.as_str());
    let mut items = Items { s: &s, file: n, is_test, out: vec![] };
    let end = TextSize::of(s.text.as_str());
    items.add("", Kind::Body, TextRange::up_to(end), TextRange::default(), None);
    items.all(s.body(), None);
    let is_program = s.text.as_str().starts_with("#!") || s.body().iter().any(|b| matches!(b, Stmt::If(i) if is_main_check(&i.test)));
    let reads_globals = ["globals()", "vars()", "locals()", "sys.modules[__name__]", "dir()"].iter().any(|t| s.text.as_str().contains(t));
    let exported = s.body().iter().flat_map(|b| crate::relocate::listed(b)).map(str::to_string).collect();
    let m = Module { file, is_init: is_init(&path), path, name, is_test, nodes: vec![], imports: vec![], is_program, reads_globals, exported };
    Some((m, items.out))
}

struct InClasses<'a>(&'a mut FxHashSet<String>);

impl<'n> SourceOrderVisitor<'n> for InClasses<'_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        if let AnyNodeRef::StmtClassDef(c) = node {
            self.0.extend(scopes::bound(&c.body).into_iter().map(|(n, _)| n));
        }
        TraversalSignal::Traverse
    }
}

fn read_uses(db: &ProjectDatabase, file: File, name: &str, is_init: bool) -> Found {
    let s = Source::new(db, file);
    let has_star = s.body().iter().any(|b| matches!(b, Stmt::ImportFrom(i) if i.names.iter().any(|a| a.name.as_str() == "*")));
    let mut names: FxHashSet<String> = scopes::bound(s.body()).into_iter().map(|(n, _)| n).collect();
    // `size = property(_get_size)`
    let mut classes = InClasses(&mut names);
    s.body().iter().for_each(|b| classes.visit_stmt(b));
    let mut r = Reader { s: &s, package: package_of(name, is_init), names: &names, has_star, types: vec![], out: Found::default() };
    salsa::attach(db, || s.body().iter().for_each(|b| r.visit_stmt(b)));
    r.out
}

/// Bases that do nothing with their subclasses, and call nothing on them that isn't in Python's own list.
const PLAIN_BASES: &[&str] = &["object", "Generic", "Protocol", "ABC", "BaseModel", "NamedTuple", "TypedDict", "Exception"];

fn read_above(db: &ProjectDatabase, n: &Node, module: &Module, at: &dyn Fn(File, TextSize) -> Option<usize>) -> Above {
    let mut out = Above::default();
    let mut work = vec![signature::Place { file: module.file, name: n.at }];
    let mut seen: Vec<(File, TextRange)> = vec![];
    while let Some(c) = work.pop() {
        if seen.contains(&(c.file, c.name)) {
            continue;
        }
        seen.push((c.file, c.name));
        let s = Source::new(db, c.file);
        let Some(class) = members::class_at(&s, c.name) else { continue };
        let above = members::above(db, &c);
        let is_ours = at(c.file, c.name.start());
        if seen.len() > 1 {
            match is_ours {
                Some(n) => out.ours.push(n),
                None => {
                    out.outside.extend(members::given(class));
                    let is_plain = PLAIN_BASES.contains(&class.name.as_str()) || class.name.ends_with("Error") || class.name.ends_with("Exception") || class.name.ends_with("Warning");
                    if !is_plain {
                        out.names.push(class.name.to_string());
                    }
                }
            }
        }
        let named = class.arguments.iter().flat_map(|a| &a.args).filter(|b| {
            let t = &s.text.as_str()[b.range()];
            !PLAIN_BASES.contains(&imports::last(t.split('[').next().unwrap_or("")))
        });
        if is_ours.is_some() && named.count() > above.len() {
            out.is_unknown = true;
        }
        if is_ours.is_some() && class.arguments.iter().any(|a| a.find_keyword("metaclass").is_some_and(|k| !s.text.as_str()[k.value.range()].ends_with("ABCMeta"))) {
            out.is_unknown = true;
        }
        work.extend(above.into_iter().map(|(_, p)| p));
    }
    out
}

impl Graph {
    pub fn new(db: &ProjectDatabase) -> Graph {
        let files: Vec<File> = db.project_files().collect();
        let numbers: FxHashMap<File, usize> = files.iter().enumerate().map(|(i, f)| (*f, i)).collect();
        let read = imports::in_each(db, files, |db, f| read_items(db, f, numbers[&f]));
        let (mut modules, mut nodes): (Vec<Module>, Vec<Node>) = Default::default();
        for (mut m, own) in read.into_iter().flatten() {
            let start = nodes.len();
            for mut n in own {
                n.file = modules.len();
                n.parent = n.parent.map(|p| p + start);
                m.nodes.push(nodes.len());
                nodes.push(n);
            }
            modules.push(m);
        }
        let place: FxHashMap<File, usize> = modules.iter().enumerate().map(|(i, m)| (m.file, i)).collect();
        let names: Vec<(File, String, bool)> = modules.iter().map(|m| (m.file, m.name.clone().unwrap_or_default(), m.is_init)).collect();
        let found = imports::in_each(db, modules.iter().map(|m| m.file).collect(), |db, f| {
            let (_, name, is_init) = &names[place[&f]];
            read_uses(db, f, name, *is_init)
        });
        let count = nodes.len();
        let mut g = Graph {
            uses: vec![BTreeSet::new(); count],
            loads: vec![BTreeSet::new(); count],
            maybe: vec![BTreeSet::new(); count],
            strings: vec![BTreeSet::new(); count],
            given: vec![BTreeSet::new(); count],
            unsure: FxHashSet::default(),
            above: vec![Above::default(); count],
            by_name: FxHashMap::default(),
            by_module: Modules::new(modules.iter().map(|m| (m.name.as_deref(), m.path.as_path()))),
            beginnings: BTreeSet::new(),
            modules,
            nodes,
        };
        for (i, n) in g.nodes.iter().enumerate().filter(|(_, n)| n.kind != Kind::Body) {
            g.by_name.entry(imports::last(&n.name).to_string()).or_default().push(i);
        }
        for (m, f) in found.into_iter().enumerate() {
            g.link(db, m, f, &place);
        }
        g.link_classes(db, &place);
        g.link_strings();
        g.link_registered();
        g.link_tests();
        for (i, all) in g.uses.iter_mut().enumerate() {
            all.remove(&i);
        }
        g
    }

    /// The innermost item at a place of a file.
    fn at(&self, module: usize, at: TextSize) -> usize {
        let all = &self.modules[module].nodes;
        let own = all.iter().rev().filter(|n| self.nodes[**n].range.contains_inclusive(at)).min_by_key(|n| self.nodes[**n].range.len());
        *own.unwrap_or(&all[0])
    }

    /// The item that is defined at a place.
    fn defined(&self, module: usize, at: TextRange) -> usize {
        let own = self.modules[module].nodes[1..].iter().find(|n| self.nodes[**n].at == at);
        own.copied().unwrap_or_else(|| self.at(module, at.start()))
    }

    fn body(&self, module: usize) -> usize {
        self.modules[module].nodes[0]
    }

    fn link(&mut self, db: &ProjectDatabase, m: usize, f: Found, place: &FxHashMap<File, usize>) {
        let text = source_text(db, self.modules[m].file);
        let s = Source::new(db, self.modules[m].file);
        let body = self.body(m);
        // `if __name__ == "__main__":`
        let main: Vec<TextRange> = s.body().iter().filter(|b| matches!(b, Stmt::If(i) if is_main_check(&i.test))).map(|b| b.range()).collect();
        for Link { at, file, range, how } in f.links {
            let Some(to) = place.get(&file).copied() else { continue };
            let from = self.at(m, at);
            if from == body && how == How::Imports {
                continue;
            }
            let target = self.defined(to, range);
            if how == How::Stores && !matches!(self.nodes[target].kind, Kind::Method) {
                continue;
            }
            if how == How::Types || from == body && main.iter().any(|r| r.contains(at)) {
                self.loads[from].insert(target);
                continue;
            }
            // A local variable of the same function, or the `self.x = ..` of a method.
            if target != from {
                self.uses[from].insert(target);
            }
            if matches!(self.nodes[from].kind, Kind::Variable | Kind::Attribute) {
                self.loads[body].insert(target);
            }
        }
        for (at, name, is_member) in f.modules {
            let from = self.at(m, at);
            if !is_member {
                let line = text[..at.to_usize()].matches('\n').count() + 1;
                self.modules[m].imports.push((name.clone(), line));
            }
            let mut part = name.as_str();
            while !part.is_empty() {
                if let Some(to) = self.by_module.get(m, part).filter(|t| *t != m) {
                    let to = self.body(to);
                    self.uses[from].insert(to);
                    if is_member && part == name {
                        let line = text[..at.to_usize()].matches('\n').count() + 1;
                        self.modules[m].imports.push((name.clone(), line));
                    }
                }
                part = imports::parent(part);
            }
        }
        for (at, file, range) in f.given {
            let Some(to) = place.get(&file) else { continue };
            let (from, class) = (self.at(m, at), self.at(*to, range.start()));
            if self.nodes[class].kind == Kind::Class {
                let public: Vec<usize> = self.members(class).filter(|n| !imports::last(&self.nodes[*n].name).starts_with('_') || self.nodes[*n].name.ends_with(".__call__")).collect();
                self.given[from].extend(public);
            }
        }
        for (at, name) in f.maybe {
            let from = self.at(m, at);
            self.maybe[from].insert(name);
        }
        for (at, text) in f.strings {
            let from = self.at(m, at);
            // `__all__` offers names; it doesn't use them.
            if self.nodes[from].name != "__all__" && !(from == body && self.modules[m].exported.contains(&text)) {
                self.strings[from].insert(text);
            }
        }
        self.beginnings.extend(f.beginnings);
        // Several variables of one statement, and several definitions of one name.
        let own = self.modules[m].nodes.clone();
        let mut first: FxHashMap<&str, usize> = FxHashMap::default();
        for w in &own[1..] {
            self.uses[*w].insert(body);
            if let Some(p) = self.nodes[*w].parent {
                self.uses[*w].insert(p);
            }
            let at = self.at(m, self.nodes[*w].range.start());
            if at != *w && self.nodes[at].range == self.nodes[*w].range {
                self.uses[*w].insert(at);
            }
            if let Some(other) = first.insert(&self.nodes[*w].name, *w) {
                self.uses[*w].insert(other);
                self.uses[other].insert(*w);
            }
        }
    }

    fn members(&self, class: usize) -> impl Iterator<Item = usize> + '_ {
        let own = &self.modules[self.nodes[class].file].nodes;
        own.iter().copied().filter(move |n| self.nodes[*n].parent == Some(class))
    }

    fn link_classes(&mut self, db: &ProjectDatabase, place: &FxHashMap<File, usize>) {
        let classes: Vec<usize> = (0..self.nodes.len()).filter(|n| self.nodes[*n].kind == Kind::Class).collect();
        let mut by_file: FxHashMap<File, Vec<usize>> = FxHashMap::default();
        for c in &classes {
            by_file.entry(self.modules[self.nodes[*c].file].file).or_default().push(*c);
        }
        let g = &*self;
        let at = |f: File, at: TextSize| place.get(&f).map(|m| g.at(*m, at));
        let above = imports::in_each(db, by_file.keys().copied().collect(), |db, f| {
            salsa::attach(db, || by_file[&f].iter().map(|c| (*c, read_above(db, &g.nodes[*c], &g.modules[g.nodes[*c].file], &at))).collect::<Vec<_>>())
        });
        for (c, a) in above.into_iter().flatten() {
            self.above[c] = a;
        }
        for c in classes {
            let own: Vec<usize> = self.members(c).collect();
            let a = self.above[c].clone();
            let has_users = a.is_unknown || !a.names.is_empty();
            for m in &own {
                let name = imports::last(&self.nodes[*m].name).to_string();
                let is_special = name.starts_with("__") && name.ends_with("__");
                let is_prepared = tests::PREPARES.contains(&name.as_str());
                if self.nodes[c].is_test && !is_special && !is_prepared {
                    continue;
                }
                if name == "__call__" && !has_users {
                    self.given[c].insert(*m);
                    continue;
                }
                if is_special || is_prepared || a.outside.contains(&name) || has_users && self.nodes[*m].kind != Kind::Class {
                    self.uses[c].insert(*m);
                    if !is_prepared && !matches!(name.as_str(), "__init__" | "__new__" | "__post_init__" | "__init_subclass__" | "__set_name__") {
                        self.unsure.insert((c, *m));
                    }
                }
            }
            // A call through a class above can end here, and mixins fill in for each other.
            let all: Vec<Vec<usize>> = std::iter::once(own).chain(a.ours.iter().map(|o| self.members(*o).collect())).collect();
            for (i, lower) in all.iter().enumerate() {
                for l in lower {
                    let name = imports::last(&self.nodes[*l].name);
                    let same = all[i + 1..].iter().flatten().filter(|u| imports::last(&self.nodes[**u].name) == name);
                    let same: Vec<usize> = same.copied().collect();
                    if i > 0 && a.outside.contains(name) {
                        self.uses[c].insert(*l);
                    }
                    for u in same {
                        self.uses[u].insert(*l);
                        if imports::last(&self.nodes[*l].name) != "__init__" {
                            self.unsure.insert((u, *l));
                        }
                    }
                }
            }
        }
    }

    /// The item with this full name, such as `shop.cart.Cart.add` or `shop.cart:main`, for a module.
    fn called(&self, from: usize, name: &str) -> Option<usize> {
        let name = name.replace(':', ".");
        let mut module = name.as_str();
        while !module.is_empty() {
            if let Some(m) = self.by_module.get(from, module) {
                let rest = name[module.len()..].trim_start_matches('.');
                if rest.is_empty() {
                    return Some(self.body(m));
                }
                return self.modules[m].nodes.iter().copied().find(|n| self.nodes[*n].name == rest);
            }
            module = imports::parent(module);
        }
        None
    }

    fn link_strings(&mut self) {
        for n in 0..self.nodes.len() {
            let full: Vec<usize> = self.strings[n].iter().filter(|s| s.contains(['.', ':'])).filter_map(|s| self.called(self.nodes[n].file, s)).collect();
            self.uses[n].extend(full);
        }
    }

    /// `@app.route("/")` and the like: who uses `app` can get to the function.
    fn link_registered(&mut self) {
        for m in 0..self.modules.len() {
            for n in self.modules[m].nodes.clone() {
                if self.nodes[n].decorators.is_empty() || self.nodes[n].parent.is_some() || self.nodes[n].fixture.is_some() {
                    continue;
                }
                let objects: Vec<usize> = self.uses[n].iter().copied().filter(|u| {
                    let v = &self.nodes[*u];
                    let name = imports::last(&v.name);
                    v.kind == Kind::Variable && self.nodes[n].decorators.iter().any(|d| d.starts_with(name) && d[name.len()..].starts_with('.') || d.contains(&format!(".{name}.")))
                }).collect();
                for o in objects {
                    self.uses[o].insert(n);
                }
            }
        }
    }

    /// Everything that can be reached, with the steps that it takes and the last item before it.
    fn reach(along: &[BTreeSet<usize>], from: impl IntoIterator<Item = usize>) -> FxHashMap<usize, (usize, usize)> {
        let mut seen: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
        let mut work: std::collections::VecDeque<(usize, usize, usize)> = from.into_iter().map(|n| (n, 0, n)).collect();
        while let Some((n, far, before)) = work.pop_front() {
            if seen.contains_key(&n) {
                continue;
            }
            seen.insert(n, (far, before));
            work.extend(along[n].iter().filter(|t| !seen.contains_key(t)).map(|t| (*t, far + 1, n)));
        }
        seen
    }
}

/// A path as the caller would write it.
pub fn shown(path: &SystemPath, cwd: &SystemPath) -> String {
    let raw = match path.strip_prefix(cwd) {
        Ok(p) => p.as_str(),
        Err(_) => path.as_str(),
    };
    if cfg!(windows) { raw.replace('\\', "/") } else { raw.to_owned() }
}

/// `semadex/task`: `{task, args, cwd}` gives `{ok, text, data}`, and `edit` with what is to be written.
pub fn task(projects: &[ProjectDatabase], p: &Value) -> Result<Value, String> {
    let args: Vec<&str> = p["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let cwd = SystemPathBuf::from(p["cwd"].as_str().unwrap_or("/"));
    // What runs something does it for the project that the caller is in.
    let own = text::project_of(projects, &cwd).filter(|_| matches!(p["task"].as_str(), Some("coverage" | "profile" | "affected-tests")));
    let (mut text, mut data, mut ok) = (Vec::new(), Vec::new(), true);
    let mut edits: Vec<Value> = Vec::new();
    for db in projects.iter().filter(|db| own.is_none_or(|o| std::ptr::eq(o, *db))) {
        let (own_ok, own_text, own_data) = match p["task"].as_str().unwrap_or("") {
            "unused" => unused::run(db, &args, &cwd)?,
            "affected-tests" => affected::run(db, &args, &cwd)?,
            "coverage" => crate::coverage::run(db, &args, &cwd)?,
            "profile" => crate::profile::run(db, &args, &cwd)?,
            "import-cycles" => crate::cycles::run(db, &args, &cwd)?,
            "dependencies" => crate::dependencies::run(db, &args, &cwd)?,
            "package-api" => crate::package_api::run(db, &args)?,
            "api-diff" => crate::api_diff::run(db, &args, &cwd)?,
            task @ ("find" | "replace") => {
                let (ok, text, data, own) = crate::shape::run(db, task, &args, &cwd)?;
                edits.extend(own.and_then(|c| c.into_edit(db)["documentChanges"].as_array().cloned()).into_iter().flatten());
                (ok, text, data)
            }
            "annotate" => {
                let (ok, text, data, own) = crate::annotate::run(db, &args, &cwd)?;
                edits.extend(own.and_then(|c| c.into_edit(db)["documentChanges"].as_array().cloned()).into_iter().flatten());
                (ok, text, data)
            }
            other => return Err(format!("no task `{other}`")),
        };
        ok &= own_ok;
        text.push(own_text);
        data.push(own_data);
    }
    let data = if data.len() == 1 { data.remove(0) } else { json!(data) };
    let edit = if edits.is_empty() { Value::Null } else { json!({"documentChanges": edits}) };
    Ok(json!({"ok": ok, "text": text.join("\n"), "data": data, "edit": edit}))
}
