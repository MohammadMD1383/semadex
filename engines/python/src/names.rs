//! What a name stands for, by its full name: `loads` after `from json import loads` is `json.loads`.
//!
//! Follows imports through the modules that hand a name on, so that `flask.Flask` and `flask.app.Flask`
//! are the same. Only the text of the modules is needed, so it works for packages that aren't installed.

use crate::imports::{ProjectFiles, absolute, in_each, package_of};
use crate::{cycles, moving, scopes, text};
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use ty_project::ProjectDatabase;
use ty_project::SemanticDb as _;
use ty_python_semantic::SemanticModel;

/// Modules hand on names through others, but not through more than this.
const FAR: usize = 12;

#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    /// The name that it gives in the file.
    pub name: String,
    /// `a.b` for `import a.b as c`, and for `import a.b` only `a`, which is what the name stands for.
    pub module: String,
    /// What it takes out of the module.
    pub item: Option<String>,
    /// The module named in the statement.
    pub from: String,
    pub range: TextRange,
    /// Below `if TYPE_CHECKING:`.
    pub is_for_types: bool,
}

impl Import {
    /// The statement again, as it would stand in any other file.
    pub fn written(&self) -> String {
        let last = |full: &str| if full == self.name { String::new() } else { format!(" as {}", self.name) };
        match &self.item {
            Some(item) => format!("from {} import {item}{}", self.module, last(item)),
            None => format!("import {}{}", self.module, last(&self.module)),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Bind {
    imports: Vec<Import>,
    /// A function or class.
    is_made: bool,
    is_set: bool,
}

/// What a file binds.
#[derive(Debug, Default)]
pub struct Known {
    /// Its name as a module, or something like it if it can't be imported.
    pub module: String,
    globals: FxHashMap<String, Bind>,
    pub imports: Vec<Import>,
    /// `from a import *`, by module.
    pub stars: Vec<(String, TextRange)>,
    /// What `__all__` lists, where it is written out.
    offered: Option<Vec<String>>,
    /// Names of functions and classes, where they are defined.
    made: FxHashSet<TextRange>,
}

struct Reader<'a> {
    package: &'a str,
    known: Known,
    for_types: Vec<TextRange>,
}

impl<'a> SourceOrderVisitor<'a> for Reader<'_> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            AnyNodeRef::StmtImport(i) => self.known.imports.extend(i.names.iter().map(|a| {
                let from = a.name.to_string();
                let top = from.split('.').next().unwrap_or("").to_string();
                let (name, module) = a.asname.as_ref().map_or((top.clone(), top), |n| (n.to_string(), from.clone()));
                Import { name, module, item: None, from, range: a.range(), is_for_types: false }
            })),
            AnyNodeRef::StmtImportFrom(i) => {
                let Some(from) = absolute(i.level, i.module.as_ref().map(|m| m.as_str()), self.package) else { return TraversalSignal::Skip };
                for a in &i.names {
                    if a.name.as_str() == "*" {
                        self.known.stars.push((from.clone(), i.range()));
                        continue;
                    }
                    let name = a.asname.as_ref().unwrap_or(&a.name).to_string();
                    self.known.imports.push(Import { name, module: from.clone(), item: Some(a.name.to_string()), from: from.clone(), range: a.range(), is_for_types: false });
                }
            }
            AnyNodeRef::StmtIf(i) if cycles::is_for_types_only(&i.test) => {
                self.for_types.extend(i.body.first().zip(i.body.last()).map(|(a, b)| TextRange::new(a.start(), b.end())));
            }
            AnyNodeRef::StmtFunctionDef(f) => _ = self.known.made.insert(f.name.range()),
            AnyNodeRef::StmtClassDef(c) => _ = self.known.made.insert(c.name.range()),
            _ => return TraversalSignal::Traverse,
        }
        TraversalSignal::Traverse
    }
}

