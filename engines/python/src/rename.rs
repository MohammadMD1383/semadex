//! Renames. ty finds what refers to one definition; this adds what belongs to it besides: the methods
//! that override it, the parameters of pytest fixtures, docstrings. It refuses where the new name
//! would mean something else.

use crate::{docs, examples};
use crate::imports::{Edits, ProjectFiles, Source, in_each, is_docstring};
use crate::moving::Change;
use crate::names::Names;
use crate::signature::{self, Place, unknown_receivers};
use crate::{members, scopes, text};
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_python_ast::find_node::covering_node;
use ruff_python_ast::visitor::source_order::{self, SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Stmt};
use ruff_python_stdlib::identifiers::is_identifier;
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::FxHashSet;
use std::collections::{BTreeMap, BTreeSet};
use ty_ide::HasNavigationTargets as _;
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::HasType as _;
use ty_python_semantic::types::certainty;

/// All places that change, and what they are.
struct Rename<'a> {
    db: &'a ProjectDatabase,
    old: String,
    new: &'a str,
    found: FxHashSet<(File, TextRange)>,
    /// Classes that have the member.
    classes: Vec<Place>,
    /// Classes that get it from those.
    heirs: Vec<Place>,
    keys: Keys,
}

/// Which strings name a member as well.
#[derive(Clone, Copy, PartialEq)]
enum Keys {
    No,
    /// `Color["NAME"]`.
    OfTheClass,
    /// `t["name"]` of a `TypedDict`.
    OfObjects,
}

/// Python writes the name of the class before it.
fn is_private(name: &str) -> bool {
    name.starts_with("__") && !name.ends_with("__")
}

fn is_same(a: &Place, b: &Place) -> bool {
    a.file == b.file && a.name == b.name
}

pub fn done(db: &ProjectDatabase, file: File, at: TextSize, new: &str) -> Result<(Change, Option<String>), String> {
    let (file, at) = field_at(db, file, at).unwrap_or((file, at));
    if !is_identifier(new) {
        return Err(format!("`{new}` is not a name in Python"));
    }
    let own = ty_ide::can_rename(db, db.program_file(file), at).ok_or("this can't be renamed")?;
    let old = source_text(db, file).as_str()[own].trim_matches(['"', '\'']).to_string();
    if old == new {
        return Err(format!("it is called `{new}` already"));
    }
    if old.len() > 4 && old.starts_with("__") && old.ends_with("__") {
        return Err(format!("Python itself looks for `{old}`"));
    }
    let mut r = Rename { db, old, new, found: FxHashSet::default(), classes: vec![], heirs: vec![], keys: Keys::No };
    r.follow(file, at);
    r.siblings()?;
    r.exports();
    r.fixtures(file, at)?;
    r.hierarchy()?;
    r.strings();
    r.parameters()?;
    r.twins();
    r.siblings()?;
    r.refuse_conflicts()?;
    r.finish()
}

/// A scope around a place, the innermost first.
struct Around<'a> {
    node: AnyNodeRef<'a>,
    names: Vec<(String, TextRange)>,
    is_class: bool,
}

/// The scopes that the name at this place is looked up in.
fn scopes_around<'a>(s: &'a Source, at: TextRange) -> Vec<Around<'a>> {
    let within = |r: TextRange| r.contains_range(at);
    let parameters = |p: &ast::Parameters| -> Vec<(String, TextRange)> { p.iter().map(|p| (p.name().to_string(), p.name().range())).collect() };
    let mut out = Vec::new();
    for n in covering_node(s.parsed.syntax().into(), at).ancestors() {
        let (names, is_class) = match n {
            AnyNodeRef::StmtFunctionDef(f) => {
                let is_parameter = f.parameters.iter().any(|p| p.name().range() == at);
                if !is_parameter && !f.body.iter().any(|b| within(b.range())) {
                    continue;
                }
                let mut names = parameters(&f.parameters);
                names.extend(scopes::bound(&f.body));
                (names, false)
            }
            AnyNodeRef::ExprLambda(l) => {
                let Some(p) = l.parameters.as_deref() else { continue };
                if !within(l.body.range()) && !p.iter().any(|p| p.name().range() == at) {
                    continue;
                }
                (parameters(p), false)
            }
            AnyNodeRef::StmtClassDef(c) => {
                if !c.body.iter().any(|b| within(b.range())) {
                    continue;
                }
                (scopes::bound(&c.body), true)
            }
            AnyNodeRef::ModModule(m) => (scopes::bound(&m.body), false),
            n => {
                let generators: &[ast::Comprehension] = match n {
                    AnyNodeRef::ExprListComp(c) => &c.generators,
                    AnyNodeRef::ExprSetComp(c) => &c.generators,
                    AnyNodeRef::ExprDictComp(c) => &c.generators,
                    AnyNodeRef::ExprGenerator(c) => &c.generators,
                    _ => continue,
                };
                if generators.first().is_some_and(|g| within(g.iter.range())) {
                    continue;
                }
                (generators.iter().flat_map(|g| scopes::bound_by(&g.target).into_iter().map(|n| (n, g.target.range()))).collect(), false)
            }
        };
        out.push(Around { node: n, names, is_class });
    }
    out
}

/// What stands at a place that changes.
enum Kind<'a> {
    /// A name by itself, looked up in scopes.
    Name,
    Attribute(&'a ast::ExprAttribute),
    Keyword,
    Parameter(&'a ast::StmtFunctionDef),
    Other,
}

fn kind_at<'a>(s: &'a Source, at: TextRange) -> Kind<'a> {
    let node = covering_node(s.parsed.syntax().into(), at);
    for n in node.ancestors() {
        match n {
            AnyNodeRef::ExprAttribute(a) if a.attr.range() == at => return Kind::Attribute(a),
            AnyNodeRef::Keyword(k) if k.arg.as_ref().is_some_and(|a| a.range() == at) => return Kind::Keyword,
            AnyNodeRef::StmtFunctionDef(f) if f.parameters.iter().any(|p| p.name().range() == at) => return Kind::Parameter(f),
            AnyNodeRef::ExprName(n) if n.range() == at => return Kind::Name,
            AnyNodeRef::Alias(a) if a.name.range() == at && a.asname.is_some() => return Kind::Other,
            AnyNodeRef::PatternKeyword(k) if k.attr.range() == at => return Kind::Other,
            AnyNodeRef::ExprStringLiteral(_) => return Kind::Other,
            n if n.is_statement() => return Kind::Name,
            AnyNodeRef::Alias(_) => return Kind::Name,
            _ => {}
        }
    }
    Kind::Name
}

