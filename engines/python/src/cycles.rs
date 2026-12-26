//! Whether every module still loads: runs the project's imports in thought, in the order that Python does.

use crate::packages::Modules;
use crate::imports::{self, Edits, ProjectFiles, absolute, package_of};
use crate::moving::Change;
use crate::text;
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_db::system::SystemPath;
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use ty_project::ProjectDatabase;

pub const CIRCULAR: &str = "a circular import";

/// What a module does while it loads, as far as imports depend on it.
#[derive(Debug)]
enum Do {
    /// `import a.b as c`: module, name that it binds, whether that is the first part only.
    Import(String, String, bool),
    From(String, Vec<(String, String)>),
    Star(String),
    Bind(String),
    /// `a.b.c`, read while the module loads.
    Read(Vec<String>),
}

#[derive(Debug)]
struct Step {
    what: Do,
    at: u32,
    /// In a `try` that handles errors, or under a condition: a failure proves nothing.
    is_soft: bool,
}

pub struct Module {
    name: String,
    place: String,
    steps: Vec<Step>,
    /// Fills itself in ways that can't be followed.
    is_dynamic: bool,
}

struct Reader<'a> {
    package: &'a str,
    text: &'a str,
    steps: Vec<Step>,
    soft: usize,
    reads_annotations: bool,
    calls_globals: bool,
}

pub fn read(name: &str, place: &str, is_init: bool, text: &str) -> Module {
    let parsed = ruff_python_parser::parse_unchecked_source(text, ast::PySourceType::Python);
    let body = &parsed.syntax().body;
    let mut r = Reader { package: package_of(name, is_init), text, steps: vec![], soft: 0, reads_annotations: true, calls_globals: false };
    r.visit_body(body);
    let fills_itself = |s: &Step| match &s.what {
        Do::Read(parts) => parts.len() == 2 && parts[0] == "sys" && parts[1] == "modules",
        _ => false,
    };
    let is_dynamic = r.calls_globals || r.steps.iter().any(fills_itself);
    Module { name: name.to_string(), place: place.to_string(), steps: r.steps, is_dynamic }
}

pub fn is_for_types_only(test: &Expr) -> bool {
    match test {
        Expr::Name(n) => n.id == "TYPE_CHECKING",
        Expr::Attribute(a) => a.attr.as_str() == "TYPE_CHECKING",
        Expr::BooleanLiteral(b) => !b.value,
        _ => false,
    }
}

impl Reader<'_> {
    fn step(&mut self, what: Do, at: TextSize) {
        let at = self.text[..at.to_usize()].matches('\n').count() as u32 + 1;
        self.steps.push(Step { what, at, is_soft: self.soft > 0 });
    }

    fn softly(&mut self, f: impl FnOnce(&mut Self)) {
        self.soft += 1;
        f(self);
        self.soft -= 1;
    }

    fn annotation(&mut self, e: Option<&Expr>) {
        if let Some(e) = e
            && self.reads_annotations
        {
            // Python 3.14 reads annotations late.
            self.softly(|r| r.visit_expr(e));
        }
    }
}

