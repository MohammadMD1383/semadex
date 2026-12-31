//! What has to change in a file when modules, or what they define, are somewhere else afterwards.

use rayon::prelude::*;
use ruff_db::files::File;
use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_db::source::{SourceText, source_text};
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::sync::Mutex;
use ty_project::ProjectDatabase;
use ty_project::parallel::ParallelIteratorExt;
use ty_project::SemanticDb as _;
use ty_python_semantic::types::{Type, certainty};
use ty_python_semantic::{HasType, SemanticModel};

/// New places, by full names: `shop.cart` for a module.
#[derive(Default, Clone)]
pub struct Moved {
    pub modules: FxHashMap<String, String>,
    /// Names in strings keep their old place, which still has them.
    pub keeps_strings: bool,
    /// (module, name) of functions, classes and variables of a module.
    pub symbols: FxHashMap<(String, String), (String, String)>,
}

pub type Edits = Vec<(TextRange, String)>;

/// A file with all that questions about it need.
pub struct Source<'db> {
    pub db: &'db ProjectDatabase,
    pub file: File,
    pub text: SourceText,
    pub parsed: ParsedModuleRef,
    pub model: SemanticModel<'db>,
}

impl<'db> Source<'db> {
    pub fn new(db: &'db ProjectDatabase, file: File) -> Self {
        let program = db.program_file(file);
        READ.with_borrow_mut(|all| {
            if let Some(all) = all {
                all.push(file);
            }
        });
        Self { db, file, text: source_text(db, file), parsed: parsed_module(db, program.python_file(db)).load(db), model: SemanticModel::new(db, program) }
    }

    pub fn body(&self) -> &[Stmt] {
        &self.parsed.syntax().body
    }

    pub fn str(&self, range: TextRange) -> &str {
        &self.text.as_str()[range]
    }

    /// `path:line` for a message.
    pub fn place(&self, at: TextSize) -> String {
        let line = crate::text::line(self.db, self.file, at);
        let path = crate::text::disk_path(self.db, self.file).map_or("", |p| p.strip_prefix(ty_project::Db::project(self.db).root(self.db)).unwrap_or(p).as_str());
        let path = if cfg!(windows) { path.replace('\\', "/") } else { path.to_owned() };
        format!("{path}:{line}")
    }

    pub fn line_start(&self, at: TextSize) -> TextSize {
        let before = &self.text.as_str()[..at.to_usize()];
        crate::text::size(before.rfind('\n').map_or(0, |i| i + 1))
    }

    /// The end of the line, with its line break.
    pub fn line_end(&self, at: TextSize) -> TextSize {
        let after = &self.text.as_str()[at.to_usize()..];
        at + crate::text::size(after.find('\n').map_or(after.len(), |i| i + 1))
    }
}

/// The package that relative imports of a module start from.
pub fn package_of(module: &str, is_init: bool) -> &str {
    if is_init { module } else { module.rsplit_once('.').map_or("", |(p, _)| p) }
}

/// The full name of what `from ..a import` names.
pub fn absolute(level: u32, module: Option<&str>, package: &str) -> Option<String> {
    if level == 0 {
        return module.map(str::to_string);
    }
    let mut parts: Vec<&str> = package.split('.').filter(|p| !p.is_empty()).collect();
    for _ in 1..level {
        parts.pop()?;
    }
    parts.extend(module.into_iter().flat_map(|m| m.split('.')));
    (!parts.is_empty()).then(|| parts.join("."))
}

/// How to write a module after `from`, relative if it was and still can be.
pub fn written(was_relative: bool, target: &str, package: &str) -> String {
    let (to, from): (Vec<&str>, Vec<&str>) = (target.split('.').collect(), package.split('.').filter(|p| !p.is_empty()).collect());
    let common = to.iter().zip(&from).take_while(|(a, b)| a == b).count();
    if !was_relative || common == 0 {
        return target.to_string();
    }
    ".".repeat(from.len() - common + 1) + &to[common..].join(".")
}