impl Rename<'_> {
    /// Everything that ty connects with the name at a place.
    fn follow(&mut self, file: File, at: TextSize) {
        self.follow_all(&[(file, at)]);
    }

    /// One search for all of them, as each reads the whole project.
    fn follow_all(&mut self, starts: &[(File, TextSize)]) {
        let starts: Vec<_> = starts.iter().map(|(f, at)| (self.db.program_file(*f), *at)).collect();
        for r in ty_ide::rename_all(self.db, &starts) {
            let place = (r.file(), r.range());
            // An operand of `import a.b` and the like may say something else.
            if &source_text(self.db, r.file()).as_str()[r.range()] == self.old.as_str() {
                self.found.insert(place);
            }
        }
    }

    /// All that one scope calls by the name is one variable, such as a function defined once in `if` and once in `else`.
    fn siblings(&mut self) -> Result<(), String> {
        let mut seen: FxHashSet<(File, TextRange)> = FxHashSet::default();
        loop {
            let next: Vec<_> = self.places().into_iter().filter(|p| !seen.contains(p)).collect();
            if next.is_empty() {
                return Ok(());
            }
            for (f, r) in next {
                seen.insert((f, r));
                let s = Source::new(self.db, f);
                if !matches!(kind_at(&s, r), Kind::Name | Kind::Parameter(_)) {
                    continue;
                }
                let around = scopes_around(&s, r);
                let own = around.iter().enumerate().find(|(n, a)| (*n == 0 || !a.is_class) && a.names.iter().any(|(n, _)| *n == self.old));
                let all: Vec<TextRange> = own.into_iter().flat_map(|(_, a)| &a.names).filter(|(n, _)| *n == self.old).map(|(_, r)| *r).collect();
                for at in all {
                    if self.found.iter().any(|(x, r)| *x == f && at.contains_range(*r)) {
                        continue;
                    }
                    if s.str(at) != self.old || matches!(covering_node(s.parsed.syntax().into(), at).node(), AnyNodeRef::Alias(_)) {
                        return Err(format!("{}: `{}` is also imported there", s.place(at.start()), self.old));
                    }
                    self.follow(f, at.start());
                    self.found.insert((f, at));
                }
            }
        }
    }

    /// `from a import name as name` hands it on under the same name, and `package.name` finds it there.
    fn exports(&mut self) {
        let db = self.db;
        let written = format!(" as {}", self.old);
        let files: Vec<File> = db.project_files().filter(|f| source_text(db, *f).as_str().contains(&written)).collect();
        let mut open: Vec<(File, TextRange, Option<TextRange>)> = Vec::new();
        for file in files {
            let s = Source::new(db, file);
            for b in s.body().iter().filter_map(|b| b.as_import_from_stmt()) {
                let named = b.names.iter().filter_map(|a| Some((a, a.asname.as_ref().filter(|n| n.as_str() == self.old)?)));
                open.extend(named.map(|(a, n)| (file, n.range(), (a.name.as_str() == self.old).then(|| a.name.range()))));
            }
        }
        loop {
            let declared = |file: File, r: TextRange| salsa::attach(db, || ty_ide::goto_declaration(db, db.program_file(file), r.start()).into_iter().flat_map(|t| t.value.into_iter()).map(|t| (t.file(), t.focus_range())).collect::<Vec<_>>());
            let Some(i) = open.iter().position(|(file, own, from)| self.found.contains(&(*file, *own)) || from.is_some_and(|r| self.found.contains(&(*file, r)) || declared(*file, r).iter().any(|d| self.found.contains(d)))) else { return };
            let (file, own, from) = open.swap_remove(i);
            for r in [Some(own), from].into_iter().flatten() {
                self.follow(file, r.start());
                self.found.insert((file, r));
            }
            let dotted = format!(".{}", self.old);
            let users: Vec<File> = db.project_files().filter(|f| source_text(db, *f).as_str().contains(&dotted)).collect();
            let old = self.old.as_str();
            let found = in_each(db, users, |db, user| {
                let s = Source::new(db, user);
                let mut a = Attributes(old, vec![]);
                s.body().iter().for_each(|b| a.visit_stmt(b));
                let is_module = |of: TextRange| {
                    let targets = salsa::attach(db, || ty_ide::goto_definition(db, db.program_file(user), of.end() - text::size(1)).into_iter().flat_map(|t| t.value.into_iter()).collect::<Vec<_>>());
                    targets.iter().any(|t| t.file() == file && t.focus_range().is_empty())
                };
                a.1.into_iter().filter(|(of, _)| is_module(*of)).map(|(_, r)| (user, r)).collect::<Vec<_>>()
            });
            self.found.extend(found.into_iter().flatten());
        }
    }

    fn places(&self) -> Vec<(File, TextRange)> {
        let mut all: Vec<_> = self.found.iter().copied().collect();
        all.sort_by_key(|(f, r)| (text::disk_path(self.db, *f).map(|p| p.to_path_buf()), r.start()));
        all
    }

    /// A pytest fixture is asked for by the name of a parameter.
    fn fixtures(&mut self, file: File, at: TextSize) -> Result<(), String> {
        let s = Source::new(self.db, file);
        let starts: Vec<(File, TextRange)> = self.places().into_iter().chain([(file, TextRange::empty(at))]).collect();
        let is_fixture = |s: &Source, at: TextRange| signature::function_at(s.body(), at).is_some_and(|f| signature::is_fixture(f.function));
        let is_asked_for = matches!(kind_at(&s, starts.iter().find(|(f, r)| *f == file && r.contains_inclusive(at)).map_or(TextRange::empty(at), |r| r.1)), Kind::Parameter(_));
        if !is_asked_for && !starts.iter().any(|(f, r)| !r.is_empty() && is_fixture(&Source::new(self.db, *f), *r)) {
            return Ok(());
        }
        let mut all: Vec<(File, TextRange)> = Vec::new();
        for r in ty_ide::find_references(self.db, self.db.program_file(file), at, true).into_iter().flatten() {
            all.push((r.file(), r.range()));
        }
        let Some(definition) = all.iter().copied().find(|(f, r)| is_fixture(&Source::new(self.db, *f), *r)) else { return Ok(()) };
        if !members::is_ours(self.db, definition.0) {
            return Err(format!("`{}` is a fixture that is not part of the project", self.old));
        }
        self.requests(definition.0);
        for (f, r) in all {
            if self.found.contains(&(f, r)) || !members::is_ours(self.db, f) {
                continue;
            }
            let s = Source::new(self.db, f);
            let written = s.str(r);
            if written == self.old {
                self.found.insert((f, r));
                self.follow(f, r.start());
            } else if let Some(i) = written.find(self.old.as_str()).filter(|_| written.trim_matches(['"', '\'']) == self.old) {
                self.found.insert((f, TextRange::at(r.start() + text::size(i), text::size(self.old.len()))));
            }
        }
        Ok(())
    }

    /// `@pytest.mark.usefixtures("name")` and `request.getfixturevalue("name")`.
    fn requests(&mut self, home: File) {
        let old = self.old.as_str();
        let Some(folder) = text::disk_path(self.db, home).and_then(|p| p.parent()) else { return };
        let is_shared = text::disk_path(self.db, home).is_some_and(|p| p.file_stem() == Some("conftest"));
        let files: Vec<File> = self.db.project_files().filter(|f| source_text(self.db, *f).as_str().contains(old)).collect();
        let found = in_each(self.db, files, |db, file| {
            let s = Source::new(db, file);
            let mut r = Requests { old, found: vec![], defines: false };
            s.body().iter().for_each(|b| r.visit_stmt(b));
            // Another fixture of this name may be meant.
            let is_other = r.defines && file != home;
            let is_near = file == home || is_shared && text::disk_path(db, file).is_some_and(|p| p.starts_with(folder));
            (is_other, if is_near { r.found } else { vec![] }.into_iter().map(|r| (file, r)).collect::<Vec<_>>())
        });
        if !found.iter().any(|(is_other, _)| *is_other) {
            self.found.extend(found.into_iter().flat_map(|(_, r)| r));
        }
    }

    /// The same member in the classes above and below.
    fn hierarchy(&mut self) -> Result<(), String> {
        let mut work: Vec<Place> = Vec::new();
        for (f, r) in self.places() {
            work.extend(owner(&Source::new(self.db, f), &self.old, r));
        }
        if is_private(&self.old) {
            work.dedup_by(|a, b| is_same(a, b));
            self.classes = work;
            return Ok(());
        }
        let old = self.old.clone();
        let has = |c: &Place| !given_at(self.db, c, &old).is_empty();
        let mut line = relatives(self.db, work, has);
        let tied = by_metaclass(self.db, &line, &old);
        if !tied.is_empty() {
            line = relatives(self.db, line.classes.into_iter().chain(tied).collect(), has);
        }
        if let Some(title) = line.outside {
            return Err(format!("`{title}.{old}`, which it overrides, is not part of the project"));
        }
        let all = line.classes.iter().flat_map(|c| given_at(self.db, c, &old).into_iter().map(|r| (c.file, r)));
        let more: Vec<_> = all.filter(|p| !self.found.contains(p)).collect();
        self.follow_all(&more.iter().map(|(f, r)| (*f, r.start())).collect::<Vec<_>>());
        self.found.extend(more);
        self.classes = line.classes;
        self.heirs = line.heirs;
        self.keys = keys(self.db, &self.classes, &line.bases);
        Ok(())
    }

    /// `getattr(x, "name")`, `case Class(name=1)`, `replace(x, name=1)`, `Color["NAME"]`.
    fn strings(&mut self) {
        if self.classes.is_empty() {
            return;
        }
        let all: Vec<&Place> = self.classes.iter().chain(&self.heirs).collect();
        let classes: Vec<_> = all.iter().map(|c| (c.file, c.name)).collect();
        self.found.extend(looked_up(self.db, &self.old, self.keys, &all));
        self.found.extend(named_in_calls(self.db, &self.old, &classes));
        for c in &self.classes {
            let s = Source::new(self.db, c.file);
            for a in members::class_at(&s, c.name).into_iter().flat_map(|c| &c.body).filter_map(|b| b.as_assign_stmt()) {
                if a.targets.iter().any(|t| matches!(t, Expr::Name(n) if n.id == "__match_args__"))
                    && let Expr::Tuple(t) = &*a.value
                {
                    let strings = t.elts.iter().filter_map(|e| e.as_string_literal_expr()?.as_single_part_string());
                    self.found.extend(strings.filter(|l| *l.value == *self.old).map(|l| (c.file, l.content_range())));
                }
            }
        }
    }

    /// The parameter in the methods that override its method, and what docstrings and `parametrize` say of it.
    fn parameters(&mut self) -> Result<(), String> {
        // `@overload` says the same function again and again.
        let mut again = Vec::new();
        for (f, r) in self.places() {
            let s = Source::new(self.db, f);
            let Kind::Parameter(function) = kind_at(&s, r) else { continue };
            let list = s.body().iter().find(|b| b.range() == function.range()).map(|_| s.body());
            let same: Vec<_> = list.into_iter().flatten().filter_map(|b| b.as_function_def_stmt()).filter(|x| x.name.as_str() == function.name.as_str()).collect();
            if same.iter().any(|x| x.decorator_list.iter().any(|d| s.str(d.range()).ends_with("overload"))) {
                again.extend(same.iter().flat_map(|x| x.parameters.iter()).filter(|p| p.name().as_str() == self.old).map(|p| (f, p.name().start())));
            }
        }
        if again.len() > 1 {
            self.follow_all(&again);
        }
        for (f, r) in self.places() {
            let s = Source::new(self.db, f);
            let Kind::Parameter(function) = kind_at(&s, r) else { continue };
            let Some(found) = signature::function_at(s.body(), function.name.range()) else { continue };
            let Some(class) = found.class.filter(|_| !function.name.starts_with("__")) else { continue };
            let method = function.name.as_str();
            let line = relatives(self.db, vec![Place { file: f, name: class.name.range() }], |c| !given_at(self.db, c, method).is_empty());
            let mut more = Vec::new();
            // Where one of them is not part of the project, its name stays, as it may do anyway.
            for m in line.classes.iter().flat_map(|c| given_at(self.db, c, method).into_iter().map(|r| Place { file: c.file, name: r })) {
                let s = Source::new(self.db, m.file);
                let Some(f) = signature::function_at(s.body(), m.name) else { continue };
                if let Some(p) = f.function.parameters.iter().find(|p| p.name().as_str() == self.old)
                    && !self.found.contains(&(m.file, p.name().range()))
                {
                    more.push((m.file, p.name().start()));
                }
            }
            self.follow_all(&more);
        }
        let mut more = Vec::new();
        for (f, r) in self.places() {
            let s = Source::new(self.db, f);
            let Kind::Parameter(function) = kind_at(&s, r) else { continue };
            for t in signature::twins(self.db, &Place { file: f, name: function.name.range() }) {
                let there = Source::new(self.db, t.file);
                let Some(x) = signature::function_at(there.body(), t.name) else { continue };
                more.extend(x.function.parameters.iter().filter(|p| p.name().as_str() == self.old && !self.found.contains(&(t.file, p.name().range()))).map(|p| (t.file, p.name().start())));
            }
        }
        self.follow_all(&more);
        let mut functions: Vec<(File, TextRange)> = Vec::new();
        for (f, r) in self.places() {
            let s = Source::new(self.db, f);
            let Kind::Parameter(function) = kind_at(&s, r) else { continue };
            functions.push((f, function.name.range()));
            if let Some(d) = function.body.first().filter(|b| is_docstring(b)) {
                self.found.extend(described(s.str(d.range()), &self.old).into_iter().map(|x| (f, x + d.start())));
            }
            for d in &function.decorator_list {
                let Expr::Call(c) = &d.expression else { continue };
                if s.str(c.func.range()).ends_with("parametrize")
                    && let Some(names) = c.arguments.args.first()
                {
                    let text = s.str(names.range());
                    self.found.extend(words(text, &self.old).map(|x| (f, x + names.start())));
                }
            }
        }
        self.found.extend(named_in_calls(self.db, &self.old, &functions));
        Ok(())
    }

    /// A stub `a.pyi` next to `a.py` says the same once more.
    fn twins(&mut self) {
        for (f, r) in self.places() {
            let Some(path) = text::disk_path(self.db, f) else { continue };
            let Some(other) = (match path.extension() {
                Some("pyi") => Some(path.with_extension("py")),
                Some("py") => Some(path.with_extension("pyi")),
                _ => None,
            }) else {
                continue;
            };
            let Ok(other) = ruff_db::files::system_path_to_file(self.db, &other) else { continue };
            let s = Source::new(self.db, f);
            let around = scopes_around(&s, r);
            if !matches!(kind_at(&s, r), Kind::Name) || !around.first().is_some_and(|a| a.names.iter().any(|(n, x)| *n == self.old && *x == r)) {
                continue;
            }
            let mut classes: Vec<&str> = Vec::new();
            if !around.iter().rev().skip(1).all(|a| if let AnyNodeRef::StmtClassDef(c) = a.node { classes.push(c.name.as_str()); true } else { false }) {
                continue;
            }
            let there = Source::new(self.db, other);
            let mut body = there.body();
            for c in classes {
                body = body.iter().filter_map(|b| b.as_class_def_stmt()).find(|x| x.name.as_str() == c).map_or(&[], |c| &c.body);
            }
            let twins: Vec<TextRange> = scopes::bound(body).into_iter().filter(|(n, _)| *n == self.old).map(|(_, r)| r).collect();
            for t in twins {
                if !self.found.contains(&(other, t)) && there.str(t) == self.old {
                    self.follow(other, t.start());
                    self.found.insert((other, t));
                }
            }
        }
    }

    fn refuse_conflicts(&self) -> Result<(), String> {
        let new = self.new;
        for c in &self.classes {
            let mut all = vec![c.clone()];
            let mut next: Vec<Place> = members::above(self.db, c).into_iter().chain(members::below(self.db, c)).map(|(_, p)| p).collect();
            while let Some(p) = next.pop() {
                if !all.iter().any(|x| x.file == p.file && x.name == p.name) {
                    next.extend(members::above(self.db, &p).into_iter().map(|(_, p)| p));
                    all.push(p);
                }
            }
            for p in all {
                if let Some(at) = given_at(self.db, &p, new).first() {
                    let s = Source::new(self.db, p.file);
                    return Err(format!("{}: `{}` has a `{new}` already", s.place(at.start()), s.str(p.name)));
                }
            }
        }
        let mut checked: BTreeSet<(TextSize, TextSize, bool)> = BTreeSet::new();
        let mut last = None;
        for (f, r) in self.places() {
            if last != Some(f) {
                checked.clear();
                last = Some(f);
            }
            let s = Source::new(self.db, f);
            match kind_at(&s, r) {
                Kind::Attribute(_) if is_private(new) => {
                    let inside = scopes_around(&s, r).into_iter().find_map(|a| if let AnyNodeRef::StmtClassDef(c) = a.node { Some(c.name.range()) } else { None });
                    if !inside.is_some_and(|c| self.classes.iter().all(|x| x.file == f && x.name == c)) {
                        return Err(format!("{}: `{new}` can't be reached from there, Python keeps it to its class", s.place(r.start())));
                    }
                }
                Kind::Keyword => {
                    let arguments = covering_node(s.parsed.syntax().into(), r).ancestors().find_map(|n| if let AnyNodeRef::Arguments(a) = n { Some(a) } else { None });
                    if arguments.is_some_and(|a| a.keywords.iter().any(|k| k.arg.as_ref().is_some_and(|n| n.as_str() == new))) {
                        return Err(format!("{}: `{new}` is passed there already", s.place(r.start())));
                    }
                }
                Kind::Name | Kind::Parameter(_) => {
                    let around = scopes_around(&s, r);
                    for (n, a) in around.iter().enumerate() {
                        if n > 0 && a.is_class {
                            continue;
                        }
                        if let Some((_, at)) = a.names.iter().find(|(n, _)| n == new) {
                            return Err(format!("{}: `{new}` is something else already", s.place(at.start())));
                        }
                        if !a.names.iter().any(|(n, _)| *n == self.old) {
                            continue;
                        }
                        // Who says the new name inside, means one further out.
                        if checked.insert((a.node.start(), a.node.end(), a.is_class))
                            && let Some(at) = read_inside(&s, a, new)
                        {
                            return Err(format!("{}: `{new}` means something else there, and would mean this one", s.place(at.start())));
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(Change, Option<String>), String> {
        let is_local = self.places().iter().all(|(f, r)| {
            let s = Source::new(self.db, *f);
            matches!(kind_at(&s, *r), Kind::Name | Kind::Parameter(_)) && scopes_around(&s, *r).iter().find(|a| a.names.iter().any(|(n, _)| *n == self.old)).is_some_and(|a| !a.is_class && !matches!(a.node, AnyNodeRef::ModModule(_)))
        });
        let quoted;
        if !is_local && !self.places().iter().any(|(f, r)| matches!(kind_at(&Source::new(self.db, *f), *r), Kind::Parameter(_))) {
            quoted = self.mentions();
        } else {
            quoted = self.unpacked();
        }
        let mut change = Change::default();
        let mut told = Vec::new();
        if !is_local && !is_private(&self.old) {
            told = self.documentation(&mut change);
        }
        if !is_private(&self.old) {
            told.extend(self.named_in_text(&mut change));
            told.sort();
            told.dedup();
        }
        let places = self.places();
        for f in places.iter().map(|(f, _)| *f).collect::<FxHashSet<_>>() {
            let edits: Edits = places.iter().filter(|(x, _)| *x == f).map(|(_, r)| (*r, self.new.to_string())).collect();
            change.add(self.db, f, edits);
        }
        let mut notes = Vec::new();
        let listed = |all: &[String]| format!("{}{}", all[..all.len().min(8)].join(", "), if all.len() > 8 { format!(" and {} more", all.len() - 8) } else { String::new() });
        if !self.classes.is_empty() {
            let unsure = unknown_receivers(self.db, &self.old, &self.found);
            if !unsure.is_empty() {
                notes.push(format!("not changed, because the type before `.{}` is unknown there: {}", self.old, listed(&unsure)));
            }
        }
        let fitting = self.fitting();
        if !fitting.is_empty() {
            notes.push(format!("not changed, what a protocol ties to it by the name `{}`: {}", self.old, listed(&fitting)));
        }
        let made_of = if is_local { vec![] } else { self.made_of() };
        if !made_of.is_empty() {
            notes.push(format!("not changed, functions named after it: {}", listed(&made_of)));
        }
        let together = if is_local || self.places().iter().any(|(f, r)| matches!(kind_at(&Source::new(self.db, *f), *r), Kind::Parameter(_) | Kind::Keyword)) { vec![] } else { crate::signature::put_together(self.db, &self.old) };
        if !together.is_empty() {
            notes.push(format!("`{}` may also be looked for by a name that is put together there: {}", self.old, listed(&together)));
        }
        if let Some(place) = self.only_for_types() {
            notes.push(format!("{place} is only there for type checkers: what runs in its place may need the new name too"));
        }
        if let Some((f, r)) = places.iter().find(|(f, _)| self.only_elsewhere(*f)) {
            notes.push(format!("{} is for another operating system: code that reaches it only there may still use the old name", Source::new(self.db, *f).place(r.start())));
        }
        if !quoted.is_empty() {
            notes.push(format!("not changed, strings that may mean it: {}", listed(&quoted)));
        }
        if !told.is_empty() {
            notes.push(format!("not changed, documentation that may mean it: {}", listed(&told)));
        }
        Ok((change, (!notes.is_empty()).then(|| notes.join("\n"))))
    }

    /// Classes that fit a protocol whose member changes, without naming it, and protocols that a class
    /// fits only until its member changes.
    fn fitting(&self) -> Vec<String> {
        if self.classes.is_empty() || is_private(&self.old) {
            return vec![];
        }
        let old = self.old.as_str();
        let files: Vec<File> = self.db.project_files().filter(|f| source_text(self.db, *f).as_str().contains(old)).collect();
        let found = in_each(self.db, files, |db, file| {
            let s = Source::new(db, file);
            struct Classes<'n>(Vec<&'n ast::StmtClassDef>);
            impl<'n> SourceOrderVisitor<'n> for Classes<'n> {
                fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
                    if let AnyNodeRef::StmtClassDef(c) = node {
                        self.0.push(c);
                    }
                    if node.is_expression() { TraversalSignal::Skip } else { TraversalSignal::Traverse }
                }
            }
            let mut classes = Classes(vec![]);
            s.body().iter().for_each(|b| classes.visit_stmt(b));
            let all = classes.0.into_iter().filter_map(|c| {
                let names = members_of(c);
                names.contains(old).then(|| (Place { file, name: c.name.range() }, names, ty_python_semantic::types::written::is_protocol(&s.model, c), format!("`{}` {}", c.name, s.place(c.name.start()))))
            });
            all.collect::<Vec<_>>()
        });
        let all: Vec<_> = found.into_iter().flatten().collect();
        let is_own = |p: &Place| self.classes.iter().chain(&self.heirs).any(|c| is_same(c, p));
        let (own, others): (Vec<_>, Vec<_>) = all.iter().partition(|(p, ..)| is_own(p));
        // Members come from classes above as well, and those below have all of them.
        let with_above = |p: &Place| {
            let (mut names, mut work, mut seen) = (FxHashSet::default(), vec![p.clone()], FxHashSet::default());
            while let Some(p) = work.pop() {
                if seen.insert((p.file, p.name)) && members::is_ours(self.db, p.file) {
                    let s = Source::new(self.db, p.file);
                    names.extend(members::class_at(&s, p.name).map(members_of).into_iter().flatten());
                    work.extend(members::above(self.db, &p).into_iter().map(|(_, p)| p));
                }
            }
            names
        };
        let mine: FxHashSet<String> = if others.iter().any(|(.., is_protocol, _)| *is_protocol) { self.classes.iter().chain(&self.heirs).take(50).flat_map(with_above).collect() } else { FxHashSet::default() };
        let is_told = |(p, names, is_protocol, _): &&&(Place, FxHashSet<String>, bool, String)| {
            *is_protocol && names.is_subset(&mine) || own.iter().any(|(_, theirs, am_protocol, _)| *am_protocol && (theirs.is_subset(names) || theirs.is_subset(&with_above(p))))
        };
        others.iter().filter(is_told).map(|(.., place)| place.clone()).collect()
    }

    /// `f(**settings)` with `settings = {"size": 1}` near it, for a parameter `size` of `f`.
    fn unpacked(&self) -> Vec<String> {
        let mut functions: FxHashSet<String> = FxHashSet::default();
        for (f, r) in self.places() {
            let s = Source::new(self.db, f);
            let Kind::Parameter(function) = kind_at(&s, r) else { continue };
            let Some(found) = signature::function_at(s.body(), function.name.range()) else { continue };
            functions.insert(match (function.name.as_str(), found.class) {
                ("__init__" | "__new__", Some(c)) => c.name.to_string(),
                (name, _) => name.to_string(),
            });
        }
        if functions.is_empty() {
            return vec![];
        }
        struct Finder<'a> {
            old: &'a str,
            unpacks: bool,
            keys: Vec<TextRange>,
        }
        impl<'n> SourceOrderVisitor<'n> for Finder<'_> {
            fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
                match node {
                    AnyNodeRef::ExprCall(c) => self.unpacks |= c.arguments.keywords.iter().any(|k| k.arg.is_none() && !k.value.is_dict_expr()),
                    AnyNodeRef::ExprDict(d) => self.keys.extend(d.items.iter().filter_map(|i| i.key.as_ref()?.as_string_literal_expr()).filter(|k| k.value.to_str() == self.old).map(|k| k.range())),
                    _ => {}
                }
                TraversalSignal::Traverse
            }
        }
        let quoted = [format!("\"{}\"", self.old), format!("'{}'", self.old)];
        let files: Vec<File> = self.db.project_files().filter(|f| {
            let t = source_text(self.db, *f);
            let t = t.as_str();
            t.contains("**") && quoted.iter().any(|q| t.contains(q)) && functions.iter().any(|n| text::has_word(t, n))
        }).collect();
        let (old, known) = (self.old.as_str(), &self.found);
        let found = in_each(self.db, files, |db, file| {
            let s = Source::new(db, file);
            let mut f = Finder { old, unpacks: false, keys: vec![] };
            s.body().iter().for_each(|b| f.visit_stmt(b));
            f.keys.retain(|k| f.unpacks && !known.iter().any(|(x, r)| *x == file && k.contains_range(*r)));
            f.keys.into_iter().map(|k| s.place(k.start())).collect::<Vec<_>>()
        });
        found.into_iter().flatten().collect()
    }

    /// `visit_Block` for a class `Block`, which `getattr(self, f"visit_{type(node).__name__}")` finds.
    fn made_of(&self) -> Vec<String> {
        if !self.old.starts_with(|c: char| c.is_uppercase()) || !self.classes.is_empty() {
            return vec![];
        }
        let (before, after) = (format!("def {}_", self.old), format!("_{}(", self.old));
        let mut all = Vec::new();
        for f in self.db.project_files() {
            let source = source_text(self.db, f);
            if !source.as_str().contains(&after) && !source.as_str().contains(&before) {
                continue;
            }
            for (n, l) in source.as_str().lines().enumerate() {
                let Some(name) = l.trim_start().trim_start_matches("async ").strip_prefix("def ").and_then(|l| l.split('(').next()) else { continue };
                if name.strip_suffix(self.old.as_str()).is_some_and(|b| b.ends_with('_')) || name.strip_prefix(self.old.as_str()).is_some_and(|a| a.starts_with('_')) {
                    let root = ty_project::Db::project(self.db).root(self.db);
                    let path = text::disk_path(self.db, f).map_or("", |p| p.strip_prefix(root).unwrap_or(p).as_str());
                    all.push(format!("`{name}` {path}:{}", n + 1));
                }
            }
        }
        all
    }

    /// Whether the first statements of a file say that it is for a system other than this one:
    /// `assert sys.platform == "win32" or not TYPE_CHECKING`.
    fn only_elsewhere(&self, file: File) -> bool {
        let text = source_text(self.db, file);
        let here = if cfg!(target_os = "macos") { "darwin" } else { "linux" };
        let says = |l: &str, how: &str| l.contains(&format!("sys.platform {how} \"{here}\"")) || l.contains(&format!("sys.platform {how} '{here}'"));
        text.as_str().lines().any(|l| l.starts_with("assert ") && !says(l, "==") && (says(l, "!=") || l.contains("sys.platform == ")))
    }

    /// A function in `if TYPE_CHECKING:` that has the name, or a parameter of it.
    fn only_for_types(&self) -> Option<String> {
        self.places().into_iter().find_map(|(f, r)| {
            if !source_text(self.db, f).as_str().contains("TYPE_CHECKING") {
                return None;
            }
            let s = Source::new(self.db, f);
            let is_function = match kind_at(&s, r) {
                Kind::Parameter(_) => true,
                Kind::Name => signature::function_at(s.body(), r).is_some_and(|f| f.function.name.range() == r),
                _ => false,
            };
            let node = covering_node(s.parsed.syntax().into(), r);
            let is_unseen = |n: AnyNodeRef| matches!(n, AnyNodeRef::StmtIf(i) if crate::cycles::is_for_types_only(&i.test) && i.body.iter().any(|b| b.range().contains_range(r)));
            (is_function && node.ancestors().any(is_unseen)).then(|| s.place(r.start()))
        })
    }

    /// Changes the documentation of the project and the examples in docstrings. Returns the places that may
    /// mean it as well.
    fn documentation(&mut self, change: &mut Change) -> Vec<String> {
        let all: Vec<_> = docs::files(self.db).into_iter().filter_map(|(f, is_history)| Some((f, is_history, docs::with_word(self.db, f, &self.old)?))).collect();
        let old = self.old.clone();
        let files: Vec<File> = self.db.project_files().filter(|f| text::has_word(source_text(self.db, *f).as_str(), &old)).collect();
        // Docstrings with an example, and what the names of their module mean.
        let examples: Vec<_> = in_each(self.db, files, |db, file| {
            let s = Source::new(db, file);
            let mut all = docstrings(&s);
            all.retain(|r| text::has_word(s.str(*r), &old) && [">>>", "```", "::"].iter().any(|m| s.str(*r).contains(m)));
            let module = if all.is_empty() { String::new() } else { members::module(db, &s).0 };
            let bound = if all.is_empty() { vec![] } else { scopes::bound(s.body()) };
            (file, all, bound.into_iter().map(|(n, _)| (n.clone(), format!("{module}.{n}"))).collect::<rustc_hash::FxHashMap<_, _>>())
        });
        let examples: Vec<_> = examples.into_iter().filter(|(_, all, _)| !all.is_empty()).collect();
        if all.is_empty() && examples.is_empty() {
            return vec![];
        }
        let is_member = !self.classes.is_empty();
        let mut full: FxHashSet<String> = FxHashSet::default();
        for c in self.classes.iter().chain(&self.heirs) {
            let s = Source::new(self.db, c.file);
            full.insert(format!("{}.{}", members::module(self.db, &s).0, s.str(c.name)));
        }
        if !is_member {
            for (f, r) in self.places() {
                let s = Source::new(self.db, f);
                let is_definition = s.body().iter().any(|b| match b {
                    Stmt::FunctionDef(d) => d.name.range() == r,
                    Stmt::ClassDef(d) => d.name.range() == r,
                    b => !matches!(b, Stmt::Import(_) | Stmt::ImportFrom(_)) && b.range().contains_range(r) && crate::scopes::bound(std::slice::from_ref(b)).iter().any(|(_, x)| *x == r),
                });
                if is_definition {
                    full.insert(format!("{}.{}", members::module(self.db, &s).0, self.old));
                }
            }
        }
        let names = Names::new(self.db);
        let known: std::cell::RefCell<rustc_hash::FxHashMap<String, bool>> = std::cell::RefCell::default();
        let is_only_one = |name: &str| {
            if let Some(k) = known.borrow().get(name) {
                return *k;
            }
            let (all, is_variable) = names.meanings(self.db, name);
            let is_it = !all.is_empty() && !(is_variable && is_member) && all.iter().all(|m| full.contains(&m.full));
            known.borrow_mut().insert(name.to_string(), is_it);
            is_it
        };
        let is_also_member = !is_member && self.db.project_files().any(|f| {
            let source = source_text(self.db, f);
            source.as_str().match_indices(&format!("def {}(", self.old)).any(|(i, _)| source.as_str()[..i].ends_with([' ', '\t']))
        });
        let thing = docs::Thing { db: self.db, names: &names, old: &old, full: full.clone(), is_member, is_only_one: &is_only_one, is_also_member };
        let root = ty_project::Db::project(self.db).root(self.db);
        let mut unsure = Vec::new();
        for (file, is_history, text) in all {
            let path = text::disk_path(self.db, file);
            let is_markdown = path.is_some_and(|p| matches!(p.extension(), Some("md" | "mdx")));
            let found = docs::mentions(&thing, &text, if is_markdown { docs::Format::Markdown } else { docs::Format::Restructured }, is_history);
            change.add(self.db, file, found.certain.into_iter().map(|r| (r, self.new.to_string())).collect());
            let shown = path.map_or("", |p| p.strip_prefix(root).unwrap_or(p).as_str());
            unsure.extend(found.unsure.into_iter().map(|n| format!("{shown}:{}", n + 1)));
        }
        let mut more = Vec::new();
        for (file, all, imported) in examples {
            let s = Source::new(self.db, file);
            for r in all {
                let found = docs::mentions(&thing, s.str(r), docs::Format::Docstring(imported.clone()), false);
                more.extend(found.certain.into_iter().map(|x| (file, x + r.start())));
                let first = s.str(TextRange::new(TextSize::new(0), r.start())).matches('\n').count();
                // A member of that name of something else is all that most examples show.
                let is_near = || full.iter().any(|f| text::has_word(s.str(r), f.rsplit('.').next().unwrap_or("")) || self.classes.iter().any(|c| c.file == file));
                if !found.unsure.is_empty() && is_near() {
                    let place = s.place(TextSize::new(0));
                    let path = place.rsplit_once(':').map_or("", |p| p.0);
                    unsure.extend(found.unsure.into_iter().map(|n| format!("{path}:{}", first + n + 1)));
                }
            }
        }
        self.found.extend(more);
        unsure
    }

    /// `make(old=1)` in docstrings, comments and documentation, where a parameter or field changes.
    fn named_in_text(&mut self, change: &mut Change) -> Vec<String> {
        // What the calls are called, and whether that is a method, which has something before it.
        let mut called: BTreeMap<String, bool> = BTreeMap::new();
        let mut packages: Vec<String> = Vec::new();
        for (file, r) in self.places() {
            let s = Source::new(self.db, file);
            let around = covering_node(s.parsed.syntax().into(), r);
            let class = around.ancestors().find_map(|n| if let AnyNodeRef::StmtClassDef(c) = n { Some(c) } else { None });
            let function = match kind_at(&s, r) {
                Kind::Parameter(f) => Some(f),
                // A field of a dataclass or the like.
                Kind::Name if class.is_some_and(|c| c.body.iter().any(|b| matches!(b, Stmt::AnnAssign(a) if a.target.range() == r))) => None,
                _ => continue,
            };
            let is_method = function.is_some_and(|f| class.is_some_and(|c| c.body.iter().any(|b| b.range() == f.range())));
            match (function, class) {
                (Some(f), _) if !is_method => called.insert(f.name.to_string(), false),
                (Some(f), _) if !f.name.starts_with("__") => called.insert(f.name.to_string(), true),
                (f, Some(c)) if f.is_none_or(|f| f.name.as_str() == "__init__" || f.name.as_str() == "__new__") => {
                    // Subclasses are made the same way, unless they say otherwise.
                    let mut next = vec![Place { file, name: c.name.range() }];
                    let mut seen: Vec<Place> = Vec::new();
                    while let Some(p) = next.pop() {
                        if seen.iter().any(|x| is_same(x, &p)) || !seen.is_empty() && !given_at(self.db, &p, "__init__").is_empty() {
                            continue;
                        }
                        next.extend(members::below(self.db, &p).into_iter().map(|(_, p)| p));
                        seen.push(p);
                    }
                    seen.iter().for_each(|p| _ = called.insert(source_text(self.db, p.file).as_str()[p.name].to_string(), false));
                    None
                }
                _ => continue,
            };
            let module = members::module(self.db, &s).0;
            packages.push(module.split('.').next().unwrap_or("").to_string());
        }
        if called.is_empty() {
            return vec![];
        }
        let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
        let old = self.old.as_str();
        // Another function of the project that is called the same and takes the same.
        let found = &self.found;
        let functions: Vec<&String> = called.keys().collect();
        let files: Vec<File> = self.db.project_files().filter(|f| functions.iter().any(|n| text::has_word(source_text(self.db, *f).as_str(), n))).collect();
        let looks: Vec<_> = in_each(self.db, files, |db, file| {
            let s = Source::new(db, file);
            let mut others = Others { called: &called, old, found: vec![] };
            s.body().iter().for_each(|b| others.visit_stmt(b));
            others.found.retain(|(_, r)| r.is_none_or(|r| !found.contains(&(file, r))));
            let mut texts = docstrings(&s);
            texts.extend(s.parsed.tokens(db).iter().filter(|t| t.kind() == ruff_python_ast::token::TokenKind::Comment).map(|t| t.range()));
            texts.retain(|r| text::has_word(s.str(*r), old));
            (file, texts, others.found.into_iter().map(|(n, _)| n).collect::<Vec<_>>())
        });
        let ambiguous: FxHashSet<String> = looks.iter().flat_map(|(_, _, o)| o.iter().cloned()).collect();
        let mut texts: Vec<(File, TextRange, String)> = Vec::new();
        for (file, all, _) in &looks {
            let source = source_text(self.db, *file);
            texts.extend(all.iter().map(|r| (*file, *r, source.as_str()[*r].to_string())));
        }
        for (file, _) in docs::files(self.db).into_iter().filter(|(_, is_history)| !is_history) {
            if let Some(text) = docs::with_word(self.db, file, old) {
                texts.push((file, TextRange::up_to(text::size(text.len())), text));
            }
        }
        let root = ty_project::Db::project(self.db).root(self.db);
        let (mut unsure, mut own) = (Vec::new(), Vec::new());
        let is_code: FxHashSet<File> = looks.iter().map(|(f, ..)| *f).collect();
        for (file, at, text) in texts {
            let mut certain: Edits = Vec::new();
            for (function, is_method) in &called {
                let is_foreign = !is_method && examples::is_imported_from_elsewhere(&text, function, &packages);
                for (r, before) in examples::named(&text, function, old) {
                    let is_it = match before {
                        examples::Before::Nothing => !is_method && !is_foreign,
                        examples::Before::Path(p) => *is_method || packages.contains(&p.split('.').next().unwrap_or("")),
                        examples::Before::Other => *is_method,
                    };
                    if is_it && !ambiguous.contains(function) {
                        certain.push((TextRange::new(text::size(r.start), text::size(r.end)) + at.start(), self.new.to_string()));
                    } else if is_it {
                        let source = source_text(self.db, file);
                        let line = source.as_str()[..at.start().to_usize() + r.start].matches('\n').count() + 1;
                        let path = text::disk_path(self.db, file).map_or("", |p| p.strip_prefix(root).unwrap_or(p).as_str());
                        unsure.push(format!("{path}:{line}"));
                    }
                }
            }
            if is_code.contains(&file) {
                own.extend(certain.into_iter().map(|(r, _)| (file, r)));
            } else {
                change.add(self.db, file, certain);
            }
        }
        self.found.extend(own);
        unsure
    }

    /// Finds the name where text speaks of it: `"package.module.name"` and what docstrings put between
    /// backticks change with it. Returns the strings that are the bare name.
    fn mentions(&mut self) -> Vec<String> {
        // `a.b.C` for each definition, as others write it.
        let mut full: FxHashSet<String> = FxHashSet::default();
        let mut homes: FxHashSet<File> = FxHashSet::default();
        for c in &self.classes {
            let s = Source::new(self.db, c.file);
            let module = members::module(self.db, &s).0;
            full.insert(format!("{module}.{}.{}", s.str(c.name), self.old));
            homes.insert(c.file);
        }
        if self.classes.is_empty() {
            for (f, r) in self.places() {
                let s = Source::new(self.db, f);
                let around = scopes_around(&s, r);
                if around.len() == 1 && matches!(kind_at(&s, r), Kind::Name) && around[0].names.iter().any(|(n, x)| *n == self.old && x.contains_range(r)) {
                    full.insert(format!("{}.{}", members::module(self.db, &s).0, self.old));
                    homes.insert(f);
                }
            }
        }
        let is_member = !self.classes.is_empty();
        let old = self.old.clone();
        let files: Vec<File> = self.db.project_files().filter(|f| source_text(self.db, *f).as_str().contains(&old)).collect();
        let found = in_each(self.db, files, |db, file| {
            let s = Source::new(db, file);
            let mut m = Mentions { s: &s, old: &old, full: &full, is_member, is_home: homes.contains(&file), classes: vec![], edits: vec![], bare: vec![] };
            s.body().iter().for_each(|b| m.visit_stmt(b));
            s.parsed.tokens(db).iter().filter(|t| t.kind() == ruff_python_ast::token::TokenKind::Comment).for_each(|t| {
                m.paths(t.range());
                m.members(t.range());
            });
            (file, m.edits, m.bare.into_iter().map(|r| (r, s.place(r.start()))).collect::<Vec<_>>())
        });
        let mut bare = Vec::new();
        for (file, edits, maybe) in found {
            self.found.extend(edits.into_iter().map(|r| (file, r)));
            bare.extend(maybe.into_iter().map(|(r, p)| (file, r, p)));
        }
        if !is_member {
            // `__all__` of a module that takes the name with `from … import *`.
            let mut open: Vec<(File, TextRange, Vec<File>)> = Vec::new();
            for (file, r, _) in &bare {
                let s = Source::new(self.db, *file);
                let is_listed = |a: &Stmt| match a {
                    Stmt::Assign(a) => matches!(a.targets.as_slice(), [Expr::Name(n)] if n.id == "__all__"),
                    Stmt::AugAssign(a) => matches!(&*a.target, Expr::Name(n) if n.id == "__all__"),
                    Stmt::AnnAssign(a) => matches!(&*a.target, Expr::Name(n) if n.id == "__all__"),
                    _ => false,
                };
                if !s.body().iter().any(|b| b.range().contains_range(*r) && is_listed(b)) {
                    continue;
                }
                let stars = s.body().iter().filter_map(|b| b.as_import_from_stmt()).filter(|i| i.names.iter().any(|a| a.name.as_str() == "*"));
                let program = self.db.program_file(*file);
                let from = stars.filter_map(|i| i.module.as_ref()).flat_map(|m| {
                    let targets = salsa::attach(self.db, || ty_ide::goto_definition(self.db, program, m.end() - text::size(1)));
                    targets.into_iter().flat_map(|t| t.value.into_iter()).map(|t| t.file()).collect::<Vec<_>>()
                });
                open.push((*file, *r, from.collect()));
            }
            while let Some(i) = open.iter().position(|(file, _, from)| homes.contains(file) || from.iter().any(|f| homes.contains(f))) {
                let (file, r, _) = open.swap_remove(i);
                homes.insert(file);
                self.found.insert((file, r));
            }
        }
        bare.into_iter().filter(|(file, r, _)| !self.found.iter().any(|(f, x)| f == file && r.contains_range(*x))).map(|(_, _, p)| p).collect()
    }
}