impl<'a> Visitor<'a> for Reader<'_> {
    fn visit_stmt(&mut self, s: &'a Stmt) {
        match s {
            Stmt::Import(i) => {
                for a in &i.names {
                    let full = a.name.to_string();
                    let bound = a.asname.as_ref().map_or_else(|| full.split('.').next().unwrap_or("").to_string(), |n| n.to_string());
                    self.step(Do::Import(full, bound, a.asname.is_none()), s.start());
                }
            }
            Stmt::ImportFrom(i) => {
                let Some(module) = absolute(i.level, i.module.as_ref().map(|m| m.as_str()), self.package) else { return };
                if module == "__future__" {
                    self.reads_annotations &= !i.names.iter().any(|a| a.name.as_str() == "annotations");
                }
                if i.names.iter().any(|a| a.name.as_str() == "*") {
                    return self.step(Do::Star(module), s.start());
                }
                let names = i.names.iter().map(|a| (a.name.to_string(), a.asname.as_ref().unwrap_or(&a.name).to_string())).collect();
                self.step(Do::From(module, names), s.start());
            }
            Stmt::FunctionDef(f) => {
                f.decorator_list.iter().for_each(|d| self.visit_expr(&d.expression));
                for p in f.parameters.iter() {
                    if let Some(d) = p.default() {
                        self.visit_expr(d);
                    }
                    self.annotation(p.annotation());
                }
                self.annotation(f.returns.as_deref());
                self.step(Do::Bind(f.name.to_string()), s.start());
            }
            Stmt::ClassDef(c) => {
                c.decorator_list.iter().for_each(|d| self.visit_expr(&d.expression));
                if let Some(a) = &c.arguments {
                    self.visit_arguments(a);
                }
                // What a class binds is its own.
                let start = self.steps.len();
                self.visit_body(&c.body);
                let inner = self.steps.split_off(start);
                self.steps.extend(inner.into_iter().filter(|s| !matches!(s.what, Do::Bind(_))));
                self.step(Do::Bind(c.name.to_string()), s.start());
            }
            Stmt::If(i) => {
                let is_main = matches!(&*i.test, Expr::Compare(c) if matches!(c.operands.first(), Some(Expr::Name(n)) if n.id == "__name__"));
                if is_main {
                    return;
                }
                self.visit_expr(&i.test);
                if !is_for_types_only(&i.test) {
                    self.softly(|r| r.visit_body(&i.body));
                }
                for c in &i.elif_else_clauses {
                    self.softly(|r| r.visit_body(&c.body));
                }
            }
            Stmt::Try(t) => {
                if t.handlers.is_empty() { self.visit_body(&t.body) } else { self.softly(|r| r.visit_body(&t.body)) }
                self.softly(|r| {
                    for ast::ExceptHandler::ExceptHandler(h) in &t.handlers {
                        r.visit_body(&h.body);
                    }
                    r.visit_body(&t.orelse);
                });
                self.visit_body(&t.finalbody);
            }
            Stmt::AnnAssign(a) => {
                self.annotation(Some(&a.annotation));
                if let Some(v) = &a.value {
                    self.visit_expr(v);
                    self.visit_expr(&a.target);
                }
            }
            Stmt::Assign(a) => {
                self.visit_expr(&a.value);
                a.targets.iter().for_each(|t| self.visit_expr(t));
            }
            _ => visitor::walk_stmt(self, s),
        }
    }

    fn visit_expr(&mut self, e: &'a Expr) {
        match e {
            Expr::Lambda(_) | Expr::Generator(_) => {}
            Expr::Name(n) if n.id == "globals" || n.id == "vars" => self.calls_globals = true,
            Expr::Name(n) if !n.ctx.is_load() => self.step(Do::Bind(n.id.to_string()), n.start()),
            Expr::Attribute(a) if a.ctx.is_load() => {
                let mut parts = vec![a.attr.to_string()];
                let mut value = &*a.value;
                while let Expr::Attribute(inner) = value {
                    parts.push(inner.attr.to_string());
                    value = &inner.value;
                }
                if let Expr::Name(n) = value {
                    parts.push(n.id.to_string());
                    parts.reverse();
                    self.step(Do::Read(parts), a.start());
                } else {
                    self.visit_expr(value);
                }
            }
            _ => visitor::walk_expr(self, e),
        }
    }
}

pub struct Project {
    modules: Vec<Module>,
    by_name: Modules,
    /// Every module that is in a circle of imports, or leads to one.
    leads_to_circle: Vec<bool>,
    circle: Vec<usize>,
}

/// What a name of a loaded module stands for, if it is a module of the project.
type Names = FxHashMap<String, Option<usize>>;

struct Run<'p> {
    p: &'p Project,
    names: FxHashMap<usize, Names>,
    loading: Vec<usize>,
}

impl Project {
    #[cfg(test)]
    pub fn new(modules: Vec<Module>) -> Self {
        let by_name = Modules::new(modules.iter().map(|m| (Some(m.name.as_str()), SystemPath::new(&m.place))));
        Self { leads_to_circle: vec![false; modules.len()], modules, by_name, circle: vec![] }.with_circles()
    }

    /// Reads only the modules that some of them need, near or far: a circle through one of those has nothing else.
    fn around(names: Vec<(String, String)>, starts: Vec<usize>, read: impl Fn(&[usize]) -> Vec<Module>) -> Self {
        let modules: Vec<Module> = names.into_iter().map(|(name, place)| Module { name, place, steps: vec![], is_dynamic: false }).collect();
        let by_name = Modules::new(modules.iter().map(|m| (Some(m.name.as_str()), SystemPath::new(&m.place))));
        let mut p = Self { leads_to_circle: vec![false; modules.len()], modules, by_name, circle: vec![] };
        let mut is_known = vec![false; p.modules.len()];
        let mut next = starts;
        next.retain(|i| !std::mem::replace(&mut is_known[*i], true));
        while !next.is_empty() {
            for (i, m) in next.iter().zip(read(&next)) {
                p.modules[*i] = m;
            }
            next = next.iter().flat_map(|i| p.needs(*i, &p.modules[*i])).collect();
            next.retain(|i| !std::mem::replace(&mut is_known[*i], true));
        }
        p.with_circles()
    }