/// The names in `__all__`. None without one, or if some of it can't be read here.
pub fn offered(body: &[Stmt]) -> Option<Vec<String>> {
    let is_all = |e: &Expr| matches!(e, Expr::Name(n) if n.id == "__all__");
    let mut out: Option<Vec<String>> = None;
    for s in body {
        let value = match s {
            Stmt::Assign(a) if a.targets.iter().any(is_all) => Some(&*a.value),
            Stmt::AnnAssign(a) if is_all(&a.target) => a.value.as_deref(),
            Stmt::AugAssign(a) if is_all(&a.target) => Some(&*a.value),
            Stmt::Expr(e) if matches!(&*e.value, Expr::Call(c) if matches!(&*c.func, Expr::Attribute(a) if is_all(&a.value))) => return None,
            _ => continue,
        };
        let (Expr::List(ast::ExprList { elts, .. }) | Expr::Tuple(ast::ExprTuple { elts, .. })) = value? else { return None };
        let names: Option<Vec<String>> = elts.iter().map(|e| Some(e.as_string_literal_expr()?.value.to_str().to_string())).collect();
        out.get_or_insert_default().extend(names?);
    }
    out
}

fn read(body: &[Stmt], module: String, is_init: bool) -> Known {
    let mut r = Reader { package: package_of(&module, is_init), known: Known::default(), for_types: vec![] };
    walk_body(&mut r, body);
    let mut known = r.known;
    known.imports.iter_mut().for_each(|i| i.is_for_types = r.for_types.iter().any(|t| t.contains_range(i.range)));
    known.globals = known.binds(scopes::bound(body));
    known.offered = offered(body);
    known.module = module;
    known
}

impl Known {
    fn binds(&self, bound: Vec<(String, TextRange)>) -> FxHashMap<String, Bind> {
        let mut out: FxHashMap<String, Bind> = FxHashMap::default();
        for (name, range) in bound {
            let b = out.entry(name).or_default();
            match self.imports.iter().find(|i| i.range == range) {
                Some(i) => b.imports.push(i.clone()),
                None if self.made.contains(&range) => b.is_made = true,
                None => b.is_set = true,
            }
        }
        out
    }

    /// The names that it gives to others: those in `__all__`, or all that are public. In a package,
    /// imports count, since that is how it offers what its modules hold.
    pub fn given(&self, is_init: bool) -> Vec<String> {
        let mut all: Vec<String> = match &self.offered {
            Some(all) => all.clone(),
            None => {
                let top = self.module.split('.').next().unwrap_or("");
                let is_own = |i: &Import| i.from.split('.').next() == Some(top) && i.item.is_some();
                let is_given = |b: &Bind| b.is_made || b.is_set || is_init && b.imports.iter().any(is_own);
                self.globals.iter().filter(|(n, b)| !n.starts_with('_') && is_given(b)).map(|(n, _)| n.clone()).collect()
            }
        };
        all.sort();
        all.dedup();
        all
    }

    pub fn has(&self, name: &str) -> bool {
        self.globals.contains_key(name)
    }

    pub fn sets(&self, name: &str) -> bool {
        self.globals.get(name).is_some_and(|b| b.is_set && !b.is_made && b.imports.is_empty())
    }

    pub fn makes(&self, name: &str) -> bool {
        self.globals.get(name).is_some_and(|b| b.is_made)
    }
}

/// All that is known about names in a project. Threads share it.
#[derive(Default)]
pub struct Names {
    pub roots: Vec<SystemPathBuf>,
    /// Any file of the project: imports are looked up from it.
    first: Option<File>,
    files: Mutex<FxHashMap<File, Arc<Known>>>,
    modules: Mutex<FxHashMap<String, Option<File>>>,
    origins: Mutex<FxHashMap<String, String>>,
}

fn join(a: &str, b: &str) -> String {
    if b.is_empty() { a.to_string() } else { format!("{a}.{b}") }
}

impl Names {
    pub fn new(db: &ProjectDatabase) -> Self {
        let first = db.project_files().next();
        Self { roots: first.map(|f| moving::roots(db, f)).unwrap_or_default(), first, ..Self::default() }
    }

    fn known(&self, db: &ProjectDatabase, file: File, module: impl FnOnce() -> String) -> Arc<Known> {
        if let Some(k) = self.files.lock().unwrap().get(&file) {
            return k.clone();
        }
        // The tree is not kept: a search reads many files once.
        let parsed = ruff_python_parser::parse_unchecked_source(source_text(db, file).as_str(), if source_text(db, file).is_notebook() { ast::PySourceType::Ipynb } else { ast::PySourceType::Python });
        let is_init = file.path(db).as_str().rsplit(['/', '\\']).next().is_some_and(|n| n.starts_with("__init__."));
        let known = Arc::new(read(&parsed.syntax().body, module(), is_init));
        self.files.lock().unwrap().insert(file, known.clone());
        known
    }