/// The function that takes the parameter at a place.
pub fn function_of(db: &ProjectDatabase, file: File, at: TextRange) -> Option<TextRange> {
    match kind_at(&Source::new(db, file), at) {
        Kind::Parameter(f) => Some(f.name.range()),
        _ => None,
    }
}

/// Where the parameter is named, though ty doesn't see it: `partial(function, name=1)`,
/// `pool.submit(function, name=1)`, `builds(Class, name=1)`, and `function(name=1)` where a decorator
/// hides what the function takes.
pub fn named_in_calls(db: &ProjectDatabase, old: &str, functions: &[(File, TextRange)]) -> Vec<(File, TextRange)> {
    if functions.is_empty() {
        return vec![];
    }
    let names: Vec<String> = functions.iter().map(|(f, r)| source_text(db, *f).as_str()[*r].to_string()).collect();
    let files = db.project_files().filter(|f| source_text(db, *f).as_str().contains(old));
    let found = in_each(db, files.collect(), |db, file| {
        let s = Source::new(db, file);
        let mut p = Partials(old, vec![], &names);
        s.body().iter().for_each(|b| p.visit_stmt(b));
        let targets = |at: TextRange| {
            let targets = salsa::attach(db, || ty_ide::goto_definition(db, db.program_file(file), at.end() - text::size(1)));
            targets.into_iter().flat_map(|t| t.value.into_iter()).map(|t| (t.file(), t.focus_range())).collect::<Vec<_>>()
        };
        // The function that is called may have a parameter of this name itself.
        let is_one = |p: &Partial| (p.is_partial || targets(p.name).is_empty()) && p.given.iter().any(|of| targets(*of).iter().any(|t| functions.contains(t)));
        p.1.into_iter().filter(is_one).map(|p| (file, p.name)).collect::<Vec<_>>()
    });
    found.into_iter().flatten().collect()
}

