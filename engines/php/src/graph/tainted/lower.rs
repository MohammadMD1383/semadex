//! What a function does with values, without everything that doesn't matter for where data goes.
//! It is kept for the whole project, so it holds no syntax.

use super::known::{self, Harm};
use crate::bugs::{bare, text_of};
use crate::graph::read::What;
use crate::graph::{Graph, Read, Sort, key};
use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::parser::parse_file;
use phpantom_lsp::Backend;
use phpantom_lsp::uses::Used;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// A property of the project by its declaration, or a global variable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Field {
    Of(usize),
    Global(String),
}

/// Where a value can be put.
#[derive(Debug, Clone)]
pub enum Place {
    Var(u32),
    Field(Field),
    /// `$a['x']` or `$a->x`; without a name where that is computed.
    Key(Box<Place>, Option<Arc<str>>),
}

#[derive(Debug)]
pub enum Expr {
    Nothing,
    Source(Arc<str>, u32),
    Get(Place, u32),
    Key(Box<Expr>, Option<Arc<str>>),
    List(Vec<(Option<Arc<str>>, Expr)>),
    /// Something made of all of these.
    Join(Vec<Expr>),
    /// The arrays put together, so that the keys stay.
    Merge(Vec<Expr>),
    Clean(Harm, Box<Expr>),
    Set(Place, Box<Expr>, u32),
    /// `.=`, `??=`
    Add(Place, Box<Expr>, u32),
    If(Box<Test>, Box<Expr>, Box<Expr>),
    /// All of them run; the value is the last one's.
    Seq(Vec<Expr>),
    Sink(Harm, Arc<str>, u32, Box<Expr>),
    Call(Box<Call>),
    /// A function without a name, what it takes from around it, and what its first parameter gets.
    Lambda(Box<Body>, Vec<(u32, u32)>, Option<Box<Expr>>),
    Include(Vec<usize>, u32),
    Extract(Box<Expr>, u32),
    Stop,
}

#[derive(Debug)]
pub struct Call {
    pub at: u32,
    pub name: Arc<str>,
    /// The functions of the project that it can be.
    pub to: Vec<usize>,
    pub args: Vec<Arg>,
    pub receiver: Option<Expr>,
    pub harms: Vec<(usize, Harm)>,
    /// For what the result is still dangerous when it is no function of the project.
    pub keeps: Harm,
    /// An object, which is not the text it was made of.
    pub is_new: bool,
}

#[derive(Debug)]
pub struct Arg {
    pub value: Expr,
    pub place: Option<Place>,
    pub name: Option<String>,
    pub spread: bool,
}

/// A condition, and what is harmless after it when it holds and when it doesn't.
#[derive(Debug)]
pub struct Test {
    pub value: Expr,
    pub yes: Vec<Place>,
    pub no: Vec<Place>,
}

#[derive(Debug)]
pub enum Step {
    Do(Expr),
    Return(Expr),
    /// `break`, `continue`
    Leave,
    If(Test, Vec<Step>, Vec<Step>),
    Loop(Vec<Step>),
    Each(Expr, Option<Place>, Option<Place>, Vec<Step>, u32),
    /// The cases of a `switch`; the flag tells whether one of them always runs.
    Cases(Expr, Option<Place>, Vec<(bool, Vec<Step>)>, bool),
    Try(Vec<Step>, Vec<Vec<Step>>, Vec<Step>),
    Unset(Place),
}

#[derive(Debug, Default)]
pub struct Body {
    pub names: Vec<Arc<str>>,
    pub params: Vec<Param>,
    pub steps: Vec<Step>,
    /// What the file sets is there for who includes it.
    pub is_file: bool,
    pub gives_text: bool,
    pub reads: HashSet<Field>,
    pub calls: HashSet<usize>,
}

#[derive(Debug)]
pub struct Param {
    pub var: u32,
    pub by_ref: bool,
    pub variadic: bool,
    pub is_text: bool,
    /// The property that `private string $x` declares.
    pub field: Option<Field>,
}

/// What is the same for all files.
pub struct Around<'a> {
    pub g: &'a Graph,
    pub b: &'a Backend,
    pub functions: HashMap<String, Vec<usize>>,
    /// Node by file and place of its name.
    pub at: HashMap<(usize, usize), usize>,
    /// The first node of each file.
    pub first: &'a [usize],
    /// Whether what a function or method that isn't the project's gives can be text.
    pub gives: Mutex<HashMap<String, bool>>,
}

pub struct Lowered {
    pub bodies: Vec<(usize, Body)>,
    /// Properties that hold only numbers or objects.
    pub no_text: Vec<Field>,
}

pub fn lower(a: &Around<'_>, file: usize, r: &Read) -> Lowered {
    let arena = LocalArena::new();
    let source = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(r.text.as_bytes().to_vec()));
    let program = parse_file(&arena, &source);
    let uses = r.uses.iter().map(|(at, u)| (*at, u)).collect();
    let mut l = Lower { a, file, uses, read: r, out: Lowered { bodies: Vec::new(), no_text: Vec::new() }, now: Now::default() };
    l.now.body.is_file = true;
    l.now.html = !r.text.starts_with("#!");
    let steps = l.steps(program.statements.as_slice());
    let mut body = std::mem::take(&mut l.now).body;
    body.steps = steps;
    body.gives_text = true;
    l.out.bodies.push((a.first[file], body));
    l.out
}

/// The function that is being read.
#[derive(Default)]
struct Now {
    body: Body,
    vars: HashMap<Vec<u8>, u32>,
    globals: HashSet<Vec<u8>>,
    /// What is printed goes to a browser as HTML.
    html: bool,
    class: Option<usize>,
    /// The pieces of `$x = "SELECT …"` don't matter, only what a text starts with.
    nested: u32,
}

struct Lower<'a, 'r> {
    a: &'a Around<'a>,
    file: usize,
    uses: HashMap<u32, &'r Used>,
    read: &'r Read,
    out: Lowered,
    now: Now,
}

fn at(s: Span) -> u32 {
    s.start.offset
}

fn literal(e: &Expression<'_>) -> Option<Arc<str>> {
    match bare(e) {
        Expression::Literal(Literal::String(s)) => s.value.map(|v| text_of(v).into()),
        Expression::Literal(Literal::Integer(i)) => i.value.map(|v| v.to_string().into()),
        _ => None,
    }
}

fn is_literal(e: &Expression<'_>) -> bool {
    matches!(bare(e), Expression::Literal(_) | Expression::ConstantAccess(_) | Expression::Access(Access::ClassConstant(_)))
}

fn direct<'x>(e: &Expression<'x>) -> Option<&'x [u8]> {
    match bare(e) {
        Expression::Variable(Variable::Direct(v)) => Some(v.name),
        _ => None,
    }
}

/// Whether a value of this type can hold text.
fn hint_is_text(h: &Hint<'_>) -> bool {
    match h {
        Hint::Identifier(_)
        | Hint::Null(_)
        | Hint::True(_)
        | Hint::False(_)
        | Hint::Void(_)
        | Hint::Never(_)
        | Hint::Float(_)
        | Hint::Bool(_)
        | Hint::Integer(_)
        | Hint::Object(_)
        | Hint::Static(_)
        | Hint::Self_(_)
        | Hint::Parent(_)
        | Hint::Callable(_)
        | Hint::Intersection(_) => false,
        Hint::Nullable(n) => hint_is_text(n.hint),
        Hint::Parenthesized(p) => hint_is_text(p.hint),
        Hint::Union(u) => hint_is_text(u.left) || hint_is_text(u.right),
        _ => true,
    }
}

/// The same for how PHPantom writes a type.
fn type_is_text(t: &str) -> bool {
    let mut depth = 0;
    let mut parts = vec![String::new()];
    for c in t.trim_start_matches('?').chars() {
        match c {
            '<' | '{' | '(' => depth += 1,
            '>' | '}' | ')' => depth -= 1,
            '|' if depth == 0 => {
                parts.push(String::new());
                continue;
            }
            _ => {}
        }
        if let Some(last) = parts.last_mut() {
            last.push(c);
        }
    }
    parts.iter().any(|p| {
        let word = p.trim().split(['<', '{', '(']).next().unwrap_or("").to_ascii_lowercase();
        word.ends_with("string") || word.ends_with("[]") || matches!(word.as_str(), "" | "mixed" | "array" | "list" | "iterable" | "scalar" | "non-empty-array" | "non-empty-list" | "tkey" | "tvalue" | "t" | "array-key")
    })
}

