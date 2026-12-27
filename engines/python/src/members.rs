//! Moves members up and down between classes, and deletes what nothing uses.

use crate::actions::Offer;
use crate::extract::{self, Selected, does, indent_of};
use crate::imports::{Edits, ProjectFiles, Source, is_docstring};
use crate::inline::{whole_lines, without_function, without_import};
use crate::moving::{self, Change, is_init, module_at};
use crate::signature::{self, Place, decorators};
use crate::{certain, cycles, imports, relocate, scopes, text};
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_python_ast::find_node::covering_node;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Stmt, visitor};
use ruff_python_stdlib::builtins::is_python_builtin;
use ruff_python_stdlib::identifiers::is_identifier;
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::FxHashSet;
use ty_project::{ProjectDatabase, SemanticDb as _};

pub const UP: &str = "pull up";
pub const DOWN: &str = "push down";
pub const SUPERCLASS: &str = "extract superclass";
pub const PROTOCOL: &str = "extract protocol";
pub const DELETE: &str = "safe delete";

/// Members of one class whose names are selected.
pub struct Members<'a> {
    pub class: &'a ast::StmtClassDef,
    pub all: Vec<&'a Stmt>,
}

fn name_of(s: &Stmt) -> Option<(&str, TextRange)> {
    match s {
        Stmt::FunctionDef(f) => Some((f.name.as_str(), f.name.range())),
        Stmt::Assign(a) => match a.targets.as_slice() {
            [Expr::Name(n)] => Some((n.id.as_str(), n.range())),
            _ => None,
        },
        Stmt::AnnAssign(a) => a.target.as_name_expr().map(|n| (n.id.as_str(), n.range())),
        _ => None,
    }
}

impl<'a> Members<'a> {
    fn names(&self) -> Vec<&'a str> {
        let mut all: Vec<&str> = self.all.iter().filter_map(|m| Some(name_of(m)?.0)).collect();
        all.dedup();
        all
    }

    fn shown(&self) -> String {
        self.names().iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
    }
}

pub fn members<'a>(s: &'a Source, range: TextRange) -> Option<Members<'a>> {
    let node = covering_node(s.parsed.syntax().into(), TextRange::empty(range.start()));
    let class = node.ancestors().find_map(|n| match n {
        AnyNodeRef::StmtClassDef(c) if c.body.first().is_some_and(|b| s.line_start(b.start()) <= range.start()) => Some(c),
        _ => None,
    })?;
    let names: FxHashSet<&str> = class.body.iter().filter_map(name_of).filter(|(_, at)| range.contains_range(*at) || at.contains_range(range)).map(|(n, _)| n).collect();
    let all: Vec<&Stmt> = class.body.iter().filter(|b| name_of(b).is_some_and(|(n, _)| names.contains(n))).collect();
    (!all.is_empty()).then_some(Members { class, all })
}

pub fn class_at<'a>(s: &'a Source, at: TextRange) -> Option<&'a ast::StmtClassDef> {
    covering_node(s.parsed.syntax().into(), at).ancestors().find_map(|n| match n {
        AnyNodeRef::StmtClassDef(c) if c.name.range().contains_range(at) => Some(c),
        _ => None,
    })
}

fn place(i: ty_ide::TypeHierarchyItem) -> (String, Place) {
    (i.name.to_string(), Place { file: i.file, name: i.selection_range })
}

pub fn above(db: &ProjectDatabase, c: &Place) -> Vec<(String, Place)> {
    ty_ide::type_hierarchy_supertypes(db, db.program_file(c.file), c.name.start()).into_iter().map(place).filter(|(n, _)| n != "object").collect()
}

pub fn below(db: &ProjectDatabase, c: &Place) -> Vec<(String, Place)> {
    // ty would look at every class of the project, for each class anew.
    let name = source_text(db, c.file).as_str()[c.name].to_string();
    let mut files: Vec<(File, Vec<String>)> = Vec::new();
    for (file, class) in certain::named_as_base(db, &name) {
        match files.last_mut().filter(|(f, _)| *f == file) {
            Some((_, all)) => all.push(class),
            None => files.push((file, vec![class])),
        }
    }
    struct Finder<'a>(&'a [String], Vec<(String, TextRange)>);
    impl<'n> SourceOrderVisitor<'n> for Finder<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
            if let AnyNodeRef::StmtClassDef(c) = node
                && self.0.iter().any(|n| *n == *c.name)
            {
                self.1.push((c.name.to_string(), c.name.range()));
            }
            TraversalSignal::Traverse
        }
    }
    let found = imports::in_each(db, files.iter().map(|(f, _)| *f).collect(), |db, file| {
        let s = Source::new(db, file);
        let mut f = Finder(files.iter().find(|(f, _)| *f == file).map_or(&[], |(_, names)| names), vec![]);
        s.body().iter().for_each(|b| f.visit_stmt(b));
        let all = f.1.into_iter().map(|(n, r)| (n, Place { file, name: r }));
        all.filter(|(_, p)| above(db, p).iter().any(|(_, a)| a.file == c.file && a.name == c.name)).collect::<Vec<_>>()
    });
    found.into_iter().flatten().collect()
}