    fn with_circles(mut self) -> Self {
        let p = &mut self;
        let next: Vec<Vec<usize>> = p.modules.iter().enumerate().map(|(i, m)| p.needs(i, m)).collect();
        let groups = groups(&next);
        for group in &groups {
            let is_circle = group.len() > 1;
            if is_circle {
                p.circle.extend(group);
            }
            // Groups come after all that they need.
            let leads = is_circle || group.iter().any(|m| next[*m].iter().any(|n| p.leads_to_circle[*n]));
            group.iter().for_each(|m| p.leads_to_circle[*m] = leads);
        }
        self
    }

    fn needs(&self, from: usize, m: &Module) -> Vec<usize> {
        let mut all: Vec<usize> = Vec::new();
        let mut add = |name: &str| {
            let mut name = name;
            while !name.is_empty() {
                all.extend(self.by_name.get(from, name));
                name = imports::parent(name);
            }
        };
        add(imports::parent(&m.name));
        for s in &m.steps {
            match &s.what {
                Do::Import(module, ..) | Do::Star(module) => add(module),
                Do::From(module, names) => {
                    add(module);
                    names.iter().for_each(|(n, _)| add(&format!("{module}.{n}")));
                }
                _ => {}
            }
        }
        all.sort_unstable();
        all.dedup();
        all
    }

    /// The error of `import name` in a new Python, if it fails on a circle.
    pub fn failure(&self, name: &str) -> Option<String> {
        self.failure_of(self.modules.iter().position(|m| m.name == name)?)
    }

    fn failure_of(&self, start: usize) -> Option<String> {
        let mut run = Run { p: self, names: FxHashMap::default(), loading: vec![] };
        run.import(start, &self.modules[start].name).err()
    }
}

impl Run<'_> {
    fn import(&mut self, from: usize, name: &str) -> Result<(), String> {
        let ends = name.match_indices('.').map(|(i, _)| i).chain([name.len()]);
        for end in ends {
            if let Some(m) = self.p.by_name.get(from, &name[..end]) {
                self.load(m)?;
                let part = &name[..end];
                if let Some(names) = self.p.by_name.get(from, imports::parent(part)).and_then(|p| self.names.get_mut(&p)) {
                    names.insert(imports::last(part).to_string(), Some(m));
                }
            }
        }
        Ok(())
    }

    fn load(&mut self, m: usize) -> Result<(), String> {
        if self.names.contains_key(&m) || !self.p.leads_to_circle[m] {
            return Ok(());
        }
        self.names.insert(m, Names::default());
        self.loading.push(m);
        for step in &self.p.modules[m].steps {
            let done = self.step(m, step);
            if !step.is_soft {
                done?;
            }
        }
        self.loading.pop();
        Ok(())
    }

    fn bind(&mut self, m: usize, name: &str, to: Option<usize>) {
        if let Some(names) = self.names.get_mut(&m) {
            names.insert(name.to_string(), to);
        }
    }

    fn is_unfinished(&self, m: usize) -> bool {
        self.loading.contains(&m) && !self.p.modules[m].is_dynamic && !self.names.get(&m).is_some_and(|n| n.contains_key("__getattr__"))
    }

    fn step(&mut self, m: usize, s: &Step) -> Result<(), String> {
        let module = &self.p.modules[m];
        let fails = |what: &str, from: usize| {
            let (place, line, from) = (&module.place, s.at, &self.p.modules[from].name);
            Err(format!("{place}:{line} needs `{what}` from `{from}`, which is still loading at that point ({CIRCULAR})"))
        };
        match &s.what {
            Do::Bind(n) => self.bind(m, n, None),
            Do::Import(full, bound, is_first) => {
                self.import(m, full)?;
                let to = if *is_first { full.split('.').next().unwrap_or("") } else { full };
                self.bind(m, bound, self.p.by_name.get(m, to));
            }
            Do::Star(full) => {
                self.import(m, full)?;
                if let Some(from) = self.p.by_name.get(m, full)
                    && let Some(names) = self.names.get(&from).cloned()
                {
                    names.into_iter().filter(|(n, _)| !n.starts_with('_')).for_each(|(n, to)| self.bind(m, &n, to));
                }
            }
            Do::From(full, names) => {
                self.import(m, full)?;
                let from = self.p.by_name.get(m, full);
                for (name, bound) in names {
                    let known = from.and_then(|f| self.names.get(&f)?.get(name).copied());
                    let to = match known {
                        Some(to) => to,
                        None => {
                            let sub = format!("{full}.{name}");
                            let sub_module = self.p.by_name.get(m, &sub);
                            if sub_module.is_some() {
                                self.import(m, &sub)?;
                            } else if let Some(f) = from.filter(|f| self.is_unfinished(*f)) {
                                return fails(name, f);
                            }
                            sub_module
                        }
                    };
                    self.bind(m, bound, to);
                }
            }
            Do::Read(parts) => {
                let mut now = self.names.get(&m).and_then(|n| n.get(&parts[0]).copied()).flatten();
                for part in &parts[1..] {
                    let Some(of) = now else { break };
                    now = match self.names.get(&of).and_then(|n| n.get(part)) {
                        Some(to) => *to,
                        None if self.is_unfinished(of) && !part.starts_with("__") => return fails(part, of),
                        None => None,
                    };
                }
            }
        }
        Ok(())
    }
}