pub fn parent(name: &str) -> &str {
    name.rsplit_once('.').map_or("", |(p, _)| p)
}

pub fn last(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn top(name: &str) -> &str {
    name.split('.').next().unwrap_or(name)
}

/// All names that a file binds or mentions, and how.
#[derive(Default)]
pub struct Bindings {
    /// Bound by something other than an import.
    pub made: FxHashSet<String>,
    pub mentioned: FxHashSet<String>,
}

impl<'a> SourceOrderVisitor<'a> for Bindings {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        let made = match node {
            AnyNodeRef::ExprName(n) => {
                self.mentioned.insert(n.id.to_string());
                (!n.ctx.is_load()).then_some(n.id.as_str())
            }
            AnyNodeRef::Parameter(p) => Some(p.name.as_str()),
            AnyNodeRef::StmtFunctionDef(f) => Some(f.name.as_str()),
            AnyNodeRef::StmtClassDef(c) => Some(c.name.as_str()),
            AnyNodeRef::ExceptHandlerExceptHandler(h) => h.name.as_ref().map(|n| n.as_str()),
            AnyNodeRef::Alias(a) => {
                self.mentioned.insert(a.asname.as_ref().unwrap_or(&a.name).to_string());
                None
            }
            _ => None,
        };
        if let Some(name) = made {
            self.made.insert(name.to_string());
            self.mentioned.insert(name.to_string());
        }
        TraversalSignal::Traverse
    }
}

pub fn bindings(body: &[Stmt]) -> Bindings {
    let mut b = Bindings::default();
    walk_body(&mut b, body);
    b
}

/// Whether other files can use a name that this module binds, by way of the module.
pub fn is_shared(s: &Source, module: &str, name: &str) -> bool {
    if s.text.as_str().contains(&format!("\"{name}\"")) || s.text.as_str().contains(&format!("'{name}'")) {
        return true;
    }
    let is_init = crate::text::disk_path(s.db, s.file).is_some_and(|p| p.file_stem() == Some("__init__"));
    s.db.project_files().any(|f| {
        if f == s.file {
            return false;
        }
        let text = source_text(s.db, f);
        let text = text.as_str();
        let owner = last(module);
        text.contains(name) && (owner.is_empty() || text.contains(&format!("{owner}.{name}"))
            || text.lines().any(|l| l.contains("import") && l.contains(name) && (l.contains(owner) || is_init && l.contains("from ."))))
    })
}

/// Files of the project, for those who only have the database.
pub trait ProjectFiles {
    fn project_files(&self) -> Box<dyn Iterator<Item = File> + '_>;
}

thread_local! {
    /// The files that `Source` read for `in_each`.
    static READ: std::cell::RefCell<Option<Vec<File>>> = const { std::cell::RefCell::new(None) };
}

/// Runs on several threads, in the order of the files.
pub fn in_each<R: Send>(db: &ProjectDatabase, files: Vec<File>, f: impl Fn(&ProjectDatabase, File) -> R + Sync) -> Vec<R> {
    let out = Mutex::new(Vec::with_capacity(files.len()));
    let is_large = files.len() > 1000;
    let numbered: Vec<(usize, File)> = files.into_iter().enumerate().collect();
    numbered.into_par_iter().for_each_with_project_db(db, |db, (n, file)| {
        READ.set(is_large.then(Vec::new));
        let r = f(db, file);
        // Their trees would take more memory than all else. Only those that were read: asking for one reads it.
        for f in READ.take().into_iter().flatten() {
            parsed_module(db, db.program_file(f).python_file(db)).clear_if_closed(db);
        }
        out.lock().unwrap().push((n, r));
    });
    let mut out = out.into_inner().unwrap();
    out.sort_by_key(|(n, _)| *n);
    out.into_iter().map(|(_, r)| r).collect()
}

