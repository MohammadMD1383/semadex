//! Changes the parameters of a function, in all overrides and with all calls.

use crate::actions::Offer;
use crate::imports::{Edits, ProjectFiles, Source};
use crate::moving::Change;
use crate::{cycles, scopes, text};
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_python_ast::find_node::covering_node;
use ruff_python_ast::token::parenthesized_range;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef, AnyParameterRef, Expr, ExprRef, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::HasType;
use ty_python_semantic::types::{Type, certainty, written};

pub const WHAT: &str = "signature";

/// Decorators that leave the parameters to whoever calls the function.
const PLAIN: &[&str] = &[
    "staticmethod", "classmethod", "abstractmethod", "override", "final", "cache", "lru_cache", "contextmanager", "asynccontextmanager", "wraps",
    "deprecated", "no_type_check", "coroutine", "overload",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    PositionOnly,
    Any,
    Rest,
    KeywordOnly,
    Keywords,
}

#[derive(Clone, Debug, PartialEq)]
struct Parameter {
    name: String,
    kind: Kind,
    annotation: Option<String>,
    default: Option<String>,
}

impl Parameter {
    fn is_positional(&self) -> bool {
        matches!(self.kind, Kind::PositionOnly | Kind::Any)
    }

    fn text(&self) -> String {
        let stars = match self.kind {
            Kind::Rest => "*",
            Kind::Keywords => "**",
            _ => "",
        };
        let mut out = format!("{stars}{}", self.name);
        if let Some(a) = &self.annotation {
            out += &format!(": {a}");
        }
        if let Some(d) = &self.default {
            out += &if self.annotation.is_some() { format!(" = {d}") } else { format!("={d}") };
        }
        out
    }
}

fn read(p: &ast::Parameters, text: &str) -> Vec<Parameter> {
    let of = |r: TextRange| text[r].to_string();
    p.iter_source_order()
        .map(|x| {
            let kind = match x {
                AnyParameterRef::Variadic(v) if p.vararg.as_ref().is_some_and(|a| a.range() == v.range()) => Kind::Rest,
                AnyParameterRef::Variadic(_) => Kind::Keywords,
                AnyParameterRef::NonVariadic(n) if p.posonlyargs.iter().any(|a| a.range() == n.range()) => Kind::PositionOnly,
                AnyParameterRef::NonVariadic(n) if p.kwonlyargs.iter().any(|a| a.range() == n.range()) => Kind::KeywordOnly,
                AnyParameterRef::NonVariadic(_) => Kind::Any,
            };
            // A default may stand in parentheses, up to the end of the parameter.
            let default = x.default().map(|d| {
                let after = x.annotation().map_or(x.name().end(), Ranged::end);
                let from = text[TextRange::new(after, d.start())].find('=').map_or(d.start(), |i| after + text::size(i + 1));
                text[TextRange::new(from, x.range().end())].trim().to_string()
            });
            Parameter { name: x.name().to_string(), kind, annotation: x.annotation().map(|a| of(a.range())), default }
        })
        .collect()
}

fn shown(all: &[Parameter]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, p) in all.iter().enumerate() {
        if p.kind == Kind::KeywordOnly && !all[..i].iter().any(|b| matches!(b.kind, Kind::Rest | Kind::KeywordOnly)) {
            out.push("*".to_string());
        }
        out.push(p.text());
        if p.kind == Kind::PositionOnly && all.get(i + 1).is_none_or(|n| n.kind != Kind::PositionOnly) {
            out.push("/".to_string());
        }
    }
    out
}

/// A function definition, where it stands.
#[derive(Clone)]
pub struct Place {
    pub file: File,
    pub name: TextRange,
}

pub struct Found<'a> {
    pub function: &'a ast::StmtFunctionDef,
    pub class: Option<&'a ast::StmtClassDef>,
}

/// The function whose name is at this place.
pub fn function_at<'a>(body: &'a [Stmt], at: TextRange) -> Option<Found<'a>> {
    struct Finder<'a> {
        at: TextRange,
        classes: Vec<&'a ast::StmtClassDef>,
        found: Option<Found<'a>>,
    }
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if self.found.is_some() || !node.range().contains_range(self.at) {
                return TraversalSignal::Skip;
            }
            match node {
                AnyNodeRef::StmtFunctionDef(f) if f.name.range().contains_range(self.at) || self.at.contains_range(f.name.range()) => {
                    let class = self.classes.last().copied().filter(|c| c.body.iter().any(|s| s.range() == f.range()));
                    self.found = Some(Found { function: f, class });
                }
                AnyNodeRef::StmtClassDef(c) => self.classes.push(c),
                _ => {}
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder { at, classes: vec![], found: None };
    body.iter().for_each(|s| f.visit_stmt(s));
    f.found
}

/// A selected line counts as its first name after `def`.
pub fn chosen(s: &Source, range: TextRange) -> TextRange {
    let line = TextRange::new(s.line_start(range.start()), s.line_end(range.start()));
    let words = s.str(line);
    match words.trim_start().strip_prefix("async ").unwrap_or(words.trim_start()).strip_prefix("def ") {
        Some(rest) if !range.is_empty() => {
            let start = line.end() - text::size(rest.len());
            let len = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
            TextRange::at(start, text::size(len))
        }
        _ => range,
    }
}

pub fn is_method(f: &Found) -> bool {
    f.class.is_some() && !decorators(f.function).any(|(n, _)| n == "staticmethod")
}

pub fn decorators(f: &ast::StmtFunctionDef) -> impl Iterator<Item = (&str, TextRange)> {
    f.decorator_list.iter().map(|d| {
        let mut e = &d.expression;
        if let Expr::Call(c) = e {
            e = &c.func;
        }
        let name = match e {
            Expr::Name(n) => n.id.as_str(),
            Expr::Attribute(a) => a.attr.as_str(),
            _ => "",
        };
        (name, d.range())
    })
}

pub fn offer(db: &ProjectDatabase, file: File, range: TextRange) -> Option<Offer> {
    text::disk_path(db, file)?;
    let s = Source::new(db, file);
    let f = function_at(s.body(), chosen(&s, range))?;
    let name = f.function.name.as_str();
    let is_special = name.starts_with("__") && name.ends_with("__") && !matches!(name, "__init__" | "__call__");
    if is_special || decorators(f.function).any(|(n, _)| matches!(n, "property" | "cached_property" | "setter" | "getter" | "deleter")) {
        return None;
    }
    let mut now = read(&f.function.parameters, s.text.as_str());
    if is_method(&f) && now.first().is_some_and(Parameter::is_positional) {
        now.remove(0);
    }
    let result = f.function.returns.as_ref().map(|r| format!(" -> {}", s.str(r.range()))).unwrap_or_default();
    Some(Offer {
        what: WHAT,
        title: format!("Change the signature of `{name}`, with all calls: the names of the parameters that stay, and new ones as `c: int = 1`"),
        kind: "refactor.rewrite.signature",
        new_name: Some(shown(&now).join(", ") + &result),
        refused: None,
    })
}

