//! Lists what an installed package, a module of it or of the standard library offers.

use crate::imports::{Source, is_docstring};
use crate::names::Names;
use crate::{scopes, text};
use ruff_db::system::SystemPath;
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;
use serde_json::{Value, json};
use ty_project::ProjectDatabase;

/// A name and what is known of it.
struct Entry {
    name: String,
    /// `def f(a: int) -> str`, `class C(Base)`, `LIMIT = 3`.
    head: String,
    about: String,
}

struct Reader<'a> {
    db: &'a ProjectDatabase,
    names: Names,
}

pub fn run(db: &ProjectDatabase, args: &[&str]) -> Result<(bool, String, Value), String> {
    let [module, wanted @ ..] = args else { return Err("say which: PACKAGE or MODULE, and maybe names in it".to_string()) };
    let r = Reader { db, names: Names::new(db) };
    let module = r.module(module)?;
    if wanted.is_empty() {
        return Ok(r.overview(&module));
    }
    let mut out = String::new();
    let mut data = Vec::new();
    for w in wanted {
        let (text, at) = r.whole(&module, w)?;
        if !out.is_empty() {
            out.push('\n');
        }
        out += &format!("{at}\n{text}\n");
        data.push(json!({"name": w, "at": at, "text": text}));
    }
    Ok((true, out, json!(data)))
}

/// The first sentence of a docstring.
fn summary(body: &[Stmt]) -> String {
    let doc = body.first().filter(|b| is_docstring(b)).and_then(|b| b.as_expr_stmt()).and_then(|e| e.value.as_string_literal_expr()).map(|l| l.value.to_str().trim().to_string());
    let line = doc.as_deref().and_then(|d| d.lines().find(|l| !l.trim().is_empty())).unwrap_or("").trim().to_string();
    shortened(&line, 100)
}

fn shortened(text: &str, most: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > most { one.chars().take(most - 1).collect::<String>() + "…" } else { one }
}

fn defined<'a>(body: &'a [Stmt], name: &str) -> Vec<&'a Stmt> {
    let mut out: Vec<&Stmt> = Vec::new();
    for b in body {
        match b {
            Stmt::FunctionDef(f) if f.name.as_str() == name => out.push(b),
            Stmt::ClassDef(c) if c.name.as_str() == name => out.push(b),
            Stmt::Assign(a) if a.targets.iter().any(|t| matches!(t, Expr::Name(n) if n.id == name)) => out.push(b),
            Stmt::AnnAssign(a) if matches!(&*a.target, Expr::Name(n) if n.id == name) => out.push(b),
            Stmt::TypeAlias(a) if matches!(&*a.name, Expr::Name(n) if n.id == name) => out.push(b),
            Stmt::If(i) => {
                out.extend(defined(&i.body, name));
                i.elif_else_clauses.iter().for_each(|c| out.extend(defined(&c.body, name)));
            }
            Stmt::Try(t) => {
                out.extend(defined(&t.body, name));
                t.handlers.iter().filter_map(|h| h.as_except_handler()).for_each(|h| out.extend(defined(&h.body, name)));
                out.extend(defined(&t.orelse, name));
            }
            _ => {}
        }
    }
    out
}

/// The declaration without its code, in one line.
fn head(s: &Source, b: &Stmt) -> String {
    let long = match b {
        Stmt::FunctionDef(f) => {
            let kind = f.decorator_list.iter().map(|d| s.str(d.range())).filter(|d| matches!(*d, "@property" | "@classmethod" | "@staticmethod" | "@cached_property" | "@functools.cached_property")).map(|d| format!("{d} ")).collect::<String>();
            let end = f.returns.as_ref().map_or(f.parameters.end(), |r| r.end());
            let start = f.name.start();
            format!("{kind}{}def {}", if f.is_async { "async " } else { "" }, s.str(TextRange::new(start, end)))
        }
        Stmt::ClassDef(c) => format!("class {}{}", c.name, c.arguments.as_ref().map_or("", |a| s.str(a.range()))),
        b => return shortened(s.str(b.range()), 110),
    };
    let one = shortened(&long, 400);
    one.replace("( ", "(").replace(", )", ")")
}