impl ProjectFiles for ProjectDatabase {
    fn project_files(&self) -> Box<dyn Iterator<Item = File> + '_> {
        use ty_project::Db;
        let all: Vec<File> = self.project().files(self).iter().collect();
        Box::new(all.into_iter())
    }
}

struct Rewriter<'a, 'db> {
    s: &'a Source<'db>,
    moved: &'a Moved,
    /// The module that the code is in afterwards.
    own: &'a str,
    edits: Edits,
    /// Names that plain imports give after the change, such as `a.b` for `import a.b`.
    plain: BTreeSet<String>,
    /// Modules that have to be imported under their full name.
    needed: BTreeSet<String>,
    /// Modules that code still reaches through a plain import.
    used: BTreeSet<String>,
    /// What plain imports named before the change and don't any more.
    lost: Vec<String>,
    /// Imported names that change: old to new.
    renamed: FxHashMap<String, String>,
    /// Plain imports that keep their name with `as`.
    kept: FxHashSet<String>,
    bindings: Bindings,
}

/// Whether a file with this text can have anything to change.
pub fn concerns(text: &str, moved: &Moved) -> bool {
    moved.modules.keys().any(|m| text.contains(last(m))) || moved.symbols.keys().any(|(_, n)| text.contains(n.as_str()))
}

/// `before` and `after` are the module's own names, which differ when the file itself moves.
pub fn rewrite(s: &Source, moved: &Moved, before: &str, after: &str, was_init: bool, is_init: bool) -> Result<Edits, String> {
    let moves = before != after || was_init != is_init;
    if !moves && !concerns(s.text.as_str(), moved) {
        return Ok(vec![]);
    }
    let mut r = Rewriter {
        s,
        moved,
        own: after,
        edits: vec![],
        plain: BTreeSet::new(),
        needed: BTreeSet::new(),
        used: BTreeSet::new(),
        lost: vec![],
        renamed: FxHashMap::default(),
        kept: FxHashSet::default(),
        bindings: bindings(s.body()),
    };
    let mut imports = Imports(vec![]);
    walk_body(&mut imports, s.body());
    let (old_package, new_package) = (package_of(before, was_init), package_of(after, is_init));
    for i in &imports.0 {
        match i {
            Import::Plain(i) => r.plain_import(i, before)?,
            Import::From(i) => r.import_from(i, before, old_package, new_package),
        }
    }
    let mut uses = Uses { r: &mut r, problem: None };
    walk_body(&mut uses, s.body());
    if let Some(p) = uses.problem {
        return Err(p);
    }
    r.missing_imports()?;
    Ok(r.edits)
}

enum Import<'a> {
    Plain(&'a ast::StmtImport),
    From(&'a ast::StmtImportFrom),
}

struct Imports<'a>(Vec<Import<'a>>);

impl<'a> SourceOrderVisitor<'a> for Imports<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            AnyNodeRef::StmtImport(i) => self.0.push(Import::Plain(i)),
            AnyNodeRef::StmtImportFrom(i) => self.0.push(Import::From(i)),
            _ => {}
        }
        if node.is_expression() { TraversalSignal::Skip } else { TraversalSignal::Traverse }
    }
}

impl Rewriter<'_, '_> {
    fn plain_import(&mut self, i: &ast::StmtImport, module: &str) -> Result<(), String> {
        for a in &i.names {
            let name = a.name.as_str();
            let Some(new) = self.moved.modules.get(name) else {
                if a.asname.is_none() {
                    self.plain.insert(name.to_string());
                }
                continue;
            };
            if a.asname.is_some() {
                self.edits.push((a.name.range(), new.clone()));
                continue;
            }
            let is_taken = top(new) != top(name) && self.bindings.made.contains(top(new));
            if !name.contains('.') && (is_taken || is_shared(self.s, module, name)) {
                self.edits.push((a.name.range(), format!("{new} as {name}")));
                self.kept.insert(name.to_string());
                continue;
            }
            if is_taken {
                return Err(format!("{}: `import {new}` would take the name `{}`, which means something else there", self.s.place(i.start()), top(new)));
            }
            self.edits.push((a.name.range(), new.clone()));
            self.plain.insert(new.clone());
            self.lost.push(name.to_string());
        }
        Ok(())
    }