/// Classes connected through what they inherit.
struct Line {
    classes: Vec<Place>,
    heirs: Vec<Place>,
    /// The names of all classes above.
    bases: Vec<String>,
    /// A class of a library that has it as well.
    outside: Option<String>,
}

/// All classes above and below that have something, starting at some that do.
fn relatives(db: &ProjectDatabase, mut work: Vec<Place>, has: impl Fn(&Place) -> bool) -> Line {
    let mut line = Line { classes: vec![], heirs: vec![], bases: vec![], outside: None };
    let key = |p: &Place| (p.file, p.name);
    // The classes, their heirs, and what is above them: a base class can have ten thousand heirs.
    let (mut own, mut heirs, mut seen) = (FxHashSet::default(), FxHashSet::default(), FxHashSet::default());
    while let Some(c) = work.pop() {
        if !own.insert(key(&c)) {
            continue;
        }
        line.classes.push(c.clone());
        let mut above = members::above(db, &c);
        let mut below = members::below(db, &c);
        while let Some((_, b)) = below.pop() {
            if own.contains(&key(&b)) || heirs.contains(&key(&b)) || !members::is_ours(db, b.file) {
                continue;
            }
            heirs.insert(key(&b));
            line.heirs.push(b.clone());
            if has(&b) {
                work.push(b.clone());
            }
            // Its other bases: one of them may stand in for this one, or the other way around.
            above.extend(members::above(db, &b));
            below.extend(members::below(db, &b));
        }
        while let Some((title, up)) = above.pop() {
            if own.contains(&key(&up)) || heirs.contains(&key(&up)) || !seen.insert(key(&up)) {
                continue;
            }
            line.bases.push(title.clone());
            if has(&up) {
                if members::is_ours(db, up.file) {
                    work.push(up.clone());
                } else {
                    line.outside.get_or_insert(title);
                }
            }
            above.extend(members::above(db, &up));
        }
    }
    line
}