/// Groups of modules that need each other, each after all that it needs (Tarjan's algorithm, without recursion).
pub fn groups(next: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let (mut index, mut low) = (vec![usize::MAX; next.len()], vec![0; next.len()]);
    let (mut open, mut is_open, mut out, mut count) = (vec![], vec![false; next.len()], vec![], 0);
    for start in 0..next.len() {
        if index[start] != usize::MAX {
            continue;
        }
        let mut work = vec![(start, 0)];
        while let Some((v, i)) = work.pop() {
            if i == 0 {
                (index[v], low[v]) = (count, count);
                count += 1;
                open.push(v);
                is_open[v] = true;
            } else {
                low[v] = low[v].min(low[next[v][i - 1]]);
            }
            let mut at = i;
            while at < next[v].len() {
                let n = next[v][at];
                at += 1;
                if index[n] == usize::MAX {
                    work.push((v, at));
                    work.push((n, 0));
                    break;
                }
                if is_open[n] {
                    low[v] = low[v].min(index[n]);
                }
            }
            if work.last().is_some_and(|(n, i)| *i == 0 && index[*n] == usize::MAX) {
                continue;
            }
            if low[v] == index[v] {
                let from = open.iter().rposition(|x| *x == v).unwrap_or(0);
                let group = open.split_off(from);
                group.iter().for_each(|m| is_open[*m] = false);
                out.push(group);
            }
        }
    }
    out
}

/// What the project's modules are after a change. `name` gives a file's place and module name then,
/// and `starts` tells where to begin: at a file, by its name then.
fn project(
    db: &ProjectDatabase, change: Option<&Change>, name: &(dyn Fn(&SystemPath) -> Option<String> + Sync), starts: &dyn Fn(&SystemPath, &str) -> bool,
) -> Project {
    let is_init = |path: &SystemPath| path.file_stem() == Some("__init__");
    let named = |file: Option<File>, path: &SystemPath| (path.extension() == Some("py")).then(|| Some((file, path.to_path_buf(), name(path)?))).flatten();
    let mut all: Vec<_> = db.project_files().filter_map(|f| named(Some(f), text::disk_path(db, f)?)).collect();
    all.extend(change.iter().flat_map(|c| c.created.keys()).filter_map(|p| named(None, p)));
    let first = (0..all.len()).filter(|i| all[*i].0.is_none() || starts(&all[*i].1, &all[*i].2)).collect();
    let places = all.iter().map(|(_, path, name)| (name.clone(), path.to_string())).collect();
    Project::around(places, first, |wanted| {
        let files: Vec<File> = wanted.iter().filter_map(|i| all[*i].0).collect();
        let names: FxHashMap<File, &str> = wanted.iter().filter_map(|i| Some((all[*i].0?, all[*i].2.as_str()))).collect();
        let mut found = imports::in_each(db, files, |db, file| {
            let path = text::disk_path(db, file)?;
            let source = source_text(db, file);
            let edits = change.and_then(|c| c.edits.get(path)).map(|(_, e)| e);
            let text = edits.map_or_else(|| source.as_str().to_string(), |e| apply(source.as_str(), e));
            Some(read(names[&file], path.as_str(), is_init(path), &text))
        }).into_iter().flatten();
        let made = |path: &SystemPath, name: &str| read(name, path.as_str(), is_init(path), change.and_then(|c| c.created.get(path)).map_or("", |t| t.as_str()));
        wanted.iter().filter_map(|i| if all[*i].0.is_some() { found.next() } else { Some(made(&all[*i].1, &all[*i].2)) }).collect()
    })
}