    fn import_from(&mut self, i: &ast::StmtImportFrom, module: &str, old_package: &str, new_package: &str) {
        let Some(from) = absolute(i.level, i.module.as_ref().map(|m| m.as_str()), old_package) else { return };
        let now = self.moved.modules.get(&from).cloned().unwrap_or_else(|| from.clone());
        // Names that are elsewhere now: (index, module, name).
        let mut away: Vec<(usize, String, String)> = Vec::new();
        for (n, a) in i.names.iter().enumerate() {
            let name = a.name.as_str();
            let full = format!("{from}.{name}");
            let is_module = || matches!(a.inferred_type(&self.s.model), Some(Type::ModuleLiteral(_)));
            if let Some(to) = self.moved.modules.get(&full).filter(|_| is_module()) {
                if parent(to) == now && last(to) == name {
                    continue;
                }
                away.push((n, parent(to).to_string(), last(to).to_string()));
            } else if let Some((to, new)) = self.moved.symbols.get(&(from.clone(), name.to_string())) {
                away.push((n, to.clone(), new.clone()));
            }
        }
        let relative = i.level > 0;
        let stays = i.names.len() > away.iter().filter(|(_, to, _)| *to != now).count();
        if stays && (now != from || relative) {
            let text = written(relative, &now, new_package);
            let start = i.start() + crate::text::size("from ".len());
            let (end, space) = match &i.module {
                Some(m) => (m.end(), ""),
                // `from . import`, where only dots can stand in between.
                None => {
                    let old = self.s.str(TextRange::new(start, i.names[0].start()));
                    (start + crate::text::size(old.find("import").unwrap_or(old.len())), " ")
                }
            };
            if self.s.str(TextRange::new(start, end)).trim() != text {
                self.edits.push((TextRange::new(start, end), format!("{text}{space}")));
            }
        }
        let mut lines: Vec<String> = Vec::new();
        let mut gone: Vec<usize> = Vec::new();
        for (n, to, new) in away {
            let a = &i.names[n];
            let name = a.name.as_str();
            let text = match &a.asname {
                Some(alias) => format!("{new} as {alias}"),
                None if new == name => new.clone(),
                None if self.can_rename(name, &new, module) => {
                    self.renamed.insert(name.to_string(), new.clone());
                    new.clone()
                }
                None => format!("{new} as {name}"),
            };
            if to == now {
                self.edits.push((a.range(), text));
                continue;
            }
            gone.push(n);
            // What came from elsewhere is defined here now.
            if to == self.own && a.asname.is_none() {
                continue;
            }
            // A module without a package around it is imported by its name alone.
            lines.push(match to.as_str() {
                "" => format!("import {text}"),
                _ => format!("from {} import {text}", written(relative, &to, new_package)),
            });
        }
        if gone.is_empty() {
            return;
        }
        let indent = self.s.str(TextRange::new(self.s.line_start(i.start()), i.start()));
        let rest = self.s.str(TextRange::new(i.end(), self.s.line_end(i.end()))).trim_start();
        let separator = if indent.trim().is_empty() && !rest.starts_with(';') { format!("\n{indent}") } else { "; ".to_string() };
        if gone.len() == i.names.len() {
            if lines.is_empty() {
                self.edits.push(without_statement(self.s, i.range()));
            } else {
                self.edits.push((i.range(), lines.join(&separator)));
            }
            return;
        }
        self.edits.extend(without_names(&i.names, &gone));
        if lines.is_empty() {
            return;
        }
        self.edits.push((TextRange::empty(i.end()), separator.clone() + &lines.join(&separator)));
    }