/// The class that a place gives the member to.
pub fn owner(s: &Source, old: &str, at: TextRange) -> Option<Place> {
    let around = scopes_around(s, at);
    let class = |c: &ast::StmtClassDef| Some(Place { file: s.file, name: c.name.range() });
    match kind_at(s, at) {
        Kind::Name => match around.first()?.node {
            AnyNodeRef::StmtClassDef(c) if around[0].names.iter().any(|(n, r)| *n == old && *r == at) => class(c),
            _ => None,
        },
        Kind::Attribute(a) if a.ctx.is_store() => {
            let n = around.iter().position(|a| a.is_class)?;
            let AnyNodeRef::StmtFunctionDef(f) = around.get(n.checked_sub(1)?)?.node else { return None };
            let first = f.parameters.iter().next()?.name().as_str();
            let AnyNodeRef::StmtClassDef(c) = around[n].node else { return None };
            matches!(&*a.value, Expr::Name(v) if v.id == first).then(|| class(c)).flatten()
        }
        _ => None,
    }
}

/// The classes that a value is of, or that it is.
fn classes_of(db: &ProjectDatabase, s: &Source, of: &Expr) -> Vec<Place> {
    // `self`, and what may be `None`.
    if let Some((file, name, _)) = salsa::attach(db, || certainty::owner(&s.model, of)) {
        return vec![Place { file, name }];
    }
    let env = s.model.program_environment();
    let targets = salsa::attach(db, || of.inferred_type(&s.model).map(|t| t.navigation_targets(db, &env)));
    targets.into_iter().flatten().map(|t| Place { file: t.file(), name: t.focus_range() }).collect()
}