/// The texts that a value starts with, as far as they are written there, and the rest of it.
fn pieces<'x, 'arena>(e: &'x Expression<'arena>, out: &mut Vec<Result<String, &'x Expression<'arena>>>) {
    match bare(e) {
        Expression::Binary(b) if b.operator.is_concatenation() => {
            pieces(b.lhs, out);
            pieces(b.rhs, out);
        }
        Expression::CompositeString(s @ (CompositeString::Interpolated(_) | CompositeString::Document(_))) => {
            for p in parts_of(s) {
                match p {
                    StringPart::Literal(l) => out.push(Ok(text_of(l.value.unwrap_or(l.raw)).into_owned())),
                    StringPart::Expression(e) => out.push(Err(e)),
                    StringPart::BracedExpression(b) => out.push(Err(b.expression)),
                }
            }
        }
        e => out.push(literal(e).map(|s| s.to_string()).ok_or(e)),
    }
}

/// What stands before a piece of a text, as far as an address is concerned.
#[derive(Default)]
struct Before {
    /// What is written there since the last value.
    text: String,
    value: bool,
}

impl Before {
    /// Takes from the value what it can't do behind this: decide where an address leads to.
    fn limits(&self, e: Expr) -> Expr {
        let text = self.text.trim_start();
        let is_open = text.ends_with("//") || !self.value && matches!(text, "" | "/");
        if is_open { e } else { Expr::Clean(known::REDIRECT | known::URL, Box::new(e)) }
    }

    fn goes_on(&mut self, piece: Option<&str>) {
        match piece {
            Some(t) => self.text.push_str(t),
            None => (self.text, self.value) = (String::new(), true),
        }
    }
}

fn parts_of<'x, 'arena>(s: &'x CompositeString<'arena>) -> &'x [StringPart<'arena>] {
    match s {
        CompositeString::ShellExecute(s) => s.parts.as_slice(),
        CompositeString::Interpolated(s) => s.parts.as_slice(),
        CompositeString::Document(s) => s.parts.as_slice(),
    }
}