/// What the agent asked for, as far as it can be read without the function.
#[derive(Clone)]
struct Wish {
    parameters: Vec<Parameter>,
    result: Option<String>,
}

impl Wish {
    /// The same for an override: what stays as it is in the first function also stays in the others.
    fn for_others(&self, f: &Found, s: &Source, first: &Plan) -> Wish {
        let mut out = self.clone();
        for p in &mut out.parameters {
            if first.old.iter().any(|o| o.name == p.name && o.annotation == p.annotation && o.default == p.default) {
                (p.annotation, p.default) = (None, None);
            }
        }
        let was = f.function.returns.as_ref().map(|r| s.str(r.range()));
        out.result = out.result.filter(|r| was != Some(r.as_str()));
        out
    }
}

pub fn has_types(f: &ast::StmtFunctionDef) -> bool {
    f.returns.is_some() || f.parameters.iter().any(|p| p.annotation().is_some())
}

fn wish(text: &str) -> Result<Wish, String> {
    let (list, result) = match text.rsplit_once("->") {
        Some((l, r)) if l.matches(['(', '[']).count() == l.matches([')', ']']).count() => (l.trim(), Some(r.trim().to_string())),
        _ => (text.trim(), None),
    };
    let list = match list.strip_prefix('(').and_then(|l| l.strip_suffix(')')) {
        Some(inner) => inner,
        None => list,
    };
    // Values in front of parameters without one are for the callers; Python wouldn't read that.
    let mut out: Vec<Parameter> = Vec::new();
    let mut kind = Kind::Any;
    for part in parts(list) {
        match part {
            "" => {}
            "/" => out.iter_mut().for_each(|p| p.kind = Kind::PositionOnly),
            "*" => kind = Kind::KeywordOnly,
            _ => {
                let code = format!("def _({part}): ...");
                let wrong = || format!("`{part}` is not a parameter; write `name`, `name: type` or `name: type = value`");
                let parsed = ruff_python_parser::parse_module(&code).map_err(|_| wrong())?;
                let Some(Stmt::FunctionDef(f)) = parsed.syntax().body.first() else { return Err(wrong()) };
                let mut p = read(&f.parameters, &code).pop().ok_or_else(wrong)?;
                match p.kind {
                    Kind::Rest => kind = Kind::KeywordOnly,
                    Kind::Any => p.kind = kind,
                    _ => {}
                }
                if out.iter().any(|o| o.name == p.name) {
                    return Err(format!("`{}` is there twice", p.name));
                }
                out.push(p);
            }
        }
    }
    Ok(Wish { parameters: out, result })
}