    /// Whether every use of a name in this file can take another one.
    fn can_rename(&self, name: &str, new: &str, module: &str) -> bool {
        !self.bindings.made.contains(name) && !self.bindings.mentioned.contains(new) && !is_shared(self.s, module, name)
    }

    fn missing_imports(&mut self) -> Result<(), String> {
        let gives = |plain: &BTreeSet<String>, name: &str| plain.iter().any(|p| p == name || p.starts_with(&format!("{name}.")));
        let mut lines: Vec<String> = Vec::new();
        let was_given = |m: &&String| self.lost.iter().any(|l| l == *m || l.starts_with(&format!("{m}.")));
        for m in self.needed.iter().chain(self.used.iter().filter(was_given)) {
            if !gives(&self.plain, m) {
                if self.bindings.made.contains(top(m)) {
                    return Err(format!("{}: `import {m}` would take the name `{}`, which means something else there", self.s.place(TextSize::new(0)), top(m)));
                }
                self.plain.insert(m.clone());
                lines.push(format!("import {m}"));
            }
        }
        if !lines.is_empty() {
            self.edits.push(add_imports(self.s, &lines));
        }
        Ok(())
    }

    /// `a.b.c.f`: the longest part of it that is a module decides.
    fn chain(&mut self, whole: &Expr) -> bool {
        let mut parts: Vec<&Expr> = vec![whole];
        while let Expr::Attribute(a) = parts[parts.len() - 1] {
            parts.push(&a.value);
        }
        let Expr::Name(root) = parts[parts.len() - 1] else { return false };
        for (n, part) in parts.iter().enumerate() {
            let Some(module) = certainty::module(&self.s.model, part) else { continue };
            let mut module = module.name(self.s.db).as_str().to_string();
            // `app.net` after `import app` alone, where some other file imports `app.net`.
            let (mut n, mut part) = (n, *part);
            let mut longer = module.clone();
            for (k, next) in parts[..n].iter().enumerate().rev() {
                let Expr::Attribute(next) = next else { break };
                longer = format!("{longer}.{}", next.attr);
                let is_unknown = next.inferred_type(&self.s.model).is_none_or(|t| matches!(t, Type::Dynamic(_) | Type::Never));
                if !is_unknown || self.s.model.resolve_module(Some(&longer), 0).is_none() {
                    break;
                }
                if self.moved.modules.contains_key(&longer) || self.moved.symbols.keys().any(|(m, _)| *m == longer) {
                    (module, n, part) = (longer.clone(), k, parts[k]);
                }
            }
            let is_plain = self.s.str(part.range()) == module;
            let member = n.checked_sub(1).and_then(|n| match parts[n] {
                Expr::Attribute(a) => Some((parts[n], a.attr.to_string())),
                _ => None,
            });
            if let Some((expr, name)) = member
                && let Some((to, new)) = self.moved.symbols.get(&(module.clone(), name))
            {
                if to == self.own {
                    self.edits.push((expr.range(), new.clone()));
                    return true;
                }
                self.edits.push((expr.range(), format!("{to}.{new}")));
                self.needed.insert(to.clone());
                return true;
            }
            // `net.http` after `from app import net`: what moves together stays reachable the same way.
            let goes_along = |new: &str| {
                let of_root = certainty::module(&self.s.model, parts[parts.len() - 1]).map(|m| m.name(self.s.db).as_str().to_string());
                of_root.is_some_and(|r| {
                    let now = self.moved.modules.get(&r).unwrap_or(&r);
                    !is_plain && module.strip_prefix(&r).zip(new.strip_prefix(now.as_str())).is_some_and(|(a, b)| a == b)
                })
            };
            match self.moved.modules.get(&module) {
                Some(new) if (is_plain || part.is_attribute_expr()) && !goes_along(new) => {
                    if self.kept.contains(&module) {
                        return true;
                    }
                    self.edits.push((part.range(), new.clone()));
                    self.needed.insert(new.clone());
                    return true;
                }
                // The package around it stands still, or an import gave it another name.
                _ => {
                    if let Some(new) = self.renamed.get(root.id.as_str()) {
                        self.edits.push((root.range(), new.clone()));
                    } else if is_plain && !self.moved.modules.contains_key(&module) && self.is_plainly_imported(root.id.as_str()) {
                        self.used.insert(module);
                    }
                    return true;
                }
            }
        }
        if let Some(new) = self.renamed.get(root.id.as_str()) {
            self.edits.push((root.range(), new.clone()));
        }
        true
    }