pub fn apply(text: &str, edits: &Edits) -> String {
    let (mut out, mut at) = (String::with_capacity(text.len()), 0);
    for (range, new) in edits {
        out.push_str(&text[at.min(range.start().to_usize())..range.start().to_usize()]);
        out.push_str(new);
        at = range.end().to_usize();
    }
    out + &text[at..]
}

/// Why a module that loads today would not load after the change.
pub fn new_failure(
    db: &ProjectDatabase, change: &Change, before: &(dyn Fn(&SystemPath) -> Option<String> + Sync), after: &(dyn Fn(&SystemPath) -> Option<String> + Sync),
) -> Option<String> {
    let is_changed = |path: &SystemPath, now: &str| change.edits.contains_key(path) || before(path).is_none_or(|b| b != now);
    let now = project(db, Some(change), after, &is_changed);
    let failed: Vec<(&str, String)> = now.circle.iter().filter_map(|m| Some((now.modules[*m].name.as_str(), now.failure_of(*m)?))).collect();
    if failed.is_empty() {
        return None;
    }
    let names: FxHashMap<String, String> = db.project_files().filter_map(|f| {
        let path = text::disk_path(db, f)?;
        Some((after(path)?, before(path)?))
    }).collect();
    let old: FxHashSet<&str> = failed.iter().filter_map(|(n, _)| names.get(*n)).map(String::as_str).collect();
    let then = project(db, None, before, &|_, name| old.contains(name));
    let mut seen = FxHashSet::default();
    failed.into_iter().find_map(|(name, why)| {
        let old = names.get(name)?;
        (then.failure(old).is_none() && seen.insert(old)).then(|| format!("`import {name}` would fail: {why}"))
    })
}