/// Splits at commas outside of brackets and strings.
pub fn parts(list: &str) -> Vec<&str> {
    let (mut out, mut start, mut depth, mut quote) = (vec![], 0, 0i32, None);
    let mut escaped = false;
    for (i, c) in list.char_indices() {
        match (quote, c) {
            (Some(_), _) if escaped => escaped = false,
            (Some(_), '\\') => escaped = true,
            (Some(q), _) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth -= 1,
            (None, ',') if depth == 0 => {
                out.push(list[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(list[start..].trim());
    out
}

/// One parameter afterwards.
#[derive(Clone)]
struct New {
    /// Its place among the old ones.
    was: Option<usize>,
    now: Parameter,
    /// What callers pass that don't give it.
    passed: Option<String>,
}

/// The new parameters for a function that has these. `names` tells how an override calls what the first function names otherwise.
fn planned(old: &[Parameter], wish: &Wish, names: &FxHashMap<String, String>, extra: &[usize]) -> Vec<New> {
    let mut out: Vec<New> = Vec::new();
    for w in &wish.parameters {
        let name = names.get(&w.name).unwrap_or(&w.name);
        let was = old.iter().position(|o| o.name == *name);
        let mut now = match was {
            Some(i) if w.annotation.is_none() && w.default.is_none() => Parameter { kind: w.kind, ..old[i].clone() },
            _ => Parameter { name: name.clone(), ..w.clone() },
        };
        if let Some(i) = was
            && matches!(old[i].kind, Kind::Rest | Kind::Keywords)
        {
            now.kind = old[i].kind;
        }
        out.push(New { was, now, passed: None });
    }
    for i in extra {
        let at = out.iter().position(|n| old[*i].is_positional() && !n.now.is_positional() || n.now.kind == Kind::Keywords).unwrap_or(out.len());
        out.insert(at, New { was: Some(*i), now: old[*i].clone(), passed: None });
    }
    // A value in front of a parameter without one can't be a default.
    let last = out.iter().rposition(|n| n.now.is_positional() && n.now.default.is_none()).unwrap_or(0);
    for (i, n) in out.iter_mut().enumerate() {
        let had = n.was.and_then(|w| old[w].default.clone());
        if n.now.is_positional() && i < last && n.now.default.is_some() {
            n.passed = n.now.default.take();
        } else if n.now.default.is_none() {
            n.passed = had;
        }
    }
    out
}

/// Whether every call that fits the old parameters fits the new ones and means the same.
fn is_compatible(old: &[Parameter], new: &[New]) -> bool {
    let kept = |i: usize| new.iter().any(|n| n.was == Some(i));
    let positional = |k: Kind| matches!(k, Kind::PositionOnly | Kind::Any);
    let same_order = old.iter().enumerate().filter(|(_, o)| o.is_positional()).all(|(i, o)| {
        new.get(i).is_some_and(|n| n.was == Some(i) && positional(n.now.kind) && (o.kind == n.now.kind || n.now.kind == Kind::Any) && (o.default.is_none() || n.now.default.is_some()))
    });
    let rest_moves = old.iter().any(|o| o.kind == Kind::Rest) && new.iter().any(|n| n.was.is_none() && n.now.is_positional());
    (0..old.len()).all(kept) && same_order && !rest_moves && new.iter().all(|n| n.was.is_some() || n.now.default.is_some() || !n.now.is_positional() && n.now.kind != Kind::KeywordOnly)
        && new.iter().all(|n| n.now.kind != Kind::KeywordOnly || n.now.default.is_some() || n.was.is_some_and(|w| old[w].default.is_none()))
}

/// Functions that share one signature, and what they are called by.
pub struct Family {
    pub members: Vec<Place>,
    /// Classes whose constructor it is.
    pub built: Vec<Place>,
}

fn same_place(a: &Place, b: &Place) -> bool {
    a.file == b.file && a.name == b.name
}

pub fn family(db: &ProjectDatabase, s: &Source, f: &Found) -> Result<Family, String> {
    let own = Place { file: s.file, name: f.function.name.range() };
    let Some(class) = f.class else { return Ok(Family { members: vec![own], built: vec![] }) };
    let name = f.function.name.as_str();
    let start = Place { file: s.file, name: class.name.range() };
    let item = |i: ty_ide::TypeHierarchyItem| Place { file: i.file, name: i.selection_range };
    let below = |c: &Place| -> Vec<Place> { crate::members::below(db, c).into_iter().map(|(_, p)| p).collect() };
    let is_ours = |c: &Place| text::disk_path(db, c.file).is_some_and(text::is_code) && is_of_project(db, c.file);
    if name == "__init__" {
        let mut built = vec![start.clone()];
        let mut work = vec![start];
        while let Some(c) = work.pop() {
            for b in below(&c) {
                if is_ours(&b) && !built.iter().any(|x| same_place(x, &b)) && method_of(db, &b, name)?.is_none() {
                    built.push(b.clone());
                    work.push(b);
                }
            }
        }
        return Ok(Family { members: vec![own], built });
    }
    let mut classes = vec![start.clone()];
    let mut work = vec![start];
    let mut members = vec![own];
    // Every class above that has it, everything below those.
    while let Some(c) = work.pop() {
        let mut above = vec![c.clone()];
        while let Some(a) = above.pop() {
            for up in ty_ide::type_hierarchy_supertypes(db, db.program_file(a.file), a.name.start()).into_iter().filter(|t| t.name.as_str() != "object") {
                let title = up.name.to_string();
                let up = item(up);
                if classes.iter().any(|x| same_place(x, &up)) {
                    continue;
                }
                let found = method_of(db, &up, name);
                if !is_ours(&up) && !matches!(found, Ok(None)) {
                    return Err(format!("`{title}.{name}`, which it overrides, is not part of the project"));
                }
                if let Some(m) = found? {
                    classes.push(up.clone());
                    work.push(up.clone());
                    members.push(m);
                }
                above.push(up);
            }
        }
        for b in below(&c) {
            if is_ours(&b) && !classes.iter().any(|x| same_place(x, &b)) {
                members.extend(method_of(db, &b, name)?);
                classes.push(b.clone());
                work.push(b);
            }
        }
    }
    Ok(Family { members, built: vec![] })
}

fn is_of_project(db: &ProjectDatabase, file: File) -> bool {
    ty_project::Db::project(db).files(db).contains(file)
}

/// What a stub `a.pyi` next to `a.py` says about the same function, or the function that a stub is about.
pub fn twins(db: &ProjectDatabase, at: &Place) -> Vec<Place> {
    let other = || {
        let path = text::disk_path(db, at.file)?;
        let other = match path.extension()? {
            "pyi" => path.with_extension("py"),
            "py" => path.with_extension("pyi"),
            _ => return None,
        };
        ruff_db::files::system_path_to_file(db, &other).ok()
    };
    let Some(other) = other() else { return vec![] };
    let s = Source::new(db, at.file);
    let Some(f) = function_at(s.body(), at.name) else { return vec![] };
    let there = Source::new(db, other);
    let body = match f.class {
        Some(c) if s.body().iter().any(|b| b.range() == c.range()) => there.body().iter().filter_map(|b| b.as_class_def_stmt()).find(|x| x.name.as_str() == c.name.as_str()).map_or(&[][..], |c| &c.body),
        None if s.body().iter().any(|b| b.range() == f.function.range()) => there.body(),
        _ => return vec![],
    };
    body.iter().filter_map(|b| b.as_function_def_stmt()).filter(|x| x.name.as_str() == f.function.name.as_str()).map(|x| Place { file: other, name: x.name.range() }).collect()
}

/// The method of this name in the class itself.
fn method_of(db: &ProjectDatabase, class: &Place, name: &str) -> Result<Option<Place>, String> {
    let s = Source::new(db, class.file);
    let node = covering_node(s.parsed.syntax().into(), class.name);
    let Some(AnyNodeRef::StmtClassDef(c)) = node.ancestors().find(|n| matches!(n, AnyNodeRef::StmtClassDef(_))) else { return Ok(None) };
    let all: Vec<&ast::StmtFunctionDef> = c.body.iter().filter_map(|b| b.as_function_def_stmt()).filter(|f| f.name.as_str() == name).collect();
    if let Some((_, at)) = scopes::bound(&c.body).iter().find(|(n, at)| n == name && !all.iter().any(|f| f.name.range() == *at)) {
        return Err(format!("{}: `{name}` is no plain function there", s.place(at.start())));
    }
    match all.as_slice() {
        [] => Ok(None),
        [f] => Ok(Some(Place { file: class.file, name: f.name.range() })),
        [_, second, ..] => Err(format!("{}: `{name}` is defined more than once there", s.place(second.name.start()))),
    }
}

/// How the parts of one function change.
struct Plan {
    old: Vec<Parameter>,
    new: Vec<New>,
    /// Whether calls leave out the first one.
    has_receiver: bool,
    is_class_method: bool,
}

/// What a request gives: the change, and what the agent should look at itself.
pub fn done(db: &ProjectDatabase, file: File, range: TextRange, wanted: &str) -> Result<(Change, Option<String>), String> {
    let s = Source::new(db, file);
    let f = function_at(s.body(), chosen(&s, range)).ok_or("no function is defined here")?;
    let name = f.function.name.to_string();
    let mut wish = wish(wanted)?;
    let first = plan_of(&s, &f, &mut wish, None)?;
    let mut family = family(db, &s, &f)?;
    for m in family.members.clone() {
        let twins = twins(db, &m);
        if twins.len() > 1 {
            return Err(format!("{}: `{name}` is defined more than once there", Source::new(db, twins[1].file).place(twins[1].name.start())));
        }
        for t in twins {
            if !family.members.iter().any(|x| same_place(x, &t)) {
                family.members.push(t);
            }
        }
    }
    let is_easy = is_compatible(&first.old, &first.new);
    let mut change = Change::default();
    let mut plans: Vec<(Place, Plan)> = Vec::new();
    let mut for_others = wish.for_others(&f, &s, &first);
    let mut passes_all = Vec::new();
    for m in &family.members {
        let s = Source::new(db, m.file);
        let Some(f) = function_at(s.body(), m.name) else { continue };
        let is_first = m.file == file && m.name == family.members[0].name;
        let mut plan = if is_first { plan_of(&s, &f, &mut wish, None)? } else { plan_of(&s, &f, &mut for_others, Some(&first))? };
        if !is_first && !has_types(f.function) {
            for n in &mut plan.new {
                n.now.annotation = None;
            }
        }
        if let Some(n) = plan.new.iter().find(|n| plan.new.iter().filter(|x| x.now.name == n.now.name).count() > 1) {
            return Err(format!("{}: `{}` is a parameter there already", s.place(m.name.start()), n.now.name));
        }
        // `def f(self, *args, **kwargs)` hands on whatever it gets.
        if !is_first && plan.old.iter().skip(usize::from(plan.has_receiver)).all(|p| matches!(p.kind, Kind::Rest | Kind::Keywords)) {
            passes_all.push(m.clone());
            continue;
        }
        // `def f(self, a, *args, **kwargs)` takes the rest as well, as long as `a` stays where it is.
        let theirs = |kind: Kind| first.old.iter().any(|p| p.kind == kind);
        let has = |kind: Kind| plan.old.iter().any(|p| p.kind == kind);
        if !is_first && (has(Kind::Rest) && !theirs(Kind::Rest) || has(Kind::Keywords) && !theirs(Kind::Keywords)) {
            let named = plan.old.iter().filter(|p| p.is_positional()).count();
            let stays = first.new.iter().take(named).enumerate().all(|(i, n)| n.was == Some(i)) && first.new.len() >= named;
            let takes = |n: &New| match n.now.kind {
                Kind::KeywordOnly | Kind::Keywords => has(Kind::Keywords),
                _ => has(Kind::Rest) && has(Kind::Keywords),
            };
            let others_stay = plan.old.iter().filter(|p| p.kind == Kind::KeywordOnly).all(|p| first.new.iter().any(|n| n.now.name == p.name));
            if stays && others_stay && plan.has_receiver == first.has_receiver && first.new.iter().skip(named).all(takes) {
                passes_all.push(m.clone());
                continue;
            }
            return Err(format!("{}: this override takes the rest as `*args` or `**kwargs`, so change it by hand first", s.place(f.function.name.start())));
        }
        plans.push((m.clone(), plan));
    }

    // The calls, by file.
    let mut uses: Vec<(File, TextRange, usize, bool)> = Vec::new();
    for (n, (m, _)) in plans.iter().enumerate() {
        for r in ty_ide::find_references(db, db.program_file(m.file), m.name.start(), false).into_iter().flatten() {
            uses.push((r.file(), r.range(), n, false));
        }
    }
    for m in &passes_all {
        for r in ty_ide::find_references(db, db.program_file(m.file), m.name.start(), false).into_iter().flatten() {
            uses.push((r.file(), r.range(), 0, false));
        }
    }
    for c in &family.built {
        for r in ty_ide::find_references(db, db.program_file(c.file), c.name.start(), false).into_iter().flatten() {
            uses.push((r.file(), r.range(), 0, true));
        }
        uses.extend(own_constructions(db, c).into_iter().map(|r| (c.file, r, 0, true)));
    }
    uses.sort_by_key(|(f, r, ..)| (*f, r.start()));
    uses.dedup_by_key(|(f, r, ..)| (*f, *r));
    let mut by_file: FxHashMap<File, Vec<Call>> = FxHashMap::default();
    for (file, range, n, builds) in &uses {
        let s = Source::new(db, *file);
        let plan = &plans[*n].1;
        match call_at(&s, *range, plan, *builds, is_easy, &name)? {
            Some(c) => by_file.entry(*file).or_default().push(Call { plan: *n, ..c }),
            None => continue,
        }
    }

    // Arguments that go away may name parameters that do.
    let mut dropped: FxHashMap<File, Vec<TextRange>> = FxHashMap::default();
    for (file, calls) in by_file {
        let s = Source::new(db, file);
        let mut edits: Edits = Vec::new();
        let mut calls = calls;
        // Inner calls first: their new text goes into the outer ones.
        calls.sort_by_key(|c| std::cmp::Reverse(c.arguments.start()));
        for c in &calls {
            let away = rewrite_call(&s, c, &plans[c.plan].1, &mut edits)?;
            dropped.entry(file).or_default().extend(away);
        }
        change.add(db, file, edits);
    }
    let mut imported: FxHashMap<File, Vec<String>> = FxHashMap::default();
    for (m, plan) in &plans {
        let s = Source::new(db, m.file);
        let Some(f) = function_at(s.body(), m.name) else { continue };
        let none = vec![];
        let is_first = m.file == file && m.name == family.members[0].name;
        let asked = if is_first { &wish } else { &for_others };
        let result = asked.result.as_ref().filter(|_| is_first || has_types(f.function));
        let edits = rewrite_definition(&s, &f, plan, result, dropped.get(&m.file).unwrap_or(&none))?;
        if m.file != file {
            let texts = plan.new.iter().filter(|n| n.was.is_none_or(|w| plan.old[w] != n.now)).flat_map(|n| [&n.now.annotation, &n.now.default]).flatten();
            imported.entry(m.file).or_default().extend(texts.chain(result).cloned());
        }
        change.add(db, m.file, edits);
    }
    for (to, texts) in imported {
        let (from, to) = (Source::new(db, file), Source::new(db, to));
        let known: FxHashSet<String> = scopes::bound(from.body()).into_iter().map(|(n, _)| n).collect();
        let mut names: Vec<String> = Vec::new();
        for t in &texts {
            if let Ok(e) = ruff_python_parser::parse_expression(t) {
                names.extend(scopes::free_in(&e.syntax().body, t).into_iter().map(|f| f.name).filter(|n| known.contains(n)));
            }
        }
        names.sort();
        names.dedup();
        let ((a, a_init), (b, b_init)) = (crate::members::module(db, &from), crate::members::module(db, &to));
        let edits = crate::relocate::bring((&from, &a, a_init), (&to, &b, b_init), &names.iter().map(String::as_str).collect::<Vec<_>>())?;
        change.add(db, to.file, edits);
    }
    let unsure = if is_easy || f.class.is_none() || name == "__init__" { vec![] } else { unknown_receivers(db, &name, &uses.iter().map(|(f, r, ..)| (*f, *r)).collect()) };
    let listed = |all: &[String]| format!("{}{}", all[..all.len().min(8)].join(", "), if all.len() > 8 { format!(" and {} more", all.len() - 8) } else { String::new() });
    let mut notes = Vec::new();
    if !unsure.is_empty() {
        notes.push(format!("not changed, because the type before `.{name}(` is unknown there: {}", listed(&unsure)));
    }
    if name == "__call__" && !is_easy {
        notes.push("calls of its objects where their type is unknown are not changed and can't be listed, such as `self.validator(…)`".to_string());
    }
    let together = if is_easy { vec![] } else { put_together(db, &name) };
    if !together.is_empty() {
        notes.push(format!("`{name}` may also be called through a name that is put together there: {}", listed(&together)));
    }
    Ok((change, (!notes.is_empty()).then(|| notes.join("\n"))))
}

fn plan_of(s: &Source, f: &Found, wish: &mut Wish, like: Option<&Plan>) -> Result<Plan, String> {
    let old = read(&f.function.parameters, s.text.as_str());
    let place = s.place(f.function.name.start());
    let has_receiver = is_method(f) && old.first().is_some_and(Parameter::is_positional);
    let is_class_method = decorators(f.function).any(|(n, _)| n == "classmethod");
    if decorators(f.function).any(|(n, _)| n == "overload") {
        return Err(format!("{place}: it has overloads"));
    }
    let own = usize::from(has_receiver);
    if has_receiver && like.is_none() && wish.parameters.first().is_none_or(|p| p.name != old[0].name) {
        wish.parameters.insert(0, Parameter { annotation: None, default: None, ..old[0].clone() });
    }
    // Overrides can name things in their own way: what stands at the same place is the same.
    let mut names: FxHashMap<String, String> = FxHashMap::default();
    let mut extra: Vec<usize> = Vec::new();
    if let Some(first) = like {
        let theirs = usize::from(first.has_receiver);
        if has_receiver && first.has_receiver {
            names.insert(first.old[0].name.clone(), old[0].name.clone());
        }
        for (i, o) in old.iter().enumerate().skip(own) {
            let same_place = first.old.get(i - own + theirs);
            let same_name = first.old.iter().any(|p| p.name == o.name);
            match same_place {
                _ if same_name => {}
                Some(p) if p.is_positional() && o.is_positional() && !old.iter().any(|x| x.name == p.name) => {
                    names.insert(p.name.clone(), o.name.clone());
                }
                _ => extra.push(i),
            }
        }
    }
    let new = planned(&old, wish, &names, &extra);
    let plan = Plan { new, has_receiver, is_class_method, old };
    if !is_compatible(&plan.old, &plan.new)
        && let Some((_, at)) = decorators(f.function).find(|(n, _)| !PLAIN.contains(n))
    {
        return Err(format!("{}: `{}` may call it in its own way", s.place(at.start()), s.str(at)));
    }
    Ok(plan)
}

/// `cls(…)`, `type(self)(…)` and `self.__class__(…)` in the class.
pub fn own_constructions(db: &ProjectDatabase, class: &Place) -> Vec<TextRange> {
    struct Calls<'a>(&'a str, Vec<TextRange>);
    impl<'a> SourceOrderVisitor<'a> for Calls<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::ExprCall(c) = node
                && matches!(&self.0[c.func.range()], "cls" | "type(self)" | "self.__class__")
            {
                self.1.push(c.func.range());
            }
            TraversalSignal::Traverse
        }
    }
    let s = Source::new(db, class.file);
    let node = covering_node(s.parsed.syntax().into(), class.name);
    let Some(AnyNodeRef::StmtClassDef(c)) = node.ancestors().find(|n| matches!(n, AnyNodeRef::StmtClassDef(_))) else { return vec![] };
    let mut calls = Calls(s.text.as_str(), vec![]);
    c.body.iter().for_each(|b| calls.visit_stmt(b));
    calls.1
}

/// One call of the function.
struct Call {
    plan: usize,
    arguments: TextRange,
    /// Parameters that the call can't give, such as `self`.
    given: usize,
    positional: Vec<Argument>,
    named: Vec<Argument>,
}

struct Argument {
    name: Option<String>,
    range: TextRange,
    /// With its name.
    full: TextRange,
    is_starred: bool,
    needs_parentheses: bool,
}

/// Whether a class goes somewhere that may call it. `above` is what stands around its parent.
pub fn is_handed_on(s: &Source, own: TextRange, parent: Option<AnyNodeRef>, above: Option<AnyNodeRef>) -> bool {
    match parent {
        Some(AnyNodeRef::Keyword(k)) => k.value.range() == own,
        Some(AnyNodeRef::Decorator(_) | AnyNodeRef::StmtReturn(_) | AnyNodeRef::StmtAssign(_)) => true,
        Some(AnyNodeRef::StmtAnnAssign(a)) => a.value.as_ref().is_some_and(|v| v.range() == own),
        Some(AnyNodeRef::Arguments(_)) => match above {
            Some(AnyNodeRef::ExprCall(c)) => {
                let f = s.str(c.func.range());
                f.ends_with("partial") || f == "map" || f.ends_with("defaultdict")
            }
            _ => false,
        },
        _ => false,
    }
}

/// None for what is no call and needs no change.
fn call_at(s: &Source, range: TextRange, plan: &Plan, builds: bool, is_easy: bool, name: &str) -> Result<Option<Call>, String> {
    let node = covering_node(s.parsed.syntax().into(), range);
    let mut around = node.ancestors().skip_while(|n| !n.is_expression() && !matches!(n, AnyNodeRef::Alias(_)));
    let Some(mut own) = around.next() else { return Ok(None) };
    if matches!(own, AnyNodeRef::Alias(_)) {
        return Ok(None);
    }
    let mut parent = around.next();
    if let Some(AnyNodeRef::ExprAttribute(a)) = parent
        && a.attr.range() == range
    {
        own = AnyNodeRef::ExprAttribute(a);
        parent = around.next();
    }
    let call = match parent {
        Some(AnyNodeRef::ExprCall(c)) if c.func.range() == own.range() => c,
        _ if builds => {
            // A class has many uses that make no object.
            let is_handed_on = is_handed_on(s, own.range(), parent, around.next());
            return if is_handed_on && !is_easy { Err(format!("{}: `{}` is handed on there, and may be called with the old arguments", s.place(range.start()), s.str(own.range()))) } else { Ok(None) };
        }
        _ => {
            let is_import_or_name = own.as_expr_ref().is_none();
            // `del f`, `f = …`, an entry of `__all__` or a decorated `@f.register`.
            if is_easy || is_import_or_name || matches!(own, AnyNodeRef::ExprStringLiteral(_)) || is_only_named(parent) {
                return Ok(None);
            }
            return Err(format!("{}: `{name}` is not called there but handed on, and may be called with the old arguments", s.place(range.start())));
        }
    };
    let is_bound = match call.func.inferred_type(&s.model) {
        _ if builds => true,
        Some(Type::FunctionLiteral(_)) => false,
        // `Class.method(x)` on a class that ty knows, against a value.
        _ => !matches!(&*call.func, Expr::Attribute(a) if matches!(a.value.inferred_type(&s.model), Some(Type::ClassLiteral(_))) && !plan.is_class_method),
    };
    let given = usize::from(plan.has_receiver && (is_bound || plan.is_class_method));
    let outer = AnyNodeRef::Arguments(&call.arguments);
    let whole = |e: &Expr| parenthesized_range(ExprRef::from(e), outer, s.parsed.tokens(s.db)).filter(|r| *r != call.arguments.range()).unwrap_or(e.range());
    let positional = call.arguments.args.iter().map(|a| Argument {
        name: None,
        range: whole(a),
        full: whole(a),
        is_starred: a.is_starred_expr(),
        needs_parentheses: matches!(a, Expr::Generator(g) if !g.parenthesized) || a.is_named_expr() && whole(a) == a.range(),
    });
    let named = call.arguments.keywords.iter().map(|k| Argument {
        name: k.arg.as_ref().map(|n| n.to_string()),
        range: whole(&k.value),
        full: k.range(),
        is_starred: k.arg.is_none(),
        needs_parentheses: false,
    });
    Ok(Some(Call { plan: 0, arguments: call.arguments.range(), given, positional: positional.collect(), named: named.collect() }))
}

/// Places that only talk about a function.
pub fn is_only_named(parent: Option<AnyNodeRef>) -> bool {
    match parent {
        Some(AnyNodeRef::StmtExpr(_) | AnyNodeRef::StmtDelete(_) | AnyNodeRef::ExprCompare(_)) => true,
        // `f.cache_clear()`, `f.short_description = "…"`.
        Some(AnyNodeRef::ExprAttribute(_)) => true,
        _ => false,
    }
}

/// Adds the edit for one call. Returns the arguments that go away.
fn rewrite_call(s: &Source, c: &Call, plan: &Plan, edits: &mut Edits) -> Result<Vec<TextRange>, String> {
    let place = || s.place(c.arguments.start());
    let all = s.text.as_str();
    // The text of an argument, with the calls in it changed already.
    let mut taken: Vec<TextRange> = Vec::new();
    let inner = |r: TextRange, edits: &Edits| {
        let own: Edits = edits.iter().filter(|(e, _)| r.contains_range(*e)).map(|(e, t)| (*e - r.start(), t.clone())).collect();
        let mut own = own;
        own.sort_by_key(|(r, _)| r.start());
        cycles::apply(&all[r], &own)
    };
    let of = |a: &Argument, edits: &Edits| {
        let t = inner(a.range, edits);
        if a.needs_parentheses { format!("({t})") } else { t }
    };
    let old_positional: Vec<usize> = (c.given..plan.old.len()).filter(|i| plan.old[*i].is_positional()).collect();
    let rest = plan.old.iter().position(|o| o.kind == Kind::Rest);

    // Who gives which parameter.
    let mut by_old: FxHashMap<usize, &Argument> = FxHashMap::default();
    let mut by_position: FxHashSet<usize> = FxHashSet::default();
    let mut more: Vec<&Argument> = Vec::new();
    let mut starred: Option<usize> = None;
    for (n, a) in c.positional.iter().enumerate() {
        if a.is_starred && starred.is_none() {
            starred = Some(n);
        }
        match old_positional.get(n) {
            Some(i) if starred.is_none() => {
                by_old.insert(*i, a);
                by_position.insert(*i);
            }
            _ => more.push(a),
        }
    }
    let mut others: Vec<&Argument> = Vec::new();
    for a in &c.named {
        let i = a.name.as_ref().and_then(|n| plan.old.iter().position(|o| o.name == *n && matches!(o.kind, Kind::Any | Kind::KeywordOnly)));
        match i {
            Some(i) => _ = by_old.insert(i, a),
            None => others.push(a),
        }
    }
    if let Some(name) = others.iter().filter_map(|a| a.name.as_ref()).find(|n| plan.new.iter().any(|p| p.was.is_none() && p.now.name == **n)) {
        // It was wrong so far, and is right with the new parameter.
        if is_compatible(&plan.old, &plan.new) && !plan.old.iter().any(|o| o.kind == Kind::Keywords) {
            return Ok(vec![]);
        }
        return Err(format!("{}: it passes a `{name}` already", place()));
    }
    let has_keywords = others.iter().any(|a| a.is_starred);
    // Behind all others, it only fills `*args`.
    let is_rest_only = starred.is_some_and(|n| n >= old_positional.len()) && rest.is_some();
    if let Some(n) = starred.filter(|_| !is_rest_only) {
        // From there on the places have to be the same.
        let tail = &old_positional[n.min(old_positional.len())..];
        let before = plan.new.iter().skip(c.given).take(n).filter(|x| x.was.is_some_and(|w| old_positional[..n].contains(&w))).count();
        let same = before == n.min(old_positional.len()) && tail.iter().all(|i| plan.new.get(*i).is_some_and(|x| x.was == Some(*i) && x.now.is_positional()));
        let grows = plan.new.iter().filter(|x| x.now.is_positional()).count() != plan.old.iter().filter(|x| x.is_positional()).count();
        if !same || grows && plan.new.iter().any(|x| x.was.is_none() && x.now.is_positional() && (x.now.default.is_none() || rest.is_some())) {
            return Err(format!("{}: `{}` gives several arguments at once", place(), &all[c.positional[n].range]));
        }
    } else if starred.is_none() && !more.is_empty() && rest.is_none() {
        return Err(format!("{}: the call has more arguments than `{}` takes", place(), plan.old.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")));
    }
    let away: Vec<TextRange> = by_old.iter().filter(|(i, _)| !plan.new.iter().any(|n| n.was == Some(**i))).map(|(_, a)| a.range).collect();
    if has_keywords && plan.old.iter().enumerate().any(|(i, o)| !by_old.contains_key(&i) && i >= c.given && matches!(o.kind, Kind::Any | Kind::KeywordOnly) && !plan.new.iter().any(|n| n.was == Some(i))) {
        return Err(format!("{}: `**` may give a parameter that goes away", place()));
    }

    let mut first: Vec<String> = Vec::new();
    // For each of `first`: its name, where it stood and what working it out can do.
    let mut stood: Vec<(&New, Option<&Argument>)> = Vec::new();
    let mut second: Vec<(usize, String)> = Vec::new();
    let is_all_named = c.positional.is_empty() && !c.named.is_empty();
    let mut has_gap = is_all_named && !plan.new.iter().any(|n| n.now.kind == Kind::PositionOnly);
    let needs_places = !more.is_empty();
    for (at, n) in plan.new.iter().enumerate().skip(c.given) {
        if matches!(n.now.kind, Kind::Rest | Kind::Keywords) {
            continue;
        }
        let given = n.was.and_then(|w| by_old.get(&w).copied());
        let is_named = given.is_some_and(|a| a.name.is_some());
        let value = match (given, &n.passed) {
            (Some(a), _) => of(a, edits),
            // The new default says something else, or there is none.
            (None, Some(p)) if n.now.default.is_none() => {
                if starred.is_some() && !is_rest_only || has_keywords && n.was.is_some() {
                    return Err(format!("{}: `{}` may or may not be among the arguments", place(), n.now.name));
                }
                if n.was.is_some() && !is_constant(p) {
                    return Err(format!("{}: `{}` has to be given there, and its old default `{p}` may mean something else", place(), n.now.name));
                }
                p.clone()
            }
            // What follows goes to `*args`, so this one can't be left out.
            (None, p) if needs_places && n.was.is_none() && n.now.is_positional() && (starred.is_none() || is_rest_only) => {
                let p = p.as_ref().or(n.now.default.as_ref()).filter(|p| is_constant(p));
                p.cloned().ok_or_else(|| format!("{}: `{}` has to be given there, before the arguments for `*`, and its value may mean something else there", place(), n.now.name))?
            }
            (None, _) => {
                if n.now.default.is_none() && n.was.is_none() && starred.is_none() && !has_keywords {
                    return Err(format!("{}: what should be passed for `{}`? Give it a value: `{} = …`", place(), n.now.name, n.now.name));
                }
                has_gap |= n.now.is_positional() && starred.is_none();
                continue;
            }
        };
        let can_stand = n.now.is_positional() && !has_gap;
        let wants_place = !is_named || n.now.kind == Kind::PositionOnly || needs_places;
        if can_stand && wants_place {
            first.push(value);
            stood.push((n, given));
        } else if n.now.kind == Kind::PositionOnly || needs_places && n.now.is_positional() {
            return Err(format!("{}: `{}` has to be given by its place there, and an argument before it is missing", place(), n.now.name));
        } else {
            has_gap |= n.now.is_positional();
            // Named ones keep their order; new ones come where their parameter is.
            let order = given.map_or(usize::MAX / 2 + at, |a| a.range.start().to_usize());
            second.push((order, format!("{}={value}", n.now.name)));
        }
    }
    // Python works arguments out as they are written: `f(a(), b())` must not become `f(b(), a())`.
    let named: Vec<&Argument> = by_old.iter().filter(|(i, _)| plan.new.iter().any(|n| n.was == Some(**i))).map(|(_, a)| *a).chain(others.iter().copied()).filter(|a| !stood.iter().any(|(_, g)| g.is_some_and(|g| g.range == a.range))).collect();
    let is_in_order = |kept: usize| {
        (0..kept).all(|i| {
            let mut later = stood[i + 1..].iter().filter_map(|(_, g)| *g).chain(more.iter().copied()).chain(named.iter().copied());
            match stood[i].1 {
                Some(a) => later.filter(|b| b.range.start() < a.range.start()).all(|b| effect(&all[a.range]) + effect(&all[b.range]) < 3),
                None => {
                    let e = effect(&first[i]);
                    e < 2 || later.all(|b| e + effect(&all[b.range]) < 3)
                }
            }
        })
    };
    let kept = (0..=stood.len()).rev().find(|k| is_in_order(*k)).unwrap_or(0);
    if kept < stood.len() {
        if !more.is_empty() || starred.is_some() || stood[kept..].iter().any(|(n, _)| n.now.kind == Kind::PositionOnly) {
            return Err(format!("{}: the arguments would be worked out in another order, and what they call may matter", place()));
        }
        for (idx, ((n, given), value)) in stood.drain(kept..).zip(first.drain(kept..)).enumerate() {
            let order = given.map_or(usize::MAX / 2 + idx, |a| a.range.start().to_usize());
            second.push((order, format!("{}={value}", n.now.name)));
        }
    }
    first.extend(more.iter().map(|a| of(a, edits)));
    second.extend(others.iter().map(|a| {
        let value = of(a, edits);
        let order = if a.is_starred { usize::MAX } else { a.range.start().to_usize() };
        (order, a.name.as_ref().map_or_else(|| format!("**{value}"), |n| format!("{n}={value}")))
    }));
    second.sort_by_key(|(o, _)| *o);
    first.extend(second.into_iter().map(|(_, t)| t));

    let before: Vec<String> = c.positional.iter().map(|a| inner(a.range, edits)).chain(c.named.iter().map(|a| {
        let value = inner(a.range, edits);
        a.name.as_ref().map_or_else(|| format!("**{value}"), |n| format!("{n}={value}"))
    })).collect();
    if before == first {
        return Ok(away);
    }
    let old = &all[c.arguments];
    if old.contains('#') && s.parsed.tokens(s.db).in_range(c.arguments).iter().any(|t| t.kind().is_comment()) {
        return Err(format!("{}: there are comments between the arguments", place()));
    }
    taken.push(c.arguments);
    edits.retain(|(e, _)| !c.arguments.contains_range(*e));
    let ranges: Vec<TextRange> = c.positional.iter().chain(&c.named).map(|a| a.full).collect();
    edits.push((c.arguments, listed(s, c.arguments, &ranges, &first)));
    Ok(away)
}

/// What working out an argument can do: 0 nothing, 1 it reads what others may change, 2 it may change something.
fn effect(text: &str) -> u8 {
    struct Look(u8);
    impl<'a> SourceOrderVisitor<'a> for Look {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            self.0 = self.0.max(match node {
                AnyNodeRef::ExprLambda(_) => return TraversalSignal::Skip,
                AnyNodeRef::ExprCall(_) | AnyNodeRef::ExprAwait(_) | AnyNodeRef::ExprYield(_) | AnyNodeRef::ExprYieldFrom(_) | AnyNodeRef::ExprNamed(_) => 2,
                AnyNodeRef::ExprAttribute(_) | AnyNodeRef::ExprSubscript(_) => 1,
                _ => 0,
            });
            TraversalSignal::Traverse
        }
    }
    let mut look = Look(0);
    match ruff_python_parser::parse_expression(&format!("({text}\n)")) {
        Ok(p) => look.visit_expr(p.expr()),
        Err(_) => return 2,
    }
    look.0
}

pub fn is_constant(text: &str) -> bool {
    match ruff_python_parser::parse_expression(text) {
        Ok(p) => match p.expr() {
            Expr::UnaryOp(u) => u.operand.is_literal_expr(),
            Expr::Tuple(t) => t.elts.iter().all(Expr::is_literal_expr),
            e => e.is_literal_expr(),
        },
        Err(_) => false,
    }
}

/// A list in parentheses, laid out as the old one was.
fn listed(s: &Source, old: TextRange, items: &[TextRange], new: &[String]) -> String {
    let own_line = |r: &TextRange| s.str(TextRange::new(s.line_start(r.start()), r.start())).trim().is_empty() && s.line_start(r.start()) > old.start();
    let last = items.last();
    let ends_apart = last.is_some_and(|l| s.str(TextRange::new(l.end(), old.end())).contains('\n'));
    if items.first().is_some_and(own_line) && ends_apart && !new.is_empty() {
        let first = items[0].start();
        let indent = s.str(TextRange::new(s.line_start(first), first)).to_string();
        let closing = s.str(TextRange::new(s.line_start(old.end()), old.end()));
        let is_one_each = items.iter().all(own_line);
        let separator = if is_one_each { format!(",\n{indent}") } else { ", ".to_string() };
        let comma = if s.str(TextRange::new(last.map_or(old.start(), |l| l.end()), old.end())).contains(',') { "," } else { "" };
        return format!("(\n{indent}{}{comma}\n{closing}", new.join(&separator));
    }
    format!("({})", new.join(", "))
}

fn rewrite_definition(s: &Source, f: &Found, plan: &Plan, result: Option<&String>, dropped: &[TextRange]) -> Result<Edits, String> {
    let mut edits: Edits = Vec::new();
    let function = f.function;
    let own = s.text.as_str();
    let names: FxHashSet<String> = scopes::bound(&function.body).into_iter().map(|(n, _)| n).collect();
    let reads = scopes::read(&function.body, own);
    for (i, o) in plan.old.iter().enumerate() {
        if plan.new.iter().any(|n| n.was == Some(i) || n.now.name == o.name) {
            continue;
        }
        if let Some(r) = reads.iter().find(|r| r.name == o.name && !dropped.iter().any(|d| d.contains_range(r.range))) {
            return Err(format!("{}: `{}` is still used there", s.place(r.range.start()), o.name));
        }
    }
    for n in plan.new.iter().filter(|n| n.was.is_none()) {
        let name = &n.now.name;
        let means_more = || scopes::bound(s.body()).iter().any(|(b, _)| b == name) || ruff_python_stdlib::builtins::is_python_builtin(name, 14, false);
        if let Some(r) = reads.iter().find(|r| r.name == *name).filter(|_| means_more()) {
            return Err(format!("{}: `{name}` means something else there already", s.place(r.range.start())));
        }
        if names.contains(name) {
            return Err(format!("{}: the function has a variable `{name}` already", s.place(function.name.start())));
        }
    }
    let now: Vec<Parameter> = plan.new.iter().map(|n| n.now.clone()).collect();
    let texts = shown(&now);
    if texts != shown(&plan.old) {
        let range = function.parameters.range();
        if s.parsed.tokens(s.db).in_range(range).iter().any(|t| t.kind().is_comment()) {
            return Err(format!("{}: there are comments between the parameters", s.place(range.start())));
        }
        let items: Vec<TextRange> = function.parameters.iter_source_order().map(|p| p.range()).collect();
        edits.push((range, listed(s, range, &items, &texts)));
    }
    if let Some(result) = result {
        match &function.returns {
            Some(r) if s.str(r.range()) != result => edits.push((r.range(), result.clone())),
            None => edits.push((TextRange::empty(function.parameters.end()), format!(" -> {result}"))),
            _ => {}
        }
    }
    Ok(edits)
}

pub fn is_fixture(f: &ast::StmtFunctionDef) -> bool {
    f.decorator_list.iter().any(|d| {
        let e = if let Expr::Call(c) = &d.expression { &c.func } else { &d.expression };
        matches!(e, Expr::Name(n) if n.id.ends_with("fixture")) || matches!(e, Expr::Attribute(a) if a.attr.ends_with("fixture"))
    })
}

/// Where a name like this is put together: `getattr(self, f"visit_{kind}")` for `visit_Block`.
pub fn put_together(db: &ProjectDatabase, name: &str) -> Vec<String> {
    let starts: Vec<&str> = name.match_indices('_').map(|(i, _)| &name[..=i]).filter(|p| p.len() > 2 && p.len() < name.len() && *p != "test_" && p.trim_matches('_').len() > 1).collect();
    if starts.is_empty() {
        return vec![];
    }
    let is_there = |line: &str, start: &str| {
        line.match_indices(start).any(|(at, _)| {
            let after = &line[at + start.len()..];
            line[..at].ends_with(['"', '\'']) && (after.starts_with(['{', '%']) && !after.starts_with("{{") || after.starts_with(['"', '\'']) && after[1..].trim_start().starts_with('+'))
        })
    };
    let files: Vec<File> = db.project_files().filter(|f| starts.iter().any(|p| source_text(db, *f).as_str().contains(p))).collect();
    let found = crate::imports::in_each(db, files, |db, file| {
        let text = source_text(db, file);
        let mut at = 0;
        let mut out = Vec::new();
        for line in text.as_str().split_inclusive('\n') {
            if starts.iter().any(|p| is_there(line, p)) {
                out.push(Source::new(db, file).place(TextSize::try_from(at).unwrap_or_default()));
            }
            at += line.len();
        }
        out
    });
    found.into_iter().flatten().collect()
}

/// `x.name` where nothing tells what `x` is, or where it has no such member.
pub fn unknown_receivers(db: &ProjectDatabase, name: &str, known: &FxHashSet<(File, TextRange)>) -> Vec<String> {
    struct Finder<'a, 's, 'db> {
        s: &'s Source<'db>,
        name: &'a str,
        found: Vec<TextRange>,
    }
    impl Finder<'_, '_, '_> {
        /// `import_module(name)`, which gives a module but doesn't tell which.
        fn is_some_module(&self, e: &Expr) -> bool {
            certainty::module(&self.s.model, e).is_none() && written::of_expression(&self.s.model, e).is_some_and(|t| t == ["\u{1}types\u{2}ModuleType\u{3}"])
        }
    }
    impl<'n> SourceOrderVisitor<'n> for Finder<'_, '_, '_> {
        fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
            if let AnyNodeRef::ExprAttribute(a) = node
                && a.attr.as_str() == self.name
                && ([a.value.inferred_type(&self.s.model), a.inferred_type(&self.s.model)].iter().any(|t| t.is_none_or(|t| matches!(t, Type::Dynamic(_) | Type::Never))) || self.is_some_module(&a.value))
            {
                self.found.push(a.attr.range());
            }
            TraversalSignal::Traverse
        }
    }
    let files: Vec<File> = db.project_files().filter(|f| source_text(db, *f).as_str().contains(&format!(".{name}"))).collect();
    let found = crate::imports::in_each(db, files, |db, file| {
        let s = Source::new(db, file);
        let mut f = Finder { s: &s, name, found: vec![] };
        salsa::attach(db, || s.body().iter().for_each(|b| f.visit_stmt(b)));
        f.found.into_iter().filter(|r| !known.contains(&(file, *r))).map(|r| s.place(r.start())).collect::<Vec<_>>()
    });
    found.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_is_asked_for() {
        let w = wish("b, a: dict[str, int] = {\"x,\": 1}, *, c=1, **kw -> list[int]").unwrap();
        assert_eq!(shown(&w.parameters).join(", "), "b, a: dict[str, int] = {\"x,\": 1}, *, c=1, **kw");
        assert_eq!(w.result.as_deref(), Some("list[int]"));
        let w = wish("(f: Callable[[int], str], /, *args)").unwrap();
        assert_eq!(shown(&w.parameters).join(", "), "f: Callable[[int], str], /, *args");
        assert!(wish("a b").is_err() && wish("a, a").is_err());
        assert!(wish("").unwrap().parameters.is_empty());
    }
}