pub fn is_ours(db: &ProjectDatabase, file: File) -> bool {
    text::disk_path(db, file).is_some_and(text::is_code) && ty_project::Db::project(db).files(db).contains(file)
}

/// Every name that the class itself gives its objects.
pub fn given(c: &ast::StmtClassDef) -> FxHashSet<String> {
    struct Finder(FxHashSet<String>);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::ExprAttribute(a) = node
                && a.ctx.is_store()
                && matches!(&*a.value, Expr::Name(n) if n.id == "self" || n.id == "cls")
            {
                self.0.insert(a.attr.to_string());
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(scopes::bound(&c.body).into_iter().map(|(n, _)| n).collect());
    c.body.iter().for_each(|b| f.visit_stmt(b));
    f.0
}

pub fn given_with_bases(db: &ProjectDatabase, start: &Place) -> FxHashSet<String> {
    let (mut out, mut work, mut seen) = (FxHashSet::default(), vec![start.clone()], vec![]);
    while let Some(c) = work.pop() {
        if seen.contains(&(c.file, c.name)) {
            continue;
        }
        seen.push((c.file, c.name));
        let s = Source::new(db, c.file);
        if let Some(class) = class_at(&s, c.name) {
            out.extend(given(class));
        }
        work.extend(above(db, &c).into_iter().map(|(_, p)| p));
    }
    out
}

/// What the members read from their object.
fn read_from_self(all: &[&Stmt]) -> Vec<(String, TextRange)> {
    struct Finder(Vec<(String, TextRange)>);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::ExprAttribute(a) = node
                && matches!(&*a.value, Expr::Name(n) if n.id == "self" || n.id == "cls")
            {
                self.0.push((a.attr.to_string(), a.attr.range()));
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(vec![]);
    all.iter().for_each(|b| f.visit_stmt(b));
    f.0
}

/// Whether a member only says what subclasses have to give.
fn is_abstract(s: &Stmt) -> bool {
    match s {
        Stmt::FunctionDef(f) => {
            let is_empty = f.body.iter().all(|b| match b {
                Stmt::Pass(_) => true,
                Stmt::Expr(e) => e.value.is_ellipsis_literal_expr() || e.value.is_string_literal_expr(),
                Stmt::Raise(r) => r.exc.as_ref().is_some_and(|e| matches!(&**e, Expr::Name(n) if n.id == "NotImplementedError") || matches!(&**e, Expr::Call(c) if matches!(&*c.func, Expr::Name(n) if n.id == "NotImplementedError"))),
                _ => false,
            });
            is_empty || decorators(f).any(|(n, _)| n == "abstractmethod")
        }
        Stmt::AnnAssign(a) => a.value.is_none(),
        _ => false,
    }
}

pub fn offers(db: &ProjectDatabase, file: File, range: TextRange) -> Vec<Offer> {
    let mut out = Vec::new();
    if !is_ours(db, file) {
        return out;
    }
    let s = Source::new(db, file);
    let mut offer = |what: &'static str, title: String, kind: &'static str, new_name: Option<String>, refused: Option<String>| out.push(Offer { what, title, kind, new_name, refused });
    if let Some(m) = members(&s, range) {
        let own = Place { file, name: m.class.name.range() };
        let list = m.shown();
        let up: Vec<(String, Place)> = above(db, &own).into_iter().filter(|(_, p)| is_ours(db, p.file)).collect();
        if let [(name, _)] = up.as_slice() {
            offer(UP, format!("Pull {list} up into `{name}`"), "refactor.move.up", None, None);
        } else if let Some((first, _)) = up.first() {
            let all: Vec<&str> = up.iter().map(|(n, _)| n.as_str()).collect();
            offer(UP, format!("Pull {list} up into a class: {}", all.join(" or ")), "refactor.move.up", Some(first.clone()), None);
        }
        if below(db, &own).iter().any(|(_, p)| is_ours(db, p.file)) {
            offer(DOWN, format!("Push {list} down into the subclasses"), "refactor.move.down", None, None);
        }
        offer(SUPERCLASS, format!("Extract a superclass with {list}"), "refactor.extract.superclass", Some(format!("Base{}", m.class.name)), None);
        if m.all.iter().all(|b| b.is_function_def_stmt()) {
            offer(PROTOCOL, format!("Extract a protocol with {list}"), "refactor.extract.protocol", Some(format!("Supports{}", camel(m.names()[0]))), None);
        }
    }
    if let Some((name, _)) = defined_at(&s, range) {
        // The search for a name that is everywhere takes seconds.
        let is_rare = db.project_files().filter(|f| text::has_word(source_text(db, *f).as_str(), &name)).nth(100).is_none();
        let refused = if is_rare { delete(db, &s, range).err() } else { None };
        // A library that gets the object may call its methods.
        let is_open = !name.starts_with('_') && members(&s, range).is_some();
        let which = match (is_rare, is_open) {
            (true, true) => "which nothing in the project uses",
            (true, false) => "which nothing uses",
            (false, _) => "if nothing uses it",
        };
        offer(DELETE, format!("Delete `{name}`, {which}"), "refactor.delete", None, refused);
    }
    out
}

fn camel(name: &str) -> String {
    name.split('_').filter(|p| !p.is_empty()).map(|p| p[..1].to_uppercase() + &p[1..]).collect()
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange, what: &str, name: &str) -> Result<Change, String> {
    let s = Source::new(db, file);
    if what == DELETE {
        return delete(db, &s, range);
    }
    let m = members(&s, range).ok_or("no member of a class is selected")?;
    for b in &m.all {
        refuse_bound(&s, b, matches!(what, UP | DOWN))?;
    }
    match what {
        UP => pull_up(db, &s, &m, name),
        DOWN => push_down(db, &s, &m),
        SUPERCLASS => superclass(db, &s, &m, name),
        _ => protocol(db, &s, &m, name),
    }
}

/// Code that only works in the class where it stands.
pub fn refuse_bound(s: &Source, b: &Stmt, changes_super: bool) -> Result<(), String> {
    let Stmt::FunctionDef(f) = b else { return Ok(()) };
    if changes_super && (does(&Selected::Statements(&f.body)).needs_class || s.str(f.range()).contains("super(")) {
        return Err(format!("{}: it calls `super()`, which would mean another class", s.place(f.name.start())));
    }
    if let Some((n, at)) = read_from_self(&[b]).iter().find(|(n, _)| n.starts_with("__") && !n.ends_with("__")) {
        return Err(format!("{}: `{n}` is private to the class", s.place(at.start())));
    }
    if f.name.starts_with("__") && !f.name.ends_with("__") {
        return Err(format!("{}: `{}` is private to the class", s.place(f.name.start()), f.name));
    }
    Ok(())
}

/// The lines of each member, the text of all with one depth of indentation taken off, and what is left to delete.
pub struct Cut {
    /// Without the indentation of the class body.
    code: String,
    pub regions: Vec<TextRange>,
}

pub fn cut(s: &Source, m: &Members) -> Result<Cut, String> {
    // What the class reads itself while it is made, such as `tag = to_json`.
    let names = m.names();
    let stays: Vec<Stmt> = m.class.body.iter().filter(|b| !m.all.iter().any(|x| x.range() == b.range())).cloned().collect();
    let deleted = stays.iter().filter_map(|b| b.as_delete_stmt()).flat_map(|d| &d.targets).filter_map(|t| t.as_name_expr()).map(|n| (n.id.to_string(), n.start()));
    // In a class, names above it are looked up as they come, so what it binds further down is free here too.
    let read = stays.iter().filter(|b| !b.is_delete_stmt()).flat_map(|b| scopes::free(std::slice::from_ref(b), s.text.as_str())).filter(|f| !f.is_late).map(|f| (f.name, f.range.start()));
    if let Some((n, at)) = read.chain(deleted).find(|(n, _)| names.contains(&n.as_str())) {
        return Err(format!("{}: the class itself uses `{n}` there", s.place(at)));
    }
    let mut regions: Vec<TextRange> = Vec::new();
    let mut code = String::new();
    for b in &m.all {
        let before = m.class.body.iter().rev().find(|x| x.end() <= b.start());
        let lines = whole_lines(s, b, before)?;
        let indent = indent_of(s, b.start()).unwrap_or("");
        if !code.is_empty() {
            code.push_str(if b.is_function_def_stmt() { "\n" } else { "" });
        }
        let start = lines.start() + text::size(indent.len());
        code.push_str(extract::shifted(s, TextRange::new(start, lines.end()), indent, "").trim_end());
        code.push('\n');
        regions.push(lines);
    }
    Ok(Cut { code, regions })
}

/// Takes the members out of their class.
pub fn without(s: &Source, m: &Members, regions: &[TextRange]) -> Edits {
    let stays = m.class.body.iter().filter(|b| !m.all.iter().any(|x| x.range() == b.range())).count();
    let mut out: Edits = Vec::new();
    let last = m.class.body.last().map(|b| b.range());
    for (b, r) in m.all.iter().zip(regions) {
        let mut range = relocate::without_gap(s, *r);
        if last == Some(b.range()) || m.class.body.iter().filter(|x| x.start() > b.start()).all(|x| m.all.iter().any(|y| y.range() == x.range())) {
            // The gap above goes, the one below the class stays.
            let floor = m.class.body.iter().rev().find(|x| x.end() <= b.start()).map_or(m.class.body[0].start(), |x| s.line_end(x.end()));
            let head = s.str(TextRange::new(floor.min(r.start()), r.start()));
            let empty = head.len() - head.trim_end_matches([' ', '\t', '\n']).len();
            range = TextRange::new(r.start() - text::size(empty), r.end());
        }
        out.push((range, String::new()));
    }
    if stays == 0
        && let Some((first, _)) = out.first().cloned()
    {
        let indent = m.all.first().and_then(|b| indent_of(s, b.start())).unwrap_or("    ");
        out[0] = (first, format!("{indent}pass\n"));
    }
    out
}

fn indented(code: &str, indent: &str) -> String {
    // Long strings were left as they are, so only lines that belong to the code get depth.
    let parsed = ruff_python_parser::parse_module(code);
    let long: Vec<TextRange> = parsed.map(|p| {
        p.tokens().iter().filter(|t| matches!(t.kind(), ast::token::TokenKind::String | ast::token::TokenKind::FStringMiddle)).map(|t| t.range()).filter(|r| code[*r].contains('\n')).collect()
    }).unwrap_or_default();
    let (mut out, mut at) = (String::new(), TextSize::new(0));
    for line in code.split_inclusive('\n') {
        let is_text = long.iter().any(|r| r.start() < at && at < r.end());
        if !line.trim().is_empty() && !is_text {
            out.push_str(indent);
        }
        out.push_str(line);
        at += text::size(line.len());
    }
    out
}

/// Puts members at the end of a class, in place of members that only stood for them.
pub fn put_in(t: &Source, class: &ast::StmtClassDef, code: &str, names: &[&str]) -> Result<Edits, String> {
    let mut edits: Edits = Vec::new();
    let last = class.body.last().ok_or("the class has no body")?;
    let Some(indent) = indent_of(t, class.body[0].start()) else {
        // `class A: ...`
        let head = TextRange::new(class.body[0].start(), last.end());
        let home = indent_of(t, class.start()).unwrap_or("");
        let depth = format!("{home}{}", extract::unit(t));
        return Ok(vec![(head, format!("\n{}", indented(code, &depth).trim_end()))]);
    };
    let mut is_empty = true;
    for b in &class.body {
        match name_of(b) {
            Some((n, at)) if names.contains(&n) => {
                if !is_abstract(b) {
                    return Err(format!("{}: `{}` has a `{n}` already", t.place(at.start()), class.name));
                }
                let before = class.body.iter().rev().find(|x| x.end() <= b.start());
                edits.push((relocate::without_gap(t, whole_lines(t, b, before)?), String::new()));
            }
            None if matches!(b, Stmt::Pass(_)) || matches!(b, Stmt::Expr(e) if e.value.is_ellipsis_literal_expr()) => {
                edits.push((TextRange::new(t.line_start(b.start()), t.line_end(b.end())), String::new()));
            }
            _ => is_empty = is_empty && is_docstring(b),
        }
    }
    let end = t.line_end(last.end());
    let has_break = t.str(TextRange::new(last.end(), end)).ends_with('\n');
    let is_first = is_empty && !class.body.iter().any(is_docstring);
    let is_small = !code.trim_start().starts_with(['d', '@', 'a', '#']) || code.lines().all(|l| !l.starts_with("def ") && !l.starts_with("async "));
    let gap = if is_first || is_small && !matches!(last, Stmt::FunctionDef(_)) { "" } else { "\n" };
    let new = format!("{}{gap}{}", if has_break { "" } else { "\n" }, indented(code, indent));
    // An edit that takes the last member away ends in the same place.
    match edits.iter_mut().find(|(r, _)| r.end() >= end) {
        Some((r, old)) => {
            *r = TextRange::new(r.start(), end);
            *old = new.trim_start_matches('\n').to_string();
        }
        None => edits.push((TextRange::empty(end), new)),
    }
    Ok(edits)
}

pub fn module(db: &ProjectDatabase, s: &Source) -> (String, bool) {
    let roots = moving::roots(db, s.file);
    text::disk_path(db, s.file).and_then(|p| Some((module_at(&roots, p)?, is_init(p)))).unwrap_or_default()
}

/// The code as another module can have it: `from .x import y` in a function means something else there.
fn for_module(db: &ProjectDatabase, s: &Source, m: &Members, t: &Source, code: &str) -> String {
    struct Finder<'a>(Vec<&'a ast::StmtImportFrom>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::StmtImportFrom(i) = node
                && i.level > 0
            {
                self.0.push(i);
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(vec![]);
    m.all.iter().for_each(|b| f.visit_stmt(b));
    let ((from, from_init), (to, to_init)) = (module(db, s), module(db, t));
    let (old, new) = (imports::package_of(&from, from_init), imports::package_of(&to, to_init));
    if old == new {
        return code.to_string();
    }
    let mut out = code.to_string();
    for i in f.0 {
        let Some(target) = imports::absolute(i.level, i.module.as_ref().map(|m| m.as_str()), old) else { continue };
        let end = i.module.as_ref().map_or(i.start() + TextSize::new(5 + i.level), |m| m.end());
        let head = s.str(TextRange::new(i.start(), end));
        out = out.replace(&format!("{head} import"), &format!("from {} import", imports::written(true, &target, new)));
    }
    out
}

/// The imports that the members need in another file.
pub fn needed(db: &ProjectDatabase, s: &Source, m: &Members, t: &Source) -> Result<Edits, String> {
    if s.file == t.file {
        return Ok(vec![]);
    }
    let body: Vec<Stmt> = m.all.iter().map(|b| (*b).clone()).collect();
    let known: FxHashSet<String> = scopes::bound(s.body()).into_iter().map(|(n, _)| n).collect();
    let mut names: Vec<String> = Vec::new();
    for f in scopes::free(&body, s.text.as_str()) {
        if known.contains(&f.name) && !names.contains(&f.name) {
            names.push(f.name);
        } else if !known.contains(&f.name) && !is_python_builtin(&f.name, 14, false) && f.name != "__name__" {
            return Err(format!("{}: `{}` only exists there", s.place(f.range.start()), f.name));
        }
    }
    let ((from, from_init), (to, to_init)) = (module(db, s), module(db, t));
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    relocate::bring((s, &from, from_init), (t, &to, to_init), &names)
}

/// Names of the module that the members read while the class is made have to exist above the other class.
fn refuse_early(s: &Source, m: &Members, t: &Source, class: &ast::StmtClassDef) -> Result<(), String> {
    if s.file != t.file {
        return Ok(());
    }
    let body: Vec<Stmt> = m.all.iter().map(|b| (*b).clone()).collect();
    let top = t.body().iter().position(|b| b.range().contains_range(class.name.range())).unwrap_or(0);
    let later: FxHashSet<String> = scopes::bound(&t.body()[top..]).into_iter().map(|(n, _)| n).collect();
    let before: FxHashSet<String> = scopes::bound(&t.body()[..top]).into_iter().map(|(n, _)| n).collect();
    match scopes::free(&body, s.text.as_str()).into_iter().find(|f| !f.is_late && !f.is_type && later.contains(&f.name) && !before.contains(&f.name)) {
        Some(f) => Err(format!("{}: `{}` is defined below `{}`", s.place(f.range.start()), f.name, class.name)),
        None => Ok(()),
    }
}

pub fn checked(db: &ProjectDatabase, file: File, change: Change) -> Result<Change, String> {
    let roots = moving::roots(db, file);
    let name = |p: &ruff_db::system::SystemPath| module_at(&roots, p);
    match cycles::new_failure(db, &change, &name, &name) {
        Some(why) => Err(why),
        None => Ok(change),
    }
}

fn pull_up(db: &ProjectDatabase, s: &Source, m: &Members, to: &str) -> Result<Change, String> {
    let own = Place { file: s.file, name: m.class.name.range() };
    let up: Vec<(String, Place)> = above(db, &own).into_iter().filter(|(_, p)| is_ours(db, p.file)).collect();
    let (title, base) = up.iter().find(|(n, _)| to.is_empty() || n == to).ok_or_else(|| format!("`{}` has no base class `{to}` in the project", m.class.name))?;
    let names = m.names();
    let has = given_with_bases(db, base);
    let mine = given(m.class);
    for (n, at) in read_from_self(&m.all) {
        if !names.contains(&n.as_str()) && !has.contains(&n) && !n.starts_with("__") {
            let owner = if mine.contains(&n) { m.class.name.as_str() } else { "a subclass" };
            return Err(format!("{}: `self.{n}` belongs to `{owner}`, and `{title}` has none; pull it up too", s.place(at.start())));
        }
    }
    let t = Source::new(db, base.file);
    let class = class_at(&t, base.name).ok_or("the base class is not found")?;
    refuse_early(s, m, &t, class)?;
    let cut = cut(s, m)?;
    let mut change = Change::default();
    change.add(db, t.file, put_in(&t, class, &for_module(db, s, m, &t, &cut.code), &names)?);
    change.add(db, t.file, needed(db, s, m, &t)?);
    change.add(db, s.file, without(s, m, &cut.regions));
    checked(db, s.file, change)
}

fn push_down(db: &ProjectDatabase, s: &Source, m: &Members) -> Result<Change, String> {
    let own = Place { file: s.file, name: m.class.name.range() };
    let subclasses = below(db, &own);
    if let Some((n, _)) = subclasses.iter().find(|(_, p)| !is_ours(db, p.file)) {
        return Err(format!("`{n}`, a subclass, is not part of the project"));
    }
    let names = m.names();
    // What still uses them on the class itself.
    for (n, at) in m.all.iter().filter_map(|b| name_of(b)) {
        let mut known = FxHashSet::default();
        for r in ty_ide::find_references(db, db.program_file(s.file), at.start(), false).into_iter().flatten() {
            known.insert((r.file(), r.range()));
            let u = Source::new(db, r.file());
            let node = covering_node(u.parsed.syntax().into(), r.range());
            let is_moved = r.file() == s.file && m.all.iter().any(|b| b.range().contains_range(r.range()));
            if is_moved {
                continue;
            }
            let value = node.ancestors().find_map(|x| match x {
                AnyNodeRef::ExprAttribute(a) if a.attr.range() == r.range() => Some(&*a.value),
                _ => None,
            });
            let on = value.and_then(|v| ty_ide::prepare_type_hierarchy(db, db.program_file(r.file()), v.range().end() - TextSize::new(1)));
            // `self` in the code of a class.
            let around = node.ancestors().find_map(|x| match x {
                AnyNodeRef::StmtClassDef(c) => Some(c.name.range()),
                _ => None,
            });
            let is_own = value.is_some_and(|v| matches!(v, Expr::Name(n) if n.id == "self" || n.id == "cls")) && around.is_some_and(|a| subclasses.iter().any(|(_, p)| p.file == r.file() && p.name == a));
            let is_below = is_own || on.is_some_and(|o| subclasses.iter().any(|(_, p)| p.file == o.file && p.name == o.selection_range));
            let is_super = value.is_some_and(|v| u.str(v.range()).starts_with("super("));
            if !is_below || is_super {
                return Err(format!("{}: `{n}` is used on `{}` itself", u.place(r.range().start()), m.class.name));
            }
        }
        if let Some(place) = signature::unknown_receivers(db, n, &known).first() {
            return Err(format!("{place}: this may use it, but the type before `.{n}` is unknown"));
        }
    }
    let cut = cut(s, m)?;
    let mut change = Change::default();
    for (_, p) in &subclasses {
        let t = Source::new(db, p.file);
        let class = class_at(&t, p.name).ok_or("a subclass is not found")?;
        let has: Vec<String> = scopes::bound(&class.body).into_iter().map(|(n, _)| n).filter(|n| names.contains(&n.as_str())).collect();
        if has.len() == names.len() {
            continue;
        }
        if let Some(n) = has.first() {
            return Err(format!("{}: `{}` has its own `{n}`, but not the others; push them down one by one", t.place(class.name.start()), class.name));
        }
        change.add(db, p.file, put_in(&t, class, &for_module(db, s, m, &t, &cut.code), &[])?);
        change.add(db, p.file, needed(db, s, m, &t)?);
    }
    change.add(db, s.file, without(s, m, &cut.regions));
    checked(db, s.file, change)
}

/// `super().name` in what stays, which would find the new class first.
fn super_reads(members: &[&Stmt], names: &[&str]) -> Option<TextRange> {
    struct Find<'a>(&'a [&'a str], Option<TextRange>);
    impl<'a> visitor::Visitor<'a> for Find<'_> {
        fn visit_expr(&mut self, e: &'a Expr) {
            if let Expr::Attribute(a) = e
                && self.0.contains(&a.attr.as_str())
                && a.value.as_call_expr().is_some_and(|c| c.func.as_name_expr().is_some_and(|n| n.id == "super"))
            {
                self.1 = self.1.or(Some(a.range()));
            }
            visitor::walk_expr(self, e);
        }
    }
    let mut find = Find(names, None);
    members.iter().for_each(|b| visitor::Visitor::visit_stmt(&mut find, b));
    find.1
}

/// The calls of `super(Class, …)`.
fn supers_of(members: &[&Stmt], class: &str) -> Vec<TextRange> {
    struct Find<'a>(&'a str, Vec<TextRange>);
    impl<'a> visitor::Visitor<'a> for Find<'_> {
        fn visit_expr(&mut self, e: &'a Expr) {
            if let Expr::Call(c) = e
                && c.func.as_name_expr().is_some_and(|n| n.id == "super")
                && c.arguments.args.first().and_then(|a| a.as_name_expr()).is_some_and(|n| n.id == self.0)
            {
                self.1.push(c.range());
            }
            visitor::walk_expr(self, e);
        }
    }
    let mut find = Find(class, Vec::new());
    members.iter().for_each(|b| visitor::Visitor::visit_stmt(&mut find, b));
    find.1
}

fn superclass(db: &ProjectDatabase, s: &Source, m: &Members, name: &str) -> Result<Change, String> {
    refuse_class_name(s, name)?;
    let class = m.class;
    if let Some(d) = class.decorator_list.first() {
        return Err(format!("{}: `{}` looks at the members of the class", s.place(d.start()), s.str(d.range())));
    }
    if class.type_params.is_some() {
        return Err("the class has type parameters".to_string());
    }
    let names = m.names();
    let mine = given(class);
    if let Some((n, at)) = read_from_self(&m.all).into_iter().find(|(n, _)| mine.contains(n) && !names.contains(&n.as_str())) {
        return Err(format!("{}: `self.{n}` would stay in `{}`; select it too", s.place(at.start()), class.name));
    }
    let home = indent_of(s, class.start()).ok_or("the class shares its line with other code")?;
    let stays: Vec<&Stmt> = class.body.iter().filter(|b| !m.all.iter().any(|x| x.range() == b.range())).collect();
    if let Some(at) = super_reads(&stays, &names) {
        return Err(format!("{}: `{}` would find the new class", s.place(at.start()), s.str(at)));
    }
    let mut cut = cut(s, m)?;
    // `super(Own, self)` goes on from the class where it stands.
    let own = format!("super({},", class.name);
    let calls = supers_of(&m.all, &class.name);
    if let Some(odd) = calls.iter().find(|c| !s.str(**c).starts_with(&own)) {
        return Err(format!("{}: it calls `super()` of `{}`, which would mean another class", s.place(odd.start()), class.name));
    }
    if !calls.is_empty() {
        cut.code = cut.code.replace(&own, &format!("super({name},"));
    }
    let depth = format!("{home}{}", extract::unit(s));
    let bases = class.arguments.as_ref().map(|a| s.str(a.range()).to_string()).filter(|a| a != "()").unwrap_or_default();
    let new = format!("{home}class {name}{bases}:\n{}\n\n", indented(&cut.code, &depth));
    let before = extract::list_of(s, extract::innermost(s.body(), class.name.range()).ok_or("the class is not found")?).and_then(|l| l.iter().rev().find(|b| b.end() <= class.start()));
    let statement = extract::innermost(s.body(), class.name.range()).ok_or("the class is not found")?;
    let start = whole_lines(s, statement, before)?.start();
    let mut edits = without(s, m, &cut.regions);
    edits.push((TextRange::empty(start), new));
    edits.push(match &class.arguments {
        Some(a) => (a.range(), format!("({name})")),
        None => (TextRange::empty(class.name.end()), format!("({name})")),
    });
    let mut change = Change::default();
    change.add(db, s.file, edits);
    Ok(change)
}

fn refuse_class_name(s: &Source, name: &str) -> Result<(), String> {
    if !is_identifier(name) {
        return Err(format!("`{name}` is not a name"));
    }
    match scopes::bound(s.body()).iter().find(|(n, _)| n == name) {
        Some((_, at)) => Err(format!("{}: there is a `{name}` already", s.place(at.start()))),
        None => Ok(()),
    }
}

/// A `Protocol` with the methods, without their code.
fn protocol(db: &ProjectDatabase, s: &Source, m: &Members, name: &str) -> Result<Change, String> {
    refuse_class_name(s, name)?;
    let home = indent_of(s, m.class.start()).ok_or("the class shares its line with other code")?;
    if !home.is_empty() {
        return Err("the class is inside of other code".to_string());
    }
    let depth = extract::unit(s);
    let mut methods: Vec<String> = Vec::new();
    for b in &m.all {
        let Stmt::FunctionDef(f) = b else { continue };
        let kept: String = f.decorator_list.iter().map(|d| (d, s.str(d.range()))).filter(|(_, t)| matches!(*t, "@property" | "@classmethod" | "@staticmethod")).map(|(_, t)| format!("{depth}{t}\n")).collect();
        let parameters = extract::shifted(s, f.parameters.range(), &depth, "");
        let result = f.returns.as_ref().map(|r| format!(" -> {}", s.str(r.range()))).unwrap_or_default();
        methods.push(format!("{kept}{depth}{}def {}{parameters}{result}: ...\n", if f.is_async { "async " } else { "" }, f.name));
    }
    let statement = extract::innermost(s.body(), m.class.name.range()).ok_or("the class is not found")?;
    let before = s.body().iter().rev().find(|b| b.end() <= statement.start());
    let start = whole_lines(s, statement, before)?.start();
    let mut edits: Edits = Vec::new();
    let new = (TextRange::empty(start), format!("class {name}(Protocol):\n{}\n\n", methods.join("\n")));
    match scopes::bound(s.body()).iter().find(|(n, _)| n == "Protocol") {
        Some((_, at)) if s.str(*at) != "Protocol" => return Err(format!("{}: `Protocol` means something else", s.place(at.start()))),
        Some(_) => {}
        None => edits.push(imports::add_imports(s, &["from typing import Protocol".to_string()])),
    }
    edits.push(new);
    let mut change = Change::default();
    change.add(db, s.file, edits);
    Ok(change)
}

/// Strings that are a name and nothing else: `getattr(x, "name")`, `__all__`. One for each file.
pub fn quoted(db: &ProjectDatabase, name: &str) -> Vec<String> {
    let quoted = [format!("\"{name}\""), format!("'{name}'")];
    let place = |f: File| {
        let at = quoted.iter().find_map(|q| source_text(db, f).as_str().find(q.as_str()))?;
        Some(Source::new(db, f).place(text::size(at)))
    };
    db.project_files().filter_map(place).collect()
}

/// The function, method or class whose definition is selected by its name.
fn defined_at<'a>(s: &'a Source, range: TextRange) -> Option<(String, &'a Stmt)> {
    let at = signature::chosen(s, range);
    let statement = extract::innermost(s.body(), TextRange::empty(at.start()))?;
    let name = match statement {
        Stmt::FunctionDef(f) => &f.name,
        Stmt::ClassDef(c) => &c.name,
        _ => return None,
    };
    (name.range().contains_range(at) || at.contains_range(name.range()) && s.line_start(at.start()) == s.line_start(name.start())).then(|| (name.to_string(), statement))
}