    /// What a file of the project binds.
    pub fn of(&self, db: &ProjectDatabase, file: File) -> Arc<Known> {
        self.known(db, file, || {
            let path = text::disk_path(db, file);
            path.and_then(|p| moving::module_at(&self.roots, p)).unwrap_or_else(|| path.map_or_else(String::new, |p| self.loosely(p)))
        })
    }

    /// A name for a file that no import can name, such as `shop.migrations.0001_initial`.
    fn loosely(&self, path: &SystemPath) -> String {
        let below = self.roots.iter().find_map(|r| path.strip_prefix(r).ok()).unwrap_or(path);
        let name = below.as_str().trim_start_matches('/').replace('/', ".");
        name.trim_end_matches(".pyi").trim_end_matches(".py").trim_end_matches(".__init__").to_string()
    }

    pub fn file(&self, db: &ProjectDatabase, module: &str) -> Option<File> {
        if let Some(f) = self.modules.lock().unwrap().get(module) {
            return *f;
        }
        let model = SemanticModel::new(db, db.program_file(self.first?));
        let file = salsa::attach(db, || model.resolve_module(Some(module), 0).and_then(|m| m.file(db)));
        self.modules.lock().unwrap().insert(module.to_string(), file);
        file
    }

    pub fn is_module(&self, db: &ProjectDatabase, module: &str) -> bool {
        self.file(db, module).is_some()
    }

    pub fn module(&self, db: &ProjectDatabase, module: &str) -> Option<Arc<Known>> {
        let file = self.file(db, module)?;
        Some(self.known(db, file, || module.to_string()))
    }

    /// Where what a module gives under this name comes from. `path` is empty for the module itself.
    pub fn origin(&self, db: &ProjectDatabase, module: &str, path: &str) -> String {
        let asked = join(module, path);
        if let Some(o) = self.origins.lock().unwrap().get(&asked) {
            return o.clone();
        }
        let o = self.follow(db, module, path, FAR);
        self.origins.lock().unwrap().insert(asked, o.clone());
        o
    }

    fn follow(&self, db: &ProjectDatabase, module: &str, path: &str, far: usize) -> String {
        let stays = || join(module, path);
        if path.is_empty() || far == 0 {
            return stays();
        }
        let (name, rest) = path.split_once('.').unwrap_or((path, ""));
        let Some(known) = self.module(db, module) else { return stays() };
        let bind = known.globals.get(name);
        if let Some(i) = bind.and_then(|b| b.imports.first()) {
            return match &i.item {
                // `from . import name` for a module next to it, which this would find for ever.
                Some(item) if i.module == module && item == name => self.follow(db, &join(module, name), rest, far - 1),
                Some(item) => self.follow(db, &i.module, &join(item, rest), far - 1),
                None => self.follow(db, &i.module, rest, far - 1),
            };
        }
        if bind.is_some_and(|b| b.is_made) {
            return stays();
        }
        let inner = join(module, name);
        if self.is_module(db, &inner) {
            return self.follow(db, &inner, rest, far - 1);
        }
        if bind.is_none() {
            let giver = known.stars.iter().map(|(s, _)| s).find(|s| self.gives(db, s, name, FAR));
            if let Some(s) = giver {
                return self.follow(db, s, path, far - 1);
            }
        }
        stays()
    }

    /// Whether `from module import *` brings this name.
    fn gives(&self, db: &ProjectDatabase, module: &str, name: &str, far: usize) -> bool {
        let is_offered = |k: &Known| k.offered.as_ref().map_or(!name.starts_with('_'), |all| all.iter().any(|n| n == name));
        far > 0 && self.module(db, module).is_some_and(|k| is_offered(&k) && (k.has(name) || k.stars.iter().any(|(s, _)| self.gives(db, s, name, far - 1))))
    }

    fn imported(&self, db: &ProjectDatabase, i: &Import) -> String {
        self.origin(db, &i.module, i.item.as_deref().unwrap_or(""))
    }