    /// Whether the name comes from `import name…` in this file, before the change.
    fn is_plainly_imported(&self, name: &str) -> bool {
        let mut imports = Imports(vec![]);
        walk_body(&mut imports, self.s.body());
        imports.0.iter().any(|i| match i {
            Import::Plain(i) => i.names.iter().any(|a| a.asname.is_none() && top(&a.name) == name),
            Import::From(_) => false,
        })
    }
}

/// Takes names out of an `import` with others that stay.
pub fn without_names(names: &[ast::Alias], gone: &[usize]) -> Edits {
    let mut out = Edits::new();
    for n in gone {
        let kept_before = (0..*n).rev().find(|k| !gone.contains(k));
        let range = match names.get(n + 1) {
            Some(next) if kept_before.is_none() || !gone.contains(&(n + 1)) => TextRange::new(names[*n].start(), next.start()),
            _ => TextRange::new(kept_before.map_or(names[*n].start(), |k| names[k].end().max(names[n - 1].end())), names[*n].end()),
        };
        out.push((range, String::new()));
    }
    out
}

/// Takes a statement out, with its line where it has one of its own.
pub fn without_statement(s: &Source, range: TextRange) -> (TextRange, String) {
    let line = TextRange::new(s.line_start(range.start()), s.line_end(range.end()));
    let indent = s.str(TextRange::new(line.start(), range.start()));
    let rest = s.str(TextRange::new(range.end(), line.end())).trim();
    if indent.is_empty() && (rest.is_empty() || rest.starts_with('#')) { (line, String::new()) } else { (range, "pass".to_string()) }
}

/// `import` lines below those that are there.
pub fn add_imports(s: &Source, lines: &[String]) -> (TextRange, String) {
    let is_future = |i: &ast::StmtImportFrom| i.module.as_ref().is_some_and(|m| m == "__future__");
    let imports = s.body().iter().take_while(|b| b.is_import_stmt() || b.is_import_from_stmt() || is_docstring(b));
    let mut at = None;
    for b in imports {
        at = Some((b.end(), is_docstring(b) || matches!(b, Stmt::ImportFrom(i) if is_future(i))));
    }
    let text = lines.join("\n");
    match at {
        Some((end, is_apart)) => (TextRange::empty(end), format!("{}{text}", if is_apart { "\n\n" } else { "\n" })),
        // `%%time` has to stay the first line of its cell.
        None if let Some(first @ Stmt::IpyEscapeCommand(_)) = s.body().first() => (TextRange::empty(first.end()), format!("\n{text}")),
        None => {
            // Below comments that belong to the file, such as `#!`.
            let first = s.body().first().map_or(TextSize::new(0), Ranged::start);
            let head = &s.text.as_str()[..first.to_usize()];
            let at = head.lines().take_while(|l| l.starts_with("#!") || l.contains("coding")).map(|l| l.len() + 1).sum::<usize>();
            (TextRange::empty(crate::text::size(at.min(head.len()))), text + "\n\n")
        }
    }
}

pub fn is_docstring(s: &Stmt) -> bool {
    matches!(s, Stmt::Expr(e) if e.value.is_string_literal_expr())
}

struct Uses<'r, 'a, 'db> {
    r: &'r mut Rewriter<'a, 'db>,
    problem: Option<String>,
}