/// Where a member of one of these classes is named without a dot.
fn looked_up(db: &ProjectDatabase, old: &str, keys: Keys, classes: &[&Place]) -> Vec<(File, TextRange)> {
    let files: Vec<File> = db.project_files().filter(|f| source_text(db, *f).as_str().contains(old)).collect();
    let found = in_each(db, files, |db, file| {
        let s = Source::new(db, file);
        let mut l = Lookups { old, keys, found: vec![] };
        s.body().iter().for_each(|b| l.visit_stmt(b));
        let is_one = |of: &Expr| {
            classes_of(db, &s, of).iter().any(|p| classes.iter().any(|c| is_same(c, p)))
        };
        l.found.into_iter().filter(|(of, _)| is_one(of)).map(|(_, r)| (file, r)).collect::<Vec<_>>()
    });
    found.into_iter().flatten().collect()
}

fn keys(db: &ProjectDatabase, classes: &[Place], bases: &[String]) -> Keys {
    let is_dict = |c: &Place| {
        let s = Source::new(db, c.file);
        members::class_at(&s, c.name).is_some_and(|c| c.arguments.as_ref().is_some_and(|a| s.str(a.range()).contains("TypedDict")))
    };
    if classes.iter().any(is_dict) || bases.iter().any(|b| b == "TypedDict") {
        Keys::OfObjects
    } else if bases.iter().any(|b| matches!(b.as_str(), "Enum" | "StrEnum" | "IntEnum" | "Flag" | "IntFlag")) {
        Keys::OfTheClass
    } else {
        Keys::No
    }
}

/// Where the field is declared that is named here without a dot.
pub fn field_at(db: &ProjectDatabase, file: File, at: TextSize) -> Option<(File, TextSize)> {
    let s = Source::new(db, file);
    let text = s.text.as_str();
    let is_part = |c: char| c == '_' || c.is_alphanumeric();
    let start = text[..at.to_usize()].rfind(|c| !is_part(c)).map_or(0, |i| i + text[i..].chars().next().map_or(1, char::len_utf8));
    let old = &text[start..text[start..].find(|c| !is_part(c)).map_or(text.len(), |i| start + i)];
    if old.is_empty() {
        return None;
    }
    let mut l = Lookups { old, keys: Keys::OfObjects, found: vec![] };
    s.body().iter().for_each(|b| l.visit_stmt(b));
    let of = l.found.into_iter().find(|(_, r)| r.contains_inclusive(at))?.0;
    let mut classes = classes_of(db, &s, of);
    let mut seen = FxHashSet::default();
    while let Some(class) = classes.pop() {
        if let Some(r) = given_at(db, &class, old).first() {
            return Some((class.file, r.start()));
        }
        if seen.insert((class.file, class.name)) {
            classes.extend(members::above(db, &class).into_iter().map(|(_, c)| c));
        }
    }
    None
}

/// Where the field that these places define is named without a dot, such as `replace(x, name=1)` and `t["name"]`.
pub fn fields_looked_up(db: &ProjectDatabase, old: &str, places: &[(File, TextRange)]) -> Vec<(File, TextRange)> {
    let work: Vec<Place> = places.iter().filter_map(|(f, r)| owner(&Source::new(db, *f), old, *r)).collect();
    if work.is_empty() || is_private(old) {
        return vec![];
    }
    let line = relatives(db, work, |c| !given_at(db, c, old).is_empty());
    let all: Vec<&Place> = line.classes.iter().chain(&line.heirs).collect();
    looked_up(db, old, keys(db, &line.classes, &line.bases), &all)
}