impl<'arena> Lower<'_, '_> {
    // ─── Names ───

    fn var(&mut self, name: &[u8]) -> u32 {
        if let Some(v) = self.now.vars.get(name) {
            return *v;
        }
        let n = self.now.body.names.len() as u32;
        self.now.body.names.push(text_of(name).into());
        self.now.vars.insert(name.to_owned(), n);
        n
    }

    fn place_of_var(&mut self, name: &[u8]) -> Place {
        if self.now.globals.contains(name) {
            let f = Field::Global(text_of(name).into_owned());
            self.now.body.reads.insert(f.clone());
            return Place::Field(f);
        }
        Place::Var(self.var(name))
    }

    fn place(&mut self, e: &Expression<'arena>) -> Option<Place> {
        Some(match bare(e) {
            Expression::Variable(Variable::Direct(v)) => self.place_of_var(v.name),
            Expression::ArrayAccess(a) => {
                let k = literal(a.index);
                if direct(a.array) == Some(b"$GLOBALS")
                    && let Some(k) = k
                {
                    let f = Field::Global(format!("${k}"));
                    self.now.body.reads.insert(f.clone());
                    return Some(Place::Field(f));
                }
                Place::Key(Box::new(self.place(a.array)?), k)
            }
            Expression::ArrayAppend(a) => Place::Key(Box::new(self.place(a.array)?), None),
            Expression::Access(Access::Property(p)) => self.property(p.object, &p.property)?,
            Expression::Access(Access::NullSafeProperty(p)) => self.property(p.object, &p.property)?,
            Expression::Access(Access::StaticProperty(p)) => {
                let Variable::Direct(v) = &p.property else { return None };
                let found = self.members(at(v.span), Sort::Property).or_else(|| self.members(at(v.span) + 1, Sort::Property))?;
                self.field(found)?
            }
            _ => return None,
        })
    }

    fn property(&mut self, object: &Expression<'arena>, name: &ClassLikeMemberSelector<'arena>) -> Option<Place> {
        let ClassLikeMemberSelector::Identifier(name) = name else { return None };
        if let Some(found) = self.members(at(name.span), Sort::Property)
            && let Some(f) = self.field(found)
        {
            return Some(f);
        }
        Some(Place::Key(Box::new(self.place(object)?), Some(text_of(name.value).into())))
    }

    fn field(&mut self, found: Vec<usize>) -> Option<Place> {
        let n = found.into_iter().find(|n| self.a.g.nodes[*n].decl.what == What::Property)?;
        self.now.body.reads.insert(Field::Of(n));
        Some(Place::Field(Field::Of(n)))
    }

    /// The members of the project that the name at `at` can mean.
    fn members(&self, at: u32, sort: Sort) -> Option<Vec<usize>> {
        let Some(Used::Member { owners, name, .. }) = self.uses.get(&at) else { return None };
        let key = key(name, sort);
        let mut found = Vec::new();
        for o in owners.iter().take(4) {
            let o = o.to_ascii_lowercase();
            if !self.a.g.classes.contains_key(&o) {
                continue;
            }
            let own = self.a.g.member(&o, &key).map(<[usize]>::to_vec).unwrap_or_default();
            // A class below can have its own.
            let below: Vec<usize> = self.a.g.below.get(&o).into_iter().flatten().filter_map(|c| self.a.g.classes.get(c)?.members.get(&key)).flatten().copied().collect();
            let only_asks = own.iter().all(|n| self.a.g.only_asks(*n));
            found.extend(own);
            if sort == Sort::Method && (only_asks || below.len() <= 8) {
                found.extend(below.into_iter().take(16));
            }
        }
        found.retain(|n| sort != Sort::Method || self.a.g.nodes[*n].decl.what == What::Method);
        found.sort_unstable();
        found.dedup();
        Some(found)
    }

    // ─── Statements ───

    fn steps(&mut self, all: &[Statement<'arena>]) -> Vec<Step> {
        let mut out = Vec::new();
        for s in all {
            self.step(s, &mut out);
        }
        out
    }

    fn step(&mut self, s: &Statement<'arena>, out: &mut Vec<Step>) {
        match s {
            Statement::Namespace(n) => out.extend(self.steps(n.statements().as_slice())),
            Statement::Class(c) => self.class(at(c.name.span), c.members.as_slice()),
            Statement::Trait(c) => self.class(at(c.name.span), c.members.as_slice()),
            Statement::Enum(c) => self.class(at(c.name.span), c.members.as_slice()),
            Statement::Function(f) => {
                if let Some(n) = self.a.at.get(&(self.file, at(f.name.span) as usize)).copied() {
                    self.function(n, None, &f.parameter_list, f.return_type_hint.as_ref(), f.body.statements.as_slice());
                }
            }
            Statement::Block(b) => out.extend(self.steps(b.statements.as_slice())),
            Statement::Declare(d) => match &d.body {
                DeclareBody::Statement(s) => self.step(s, out),
                DeclareBody::ColonDelimited(c) => out.extend(self.steps(c.statements.as_slice())),
            },
            Statement::Try(t) => {
                let body = self.steps(t.block.statements.as_slice());
                let catches = t.catch_clauses.iter().map(|c| self.steps(c.block.statements.as_slice())).collect();
                let last = t.finally_clause.as_ref().map(|f| self.steps(f.block.statements.as_slice())).unwrap_or_default();
                out.push(Step::Try(body, catches, last));
            }
            Statement::Foreach(f) => {
                let over = self.expr(f.expression);
                let key = f.target.key().and_then(|k| self.place(k));
                let mut value = f.target.value();
                if let Expression::UnaryPrefix(u) = value
                    && matches!(u.operator, UnaryPrefixOperator::Reference(_))
                {
                    value = u.operand;
                }
                let place = self.place(value);
                let mut body = Vec::new();
                let mut place_of_all = place;
                if place_of_all.is_none() {
                    // `foreach ($all as [$a, $b])`
                    let v = self.var(b"$ each");
                    place_of_all = Some(Place::Var(v));
                    let take = self.take_apart(value, &Place::Var(v));
                    body.extend(take.into_iter().map(Step::Do));
                }
                body.extend(self.steps(f.body.statements()));
                out.push(Step::Each(over, key, place_of_all, body, at(f.span())));
            }
            Statement::For(f) => {
                for e in f.initializations.iter() {
                    let e = self.expr(e);
                    out.push(Step::Do(e));
                }
                let mut body: Vec<Step> = f.conditions.iter().map(|e| Step::Do(self.expr(e))).collect();
                body.extend(self.steps(f.body.statements()));
                body.extend(f.increments.iter().map(|e| Step::Do(self.expr(e))));
                out.push(Step::Loop(body));
            }
            Statement::While(w) => {
                let test = self.test(w.condition);
                let body = self.steps(w.body.statements());
                out.push(Step::Loop(vec![Step::If(test, body, vec![Step::Leave])]));
            }
            Statement::DoWhile(w) => {
                let mut body = Vec::new();
                self.step(w.statement, &mut body);
                body.push(Step::Do(self.expr(w.condition)));
                // It runs once in any case.
                body.push(Step::Leave);
                out.push(Step::Loop(body));
            }
            Statement::Continue(_) | Statement::Break(_) => out.push(Step::Leave),
            Statement::Switch(s) => {
                let place = self.place(s.expression);
                let on = self.expr(s.expression);
                let (mut always, mut cases) = (false, Vec::new());
                for c in s.body.cases() {
                    always |= c.is_default();
                    let one = c.expression().is_some_and(is_literal);
                    cases.push((one, self.steps(c.statements())));
                }
                out.push(Step::Cases(on, place, cases, always));
            }
            Statement::If(i) => {
                let test = self.test(i.condition);
                let then = self.steps(i.body.statements());
                let mut other = i.body.else_statements().map(|s| self.steps(s)).unwrap_or_default();
                for (c, s) in i.body.else_if_clauses().into_iter().rev() {
                    let test = self.test(c);
                    let then = self.steps(s);
                    other = vec![Step::If(test, then, other)];
                }
                out.push(Step::If(test, then, other));
            }
            Statement::Return(r) => {
                let v = r.value.map_or(Expr::Nothing, |e| self.expr(e));
                out.push(Step::Return(v));
            }
            Statement::Expression(e) => {
                let e = self.expr(e.expression);
                out.push(Step::Do(e));
            }
            Statement::Echo(e) => {
                for v in e.values.iter() {
                    let e = self.printed("echo", v);
                    out.push(Step::Do(e));
                }
            }
            Statement::EchoTag(e) => {
                for v in e.values.iter() {
                    let e = self.printed("<?=", v);
                    out.push(Step::Do(e));
                }
            }
            Statement::Global(g) => {
                for v in g.variables.iter() {
                    if let Variable::Direct(v) = v {
                        self.now.globals.insert(v.name.to_owned());
                    }
                }
            }
            Statement::Unset(u) => {
                for v in u.values.iter() {
                    if let Some(p) = self.place(v) {
                        out.push(Step::Unset(p));
                    }
                }
            }
            Statement::HaltCompiler(_) => out.push(Step::Do(Expr::Stop)),
            _ => {}
        }
    }

    fn class(&mut self, name: u32, members: &[ClassLikeMember<'arena>]) {
        let Some(class) = self.a.at.get(&(self.file, name as usize)).copied() else { return };
        for m in members {
            match m {
                ClassLikeMember::Method(m) => {
                    if let (MethodBody::Concrete(b), Some(n)) = (&m.body, self.a.at.get(&(self.file, at(m.name.span) as usize)).copied()) {
                        self.function(n, Some(class), &m.parameter_list, m.return_type_hint.as_ref(), b.statements.as_slice());
                    }
                }
                ClassLikeMember::Property(Property::Plain(p)) if p.hint.as_ref().is_some_and(|h| !hint_is_text(h)) => {
                    let nodes = p.items.iter().filter_map(|i| self.a.at.get(&(self.file, at(i.variable().span) as usize)));
                    self.out.no_text.extend(nodes.map(|n| Field::Of(*n)));
                }
                _ => {}
            }
        }
    }

    fn function(&mut self, n: usize, class: Option<usize>, params: &FunctionLikeParameterList<'arena>, gives: Option<&FunctionLikeReturnTypeHint<'arena>>, steps: &[Statement<'arena>]) {
        let html = self.now.html;
        let before = std::mem::replace(&mut self.now, Now { html, class, ..Now::default() });
        let body = self.body(params, gives, |l| l.steps(steps));
        self.now = before;
        self.out.bodies.push((n, body));
    }

    fn body(&mut self, params: &FunctionLikeParameterList<'arena>, gives: Option<&FunctionLikeReturnTypeHint<'arena>>, steps: impl FnOnce(&mut Self) -> Vec<Step>) -> Body {
        for p in params.parameters.iter() {
            let var = self.var(p.variable.name);
            let field = p.is_promoted_property().then(|| self.a.at.get(&(self.file, at(p.variable.span) as usize)).map(|n| Field::Of(*n))).flatten();
            let is_text = p.hint.as_ref().is_none_or(hint_is_text);
            if let (Some(f), false) = (&field, is_text) {
                self.out.no_text.push(f.clone());
            }
            self.now.body.params.push(Param { var, by_ref: p.ampersand.is_some(), variadic: p.ellipsis.is_some(), is_text, field });
        }
        self.now.body.gives_text = gives.is_none_or(|g| hint_is_text(&g.hint));
        let steps = steps(self);
        let mut body = std::mem::take(&mut self.now.body);
        body.steps = steps;
        body
    }

    // ─── Expressions ───

    fn printed(&mut self, by: &str, e: &Expression<'arena>) -> Expr {
        let v = self.expr(e);
        if self.now.html { Expr::Sink(known::HTML, by.into(), at(e.span()), Box::new(v)) } else { v }
    }

    /// Makes `[$a, 'x' => $b] = …` single assignments.
    fn take_apart(&mut self, to: &Expression<'arena>, from: &Place) -> Vec<Expr> {
        let elements = match bare(to) {
            Expression::Array(a) => &a.elements,
            Expression::List(l) => &l.elements,
            Expression::LegacyArray(l) => &l.elements,
            _ => return Vec::new(),
        };
        let mut out = Vec::new();
        for (i, e) in elements.iter().enumerate() {
            let (k, v) = match e {
                ArrayElement::KeyValue(e) => (literal(e.key), e.value),
                ArrayElement::Value(e) => (Some(i.to_string().into()), e.value),
                _ => continue,
            };
            let part = Place::Key(Box::new(from.clone()), k);
            match self.place(v) {
                Some(p) => out.push(Expr::Set(p, Box::new(Expr::Get(part, at(v.span()))), at(v.span()))),
                None => out.extend(self.take_apart(v, &part)),
            }
        }
        out
    }

    fn array(&mut self, elements: &TokenSeparatedSequence<'arena, ArrayElement<'arena>>) -> Expr {
        let mut list = Vec::new();
        let mut merged = Vec::new();
        let mut next = 0;
        for e in elements.iter() {
            match e {
                ArrayElement::KeyValue(e) => {
                    let k = literal(e.key);
                    let v = self.expr(e.value);
                    if k.is_none() {
                        let key = self.expr(e.key);
                        list.push((None, key));
                    }
                    list.push((k, v));
                }
                ArrayElement::Value(e) => {
                    let v = self.expr(e.value);
                    list.push((Some(next.to_string().into()), v));
                    next += 1;
                }
                ArrayElement::Variadic(e) => merged.push(self.expr(e.value)),
                ArrayElement::Missing(_) => next += 1,
            }
        }
        if merged.is_empty() {
            return Expr::List(list);
        }
        merged.push(Expr::List(list));
        Expr::Merge(merged)
    }

    fn expr(&mut self, e: &Expression<'arena>) -> Expr {
        self.now.nested += 1;
        // A text put together of a thousand pieces.
        let e = if self.now.nested > 400 { Expr::Nothing } else { self.expression(e) };
        self.now.nested -= 1;
        e
    }

    fn expression(&mut self, e: &Expression<'arena>) -> Expr {
        match bare(e) {
            Expression::Binary(b) => match b.operator {
                BinaryOperator::StringConcat(_) => {
                    // They lean to the left: `((a . b) . c) . d`.
                    let mut all = vec![b.rhs];
                    let mut left = bare(b.lhs);
                    while let Expression::Binary(b) = left
                        && b.operator.is_concatenation()
                    {
                        all.push(b.rhs);
                        left = bare(b.lhs);
                    }
                    all.push(left);
                    let mut before = Before::default();
                    let mut parts = Vec::new();
                    for e in all.into_iter().rev() {
                        parts.push(before.limits(self.expr(e)));
                        let mut inside = Vec::new();
                        pieces(e, &mut inside);
                        inside.iter().for_each(|p| before.goes_on(p.as_ref().ok().map(String::as_str)));
                    }
                    Expr::Join(parts)
                }
                BinaryOperator::NullCoalesce(_) => Expr::Join(vec![self.expr(b.lhs), self.expr(b.rhs)]),
                BinaryOperator::And(_) | BinaryOperator::LowAnd(_) => {
                    let test = self.test(b.lhs);
                    let then = self.expr(b.rhs);
                    Expr::Clean(known::ALL, Box::new(Expr::If(Box::new(test), Box::new(then), Box::new(Expr::Nothing))))
                }
                BinaryOperator::Or(_) | BinaryOperator::LowOr(_) => {
                    let test = self.test(b.lhs);
                    let other = self.expr(b.rhs);
                    Expr::Clean(known::ALL, Box::new(Expr::If(Box::new(test), Box::new(Expr::Nothing), Box::new(other))))
                }
                _ => Expr::Clean(known::ALL, Box::new(Expr::Seq(vec![self.expr(b.lhs), self.expr(b.rhs)]))),
            },
            Expression::UnaryPrefix(u) => {
                let v = self.expr(u.operand);
                match u.operator {
                    UnaryPrefixOperator::ErrorControl(_)
                    | UnaryPrefixOperator::Reference(_)
                    | UnaryPrefixOperator::ArrayCast(..)
                    | UnaryPrefixOperator::ObjectCast(..)
                    | UnaryPrefixOperator::StringCast(..)
                    | UnaryPrefixOperator::BinaryCast(..) => v,
                    _ => Expr::Clean(known::ALL, Box::new(v)),
                }
            }
            Expression::CompositeString(s) => {
                let mut before = Before::default();
                let mut parts = Vec::new();
                for p in parts_of(s) {
                    let e = match p {
                        StringPart::Literal(l) => {
                            before.goes_on(Some(text_of(l.value.unwrap_or(l.raw)).as_ref()));
                            continue;
                        }
                        StringPart::Expression(e) => e,
                        StringPart::BracedExpression(b) => b.expression,
                    };
                    parts.push(before.limits(self.expr(e)));
                    before.goes_on(None);
                }
                if let CompositeString::ShellExecute(_) = s {
                    return Expr::Sink(known::SHELL, "`…`".into(), at(s.span()), Box::new(Expr::Join(parts)));
                }
                Expr::Join(parts)
            }
            Expression::Assignment(a) => self.assignment(a),
            Expression::Conditional(c) => {
                let test = self.test(c.condition);
                match c.then {
                    Some(then) => {
                        let then = self.expr(then);
                        let other = self.expr(c.r#else);
                        Expr::If(Box::new(test), Box::new(then), Box::new(other))
                    }
                    None => Expr::Join(vec![self.expr(c.condition), self.expr(c.r#else)]),
                }
            }
            Expression::Array(a) => self.array(&a.elements),
            Expression::LegacyArray(a) => self.array(&a.elements),
            Expression::ArrayAccess(a) => {
                if let Some(p) = self.place(e) {
                    return Expr::Get(p, at(e.span()));
                }
                let of = self.expr(a.array);
                Expr::Key(Box::new(of), literal(a.index))
            }
            Expression::Variable(v) => match v {
                Variable::Direct(v) => {
                    let p = self.place_of_var(v.name);
                    Expr::Get(p, at(v.span))
                }
                Variable::Indirect(_) | Variable::Nested(_) => Expr::Nothing,
            },
            Expression::Closure(c) => self.closure(c, None),
            Expression::ArrowFunction(c) => self.arrow(c, None),
            Expression::Match(m) => {
                let place = self.place(m.expression);
                let on = self.expr(m.expression);
                let mut out = Expr::Nothing;
                let arms: Vec<_> = m.arms.iter().collect();
                for arm in arms.into_iter().rev() {
                    let v = self.expr(arm.expression());
                    let mut yes = Vec::new();
                    if let MatchArm::Expression(a) = arm
                        && a.conditions.iter().all(|c| is_literal(c))
                    {
                        yes.extend(place.clone());
                    }
                    let test = Test { value: Expr::Nothing, yes, no: Vec::new() };
                    out = Expr::If(Box::new(test), Box::new(v), Box::new(out));
                }
                Expr::Seq(vec![on, out])
            }
            Expression::Yield(y) => match y {
                Yield::Value(y) => y.value.map_or(Expr::Nothing, |v| Expr::Seq(vec![self.expr(v), Expr::Nothing])),
                Yield::Pair(y) => Expr::Seq(vec![self.expr(y.value), Expr::Nothing]),
                Yield::From(y) => Expr::Seq(vec![self.expr(y.iterator), Expr::Nothing]),
            },
            Expression::Construct(c) => self.construct(c),
            Expression::Throw(t) => Expr::Seq(vec![self.expr(t.exception), Expr::Stop]),
            Expression::Clone(c) => self.expr(c.object),
            Expression::Call(c) => self.call(c),
            Expression::Access(Access::Property(p)) => self.read_property(e, p.object, &p.property),
            Expression::Access(Access::NullSafeProperty(p)) => self.read_property(e, p.object, &p.property),
            Expression::Access(Access::StaticProperty(_)) => self.place(e).map_or(Expr::Nothing, |p| Expr::Get(p, at(e.span()))),
            Expression::Instantiation(n) => self.new_object(n),
            Expression::AnonymousClass(c) => {
                let args: Vec<Expr> = c.argument_list.iter().flat_map(|a| a.arguments.iter()).filter_map(|a| a.value()).map(|v| self.expr(v)).collect();
                Expr::Seq(args.into_iter().chain([Expr::Nothing]).collect())
            }
            Expression::Pipe(p) => {
                let v = self.expr(p.input);
                match bare(p.callable) {
                    Expression::Closure(c) => self.closure(c, Some(v)),
                    Expression::ArrowFunction(c) => self.arrow(c, Some(v)),
                    Expression::PartialApplication(PartialApplication::Function(f)) if f.argument_list.is_first_class_callable() => {
                        let arg = Arg { value: v, place: None, name: None, spread: false };
                        self.function_call(f.function, vec![arg], &[])
                    }
                    _ => v,
                }
            }
            _ => Expr::Nothing,
        }
    }

    fn read_property(&mut self, e: &Expression<'arena>, object: &Expression<'arena>, name: &ClassLikeMemberSelector<'arena>) -> Expr {
        if let Some(p) = self.place(e) {
            return Expr::Get(p, at(e.span()));
        }
        let of = self.expr(object);
        let k = if let ClassLikeMemberSelector::Identifier(n) = name { Some(text_of(n.value).into()) } else { None };
        Expr::Key(Box::new(of), k)
    }

    fn assignment(&mut self, a: &Assignment<'arena>) -> Expr {
        let v = self.expr(a.rhs);
        let here = at(a.span());
        match a.operator {
            AssignmentOperator::Assign(_) => match self.place(a.lhs) {
                Some(p) => Expr::Set(p, Box::new(v), here),
                None => {
                    let t = self.var(format!("$ list{here}").as_bytes());
                    let mut all = vec![Expr::Set(Place::Var(t), Box::new(v), here)];
                    all.extend(self.take_apart(a.lhs, &Place::Var(t)));
                    all.push(Expr::Get(Place::Var(t), here));
                    Expr::Seq(all)
                }
            },
            AssignmentOperator::Concat(_) | AssignmentOperator::Coalesce(_) => {
                let v = if let AssignmentOperator::Concat(_) = a.operator { Expr::Clean(known::REDIRECT | known::URL, Box::new(v)) } else { v };
                match self.place(a.lhs) {
                    Some(p) => Expr::Add(p, Box::new(v), here),
                    None => v,
                }
            }
            // A number, or two arrays.
            _ => Expr::Clean(known::ALL, Box::new(v)),
        }
    }

    fn inner<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> (R, Now) {
        let (html, class, nested) = (self.now.html, self.now.class, self.now.nested);
        let before = std::mem::replace(&mut self.now, Now { html, class, nested, ..Now::default() });
        let r = f(self);
        (r, std::mem::replace(&mut self.now, before))
    }

    /// What the inner function does counts for the outer one.
    fn lambda(&mut self, mut body: Body, taken: Vec<(u32, u32)>, given: Option<Expr>) -> Expr {
        self.now.body.reads.extend(body.reads.drain());
        self.now.body.calls.extend(body.calls.drain());
        Expr::Lambda(Box::new(body), taken, given.map(Box::new))
    }

    fn closure(&mut self, c: &Closure<'arena>, given: Option<Expr>) -> Expr {
        let ((body, inner), _) = self.inner(|l| {
            let taken: Vec<&[u8]> = c.use_clause.iter().flat_map(|u| u.variables.iter()).map(|v| v.variable.name).collect();
            let inner: Vec<(&[u8], u32)> = taken.into_iter().map(|n| (n, l.var(n))).collect();
            let body = l.body(&c.parameter_list, c.return_type_hint.as_ref(), |l| l.steps(c.body.statements.as_slice()));
            (body, inner)
        });
        let taken = inner.into_iter().map(|(n, i)| (self.var(n), i)).collect();
        self.lambda(body, taken, given)
    }

    fn arrow(&mut self, c: &ArrowFunction<'arena>, given: Option<Expr>) -> Expr {
        let ((body, params), now) = self.inner(|l| {
            let body = l.body(&c.parameter_list, c.return_type_hint.as_ref(), |l| vec![Step::Return(l.expr(c.expression))]);
            let params: HashSet<u32> = body.params.iter().map(|p| p.var).collect();
            (body, params)
        });
        let taken = now.vars.into_iter().filter(|(_, i)| !params.contains(i)).map(|(n, i)| (self.var(&n), i)).collect();
        self.lambda(body, taken, given)
    }

    fn construct(&mut self, c: &Construct<'arena>) -> Expr {
        let clean = |e: Expr| Expr::Clean(known::ALL, Box::new(e));
        match c {
            Construct::Isset(i) => clean(Expr::Seq(i.values.iter().map(|v| self.expr(v)).collect())),
            Construct::Empty(i) => clean(self.expr(i.value)),
            Construct::Eval(i) => {
                let v = self.expr(i.value);
                Expr::Sink(known::CODE, "eval()".into(), at(i.value.span()), Box::new(v))
            }
            Construct::Include(i) => self.include("include", i.value),
            Construct::IncludeOnce(i) => self.include("include_once", i.value),
            Construct::Require(i) => self.include("require", i.value),
            Construct::RequireOnce(i) => self.include("require_once", i.value),
            Construct::Print(i) => clean(self.printed("print", i.value)),
            Construct::Exit(i) => self.exit("exit()", i.arguments.as_ref()),
            Construct::Die(i) => self.exit("die()", i.arguments.as_ref()),
        }
    }

    fn exit(&mut self, by: &str, args: Option<&ArgumentList<'arena>>) -> Expr {
        let mut all: Vec<Expr> = args.into_iter().flat_map(|a| a.arguments.iter()).map(|a| self.printed(by, a.value())).collect();
        all.push(Expr::Stop);
        Expr::Seq(all)
    }

    fn include(&mut self, by: &str, e: &Expression<'arena>) -> Expr {
        let here = at(e.span());
        let v = self.expr(e);
        let path = self.read.source.included.iter().find(|(at, _)| *at == here as usize).map(|(_, p)| p);
        let files: Vec<usize> = path
            .map(|p| self.a.first.iter().copied().filter(|n| self.a.g.files[self.a.g.nodes[*n].file].ends_with(p)).take(5).collect())
            .unwrap_or_default();
        // `include $page . '.php'` can be any file of that name.
        let mut files = if files.len() < 5 { files } else { Vec::new() };
        if files.is_empty() {
            files = self.one_of_folder(e);
        }
        self.now.body.calls.extend(&files);
        Expr::Seq(vec![Expr::Sink(known::FILE, by.into(), here, Box::new(v)), Expr::Include(files, here)])
    }

    /// `"source/{$level}.php"` is one of the files in that folder.
    fn one_of_folder(&self, e: &Expression<'arena>) -> Vec<usize> {
        let mut parts = Vec::new();
        pieces(e, &mut parts);
        let Some(last) = parts.iter().rposition(|p| p.is_err()) else { return Vec::new() };
        let Some(Ok(before)) = last.checked_sub(1).and_then(|i| parts.get(i)) else { return Vec::new() };
        let Some((folder, start)) = before.rsplit_once('/').filter(|(f, _)| f.trim_matches(['.', '/']).len() > 2) else { return Vec::new() };
        let folder = folder.trim_start_matches(['.', '/']);
        let end = parts.get(last + 1).and_then(|p| p.as_ref().ok());
        let fits = |n: &&usize| {
            let f = &self.a.g.files[self.a.g.nodes[**n].file];
            let name = f.file_name().unwrap_or_default().to_string_lossy();
            f.parent().is_some_and(|p| p.ends_with(folder)) && name.starts_with(start) && end.is_none_or(|e| name.ends_with(e.as_str()))
        };
        let found: Vec<usize> = self.a.first.iter().filter(fits).take(13).copied().collect();
        if found.len() > 12 { Vec::new() } else { found }
    }

    fn args(&mut self, list: &ArgumentList<'arena>) -> Vec<Arg> {
        list.arguments
            .iter()
            .map(|a| {
                let place = self.place(a.value());
                let value = self.expr(a.value());
                match a {
                    Argument::Positional(p) => Arg { value, place, name: None, spread: p.ellipsis.is_some() },
                    Argument::Named(n) => Arg { value, place, name: Some(format!("${}", text_of(n.name.value))), spread: false },
                }
            })
            .collect()
    }

    fn new_object(&mut self, n: &Instantiation<'arena>) -> Expr {
        let args = n.argument_list.as_ref().map(|a| self.args(a)).unwrap_or_default();
        let here = at(n.class.span());
        let class = match self.uses.get(&here) {
            Some(Used::Class(c)) => Some(c.to_ascii_lowercase()),
            Some(Used::OwnClass) => self.now.class.map(|c| self.a.g.nodes[c].decl.name.to_ascii_lowercase()),
            _ => None,
        };
        let mut before = Vec::new();
        if class.is_none() && !matches!(n.class, Expression::Identifier(_) | Expression::Self_(_) | Expression::Static(_) | Expression::Parent(_)) {
            let v = self.expr(n.class);
            before.push(Expr::Sink(known::CODE, "new".into(), here, Box::new(v)));
        }
        let class = class.unwrap_or_default();
        let to: Vec<usize> = self.a.g.member(&class, &("__construct".to_owned(), Sort::Method)).map(<[usize]>::to_vec).unwrap_or_default();
        self.now.body.calls.extend(&to);
        let harms = self.harms_of(std::slice::from_ref(&class), "__construct");
        let short = class.rsplit('\\').next().unwrap_or("").to_owned();
        // `new ArrayObject($_GET)` still has it.
        let keeps = if matches!(class.as_str(), "arrayobject" | "arrayiterator" | "splfixedarray" | "simplexmlelement") { known::ALL } else { 0 };
        before.push(Expr::Call(Box::new(Call { at: here, name: format!("new {short}()").into(), to, args, receiver: None, harms, keeps, is_new: true })));
        Expr::Seq(before)
    }

    /// The classes and all above them.
    fn with_ancestors(&self, owners: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut open: Vec<String> = owners.iter().map(|o| o.trim_start_matches('\\').to_ascii_lowercase()).collect();
        while let Some(o) = open.pop() {
            if out.contains(&o) || out.len() > 60 {
                continue;
            }
            match self.a.g.classes.get(&o) {
                Some(c) => open.extend(c.above.iter().cloned()),
                None => {
                    if let Some(c) = self.a.b.class_named(&o) {
                        open.extend(c.parent_class.iter().chain(&c.interfaces).map(|n| n.trim_start_matches('\\').to_ascii_lowercase()));
                    }
                }
            }
            out.push(o);
        }
        out
    }

    fn harms_of(&self, owners: &[String], method: &str) -> Vec<(usize, Harm)> {
        self.with_ancestors(owners).iter().find_map(|o| Some(known::harm_of_method(o, method)).filter(|h| !h.is_empty())).unwrap_or_default().to_vec()
    }

    fn call(&mut self, c: &Call_<'arena>) -> Expr {
        match c {
            Call_::Function(c) => {
                let given = self.args(&c.argument_list);
                let written: Vec<&Expression<'arena>> = c.argument_list.arguments.iter().map(|a| a.value()).collect();
                self.function_call(c.function, given, &written)
            }
            Call_::Method(c) => self.method_call(Some(c.object), None, &c.method, &c.argument_list),
            Call_::NullSafeMethod(c) => self.method_call(Some(c.object), None, &c.method, &c.argument_list),
            Call_::StaticMethod(c) => self.method_call(None, Some(c.class), &c.method, &c.argument_list),
        }
    }

    fn method_call(&mut self, object: Option<&Expression<'arena>>, class: Option<&Expression<'arena>>, method: &ClassLikeMemberSelector<'arena>, list: &ArgumentList<'arena>) -> Expr {
        let receiver = object.map(|o| self.expr(o));
        let args = self.args(list);
        let ClassLikeMemberSelector::Identifier(name) = method else {
            let all = receiver.into_iter().chain(args.into_iter().map(|a| a.value)).collect();
            return Expr::Join(all);
        };
        let _ = class;
        let here = at(name.span);
        let word = text_of(name.value).to_ascii_lowercase();
        let owners: Vec<String> = match self.uses.get(&here) {
            Some(Used::Member { owners, .. }) => owners.iter().take(4).cloned().collect(),
            _ => Vec::new(),
        };
        let above = self.with_ancestors(&owners);
        if above.iter().any(|o| known::method_gives(o, &word)) {
            let name: Arc<str> = format!("{}()", text_of(name.value)).into();
            return Expr::Source(name, here);
        }
        let cleans = above.iter().find_map(|o| known::method_cleans(o, &word));
        let harms = self.harms_of(&owners, &word);
        let to = self.members(here, Sort::Method).unwrap_or_default();
        self.now.body.calls.extend(&to);
        // On an object that nothing is known of, what it gets tells enough.
        let harms = match list.arguments.first() {
            Some(a) if harms.is_empty() && to.is_empty() && owners.is_empty() && is_sql(a.value()) => vec![(0, known::SQL)],
            _ => harms,
        };
        let keeps = match cleans {
            Some(c) => known::ALL & !c,
            None if !harms.is_empty() => 0,
            None if to.is_empty() && !owners.is_empty() && !self.method_gives_text(&owners, &word) => 0,
            None => known::ALL,
        };
        let shown = match owners.first() {
            Some(o) => format!("{}::{}()", o.rsplit('\\').next().unwrap_or(o), text_of(name.value)),
            None => format!("{}()", text_of(name.value)),
        };
        let to = if cleans.is_some() { Vec::new() } else { to };
        Expr::Call(Box::new(Call { at: here, name: shown.into(), to, args, receiver, harms, keeps, is_new: false }))
    }

    fn method_gives_text(&self, owners: &[String], method: &str) -> bool {
        let name = format!("{}::{method}", owners.join("|"));
        if let Some(known) = self.a.gives.lock().unwrap_or_else(|e| e.into_inner()).get(&name) {
            return *known;
        }
        let gives = owners.iter().any(|o| {
            let class = self.a.b.declaring_class(o, method);
            class.and_then(|c| c.get_method_ci(method).map(|m| m.return_type.as_ref().is_none_or(|t| type_is_text(&t.to_string())))).unwrap_or(true)
        });
        self.a.gives.lock().unwrap_or_else(|e| e.into_inner()).insert(name, gives);
        gives
    }

    fn function_gives_text(&self, name: &str) -> bool {
        if let Some(known) = self.a.gives.lock().unwrap_or_else(|e| e.into_inner()).get(name) {
            return *known;
        }
        let gives = self.a.b.find_or_load_function(&[name]).is_none_or(|f| f.return_type.as_ref().is_none_or(|t| type_is_text(&t.to_string())));
        self.a.gives.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_owned(), gives);
        gives
    }

    fn function_call(&mut self, function: &Expression<'arena>, mut args: Vec<Arg>, written: &[&Expression<'arena>]) -> Expr {
        let here = at(function.span());
        let Expression::Identifier(id) = bare(function) else {
            let callee = self.expr(function);
            let is_closure = matches!(callee, Expr::Lambda(..));
            let mut all: Vec<Expr> = args.into_iter().map(|a| a.value).collect();
            if is_closure {
                all.push(callee);
                return Expr::Join(all);
            }
            all.insert(0, Expr::Sink(known::CODE, "the function that is called".into(), here, Box::new(callee)));
            return Expr::Join(all);
        };
        let full = match self.uses.get(&here) {
            Some(Used::Function(f)) => f.to_ascii_lowercase(),
            _ => text_of(id.value()).trim_start_matches('\\').to_ascii_lowercase(),
        };
        let global = full.rsplit('\\').next().unwrap_or("").to_owned();
        let to = self.a.functions.get(&full).or_else(|| self.a.functions.get(&global)).cloned().unwrap_or_default();
        let shown: Arc<str> = format!("{global}()").into();
        let name = global.as_str();
        // What is known of a name is right for WordPress and its own functions too.
        let cleans = known::cleans(name);
        let boxed = |args: Vec<Arg>| Expr::Join(args.into_iter().map(|a| a.value).collect());
        match name {
            "filter_input" | "filter_input_array" => {
                let filter = written.get(2).map(|f| constant_name(f)).unwrap_or_default();
                let of = written.first().map(|f| constant_name(f)).unwrap_or_default();
                if !matches!(of.as_str(), "INPUT_GET" | "INPUT_POST" | "INPUT_COOKIE" | "INPUT_REQUEST" | "INPUT_SERVER") {
                    return boxed(args);
                }
                let what = written.get(1).and_then(|k| literal(k)).map_or_else(|| format!("{name}({of})"), |k| format!("{name}({of}, '{k}')"));
                return Expr::Clean(filtered(&filter), Box::new(Expr::Source(what.into(), here)));
            }
            "filter_var" => {
                let filter = written.get(1).map(|f| constant_name(f)).unwrap_or_default();
                return Expr::Clean(filtered(&filter), Box::new(boxed(args)));
            }
            "file_get_contents" | "fopen" | "file" if written.first().and_then(|w| literal(w)).is_some_and(|w| w.eq_ignore_ascii_case("php://input")) => {
                return Expr::Source("php://input".into(), here);
            }
            _ if known::function_gives(name) => return Expr::Source(shown, here),
            "header" => {
                let Some(first) = written.first() else { return Expr::Nothing };
                let mut parts = Vec::new();
                pieces(first, &mut parts);
                let start = match parts.first() {
                    Some(Ok(s)) => s.to_ascii_lowercase(),
                    _ => return boxed(args),
                };
                if let Some(kind) = start.strip_prefix("content-type:") {
                    self.now.html &= kind.contains("html") || kind.trim().is_empty();
                }
                // Only what the address starts with leads somewhere else.
                if start.trim_end().strip_prefix("location:").is_some_and(|rest| rest.trim().is_empty())
                    && let Some(Err(to)) = parts.get(1)
                {
                    let v = self.expr(to);
                    return Expr::Seq(vec![Expr::Sink(known::REDIRECT, "header('Location: …')".into(), at(to.span()), Box::new(v)), Expr::Nothing]);
                }
                return Expr::Clean(known::ALL, Box::new(boxed(args)));
            }
            "extract" => {
                let first = args.into_iter().next().map_or(Expr::Nothing, |a| a.value);
                return Expr::Extract(Box::new(first), here);
            }
            "compact" => {
                let names: Vec<Arc<str>> = written.iter().filter_map(|w| literal(w)).collect();
                let list = names.into_iter().map(|n| {
                    let p = self.place_of_var(format!("${n}").as_bytes());
                    (Some(n), Expr::Get(p, here))
                });
                return Expr::List(list.collect());
            }
            "array_merge" | "array_replace" | "array_merge_recursive" | "array_replace_recursive" | "wp_parse_args" if to.is_empty() => {
                return Expr::Merge(args.into_iter().map(|a| a.value).collect());
            }
            "sprintf" | "printf" | "vsprintf" => {
                let format = written.first().and_then(|w| literal(w));
                let kept = match format {
                    Some(f) if name != "vsprintf" => {
                        // `%d` takes only the number out of what it gets.
                        let kinds = conversions(&f);
                        let mut before = Before::default();
                        before.goes_on(f.split('%').next());
                        args.into_iter().skip(1).enumerate().map(|(i, a)| {
                            if kinds.get(i).is_some_and(|k| *k != 's') {
                                return Expr::Clean(known::ALL, Box::new(a.value));
                            }
                            let v = before.limits(a.value);
                            // `%2$s` may stand before `%1$s`.
                            if !f.contains('$') {
                                before.goes_on(None);
                            }
                            v
                        }).collect()
                    }
                    _ => args.into_iter().map(|a| a.value).collect(),
                };
                let v = Expr::Join(kept);
                return if name == "printf" && self.now.html { Expr::Sink(known::HTML, shown, here, Box::new(v)) } else { v };
            }
            "preg_replace" if written.first().and_then(|w| literal(w)).is_some_and(|p| leaves_only_plain(&p)) => {
                return Expr::Clean(known::ALL, Box::new(boxed(args)));
            }
            // With a table it is mostly a way to escape: `strtr($text, ['<' => '&lt;'])`.
            "strtr" if args.len() == 2 => {
                let mut all: Vec<Expr> = args.into_iter().map(|a| a.value).collect();
                let table = all.pop().unwrap_or(Expr::Nothing);
                let text = all.pop().unwrap_or(Expr::Nothing);
                return Expr::Join(vec![Expr::Clean(known::HTML | known::SQL | known::SHELL, Box::new(text)), table]);
            }
            "str_replace" | "str_ireplace" if args.len() > 2 => {
                let mut gone = 0;
                for (c, harm) in [("<", known::HTML), ("'", known::SQL), ("/", known::FILE | known::URL), ("..", known::FILE)] {
                    if written.first().is_some_and(|w| has_text(w, c)) {
                        gone |= harm;
                    }
                }
                let mut all: Vec<Expr> = args.into_iter().map(|a| a.value).collect();
                let text = std::mem::replace(&mut all[2], Expr::Nothing);
                all.push(Expr::Clean(gone, Box::new(text)));
                return Expr::Join(all);
            }
            "settype" => {
                let place = args.into_iter().next().and_then(|a| a.place);
                let number = written.get(1).and_then(|w| literal(w)).is_some_and(|t| !t.eq_ignore_ascii_case("string") && !t.eq_ignore_ascii_case("array"));
                return place.filter(|_| number).map_or(Expr::Nothing, |p| Expr::Set(p, Box::new(Expr::Nothing), here));
            }
            "array_map" | "array_walk" | "array_filter" | "preg_replace_callback" | "call_user_func" | "call_user_func_array" => {
                let (f, v) = match name {
                    "array_walk" | "array_filter" => (1, 0),
                    "preg_replace_callback" => (1, 2),
                    _ => (0, 1),
                };
                if f < args.len() && v < args.len() {
                    if let Some(called) = written.get(f).and_then(|w| literal(w)) {
                        let called = called.trim_start_matches('\\').to_ascii_lowercase();
                        if name == "array_filter" {
                            if known::checks(&called) == Some(0) {
                                return Expr::Clean(known::ALL, Box::new(boxed(args)));
                            }
                        } else if let Some(c) = known::cleans(&called) {
                            return Expr::Clean(c, Box::new(boxed(args)));
                        }
                    } else if name == "array_map" || name == "preg_replace_callback" {
                        let value = std::mem::replace(&mut args[v].value, Expr::Nothing);
                        let each = Expr::Key(Box::new(value), None);
                        match written.get(f).map(|w| bare(w)) {
                            Some(Expression::Closure(c)) => return self.closure(c, Some(each)),
                            Some(Expression::ArrowFunction(c)) => return self.arrow(c, Some(each)),
                            _ => args[v].value = each,
                        }
                    }
                }
            }
            "json_encode" | "wp_json_encode" => {
                // `<script>var x = <?= json_encode($x) ?>`
                return Expr::Clean(cleans.unwrap_or(0), Box::new(boxed(args)));
            }
            _ => {}
        }
        // `file_get_contents("https://example.com/$id")` stays on that server.
        let mut harms = known::harm_of_function(name).to_vec();
        if name == "print_r" && written.len() > 1 || !self.now.html {
            harms.retain(|h| h.1 != known::HTML);
        }
        harms.retain(|(i, h)| {
            let Some(w) = written.get(*i).filter(|_| h & (known::FILE | known::URL) != 0) else { return true };
            let mut parts = Vec::new();
            pieces(w, &mut parts);
            !matches!(parts.first(), Some(Ok(s)) if s.split_once("://").is_some_and(|(_, host)| host.contains('/')))
        });
        // With `allowed_classes`, no object comes out.
        if name == "unserialize" && args.len() > 1 {
            harms.clear();
        }
        let keeps = match cleans {
            Some(c) => known::ALL & !c,
            None if to.is_empty() && !self.function_gives_text(&global) => 0,
            None => known::ALL,
        };
        // The third argument of `preg_match` gets parts of the second.
        let mut after = Vec::new();
        let outs: &[(usize, usize)] = match name {
            "preg_match" | "preg_match_all" => &[(2, 1)],
            "parse_str" | "mb_parse_str" => &[(1, 0)],
            _ => &[],
        };
        for (to, from) in outs {
            if let Some(p) = args.get(*to).and_then(|a| a.place.clone())
                && let Some(w) = written.get(*from)
            {
                let v = self.expr(w);
                after.push(Expr::Set(p, Box::new(Expr::Key(Box::new(v), None)), here));
            }
        }
        // A name that is known is right, whatever the project's own one does.
        let to = if cleans.is_some() || !harms.is_empty() { Vec::new() } else { to };
        self.now.body.calls.extend(&to);
        let call = Expr::Call(Box::new(Call { at: here, name: shown, to, args, receiver: None, harms, keeps, is_new: false }));
        if after.is_empty() {
            return call;
        }
        after.push(call);
        Expr::Seq(after)
    }

    // ─── Conditions ───

    fn test(&mut self, e: &Expression<'arena>) -> Test {
        match bare(e) {
            Expression::UnaryPrefix(u) if matches!(u.operator, UnaryPrefixOperator::Not(_)) => {
                let t = self.test(u.operand);
                Test { value: t.value, yes: t.no, no: t.yes }
            }
            Expression::Binary(b) => match b.operator {
                BinaryOperator::And(_) | BinaryOperator::LowAnd(_) => {
                    let (a, b) = (self.test(b.lhs), self.test(b.rhs));
                    let yes = a.yes.iter().chain(&b.yes).cloned().collect();
                    let first = Test { value: a.value, yes: a.yes, no: a.no };
                    Test { value: Expr::If(Box::new(first), Box::new(b.value), Box::new(Expr::Nothing)), yes, no: Vec::new() }
                }
                BinaryOperator::Or(_) | BinaryOperator::LowOr(_) => {
                    let (a, b) = (self.test(b.lhs), self.test(b.rhs));
                    let no = a.no.iter().chain(&b.no).cloned().collect();
                    let first = Test { value: a.value, yes: a.yes, no: a.no };
                    Test { value: Expr::If(Box::new(first), Box::new(Expr::Nothing), Box::new(b.value)), yes: Vec::new(), no }
                }
                BinaryOperator::Identical(_) | BinaryOperator::Equal(_) | BinaryOperator::NotIdentical(_) | BinaryOperator::NotEqual(_) | BinaryOperator::AngledNotEqual(_) => {
                    let value = self.expr(e);
                    let (fixed, open) = if is_literal(b.lhs) { (b.lhs, b.rhs) } else { (b.rhs, b.lhs) };
                    let is = matches!(b.operator, BinaryOperator::Identical(_) | BinaryOperator::Equal(_));
                    // `preg_match(…) === 1`, `in_array(…) !== false`
                    if !matches!(bare(open), Expression::Variable(_) | Expression::ArrayAccess(_) | Expression::Access(_)) {
                        let t = self.test(open);
                        let holds = match bare(fixed) {
                            Expression::Literal(Literal::True(_)) => is,
                            Expression::Literal(Literal::Integer(i)) if i.value == Some(1) => is,
                            Expression::Literal(Literal::False(_)) => !is,
                            Expression::Literal(Literal::Integer(i)) if i.value == Some(0) => !is,
                            _ => return Test { value, yes: Vec::new(), no: Vec::new() },
                        };
                        return if holds { Test { value, yes: t.yes, no: t.no } } else { Test { value, yes: t.no, no: t.yes } };
                    }
                    let place: Vec<Place> = if is_literal(fixed) { self.place(open).into_iter().collect() } else { Vec::new() };
                    if is { Test { value, yes: place, no: Vec::new() } } else { Test { value, yes: Vec::new(), no: place } }
                }
                _ => Test { value: self.expr(e), yes: Vec::new(), no: Vec::new() },
            },
            Expression::Construct(Construct::Isset(i)) => {
                // `isset($allowed[$x])`: it is one of the keys.
                let yes = i.values.iter().filter_map(|v| if let Expression::ArrayAccess(a) = bare(v) { self.place(a.index) } else { None }).collect();
                Test { value: self.expr(e), yes, no: Vec::new() }
            }
            Expression::Call(Call_::Function(c)) => {
                let value = self.expr(e);
                let name = match bare(c.function) {
                    Expression::Identifier(i) => text_of(i.value()).rsplit('\\').next().unwrap_or("").to_ascii_lowercase(),
                    _ => String::new(),
                };
                let args: Vec<&Expression<'arena>> = c.argument_list.arguments.iter().map(|a| a.value()).collect();
                let checked = match name.as_str() {
                    "preg_match" => args.first().and_then(|p| literal(p)).filter(|p| matches_all(p)).and(args.get(1)),
                    name => known::checks(name).and_then(|i| args.get(i)),
                };
                let yes = checked.and_then(|c| self.place(c)).into_iter().collect();
                Test { value, yes, no: Vec::new() }
            }
            Expression::Assignment(_) => {
                let value = self.expr(e);
                Test { value, yes: Vec::new(), no: Vec::new() }
            }
            _ => {
                let value = self.expr(e);
                // What is empty does no harm.
                let no = self.place(e).into_iter().collect();
                Test { value, yes: Vec::new(), no }
            }
        }
    }
}

use mago_syntax::cst::Call as Call_;

fn constant_name(e: &Expression<'_>) -> String {
    match bare(e) {
        Expression::ConstantAccess(c) => text_of(c.name.value()).trim_start_matches('\\').to_owned(),
        _ => String::new(),
    }
}

/// Whether this is the text, or a list that has it.
fn has_text(e: &Expression<'_>, text: &str) -> bool {
    let elements = match bare(e) {
        Expression::Array(a) => &a.elements,
        Expression::LegacyArray(a) => &a.elements,
        e => return literal(e).is_some_and(|l| l.as_ref() == text),
    };
    elements.iter().any(|e| matches!(e, ArrayElement::Value(v) if literal(v.value).is_some_and(|l| l.as_ref() == text)))
}

/// Whether a text is written there that starts like a query.
fn is_sql(e: &Expression<'_>) -> bool {
    let mut parts = Vec::new();
    pieces(e, &mut parts);
    let Some(Ok(start)) = parts.first() else { return false };
    let mut words = start.split_whitespace().map(str::to_ascii_lowercase);
    match (words.next().as_deref(), words.next().as_deref()) {
        (Some("select"), Some(_)) => start.to_ascii_lowercase().contains(" from ") || parts.len() > 1,
        (Some("insert" | "replace"), Some("into" | "ignore")) | (Some("delete"), Some("from")) | (Some("alter" | "drop" | "create" | "truncate"), Some("table" | "database" | "view" | "index")) => true,
        (Some("update"), Some(_)) => parts.iter().any(|p| p.as_ref().is_ok_and(|p| p.to_ascii_lowercase().contains("set "))),
        _ => false,
    }
}

/// For what a value is harmless after this filter.
fn filtered(filter: &str) -> Harm {
    match filter {
        "FILTER_VALIDATE_INT" | "FILTER_VALIDATE_FLOAT" | "FILTER_VALIDATE_BOOLEAN" | "FILTER_VALIDATE_BOOL" | "FILTER_VALIDATE_IP" | "FILTER_VALIDATE_MAC" | "FILTER_VALIDATE_DOMAIN"
        | "FILTER_SANITIZE_NUMBER_INT" | "FILTER_SANITIZE_NUMBER_FLOAT" => known::ALL,
        "FILTER_SANITIZE_SPECIAL_CHARS" | "FILTER_SANITIZE_FULL_SPECIAL_CHARS" | "FILTER_SANITIZE_STRING" | "FILTER_SANITIZE_STRIPPED" => known::HTML,
        "FILTER_SANITIZE_ENCODED" => known::ALL & !known::CODE,
        "FILTER_VALIDATE_EMAIL" | "FILTER_SANITIZE_EMAIL" => known::HTML | known::FILE | known::URL | known::REDIRECT,
        _ => 0,
    }
}

/// The kinds of `%s`, `%d` in the order of the arguments.
fn conversions(format: &str) -> Vec<char> {
    let mut out = Vec::new();
    let mut rest = format;
    while let Some(i) = rest.find('%') {
        rest = &rest[i + 1..];
        if let Some(r) = rest.strip_prefix('%') {
            rest = r;
            continue;
        }
        if rest.split(|c: char| !c.is_ascii_digit()).next().is_some_and(|d| rest[d.len()..].starts_with('$')) {
            // `%2$s`: the order is another one.
            return Vec::new();
        }
        match rest.find(|c: char| c.is_ascii_alphabetic()) {
            Some(i) => {
                out.push(rest[i..].chars().next().unwrap_or('s'));
                rest = &rest[i + 1..];
            }
            None => break,
        }
    }
    out
}

/// `/[^a-z0-9_-]/i`: replaces everything that could do harm.
fn leaves_only_plain(pattern: &str) -> bool {
    let inner = pattern.get(1..).unwrap_or("");
    let Some(set) = inner.strip_prefix("[^") else { return inner.starts_with("\\D") || inner.starts_with("\\W") };
    let Some(end) = set.find(']') else { return false };
    !set[..end].contains(['.', '/', '\'', '"', '<', '\\', '`', ';', '$']) || matches!(&set[..end], "\\w" | "\\d" | "\\w-" | "\\d.")
}

/// A pattern for the whole text that doesn't take just anything.
fn matches_all(pattern: &str) -> bool {
    let Some(delimiter) = pattern.chars().next() else { return false };
    let close = match delimiter {
        '(' => ')',
        '{' => '}',
        '[' => ']',
        '<' => '>',
        c => c,
    };
    let Some(end) = pattern.rfind(close) else { return false };
    let inner = pattern.get(delimiter.len_utf8()..end).unwrap_or("");
    (inner.starts_with('^') || inner.starts_with("\\A")) && (inner.ends_with('$') || inner.to_ascii_lowercase().ends_with("\\z")) && !inner.contains(".*") && !inner.contains(".+")
}