fn delete(db: &ProjectDatabase, s: &Source, range: TextRange) -> Result<Change, String> {
    let (name, statement) = defined_at(s, range).ok_or("no function or class is defined here")?;
    let (at, own_decorators) = match statement {
        Stmt::FunctionDef(f) => (f.name.range(), &f.decorator_list),
        Stmt::ClassDef(c) => (c.name.range(), &c.decorator_list),
        _ => return Err("no function or class is defined here".to_string()),
    };
    if name.starts_with("__") && name.ends_with("__") {
        return Err(format!("Python calls `{name}` itself"));
    }
    let plain = ["staticmethod", "classmethod", "property", "cached_property", "abstractmethod", "override", "final", "cache", "lru_cache", "contextmanager", "dataclass", "total_ordering", "runtime_checkable"];
    if let Some(d) = own_decorators.iter().find(|d| !plain.iter().any(|p| s.str(d.range()).trim_start_matches('@').split('(').next().is_some_and(|n| n.rsplit('.').next() == Some(p)))) {
        return Err(format!("{}: `{}` may keep it for later", s.place(d.start()), s.str(d.range())));
    }
    let mut is_method = false;
    if let Stmt::FunctionDef(_) = statement
        && let Some(f) = signature::function_at(s.body(), at)
        && f.class.is_some()
    {
        is_method = true;
        if signature::family(db, s, &f)?.members.len() > 1 {
            return Err(format!("`{name}` overrides a method or is overridden, so it may be called by way of another class"));
        }
    }
    let mut known = FxHashSet::default();
    let mut change = Change::default();
    let mut places: Vec<String> = Vec::new();
    for r in ty_ide::find_references(db, db.program_file(s.file), at.start(), true).into_iter().flatten() {
        if !known.insert((r.file(), r.range())) || r.file() == s.file && statement.range().contains_range(r.range()) {
            continue;
        }
        let u = Source::new(db, r.file());
        let is_package = text::disk_path(db, r.file()).is_some_and(is_init);
        match without_import(&u, r.range(), &name) {
            Ok(e) if !is_package => change.add(db, r.file(), e),
            _ => places.push(u.place(r.range().start())),
        }
    }
    if places.is_empty() && is_method {
        places = signature::unknown_receivers(db, &name, &known);
    }
    if places.is_empty() {
        places = quoted(db, &name);
    }
    if !places.is_empty() {
        let more = if places.len() > 5 { format!(" and {} more", places.len() - 5) } else { String::new() };
        return Err(format!("it is used: {}{more}", places[..places.len().min(5)].join(", ")));
    }
    let edit = match statement {
        Stmt::FunctionDef(f) => without_function(s, f)?,
        Stmt::ClassDef(c) => {
            let list = extract::list_of(s, statement).unwrap_or(&[]);
            let before = list.iter().rev().find(|b| b.end() <= c.start());
            if list.len() == 1 { (c.range(), "pass".to_string()) } else { (relocate::without_gap(s, whole_lines(s, statement, before)?), String::new()) }
        }
        _ => return Err("no function or class is defined here".to_string()),
    };
    change.add(db, s.file, vec![edit]);
    Ok(change)
}