/// Places that name a member of the class or object at another place.
struct Lookups<'a, 'n> {
    old: &'a str,
    keys: Keys,
    found: Vec<(&'n Expr, TextRange)>,
}

/// The place of the name, where this is a string that has nothing else in it.
fn spelled(e: &Expr, name: &str) -> Option<TextRange> {
    let string = e.as_string_literal_expr()?.as_single_part_string()?;
    (*string.value == *name).then(|| string.content_range())
}

impl<'n> SourceOrderVisitor<'n> for Lookups<'_, 'n> {
    fn visit_expr(&mut self, e: &'n Expr) {
        // `{"name": 1}` where a `TypedDict` is expected.
        if let Expr::Dict(d) = e
            && self.keys == Keys::OfObjects
        {
            self.found.extend(d.iter_keys().flatten().filter_map(|k| spelled(k, self.old)).map(|r| (e, r)));
        }
        source_order::walk_expr(self, e);
    }

    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        let old = self.old;
        let is_old = |e: &Expr| spelled(e, old);
        match node {
            AnyNodeRef::ExprCall(c) => {
                let named = || c.arguments.keywords.iter().filter_map(|k| k.arg.as_ref()).filter(|a| a.as_str() == old).map(|a| a.range());
                if let Expr::Attribute(a) = &*c.func {
                    match a.attr.as_str() {
                        "_replace" | "__replace__" => self.found.extend(named().map(|r| (&*a.value, r))),
                        "get" | "pop" | "setdefault" if self.keys == Keys::OfObjects => self.found.extend(c.arguments.args.first().and_then(is_old).map(|r| (&*a.value, r))),
                        "update" if self.keys == Keys::OfObjects => {
                            let given = c.arguments.args.first().and_then(Expr::as_dict_expr).into_iter().flat_map(|d| d.iter_keys()).flatten().filter_map(is_old);
                            self.found.extend(named().chain(given).map(|r| (&*a.value, r)));
                        }
                        _ => {}
                    }
                }
                let name = match &*c.func {
                    Expr::Name(n) => n.id.as_str(),
                    Expr::Attribute(a) => a.attr.as_str(),
                    _ => "",
                };
                match (name, &*c.arguments.args) {
                    ("getattr" | "hasattr" | "setattr" | "delattr" | "object", [of, second, ..]) => self.found.extend(is_old(second).map(|r| (of, r))),
                    ("replace" | "evolve", [of, ..]) => {
                        self.found.extend(named().map(|r| (of, r)));
                    }
                    _ => {}
                }
            }
            AnyNodeRef::PatternMatchClass(p) => {
                let named = p.arguments.items.iter().filter_map(|i| if let ast::PatternOrKeyword::Keyword(k) = i { Some(k) } else { None }).filter(|k| k.attr.as_str() == self.old);
                self.found.extend(named.map(|k| (&*p.cls, k.attr.range())));
            }
            AnyNodeRef::ExprSubscript(x) if self.keys != Keys::No => self.found.extend(is_old(&x.slice).map(|r| (&*x.value, r))),
            // `"name" in t`.
            AnyNodeRef::ExprCompare(x) if self.keys == Keys::OfObjects => {
                for (op, pair) in x.ops.iter().zip(x.operands.windows(2)) {
                    if matches!(op, ast::CmpOp::In | ast::CmpOp::NotIn) {
                        self.found.extend(is_old(&pair[0]).map(|r| (&pair[1], r)));
                    }
                }
            }
            _ => {}
        }
        TraversalSignal::Traverse
    }
}

/// A call that names the parameter and hands on functions.
struct Partial {
    given: Vec<TextRange>,
    name: TextRange,
    is_partial: bool,
}

struct Partials<'a>(&'a str, Vec<Partial>, &'a [String]);

impl<'n> SourceOrderVisitor<'n> for Partials<'_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        if let AnyNodeRef::ExprCall(c) = node {
            let is_called = match &*c.func {
                Expr::Name(n) => self.2.iter().any(|f| *f == n.id.as_str()),
                Expr::Attribute(a) => self.2.iter().any(|f| *f == a.attr.as_str()),
                _ => false,
            };
            let given: Vec<TextRange> = c.arguments.args.iter().chain(is_called.then_some(&*c.func)).filter(|a| matches!(a, Expr::Name(_) | Expr::Attribute(_))).map(|a| a.range()).collect();
            let is_partial = matches!(&*c.func, Expr::Name(ast::ExprName { id, .. }) | Expr::Attribute(ast::ExprAttribute { attr: ast::Identifier { id, .. }, .. }) if id.starts_with("partial"));
            let named = c.arguments.keywords.iter().filter_map(|k| k.arg.as_ref()).filter(|a| a.as_str() == self.0);
            self.1.extend(named.filter(|_| !given.is_empty()).map(|a| Partial { given: given.clone(), name: a.range(), is_partial }));
        }
        TraversalSignal::Traverse
    }
}

/// `x.name`: the place of `x`, and of the name.
struct Attributes<'a>(&'a str, Vec<(TextRange, TextRange)>);

impl<'n> SourceOrderVisitor<'n> for Attributes<'_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        if let AnyNodeRef::ExprAttribute(a) = node
            && a.attr.as_str() == self.0
        {
            self.1.push((a.value.range(), a.attr.range()));
        }
        TraversalSignal::Traverse
    }
}

struct Requests<'a> {
    old: &'a str,
    found: Vec<TextRange>,
    defines: bool,
}

impl<'n> SourceOrderVisitor<'n> for Requests<'_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        match node {
            AnyNodeRef::ExprCall(c) if matches!(&*c.func, Expr::Attribute(a) if matches!(a.attr.as_str(), "usefixtures" | "getfixturevalue")) => {
                let strings = c.arguments.args.iter().filter_map(|a| a.as_string_literal_expr()?.as_single_part_string());
                self.found.extend(strings.filter(|l| *l.value == *self.old).map(|l| l.content_range()));
            }
            AnyNodeRef::StmtFunctionDef(f) if f.name.as_str() == self.old => self.defines |= signature::is_fixture(f),
            _ => {}
        }
        TraversalSignal::Traverse
    }
}

/// The docstrings of a file, and other texts that stand by themselves.
fn docstrings(s: &Source) -> Vec<TextRange> {
    struct Texts(Vec<TextRange>);
    impl<'n> SourceOrderVisitor<'n> for Texts {
        fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
            if let AnyNodeRef::StmtExpr(e) = node
                && e.value.is_string_literal_expr()
            {
                self.0.push(e.range());
            }
            if node.is_expression() { TraversalSignal::Skip } else { TraversalSignal::Traverse }
        }
    }
    let mut t = Texts(vec![]);
    s.body().iter().for_each(|b| t.visit_stmt(b));
    t.0
}

/// Functions and classes of these names that take an argument of that name.
struct Others<'a> {
    called: &'a BTreeMap<String, bool>,
    old: &'a str,
    found: Vec<(String, Option<TextRange>)>,
}

impl<'n> SourceOrderVisitor<'n> for Others<'_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        if let AnyNodeRef::StmtFunctionDef(f) = node
            && self.called.contains_key(f.name.as_str())
            && let Some(p) = f.parameters.iter().find(|p| p.name().as_str() == self.old)
        {
            self.found.push((f.name.to_string(), Some(p.name().range())));
        }
        if let AnyNodeRef::StmtClassDef(c) = node
            && self.called.contains_key(c.name.as_str())
        {
            for b in &c.body {
                match b {
                    Stmt::FunctionDef(f) if f.name.as_str() == "__init__" => self.found.extend(f.parameters.iter().filter(|p| p.name().as_str() == self.old).map(|p| (c.name.to_string(), Some(p.name().range())))),
                    Stmt::AnnAssign(a) if matches!(&*a.target, Expr::Name(n) if n.id == self.old) => self.found.push((c.name.to_string(), Some(a.target.range()))),
                    _ => {}
                }
            }
        }
        if node.is_expression() { TraversalSignal::Skip } else { TraversalSignal::Traverse }
    }
}

struct Mentions<'a, 's, 'db> {
    s: &'s Source<'db>,
    old: &'a str,
    full: &'a FxHashSet<String>,
    is_member: bool,
    is_home: bool,
    classes: Vec<String>,
    edits: Vec<TextRange>,
    bare: Vec<TextRange>,
}

impl Mentions<'_, '_, '_> {
    /// `pkg.mod.Class.name`, `Class.name`, or `name` where it is defined.
    fn means(&self, path: &str) -> bool {
        if path == self.old {
            return self.is_home && (!self.is_member || self.classes.last().is_some_and(|c| self.full.iter().any(|f| f.ends_with(&format!(".{c}.{}", self.old)))));
        }
        let is_own = |c: &String| self.full.iter().any(|f| f.ends_with(&format!(".{c}.{}", self.old)));
        if self.is_member && path.strip_prefix("self.") == Some(self.old) {
            return self.is_home && self.classes.last().is_some_and(is_own);
        }
        self.full.iter().any(|f| f == path || path.contains('.') && f.strip_suffix(path).is_some_and(|b| b.ends_with('.')) && (self.is_member || self.full.len() == 1))
    }

    fn string(&mut self, at: TextRange, content: &str) {
        self.paths(at);
        if content == self.old {
            self.bare.push(at);
        }
    }

    /// `package.module.name` wherever it stands in text, also with more behind it: `patch("shop.Cart.total")`.
    fn paths(&mut self, at: TextRange) {
        let text = self.s.str(at);
        let is_word = |c: char| c == '_' || c.is_alphanumeric();
        for full in self.full {
            for (i, _) in text.match_indices(full.as_str()) {
                let end = i + full.len();
                if !text[..i].ends_with(|c| is_word(c) || c == '.' || c == '/') && !text[end..].starts_with(is_word) {
                    self.edits.push(TextRange::at(at.start() + text::size(end - self.old.len()), text::size(self.old.len())));
                }
            }
        }
    }

    /// `Cart.total(…)` in text, where the module knows the class.
    fn members(&mut self, at: TextRange) {
        let text = self.s.str(at);
        let is_word = |c: char| c == '_' || c.is_alphanumeric();
        for full in self.full.iter().filter(|_| self.is_member) {
            let Some(class) = full.rsplit('.').nth(1) else { continue };
            let short = format!("{class}.{}", self.old);
            let mut places = text.match_indices(&short).map(|(i, _)| i).filter(|i| !text[..*i].ends_with(|c| is_word(c) || c == '.' || c == '/') && !text[i + short.len()..].starts_with(is_word)).peekable();
            let is_known = || crate::scopes::bound(self.s.body()).iter().any(|(n, _)| n == class);
            let has_its_own = || !self.is_home && self.s.body().iter().any(|b| matches!(b, Stmt::ClassDef(c) if c.name.as_str() == class));
            if places.peek().is_some() && is_known() && !has_its_own() {
                self.edits.extend(places.map(|i| TextRange::at(at.start() + text::size(i + class.len() + 1), text::size(self.old.len()))));
            }
        }
    }

    fn docstring(&mut self, at: TextRange) {
        self.paths(at);
        self.members(at);
        let text = self.s.str(at);
        let mut from = 0;
        while let Some(i) = text[from..].find('`') {
            let start = from + i + 1;
            let Some(len) = text[start..].find(['`', '\n']) else { break };
            from = start + len + 1;
            let inner = &text[start..start + len];
            let path = inner.trim_start_matches(['~', '!', '.']).trim_end_matches("()");
            // `` [`make`][shop.tools.make] ``, as MkDocs writes links.
            let is_link = || text.get(start + len + 1..).unwrap_or("").strip_prefix("][").is_some_and(|t| self.full.iter().any(|f| t.strip_prefix(f.as_str()).is_some_and(|t| t.starts_with(']'))));
            if path.ends_with(self.old) && (self.means(path) || path == self.old && is_link()) {
                let skipped = inner.len() - inner.trim_start_matches(['~', '!', '.']).len();
                let end = start + skipped + path.len();
                self.edits.push(TextRange::at(at.start() + text::size(end - self.old.len()), text::size(self.old.len())));
            }
        }
    }
}