    /// Every meaning that a name has at the top of files of the project or by an import, with a file for each, and whether it is a variable somewhere.
    pub fn meanings(&self, db: &ProjectDatabase, name: &str) -> (Vec<Meaning>, bool) {
        let files: Vec<File> = db.project_files().filter(|f| source_text(db, *f).as_str().contains(name)).collect();
        let found = in_each(db, files, |db, file| {
            let known = self.of(db, file);
            let mut out: Vec<Meaning> = Vec::new();
            for i in known.imports.iter().filter(|i| i.name == name) {
                out.push(Meaning { full: self.imported(db, i), import: i.written(), file, times: 1 });
            }
            if known.makes(name) {
                out.push(Meaning { full: join(&known.module, name), import: format!("from {} import {name}", known.module), file, times: 1 });
            }
            (out, known.sets(name))
        });
        let mut all: Vec<Meaning> = Vec::new();
        let mut is_set = false;
        for (meanings, sets) in found {
            is_set |= sets;
            for m in meanings {
                match all.iter_mut().find(|a| a.full == m.full) {
                    Some(a) => a.times += 1,
                    None => all.push(m),
                }
            }
        }
        all.sort_by_key(|m| std::cmp::Reverse(m.times));
        (all, is_set)
    }

    /// Whether the project imports something from a module of this name, or below it.
    pub fn is_used_module(&self, db: &ProjectDatabase, top: &str) -> bool {
        let files: Vec<File> = db.project_files().filter(|f| source_text(db, *f).as_str().contains(top)).collect();
        in_each(db, files, |db, file| self.of(db, file).imports.iter().any(|i| i.from.split('.').next() == Some(top))).contains(&true)
    }

    /// Whether anything in the project has this name, a parameter included.
    pub fn is_known(&self, db: &ProjectDatabase, name: &str) -> bool {
        db.project_files().any(|f| text::has_word(source_text(db, f).as_str(), name))
    }

    pub fn is_builtin(&self, db: &ProjectDatabase, name: &str) -> bool {
        self.module(db, "builtins").is_some_and(|k| k.has(name) && !k.globals[name].is_set)
    }
}

#[derive(Debug, Clone)]
pub struct Meaning {
    pub full: String,
    pub import: String,
    pub file: File,
    pub times: usize,
}

/// What a name in a file stands for.
#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    /// By full names; two after `try: import a except ImportError: import b as a`.
    Is(Vec<String>),
    /// A variable of a function, or something else that has no full name.
    Local,
    Missing,
}

impl Found {
    pub fn is(&self, full: &str) -> bool {
        matches!(self, Found::Is(all) if all.iter().any(|f| f == full))
    }
}

/// Looks names up in one file, by Python's rules for scopes.
pub struct Scopes<'a> {
    pub file: File,
    names: &'a Names,
    db: &'a ProjectDatabase,
    pub known: Arc<Known>,
    /// Functions, classes, lambdas and comprehensions, the outer ones first.
    all: Vec<AnyNodeRef<'a>>,
    bound: RefCell<FxHashMap<TextRange, Rc<FxHashMap<String, Bind>>>>,
}

struct Finder<'a>(Vec<AnyNodeRef<'a>>);

impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        if matches!(node, AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::StmtClassDef(_) | AnyNodeRef::ExprLambda(_)) || !comprehended(node).is_empty() {
            self.0.push(node);
        }
        TraversalSignal::Traverse
    }
}

fn comprehended(node: AnyNodeRef<'_>) -> &[ast::Comprehension] {
    match node {
        AnyNodeRef::ExprListComp(c) => &c.generators,
        AnyNodeRef::ExprSetComp(c) => &c.generators,
        AnyNodeRef::ExprDictComp(c) => &c.generators,
        AnyNodeRef::ExprGenerator(c) => &c.generators,
        _ => &[],
    }
}

impl<'a> Scopes<'a> {
    pub fn new(names: &'a Names, db: &'a ProjectDatabase, file: File, body: &'a [Stmt]) -> Self {
        let mut all = Finder(Vec::new());
        walk_body(&mut all, body);
        Self { file, names, db, known: names.of(db, file), all: all.0, bound: RefCell::default() }
    }

    fn binds(&self, scope: AnyNodeRef<'a>) -> Rc<FxHashMap<String, Bind>> {
        if let Some(b) = self.bound.borrow().get(&scope.range()) {
            return b.clone();
        }
        let of = |p: &ast::Parameters| p.iter().map(|p| (p.name().to_string(), p.name().range())).collect::<Vec<_>>();
        let bound = match scope {
            AnyNodeRef::StmtFunctionDef(f) => of(&f.parameters).into_iter().chain(scopes::bound(&f.body)).collect(),
            AnyNodeRef::StmtClassDef(c) => scopes::bound(&c.body),
            AnyNodeRef::ExprLambda(l) => l.parameters.as_ref().map_or_else(Vec::new, |p| of(p)),
            _ => comprehended(scope).iter().flat_map(|c| scopes::bound_by(&c.target)).map(|n| (n, TextRange::default())).collect(),
        };
        let b = Rc::new(self.known.binds(bound));
        self.bound.borrow_mut().insert(scope.range(), b.clone());
        b
    }