impl Reader<'_> {
    /// The module that a name stands for, which may be that of the package as one installs it.
    fn module(&self, asked: &str) -> Result<String, String> {
        let bare = asked.to_lowercase();
        let known = crate::certain::PACKAGES.iter().filter(|(_, p)| *p == bare).map(|(m, _)| m.to_string());
        let candidates = [asked.to_string(), asked.replace('-', "_"), bare.replace('-', "_"), asked.replace('-', ".")];
        let mut all = candidates.into_iter().chain(known);
        all.find(|m| self.names.is_module(self.db, m)).ok_or_else(|| format!("no module `{asked}` is installed or in the project"))
    }

    /// The place where something is defined, as module and path.
    fn split(&self, full: &str) -> Option<(String, String)> {
        let ends = full.match_indices('.').map(|(i, _)| i).chain([full.len()]).collect::<Vec<_>>();
        let end = ends.into_iter().rev().find(|e| self.names.is_module(self.db, &full[..*e]))?;
        Some((full[..end].to_string(), full[end..].trim_start_matches('.').to_string()))
    }

    fn overview(&self, module: &str) -> (bool, String, Value) {
        let mut out = String::new();
        let file = self.names.file(self.db, module);
        let path = file.map(|f| f.path(self.db).as_str().to_string()).unwrap_or_default();
        let is_init = path.rsplit(['/', '\\']).next().is_some_and(|n| n.starts_with("__init__."));
        let mut entries = Vec::new();
        let mut inner = Vec::new();
        for name in self.given(module, is_init) {
            match self.entry(module, &name) {
                Some(e) => entries.push(e),
                None if self.names.is_module(self.db, &format!("{module}.{name}")) => {}
                None => entries.push(Entry { head: name.clone(), about: String::new(), name }),
            }
        }
        if is_init {
            inner = modules_in(&path);
        }
        if let Some(f) = file {
            let about = summary(Source::new(self.db, f).body());
            out += &format!("{module}{}\n", if about.is_empty() { String::new() } else { format!(": {about}") });
        }
        for e in &entries {
            out += &format!("  {}{}\n", e.head, if e.about.is_empty() { String::new() } else { format!("\n      {}", e.about) });
        }
        if entries.is_empty() {
            out += "  It offers no names of its own.\n";
        }
        if !inner.is_empty() {
            out += &format!("Modules: {}\n", inner.join(", "));
        }
        let list: Vec<Value> = entries.iter().map(|e| json!({"name": e.name, "declaration": e.head, "about": e.about})).collect();
        (true, out, json!({"module": module, "names": list, "modules": inner}))
    }

    fn given(&self, module: &str, is_init: bool) -> Vec<String> {
        let Some(known) = self.names.module(self.db, module) else { return vec![] };
        let mut all = known.given(is_init);
        // `from .models import *`.
        if !all.is_empty() && crate::names::offered(Source::new(self.db, self.names.file(self.db, module).expect("it was read")).body()).is_some() {
            return all;
        }
        let top = module.split('.').next().unwrap_or("");
        for (star, _) in known.stars.iter().filter(|(s, _)| s != module && s.split('.').next() == Some(top)) {
            all.extend(self.given(star, false));
        }
        all.sort();
        all.dedup();
        all
    }

    fn entry(&self, module: &str, name: &str) -> Option<Entry> {
        let (from, path) = self.split(&self.names.origin(self.db, module, name))?;
        let s = Source::new(self.db, self.names.file(self.db, &from)?);
        let found = defined(s.body(), &path);
        let first = *found.first()?;
        let about = match first {
            Stmt::FunctionDef(f) => summary(&f.body),
            Stmt::ClassDef(c) => summary(&c.body),
            _ => String::new(),
        };
        let mut head = head(&s, first);
        if first.is_function_def_stmt() && found.len() > 1 {
            head += &format!("  (one of {})", found.len());
        }
        if path != name {
            head += &format!("  (as `{name}`)");
        }
        Some(Entry { name: name.to_string(), head, about })
    }

    /// All that is written about one name, without the code of functions.
    fn whole(&self, module: &str, wanted: &str) -> Result<(String, String), String> {
        let missing = || format!("`{module}` offers no `{wanted}`");
        let (name, member) = wanted.split_once('.').unwrap_or((wanted, ""));
        let (from, path) = self.split(&self.names.origin(self.db, module, name)).ok_or_else(missing)?;
        if path.is_empty() {
            let (_, text, _) = self.overview(&from);
            return Ok((text, from));
        }
        let file = self.names.file(self.db, &from).ok_or_else(missing)?;
        let s = Source::new(self.db, file);
        let found = defined(s.body(), &path);
        let first = *found.first().ok_or_else(missing)?;
        let place = |s: &Source, b: &Stmt| format!("{}:{}", s.file.path(self.db).as_str(), text::line(self.db, s.file, b.start()));
        if member.is_empty() {
            let mut out: Vec<String> = Vec::new();
            for b in &found {
                out.push(self.declared(&s, b));
            }
            if let Stmt::ClassDef(c) = first {
                out.push(self.members(&from, &s, c));
            }
            return Ok((out.join("\n"), place(&s, first)));
        }
        let Stmt::ClassDef(c) = first else { return Err(missing()) };
        for (_, s, c) in self.with_bases(&from, &s, c) {
            let s = Source::new(self.db, s);
            let Some(Stmt::ClassDef(c)) = defined(s.body(), &c).first().copied() else { continue };
            let found = defined(&c.body, member);
            if let Some(first) = found.first() {
                let text: Vec<String> = found.iter().map(|b| self.declared(&s, b)).collect();
                return Ok((text.join("\n"), place(&s, first)));
            }
        }
        Err(missing())
    }

    /// Decorators, declaration and docstring as they are written.
    fn declared(&self, s: &Source, b: &Stmt) -> String {
        let (body, end) = match b {
            Stmt::FunctionDef(f) => (&f.body, f.returns.as_ref().map_or(f.parameters.end(), |r| r.end())),
            Stmt::ClassDef(c) => (&c.body, c.arguments.as_ref().map_or(c.name.end(), |a| a.end())),
            b => return s.str(b.range()).to_string(),
        };
        let mut out = format!("{}:", s.str(TextRange::new(b.start(), end)));
        if let Some(doc) = body.first().filter(|b| is_docstring(b)) {
            out += &format!("\n    {}", s.str(doc.range()));
        }
        out
    }

    /// The classes that it inherits from, itself first: module, file and name.
    fn with_bases(&self, module: &str, s: &Source, c: &ast::StmtClassDef) -> Vec<(String, ruff_db::files::File, String)> {
        let mut out = vec![(module.to_string(), s.file, c.name.to_string())];
        let mut at = 0;
        while let Some((module, file, name)) = out.get(at).cloned().filter(|_| at < 40) {
            at += 1;
            let s = Source::new(self.db, file);
            let Some(Stmt::ClassDef(c)) = defined(s.body(), &name).first().copied() else { continue };
            for base in c.bases() {
                let base = if let Expr::Subscript(x) = base { &*x.value } else { base };
                let path = s.str(base.range()).to_string();
                let Some((from, path)) = self.split(&self.names.origin(self.db, &module, &path)) else { continue };
                if let Some(f) = self.names.file(self.db, &from)
                    && !path.is_empty()
                    && !out.iter().any(|(_, g, n)| *g == f && *n == path)
                {
                    out.push((from, f, path));
                }
            }
        }
        out
    }

    fn members(&self, module: &str, s: &Source, c: &ast::StmtClassDef) -> String {
        let mut out = String::new();
        let mut seen: FxHashSet<String> = FxHashSet::default();
        for (n, (_, file, name)) in self.with_bases(module, s, c).into_iter().enumerate() {
            let s = Source::new(self.db, file);
            let Some(Stmt::ClassDef(c)) = defined(s.body(), &name).first().copied() else { continue };
            let mut lines = String::new();
            for (member, _) in scopes::bound(&c.body) {
                let is_shown = !member.starts_with('_') || n == 0 && matches!(member.as_str(), "__init__" | "__call__" | "__enter__" | "__iter__" | "__getitem__" | "__len__");
                if !is_shown || !seen.insert(member.clone()) {
                    continue;
                }
                if let Some(b) = defined(&c.body, &member).first() {
                    lines += &format!("    {}\n", head(&s, b));
                }
            }
            if !lines.is_empty() {
                out += &if n == 0 { lines } else { format!("  from {name}:\n{lines}") };
            }
        }
        out
    }
}

/// The public modules beside an `__init__.py`.
fn modules_in(init: &str) -> Vec<String> {
    let Some(folder) = SystemPath::new(init).parent() else { return vec![] };
    let mut out: Vec<String> = std::fs::read_dir(folder.as_std_path()).into_iter().flatten().flatten().filter_map(|e| {
        let name = e.file_name().into_string().ok()?;
        let is_package = e.path().join("__init__.py").exists();
        let bare = if is_package { name.as_str() } else { name.strip_suffix(".py").or_else(|| name.strip_suffix(".pyi"))? };
        (!bare.starts_with('_')).then(|| bare.to_string())
    }).collect();
    out.sort();
    out.dedup();
    out
}