/// `semadex run import-cycles`: modules that need each other while they load.
pub fn run(db: &ProjectDatabase, args: &[&str], cwd: &SystemPath) -> Result<(bool, String, Value), String> {
    if let Some(a) = args.first() {
        return Err(format!("`{a}` is too much; it takes no arguments"));
    }
    let Some(first) = db.project_files().next() else { return Ok((true, "No Python files here.".into(), json!([]))) };
    let roots = crate::moving::roots(db, first);
    let p = project(db, None, &|path| crate::moving::module_at(&roots, path), &|_, _| true);
    // What `import` statements name, without the packages around it: those load first anyway.
    let next: Vec<Vec<(usize, u32)>> = p.modules.iter().enumerate().map(|(i, m)| {
        let mut all: Vec<(usize, u32)> = Vec::new();
        for s in &m.steps {
            match &s.what {
                Do::Import(module, ..) | Do::Star(module) => all.extend(p.by_name.get(i, module).map(|t| (t, s.at))),
                Do::From(module, names) => {
                    let subs: Vec<Option<usize>> = names.iter().map(|(n, _)| p.by_name.get(i, &format!("{module}.{n}"))).collect();
                    all.extend(subs.iter().flatten().map(|t| (*t, s.at)));
                    if subs.iter().any(Option::is_none) {
                        all.extend(p.by_name.get(i, module).map(|t| (t, s.at)));
                    }
                }
                _ => {}
            }
        }
        all.retain(|(t, _)| *t != i);
        all.sort_unstable();
        all.dedup_by_key(|(t, _)| *t);
        all
    }).collect();
    let plain: Vec<Vec<usize>> = next.iter().map(|n| n.iter().map(|(t, _)| *t).collect()).collect();
    let (mut lines, mut data) = (Vec::new(), Vec::new());
    let mut circles: Vec<Vec<usize>> = groups(&plain).into_iter().filter(|g| g.len() > 1).collect();
    circles.iter_mut().for_each(|c| c.sort_by_key(|m| &p.modules[*m].name));
    circles.sort_by_key(|c| (c.len(), &p.modules[c[0]].name));
    for group in &circles {
        let inside: FxHashSet<usize> = group.iter().copied().collect();
        // The shortest way round for each import in the group, each circle once.
        let mut seen: FxHashSet<Vec<usize>> = FxHashSet::default();
        let mut ways: Vec<Vec<usize>> = Vec::new();
        for start in group {
            if let Some(way) = way_round(&plain, *start, &inside) {
                let mut key = way.clone();
                key.sort_unstable();
                if seen.insert(key) {
                    ways.push(way);
                }
            }
        }
        ways.sort_by_key(Vec::len);
        lines.push(format!("{} modules need each other:", group.len()));
        for way in ways.iter().take(10) {
            let steps: Vec<String> = way.iter().enumerate().map(|(i, m)| {
                let to = way[(i + 1) % way.len()];
                let line = next[*m].iter().find(|(t, _)| *t == to).map_or(0, |(_, l)| *l);
                let place = SystemPath::new(&p.modules[*m].place);
                format!("    {}:{line} imports {}", crate::graph::shown(place, cwd), p.modules[to].name)
            }).collect();
            lines.push(format!("  {}", way.iter().map(|m| p.modules[*m].name.as_str()).collect::<Vec<_>>().join(", ")));
            lines.extend(steps);
        }
        if ways.len() > 10 {
            lines.push(format!("  and {} more ways round", ways.len() - 10));
        }
        let start = format!("{}/", cwd);
        let failing: Vec<String> = group.iter().filter_map(|m| Some(format!("  `import {}` fails in a new Python: {}", p.modules[*m].name, p.failure_of(*m)?.replacen(&start, "", 1)))).collect();
        lines.extend(failing.iter().take(5).cloned());
        let name = |m: &usize| p.modules[*m].name.clone();
        data.push(json!({"modules": group.iter().map(name).collect::<Vec<_>>(), "circles": ways.iter().map(|w| w.iter().map(name).collect::<Vec<_>>()).collect::<Vec<_>>(), "failures": failing.iter().map(|f| f.trim()).collect::<Vec<_>>()}));
    }
    if circles.is_empty() {
        lines.push("No modules need each other while they load.".into());
    }
    Ok((true, lines.join("\n"), json!(data)))
}

/// The shortest way from a module back to itself.
pub fn way_round(next: &[Vec<usize>], start: usize, inside: &FxHashSet<usize>) -> Option<Vec<usize>> {
    let mut from: FxHashMap<usize, usize> = FxHashMap::default();
    let mut work = std::collections::VecDeque::from([start]);
    while let Some(m) = work.pop_front() {
        for n in next[m].iter().filter(|n| inside.contains(n)) {
            if *n == start {
                let (mut way, mut at) = (vec![m], m);
                while at != start {
                    at = from[&at];
                    way.push(at);
                }
                way.reverse();
                return Some(way);
            }
            if !from.contains_key(n) {
                from.insert(*n, m);
                work.push_back(*n);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(files: &[(&str, bool, &str)], name: &str) -> Option<String> {
        Project::new(files.iter().map(|(n, i, t)| read(n, n, *i, t)).collect()).failure(name)
    }

    #[test]
    fn follows_the_order_of_imports() {
        let files = [("a", false, "from b import B\nclass A: ...\n"), ("b", false, "from a import A\nclass B(A): ...\n"), ("c", false, "import a\n")];
        assert_eq!(failure(&files, "a").unwrap(), "b:1 needs `A` from `a`, which is still loading at that point (a circular import)");
        assert!(failure(&files, "b").is_some() && failure(&files, "c").is_some());
        let late = [("a", false, "import b\nclass A: ...\n"), ("b", false, "import a\nclass B:\n  def f(self): return a.A\n")];
        assert_eq!(failure(&late, "a"), None);
        let base = [("a", false, "import b\nclass A: ...\n"), ("b", false, "import a\nclass B(a.A): ...\n")];
        assert!(failure(&base, "a").is_some() && failure(&base, "b").is_none());
        let typed = [("a", false, "from b import B\nA = 1\n"), ("b", false, "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n  from a import A\nB = 1\n")];
        assert_eq!(failure(&typed, "a"), None);
        let package = [("p", true, "from .x import X\nfrom .y import Y\n"), ("p.x", false, "from . import y\nX = 1\n"), ("p.y", false, "from . import X\nY = 1\n")];
        assert!(failure(&package, "p.y").is_some());
    }
}