    /// What `name` stands for in code at this place.
    pub fn look_up(&self, name: &str, at: TextSize) -> Found {
        let is_inside = |s: &AnyNodeRef| match s {
            // Defaults and annotations belong to the outside.
            AnyNodeRef::StmtFunctionDef(f) => f.body.first().is_some_and(|b| b.start() <= at),
            AnyNodeRef::StmtClassDef(c) => c.body.first().is_some_and(|b| b.start() <= at),
            AnyNodeRef::ExprLambda(l) => l.body.start() <= at,
            _ => comprehended(*s).first().is_none_or(|c| !c.iter.range().contains_inclusive(at)),
        };
        let mut is_innermost = true;
        for scope in self.all.iter().rev().filter(|s| s.start() <= at && at < s.end() && is_inside(s)) {
            let is_class = matches!(scope, AnyNodeRef::StmtClassDef(_));
            if (!is_class || is_innermost)
                && let Some(b) = self.binds(*scope).get(name)
            {
                return if b.imports.is_empty() { Found::Local } else { self.all_of(b, name) };
            }
            is_innermost &= !comprehended(*scope).is_empty();
        }
        if let Some(b) = self.known.globals.get(name) {
            return self.all_of(b, name);
        }
        if let Some(s) = self.known.stars.iter().map(|(s, _)| s).find(|s| self.names.gives(self.db, s, name, FAR)) {
            return Found::Is(vec![self.names.origin(self.db, s, name)]);
        }
        if self.names.is_builtin(self.db, name) { Found::Is(vec![join("builtins", name)]) } else { Found::Missing }
    }

    fn all_of(&self, b: &Bind, name: &str) -> Found {
        let mut all: Vec<String> = b.imports.iter().map(|i| self.names.imported(self.db, i)).collect();
        if all.is_empty() || b.is_made {
            all.push(join(&self.known.module, name));
        }
        Found::Is(all)
    }

    /// The same for `a.b.c`.
    pub fn meaning(&self, e: AnyNodeRef) -> Found {
        let Some((n, path)) = chain(e) else { return Found::Local };
        let found = self.look_up(&n.id, n.start());
        match found {
            Found::Is(all) if !path.is_empty() => Found::Is(all.iter().map(|full| self.names.member(self.db, full, &path.join("."))).collect()),
            found => found,
        }
    }
}

/// The name that `a.b.c` starts with, and what follows it. None if it starts with something else.
pub fn chain(e: AnyNodeRef<'_>) -> Option<(&ast::ExprName, Vec<&str>)> {
    let mut path: Vec<&str> = Vec::new();
    let mut root = match e {
        AnyNodeRef::ExprName(n) => return Some((n, path)),
        AnyNodeRef::ExprAttribute(a) => {
            path.push(a.attr.as_str());
            &*a.value
        }
        _ => return None,
    };
    while let Expr::Attribute(a) = root {
        path.push(a.attr.as_str());
        root = &a.value;
    }
    path.reverse();
    let Expr::Name(n) = root else { return None };
    Some((n, path))
}

impl Names {
    /// `path` of what has this full name.
    pub fn member(&self, db: &ProjectDatabase, full: &str, path: &str) -> String {
        if self.is_module(db, full) { self.origin(db, full, path) } else { join(full, path) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_a_file_binds() {
        let text = "import a.b\nimport c.d as e\nfrom . import f\nfrom .g import h as i\nfrom j import *\ndef k(): import l\nm = 1\n";
        let parsed = ruff_python_parser::parse_unchecked_source(text, ast::PySourceType::Python);
        let k = read(&parsed.syntax().body, "p.q".into(), false);
        let of = |n: &str| k.globals.get(n).and_then(|b| b.imports.first()).map(Import::written).unwrap_or_default();
        assert_eq!([of("a"), of("e"), of("f"), of("i")], ["import a", "import c.d as e", "from p import f", "from p.g import h as i"]);
        assert!(k.offered.is_none() && k.stars[0].0 == "j" && k.makes("k") && k.sets("m") && !k.has("l") && k.imports.iter().any(|i| i.name == "l"));
    }
}