impl<'n> SourceOrderVisitor<'n> for Uses<'_, '_, '_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        if self.problem.is_some() {
            return TraversalSignal::Skip;
        }
        match node {
            AnyNodeRef::ExprAttribute(a) => {
                if self.r.chain(&Expr::Attribute(a.clone())) {
                    return TraversalSignal::Skip;
                }
            }
            AnyNodeRef::ExprName(n) => {
                self.r.chain(&Expr::Name(n.clone()));
            }
            AnyNodeRef::StmtGlobal(g) if g.names.iter().any(|n| self.r.renamed.contains_key(n.as_str())) => {
                self.problem = Some(format!("{}: `global` names what is renamed", self.r.s.place(g.start())));
            }
            AnyNodeRef::StringLiteral(l) if !self.r.moved.keeps_strings => {
                for (at, new) in in_text(self.r.s.str(l.range()), self.r.moved) {
                    let range = TextRange::new(crate::text::size(at.start), crate::text::size(at.end)) + l.start();
                    self.r.edits.push((range, new));
                }
            }
            _ => {}
        }
        TraversalSignal::Traverse
    }
}

/// Full names in text: strings that Python or a tool resolves, documentation, configuration.
/// A name without a dot could be any word, so there it has to be followed by what the module has.
pub fn in_text(text: &str, moved: &Moved) -> Vec<(std::ops::Range<usize>, String)> {
    let mut out: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let is_part = |c: char| c.is_alphanumeric() || c == '_';
    let mut add = |old: &str, new: &str| {
        for (at, _) in text.match_indices(old) {
            let (before, after) = (text[..at].chars().next_back(), &text[at + old.len()..]);
            let next = after.chars().next();
            let is_apart = before.is_none_or(|c| !is_part(c) && !"./\\-".contains(c)) && next.is_none_or(|c| !is_part(c) && !"/\\-".contains(c));
            let is_followed = after.starts_with(':') && after[1..].starts_with(|c: char| c.is_alphabetic() || c == '_');
            if is_apart && (old.contains('.') || is_followed) {
                let range = at..at + old.len();
                // The longest name wins: `a.b.c` over `a.b`.
                if !out.iter().any(|(r, _)| r.start == range.start && r.end >= range.end) {
                    out.retain(|(r, _)| r.start != range.start);
                    out.push((range, new.to_string()));
                }
            }
        }
    };
    for (old, new) in &moved.modules {
        add(old, new);
    }
    for ((module, name), (to, new)) in &moved.symbols {
        add(&format!("{module}.{name}"), &format!("{to}.{new}"));
        add(&format!("{module}:{name}"), &format!("{to}:{new}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_reads_relative_names() {
        assert_eq!(absolute(1, Some("c"), "a.b").as_deref(), Some("a.b.c"));
        assert_eq!(absolute(2, None, "a.b").as_deref(), Some("a"));
        assert_eq!(absolute(3, None, "a.b"), None);
        assert_eq!(written(true, "a.b.c", "a.b"), ".c");
        assert_eq!(written(true, "a.c", "a.b"), "..c");
        assert_eq!(written(true, "a", "a"), ".");
        assert_eq!(written(true, "x.c", "a.b"), "x.c");
        assert_eq!(written(false, "a.c", "a"), "a.c");
    }

    #[test]
    fn finds_full_names_in_text() {
        let mut m = Moved::default();
        m.modules.insert("a.b".into(), "x.y".into());
        m.modules.insert("a.b.c".into(), "z".into());
        m.modules.insert("cart".into(), "shop".into());
        let found = |t: &str| in_text(t, &m).into_iter().map(|(r, n)| (t[r].to_string(), n)).collect::<Vec<_>>();
        assert_eq!(found("a.b.c.f"), [("a.b.c".to_string(), "z".to_string())]);
        assert_eq!(found("see a.b."), [("a.b".to_string(), "x.y".to_string())]);
        assert_eq!(found("cart:main"), [("cart".to_string(), "shop".to_string())]);
        assert!(found("the cart. aa.b a.bc src/a.b").is_empty());
    }
}