impl<'n> SourceOrderVisitor<'n> for Mentions<'_, '_, '_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        match node {
            AnyNodeRef::StmtClassDef(c) => self.classes.push(c.name.to_string()),
            AnyNodeRef::StmtExpr(e) if e.value.is_string_literal_expr() => {
                self.docstring(e.range());
                return TraversalSignal::Skip;
            }
            AnyNodeRef::StringLiteral(l) => self.string(l.content_range(), &l.value),
            _ => {}
        }
        TraversalSignal::Traverse
    }

    fn leave_node(&mut self, node: AnyNodeRef<'n>) {
        if matches!(node, AnyNodeRef::StmtClassDef(_)) {
            self.classes.pop();
        }
    }
}

/// Where the class itself gives its objects this member.
pub fn given_at(db: &ProjectDatabase, class: &Place, name: &str) -> Vec<TextRange> {
    if !source_text(db, class.file).as_str().contains(name) {
        return vec![];
    }
    let s = Source::new(db, class.file);
    let Some(c) = members::class_at(&s, class.name) else { return vec![] };
    let mut out: Vec<TextRange> = scopes::bound(&c.body).into_iter().filter(|(n, _)| n == name).map(|(_, r)| r).collect();
    struct Finder<'a>(&'a str, &'a str, Vec<TextRange>);
    impl<'n> SourceOrderVisitor<'n> for Finder<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
            match node {
                AnyNodeRef::StmtClassDef(_) => return TraversalSignal::Skip,
                AnyNodeRef::ExprAttribute(a) if a.ctx.is_store() && a.attr.as_str() == self.1 && matches!(&*a.value, Expr::Name(n) if n.id == self.0) => self.2.push(a.attr.range()),
                _ => {}
            }
            TraversalSignal::Traverse
        }
    }
    for f in c.body.iter().filter_map(|b| b.as_function_def_stmt()) {
        let Some(first) = f.parameters.iter().next() else { continue };
        let mut finder = Finder(first.name().as_str(), name, vec![]);
        f.body.iter().for_each(|b| finder.visit_stmt(b));
        out.append(&mut finder.2);
    }
    out
}

/// What a class says of its members, those that `self.x = …` sets included.
fn members_of(c: &ast::StmtClassDef) -> FxHashSet<String> {
    struct Set<'a>(&'a str, FxHashSet<String>);
    impl<'n> SourceOrderVisitor<'n> for Set<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
            match node {
                AnyNodeRef::StmtClassDef(_) => return TraversalSignal::Skip,
                AnyNodeRef::ExprAttribute(a) if a.ctx.is_store() && matches!(&*a.value, Expr::Name(n) if n.id == self.0) => _ = self.1.insert(a.attr.to_string()),
                _ => {}
            }
            TraversalSignal::Traverse
        }
    }
    let mut names: FxHashSet<String> = scopes::bound(&c.body).into_iter().map(|(n, _)| n).collect();
    for f in c.body.iter().filter_map(|b| b.as_function_def_stmt()) {
        if let Some(first) = f.parameters.iter().next() {
            let mut set = Set(first.name().as_str(), std::mem::take(&mut names));
            f.body.iter().for_each(|b| set.visit_stmt(b));
            names = set.1;
        }
    }
    names.retain(|n| !n.starts_with("__"));
    names
}

/// `cls.name = …` in a metaclass gives its classes the attribute: the one for the others.
fn by_metaclass(db: &ProjectDatabase, line: &Line, name: &str) -> Vec<Place> {
    struct Finder<'n>(Vec<(&'n ast::StmtClassDef, &'n Expr)>);
    impl<'n> SourceOrderVisitor<'n> for Finder<'n> {
        fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
            if let AnyNodeRef::StmtClassDef(c) = node
                && let Some(m) = c.arguments.as_ref().and_then(|a| a.find_keyword("metaclass"))
            {
                self.0.push((c, &m.value));
            }
            TraversalSignal::Traverse
        }
    }
    if line.classes.is_empty() {
        return vec![];
    }
    let files: Vec<File> = db.project_files().filter(|f| source_text(db, *f).as_str().contains("metaclass=")).collect();
    let pairs = in_each(db, files, |db, file| {
        let s = Source::new(db, file);
        let mut all = Finder(vec![]);
        s.body().iter().for_each(|b| all.visit_stmt(b));
        let mut out = Vec::new();
        for (c, m) in all.0 {
            let found = salsa::attach(db, || ty_ide::goto_definition(db, db.program_file(file), m.end() - text::size(1)).into_iter().flat_map(|t| t.value.into_iter()).map(|t| Place { file: t.file(), name: t.focus_range() }).collect::<Vec<_>>());
            out.extend(found.into_iter().map(|m| (Place { file, name: c.name.range() }, m)));
        }
        out
    });
    let has = |all: &[Place], p: &Place| all.iter().any(|x| is_same(x, p));
    let mut out = Vec::new();
    for (class, meta) in pairs.into_iter().flatten().filter(|(_, m)| members::is_ours(db, m.file)) {
        let (ours, theirs) = (has(&line.classes, &class), has(&line.classes, &meta));
        if ours == theirs {
            continue;
        }
        let s = Source::new(db, meta.file);
        let sets = given_at(db, &meta, name).iter().any(|r| matches!(kind_at(&s, *r), Kind::Attribute(_)));
        if sets && !given_at(db, &class, name).is_empty() {
            out.push(if ours { meta } else { class });
        }
    }
    out
}

/// The first place in a scope that reads a name from further out.
fn read_inside(s: &Source, a: &Around, name: &str) -> Option<TextRange> {
    let of = |b: &[Stmt]| scopes::free(b, s.text.as_str()).into_iter().find(|f| f.name == name).map(|f| f.range);
    match a.node {
        AnyNodeRef::StmtFunctionDef(f) => of(&f.body),
        // Methods don't see the names of the class.
        AnyNodeRef::StmtClassDef(c) => scopes::free(&c.body, s.text.as_str()).into_iter().find(|f| f.name == name && !f.is_late).map(|f| f.range),
        AnyNodeRef::ModModule(m) => of(&m.body),
        n => n.as_expr_ref().and_then(|_| {
            struct Names<'a>(&'a str, Option<TextRange>);
            impl<'n> SourceOrderVisitor<'n> for Names<'_> {
                fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
                    if let AnyNodeRef::ExprName(n) = node
                        && n.id == self.0
                    {
                        self.1 = self.1.or(Some(n.range()));
                    }
                    TraversalSignal::Traverse
                }
            }
            let mut names = Names(name, None);
            n.visit_source_order(&mut names);
            names.1
        }),
    }
}

/// The word in a text, not as a part of another.
fn words<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = TextRange> + 'a {
    let is_part = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).filter(move |(i, _)| !text[..*i].ends_with(is_part) && !text[i + word.len()..].starts_with(is_part)).map(move |(i, _)| TextRange::at(text::size(i), text::size(word.len())))
}

/// Where a docstring describes a parameter: `:param int name:`, `name (int): …`, `name : int`, and `` `name` ``.
fn described(text: &str, name: &str) -> Vec<TextRange> {
    let mut out = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        for w in words(line, name) {
            let (before, after) = (&line[..w.start().to_usize()], &line[w.end().to_usize()..]);
            let is_quoted = before.ends_with('`') && after.starts_with('`');
            let trimmed = before.trim_start().trim_start_matches(['"', 'r']).trim_start_matches('*');
            let field = trimmed.strip_prefix(':').and_then(|t| t.split_whitespace().next());
            let is_field = field.is_some_and(|f| matches!(f, "param" | "parameter" | "arg" | "argument" | "key" | "keyword" | "kwarg" | "type")) && after.starts_with(':') && !trimmed[1..].contains(':');
            let rest = after.trim_start();
            let is_listed = trimmed.is_empty() && !before.contains('"') && (rest.starts_with(':') || rest.starts_with('(') && rest.contains("):"));
            if is_quoted || is_field || is_listed {
                out.push(w + text::size(start));
            }
        }
        start += line.len();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docstrings_name_parameters() {
        let found = |t: &str| described(t, "size").len();
        assert_eq!(found("\"\"\":param size: the size: big\n    :type size: int\n\n    Size, size\n"), 2);
        assert_eq!(found("\"\"\"Does.\n\n    Args:\n        size (int): how big, `size` or ``size``\n        *size: x\n        a: size\n"), 4);
        assert_eq!(found("\"\"\"Does.\n\n    size : int\n        The size: a.\n"), 1);
    }
}
