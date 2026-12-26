//! Gives a piece of code a name: a function or method, a variable, a constant, a parameter.

use crate::actions::Offer;
use crate::flow::{Flow, Names};
use crate::imports::{Edits, Source, is_shared};
use crate::moving::Change;
use crate::{scopes, text};
use ruff_db::files::File;
use ruff_python_ast::find_node::covering_node;
use ruff_python_ast::token::{TokenKind, parenthesized_range};
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, ExprRef, Stmt};
use ruff_python_stdlib::builtins::is_python_builtin;
use ruff_python_stdlib::identifiers::is_identifier;
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::FxHashSet;
use ty_project::ProjectDatabase;
use ty_python_semantic::HasType;

pub const FUNCTION: &str = "extract function";
pub const VARIABLE: &str = "extract variable";
pub const EVERYWHERE: &str = "extract variable everywhere";
pub const CONSTANT: &str = "extract constant";
pub const PARAMETER: &str = "extract parameter";

pub enum Selected<'a> {
    Statements(&'a [Stmt]),
    Expression(&'a Expr),
}

/// The selection without blank space and comments around it.
fn trimmed(s: &Source, range: TextRange) -> TextRange {
    let mut tokens = s.parsed.tokens(s.db).iter().filter(|t| {
        range.contains_range(t.range()) && !t.range().is_empty() && !matches!(t.kind(), TokenKind::Comment | TokenKind::NonLogicalNewline | TokenKind::Newline | TokenKind::Indent | TokenKind::Dedent)
    });
    let Some(first) = tokens.next() else { return TextRange::empty(range.start()) };
    let last = tokens.next_back().unwrap_or(first);
    TextRange::new(first.start(), last.end())
}

fn selected<'a>(s: &'a Source, range: TextRange) -> Option<Selected<'a>> {
    struct Finder<'a> {
        at: TextRange,
        statements: Option<&'a [Stmt]>,
        expression: Option<&'a Expr>,
    }
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if self.statements.is_some() || self.expression.is_some() || !node.range().contains_range(self.at) {
                return TraversalSignal::Skip;
            }
            TraversalSignal::Traverse
        }

        fn visit_body(&mut self, body: &'a [Stmt]) {
            let inside: Vec<usize> = (0..body.len()).filter(|i| self.at.contains_range(body[*i].range())).collect();
            if let (Some(first), Some(last)) = (inside.first(), inside.last())
                && TextRange::new(body[*first].start(), body[*last].end()) == self.at
                && self.statements.is_none()
            {
                self.statements = Some(&body[*first..=*last]);
                return;
            }
            body.iter().for_each(|b| self.visit_stmt(b));
        }

        fn visit_expr(&mut self, e: &'a Expr) {
            if e.range() == self.at && self.expression.is_none() {
                self.expression = Some(e);
                return;
            }
            ruff_python_ast::visitor::source_order::walk_expr(self, e);
        }
    }
    let mut at = trimmed(s, range);
    if at.is_empty() {
        return None;
    }
    loop {
        let mut f = Finder { at, statements: None, expression: None };
        f.visit_body(s.body());
        // A call that stands alone is a statement first, but also a value.
        match (f.statements, f.expression) {
            (Some(b), _) => return Some(Selected::Statements(b)),
            (None, Some(e)) => return Some(Selected::Expression(e)),
            _ => {}
        }
        // `(a + b)`: the parentheses belong to no node.
        let inner = s.str(at).strip_prefix('(').and_then(|t| t.strip_suffix(')'))?;
        let start = at.start() + text::size(1 + inner.len() - inner.trim_start().len());
        at = TextRange::at(start, text::size(inner.trim().len()));
        if at.is_empty() {
            return None;
        }
    }
}

/// What is around a piece of code.
#[derive(Clone)]
pub struct Around<'a> {
    /// The functions that it is in, the innermost first.
    pub functions: Vec<&'a ast::StmtFunctionDef>,
    /// The class that the outermost of them is a method of.
    pub class: Option<&'a ast::StmtClassDef>,
    /// The innermost class with a method around the code, and how many of `functions` that method ends:
    /// the class may be inside a function.
    pub method: Option<(usize, &'a ast::StmtClassDef)>,
    /// The class body that the code itself is in.
    pub is_in_class_body: bool,
    /// The statement of the module.
    pub top: &'a Stmt,
    /// The innermost statement, and the list that it is in.
    pub statement: &'a Stmt,
    /// Variables of lambdas and comprehensions around it.
    pub inner: FxHashSet<String>,
    pub in_lambda: bool,
    pub in_comprehension: bool,
}

pub fn around<'a>(s: &'a Source, at: TextRange) -> Option<Around<'a>> {
    let node = covering_node(s.parsed.syntax().into(), at);
    let nodes: Vec<AnyNodeRef<'a>> = node.ancestors().collect();
    // Of several statements, the first one.
    let start = TextRange::empty(at.start());
    let top = s.body().iter().find(|b| b.range().contains_range(start))?;
    let mut a = Around { functions: vec![], class: None, method: None, is_in_class_body: false, top, statement: top, inner: FxHashSet::default(), in_lambda: false, in_comprehension: false };
    a.statement = innermost(std::slice::from_ref(top), if top.range().contains_range(at) { at } else { start })?;
    for n in nodes {
        let is_in = |b: &[Stmt]| b.iter().any(|b| b.range().contains_range(start)) && b.last().is_some_and(|b| b.end() >= at.end());
        let mut generators = |g: &[ast::Comprehension]| {
            a.in_comprehension = true;
            a.inner.extend(g.iter().flat_map(|g| scopes::bound_by(&g.target)));
        };
        match n {
            AnyNodeRef::StmtFunctionDef(f) if is_in(&f.body) => {
                a.class = None;
                a.functions.push(f);
            }
            AnyNodeRef::StmtClassDef(c) if is_in(&c.body) => {
                if a.functions.is_empty() {
                    a.is_in_class_body = true;
                } else if a.class.is_none() && c.body.iter().any(|b| a.functions.last().is_some_and(|f| b.range() == f.range())) {
                    a.class = Some(c);
                    a.method = a.method.or(Some((a.functions.len(), c)));
                }
            }
            AnyNodeRef::ExprLambda(l) => {
                a.in_lambda = true;
                a.inner.extend(l.parameters.iter().flat_map(|p| p.iter()).map(|p| p.name().to_string()));
            }
            AnyNodeRef::ExprListComp(c) => generators(&c.generators),
            AnyNodeRef::ExprSetComp(c) => generators(&c.generators),
            AnyNodeRef::ExprGenerator(c) => generators(&c.generators),
            AnyNodeRef::ExprDictComp(c) => generators(&c.generators),
            _ => {}
        }
    }
    Some(a)
}

impl Around<'_> {
    /// As the innermost class with a method sees it. What is outside of that class stays in reach of a new
    /// method there.
    fn of_method(&self) -> Self {
        let mut a = self.clone();
        if let Some((functions, class)) = self.method {
            a.functions.truncate(functions);
            a.class = Some(class);
        }
        a
    }
}

/// The innermost statement around a place.
pub fn innermost(body: &[Stmt], at: TextRange) -> Option<&Stmt> {
    struct Finder<'a>(TextRange, Option<&'a Stmt>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if node.range().contains_range(self.0) { TraversalSignal::Traverse } else { TraversalSignal::Skip }
        }
        fn visit_stmt(&mut self, s: &'a Stmt) {
            if s.range().contains_range(self.0) {
                self.1 = Some(s);
                ruff_python_ast::visitor::source_order::walk_stmt(self, s);
            }
        }
    }
    let mut f = Finder(at, None);
    body.iter().for_each(|b| f.visit_stmt(b));
    f.1
}

/// The variables of these functions, their parameters included.
pub fn variables(functions: &[&ast::StmtFunctionDef]) -> Names {
    let mut all = Names::default();
    for f in functions {
        all.extend(f.parameters.iter().map(|p| p.name().to_string()));
        all.extend(scopes::bound(&f.body).into_iter().map(|(n, _)| n));
    }
    all
}

/// What the code itself does, without the functions defined in it.
#[derive(Default)]
pub struct Does {
    pub awaits: Option<TextRange>,
    pub yields: Option<TextRange>,
    pub returns: Option<TextRange>,
    pub declares: Option<TextRange>,
    pub needs_class: bool,
    pub reads_locals: Option<TextRange>,
    pub sets_in_expression: bool,
    pub calls: bool,
}

impl<'a> SourceOrderVisitor<'a> for Does {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::ExprLambda(_) | AnyNodeRef::StmtClassDef(_) => return TraversalSignal::Skip,
            AnyNodeRef::ExprAwait(a) => self.awaits = Some(a.range()),
            AnyNodeRef::StmtFor(f) if f.is_async => self.awaits = Some(f.range()),
            AnyNodeRef::StmtWith(w) if w.is_async => self.awaits = Some(w.range()),
            AnyNodeRef::Comprehension(c) if c.is_async => self.awaits = Some(c.range()),
            AnyNodeRef::ExprYield(y) => self.yields = Some(y.range()),
            AnyNodeRef::ExprYieldFrom(y) => self.yields = Some(y.range()),
            AnyNodeRef::StmtReturn(r) => self.returns = self.returns.or(Some(r.range())),
            AnyNodeRef::StmtGlobal(g) => self.declares = Some(g.range()),
            AnyNodeRef::StmtNonlocal(g) => self.declares = Some(g.range()),
            AnyNodeRef::ExprNamed(_) => self.sets_in_expression = true,
            AnyNodeRef::ExprCall(c) => {
                self.calls = true;
                if let Expr::Name(n) = &*c.func {
                    match n.id.as_str() {
                        "super" if c.arguments.args.is_empty() => self.needs_class = true,
                        "locals" | "vars" | "eval" | "exec" | "dir" if c.arguments.args.is_empty() || matches!(n.id.as_str(), "eval" | "exec") => self.reads_locals = Some(c.range()),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        TraversalSignal::Traverse
    }
}

pub fn does(code: &Selected) -> Does {
    let mut d = Does::default();
    match code {
        Selected::Statements(b) => b.iter().for_each(|s| d.visit_stmt(s)),
        Selected::Expression(e) => d.visit_expr(e),
    }
    d
}

pub fn offers(db: &ProjectDatabase, file: File, range: TextRange) -> Vec<Offer> {
    if range.is_empty() || text::disk_path(db, file).is_none_or(|p| !text::is_code(p)) {
        return vec![];
    }
    let s = Source::new(db, file);
    let mut out = Vec::new();
    let Some(code) = selected(&s, range) else { return out };
    let mut offer = |what: &'static str, title: String, kind: &'static str, name: String, refused: Option<String>| {
        out.push(Offer { what, title, kind, new_name: refused.is_none().then_some(name), refused });
    };
    let lone_value = match &code {
        Selected::Statements([Stmt::Expr(e)]) => Some(&*e.value),
        Selected::Expression(e) => Some(*e),
        _ => None,
    };
    let Some(a) = around(&s, trimmed(&s, range)) else { return out };
    if let Some(e) = lone_value
        && !(e.is_name_expr() || e.is_starred_expr() || e.is_slice_expr() || matches!(e, Expr::Name(n) if !n.ctx.is_load()))
    {
        let name = free_name(&s, &a, &suggested(e));
        let trial = |r: Result<Edits, String>| r.err();
        offer(VARIABLE, "Extract to a variable".into(), "refactor.extract.variable", name.clone(), trial(variable(&s, e, &a, &name, false)));
        if matches!(code, Selected::Expression(_)) {
            let n = same(&s, e, &a).len();
            if n > 1 && variable(&s, e, &a, &name, true).is_ok() {
                offer(EVERYWHERE, format!("Extract to a variable, for all {n} places"), "refactor.extract.variable", name.clone(), None);
            }
            let constant_name = free_name(&s, &a, &if e.is_literal_expr() { "CONSTANT".to_string() } else { suggested(e).to_uppercase() });
            if !a.functions.is_empty() || a.is_in_class_body {
                let refused = trial(constant(&s, e, &a, &constant_name));
                if refused.is_none() {
                    offer(CONSTANT, "Extract to a constant of the module".into(), "refactor.extract.constant", constant_name, None);
                }
            }
            if !a.functions.is_empty() && parameter(&s, e, &a, &name).is_ok() {
                offer(PARAMETER, "Extract to a parameter that has this as its default".into(), "refactor.extract.parameter", name, None);
            }
        }
    }
    let a = a.of_method();
    let what = if a.class.is_some() { "method" } else { "function" };
    let name = free_name(&s, &a, if a.class.is_some() { "_extracted" } else { "extracted" });
    offer(FUNCTION, format!("Extract to a {what}"), "refactor.extract.function", name.clone(), function(&s, &code, &a, &name).err());
    out
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange, what: &str, name: &str) -> Result<Change, String> {
    let s = Source::new(db, file);
    if !is_identifier(name) {
        return Err(format!("`{name}` is not a name"));
    }
    let code = selected(&s, range).ok_or("no expression or whole statements are selected")?;
    let a = around(&s, trimmed(&s, range)).ok_or("nothing is selected")?;
    let mut change = Change::default();
    if what == FUNCTION {
        change.add(db, file, function(&s, &code, &a.of_method(), name)?);
        return Ok(change);
    }
    let e = match &code {
        Selected::Statements([Stmt::Expr(e)]) => &*e.value,
        Selected::Expression(e) => e,
        Selected::Statements(_) => return Err("select one expression".to_string()),
    };
    if what == PARAMETER {
        let (at, wanted) = parameter(&s, e, &a, name)?;
        let (mut change, _) = crate::signature::done(db, file, at, &wanted)?;
        change.add(db, file, vec![(whole(&s, e), name.to_string())]);
        return Ok(change);
    }
    change.add(db, file, match what {
        VARIABLE => variable(&s, e, &a, name, false)?,
        EVERYWHERE => variable(&s, e, &a, name, true)?,
        _ => constant(&s, e, &a, name)?,
    });
    Ok(change)
}

/// A name for a value, after what it is.
pub fn suggested(e: &Expr) -> String {
    let name = match e {
        Expr::Attribute(a) => a.attr.to_string(),
        Expr::Call(c) => match &*c.func {
            Expr::Name(n) => n.id.to_string(),
            Expr::Attribute(a) => a.attr.to_string(),
            _ => String::new(),
        },
        Expr::Subscript(x) => match (&*x.slice, &*x.value) {
            (Expr::StringLiteral(l), _) => l.value.to_str().to_string(),
            (_, Expr::Name(n)) => n.id.trim_end_matches('s').to_string(),
            _ => String::new(),
        },
        Expr::Await(a) => return suggested(&a.value),
        Expr::Compare(_) | Expr::BoolOp(_) => "is_true".to_string(),
        Expr::StringLiteral(_) | Expr::FString(_) => "text".to_string(),
        _ => String::new(),
    };
    let name = crate::relocate::snake(&name);
    let name = ["get_", "load_", "read_", "make_", "create_", "build_", "find_", "to_"].iter().find_map(|p| name.strip_prefix(p)).unwrap_or(&name).to_string();
    if is_identifier(&name) && !is_python_builtin(&name, 14, false) { name } else { "value".to_string() }
}

/// The name, or one like it that nothing here uses yet.
fn free_name(s: &Source, a: &Around, name: &str) -> String {
    let used = mentioned(s, a);
    std::iter::once(name.to_string()).chain((2..).map(|n| format!("{name}_{n}"))).find(|n| !used.contains(n)).unwrap_or_default()
}

/// Every name in the outermost function around the code, and those of the module.
pub fn mentioned(s: &Source, a: &Around) -> FxHashSet<String> {
    let mut all: FxHashSet<String> = scopes::bound(s.body()).into_iter().map(|(n, _)| n).collect();
    let near = a.functions.last().and_then(|f| innermost(std::slice::from_ref(a.top), f.name.range())).unwrap_or(a.top);
    let b = crate::imports::bindings(std::slice::from_ref(near));
    all.extend(b.made);
    all.extend(b.mentioned);
    all
}

fn refuse_taken(s: &Source, a: &Around, name: &str) -> Result<(), String> {
    if mentioned(s, a).contains(name) || is_python_builtin(name, 14, false) { Err(format!("`{name}` means something already")) } else { Ok(()) }
}

/// The expression with its parentheses.
fn whole(s: &Source, e: &Expr) -> TextRange {
    let node = covering_node(s.parsed.syntax().into(), e.range());
    let parent = node.ancestors().find(|n| n.range() != e.range());
    let is_call = matches!(parent, Some(AnyNodeRef::Arguments(_) | AnyNodeRef::ExprCall(_)));
    let found = parent.and_then(|p| parenthesized_range(ExprRef::from(e), p, s.parsed.tokens(s.db)));
    match found {
        // `f(x)` has the parentheses of the call.
        Some(r) if !is_call || !matches!(parent, Some(p) if p.range() == r) => r,
        _ => e.range(),
    }
}

/// The value as it can stand after `=` or `return`, with the lines of a longer one held together.
pub fn standing(s: &Source, e: &Expr) -> String {
    let text = s.str(e.range());
    let is_whole = !text.contains('\n') || ruff_python_parser::parse_module(&format!("x = {text}\n")).is_ok_and(|p| p.syntax().body.len() == 1);
    let is_bare = matches!(e, Expr::Generator(g) if !g.parenthesized) || e.is_named_expr();
    if is_whole && !is_bare { text.to_string() } else { format!("({text})") }
}

pub fn indent_of<'s>(s: &'s Source, at: TextSize) -> Option<&'s str> {
    let before = s.str(TextRange::new(s.line_start(at), at));
    before.chars().all(|c| c == ' ' || c == '\t').then_some(before)
}

/// Where the value is only computed at times, and so can't move in front of the statement.
pub fn is_conditional(s: &Source, e: &Expr) -> Option<&'static str> {
    let node = covering_node(s.parsed.syntax().into(), e.range());
    let at = e.range();
    for n in node.ancestors() {
        let holds = |x: &Expr| x.range().contains_range(at) && x.range() != at;
        let is_at = |x: &Expr| x.range().contains_range(at);
        match n {
            AnyNodeRef::ExprBoolOp(b) if n.range() != at && b.values.iter().skip(1).any(is_at) => return Some("it only counts when what is before it does"),
            AnyNodeRef::ExprIf(i) if n.range() != at && (is_at(&i.body) || is_at(&i.orelse)) => return Some("it only counts in one case"),
            AnyNodeRef::ExprCompare(c) if n.range() != at && c.operands.iter().skip(2).any(is_at) => return Some("it only counts when what is before it does"),
            AnyNodeRef::StmtWhile(w) if is_at(&w.test) => return Some("the loop computes it each time"),
            AnyNodeRef::StmtAssert(a) if a.msg.as_deref().is_some_and(is_at) => return Some("it only counts when the assertion fails"),
            AnyNodeRef::ElifElseClause(c) if c.test.as_ref().is_some_and(is_at) => return Some("it only counts when no condition before it does"),
            AnyNodeRef::MatchCase(c) if c.guard.as_deref().is_some_and(is_at) => return Some("it only counts when the pattern fits"),
            AnyNodeRef::ExprLambda(_) if n.range() != at => return Some("it is computed when the lambda is called"),
            AnyNodeRef::ExprListComp(c) if n.range() != at && !c.generators.first().is_some_and(|g| is_at(&g.iter)) => return Some("it is computed for each item"),
            AnyNodeRef::ExprSetComp(c) if n.range() != at && !c.generators.first().is_some_and(|g| is_at(&g.iter)) => return Some("it is computed for each item"),
            AnyNodeRef::ExprDictComp(c) if n.range() != at && !c.generators.first().is_some_and(|g| is_at(&g.iter)) => return Some("it is computed for each item"),
            AnyNodeRef::ExprGenerator(c) if n.range() != at && !c.generators.first().is_some_and(|g| is_at(&g.iter)) => return Some("it is computed for each item"),
            _ if n.is_statement() && !holds(e) => return None,
            _ => {}
        }
    }
    None
}

/// Whether the place is an annotation, which holds types and no values.
fn is_annotation(s: &Source, at: TextRange) -> bool {
    let node = covering_node(s.parsed.syntax().into(), at);
    node.ancestors().any(|n| match n {
        AnyNodeRef::StmtAnnAssign(a) => a.annotation.range().contains_range(at),
        AnyNodeRef::Parameter(p) => p.annotation.as_ref().is_some_and(|a| a.range().contains_range(at)),
        AnyNodeRef::StmtFunctionDef(f) => f.returns.as_ref().is_some_and(|a| a.range().contains_range(at)),
        AnyNodeRef::StmtTypeAlias(_) | AnyNodeRef::TypeParams(_) => true,
        _ => false,
    })
}

fn is_stored(e: &Expr) -> bool {
    match e {
        Expr::Name(n) => !n.ctx.is_load(),
        Expr::Attribute(n) => !n.ctx.is_load(),
        Expr::Subscript(n) => !n.ctx.is_load(),
        Expr::List(n) => !n.ctx.is_load(),
        Expr::Tuple(n) => !n.ctx.is_load(),
        _ => false,
    }
}

fn refuse_no_value(s: &Source, e: &Expr) -> Result<(), String> {
    if is_stored(e) {
        return Err("a value is put there, not read".to_string());
    }
    if is_annotation(s, e.range()) {
        return Err("it is a type, not a value".to_string());
    }
    let node = covering_node(s.parsed.syntax().into(), e.range());
    if node.ancestors().any(|n| matches!(n, AnyNodeRef::PatternMatchValue(_) | AnyNodeRef::PatternMatchClass(_) | AnyNodeRef::PatternMatchMapping(_))) {
        return Err("it is part of a pattern".to_string());
    }
    // `"a" "b"` in an f-string and similar have no parent that could hold a name.
    let is_quoted = s.parsed.tokens(s.db).in_range(e.range()).iter().any(|t| t.kind() == TokenKind::FStringMiddle) && !e.is_f_string_expr() && s.str(e.range()).contains('\\');
    if is_quoted { Err("it is part of a string".to_string()) } else { Ok(()) }
}

fn variable(s: &Source, e: &Expr, a: &Around, name: &str, everywhere: bool) -> Result<Edits, String> {
    refuse_no_value(s, e)?;
    refuse_taken(s, a, name)?;
    let at = whole(s, e);
    if let Stmt::Expr(x) = a.statement
        && x.value.range() == e.range()
    {
        return Ok(vec![(TextRange::empty(a.statement.start()), format!("{name} = "))]);
    }
    let frees = scopes::free_in(e, s.text.as_str());
    let reads_inner = frees.iter().any(|f| a.inner.contains(&f.name));
    let own_line = indent_of(s, a.statement.start());
    let conditional = is_conditional(s, e);
    if conditional.is_none()
        && !reads_inner
        && let Some(indent) = own_line
    {
        let mut edits: Edits = vec![(TextRange::empty(a.statement.start()), format!("{name} = {}\n{indent}", standing(s, e)))];
        let places = if everywhere { same(s, e, a) } else { vec![at] };
        edits.extend(places.into_iter().map(|r| (r, name.to_string())));
        return Ok(edits);
    }
    if everywhere {
        return Err(conditional.unwrap_or("it can't move in front of the statement").to_string());
    }
    // `:=` where it is.
    if a.in_lambda || a.in_comprehension || a.is_in_class_body {
        return Err(conditional.unwrap_or("it reads what only exists inside the expression").to_string());
    }
    if does(&Selected::Expression(e)).yields.is_some() {
        return Err("it hands a value out at this place".to_string());
    }
    Ok(vec![(at, format!("({name} := {})", s.str(e.range())))])
}

/// The same expression, from the statement on, where it still has the same value.
fn same(s: &Source, e: &Expr, a: &Around) -> Vec<TextRange> {
    struct Finder<'s> {
        text: &'s str,
        like: &'s str,
        from: TextSize,
        found: Vec<TextRange>,
    }
    impl<'a> SourceOrderVisitor<'a> for Finder<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            match node {
                AnyNodeRef::ExprLambda(_) | AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::StmtClassDef(_) => TraversalSignal::Skip,
                _ => TraversalSignal::Traverse,
            }
        }
        fn visit_expr(&mut self, e: &'a Expr) {
            if e.start() >= self.from && &self.text[e.range()] == self.like && !is_stored(e) {
                self.found.push(e.range());
            } else {
                ruff_python_ast::visitor::source_order::walk_expr(self, e);
            }
        }
    }
    let own = vec![whole(s, e)];
    let d = does(&Selected::Expression(e));
    if d.calls || d.awaits.is_some() || d.yields.is_some() {
        return own;
    }
    let Some(list) = list_of(s, a.statement) else { return own };
    let rest: Vec<&Stmt> = list.iter().filter(|b| b.start() >= a.statement.start()).collect();
    let mut f = Finder { text: s.text.as_str(), like: s.str(e.range()), from: a.statement.start(), found: vec![] };
    rest.iter().for_each(|b| f.visit_stmt(b));
    let Some(last) = f.found.last().copied() else { return own };
    let frees: FxHashSet<String> = scopes::free_in(e, s.text.as_str()).into_iter().map(|f| f.name).collect();
    let is_changed = rest.iter().filter(|b| b.start() < last.end()).any(|b| {
        let names = scopes::bound(std::slice::from_ref(b)).into_iter().any(|(n, at)| frees.contains(&n) && at.start() < last.start());
        names || !e.is_literal_expr() && changes_objects(b)
    });
    if is_changed || !f.found.contains(&e.range()) { own } else { f.found }
}

/// Whether a statement may change what attributes and items hold.
pub fn changes_objects(b: &Stmt) -> bool {
    struct Finder(bool);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            self.0 |= match node {
                AnyNodeRef::ExprAttribute(a) => !a.ctx.is_load(),
                AnyNodeRef::ExprSubscript(a) => !a.ctx.is_load(),
                AnyNodeRef::ExprAwait(_) | AnyNodeRef::ExprYield(_) => true,
                _ => false,
            };
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(false);
    f.visit_stmt(b);
    f.0
}

/// The statements among which this one stands.
pub fn list_of<'a>(s: &'a Source, statement: &Stmt) -> Option<&'a [Stmt]> {
    struct Finder<'a>(TextRange, Option<&'a [Stmt]>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn visit_body(&mut self, body: &'a [Stmt]) {
            if body.iter().any(|b| b.range() == self.0) {
                self.1 = Some(body);
            } else {
                let at = self.0;
                body.iter().filter(|b| b.range().contains_range(at)).for_each(|b| self.visit_stmt(b));
            }
        }
    }
    let mut f = Finder(statement.range(), None);
    f.visit_body(s.body());
    f.1
}

/// Whether the value is the same whenever it is computed, and nobody can change it.
fn is_fixed(e: &Expr) -> bool {
    match e {
        Expr::Name(n) => n.id.chars().all(|c| !c.is_lowercase()),
        Expr::UnaryOp(u) => is_fixed(&u.operand),
        Expr::BinOp(b) => is_fixed(&b.left) && is_fixed(&b.right),
        Expr::BoolOp(b) => b.values.iter().all(is_fixed),
        Expr::Tuple(t) => t.elts.iter().all(is_fixed),
        _ => e.is_literal_expr(),
    }
}

/// Refuses a value that needs more than what the module has above the place.
fn refuse_local(s: &Source, e: &Expr, a: &Around) -> Result<(), String> {
    let own = variables(&a.functions);
    let above: FxHashSet<String> = s.body().iter().filter(|b| b.end() <= a.top.start()).flat_map(|b| scopes::bound(std::slice::from_ref(b))).map(|(n, _)| n).collect();
    let in_class = a.is_in_class_body;
    match scopes::free_in(e, s.text.as_str()).into_iter().find(|f| own.contains(&f.name) || a.inner.contains(&f.name) || !above.contains(&f.name) && (in_class || !is_python_builtin(&f.name, 14, false))) {
        Some(f) => Err(format!("`{}` has no value outside of the function", f.name)),
        None => Ok(()),
    }
}

fn constant(s: &Source, e: &Expr, a: &Around, name: &str) -> Result<Edits, String> {
    refuse_no_value(s, e)?;
    refuse_taken(s, a, name)?;
    if !is_fixed(e) {
        return Err("it may have another value each time".to_string());
    }
    refuse_local(s, e, a)?;
    let start = above_of(s, a.top);
    Ok(vec![(TextRange::empty(start), format!("{name} = {}\n\n\n", standing(s, e))), (whole(s, e), name.to_string())])
}

/// The start of a statement of the module, with its comments.
fn above_of(s: &Source, top: &Stmt) -> TextSize {
    let before = s.body().iter().rev().find(|b| b.end() <= top.start());
    crate::relocate::lines_of(s, top, before).map_or(s.line_start(top.start()), |r| r.start())
}

/// The function whose parameters change, and what to ask for.
fn parameter(s: &Source, e: &Expr, a: &Around, name: &str) -> Result<(TextRange, String), String> {
    refuse_no_value(s, e)?;
    refuse_taken(s, a, name)?;
    refuse_local(s, e, a)?;
    let f = a.functions.first().ok_or("it is not in a function")?;
    if !is_fixed(e) {
        return Err("it may have another value each time".to_string());
    }
    let offer = crate::signature::offer(s.db, s.file, f.name.range()).ok_or("its parameters can't change")?;
    let now = offer.new_name.unwrap_or_default();
    let (list, result) = now.rsplit_once(" -> ").map_or((now.as_str(), ""), |(l, r)| (l, r));
    let mut all: Vec<String> = Vec::new();
    let new = format!("{name}={}", standing(s, e));
    let mut parts: Vec<&str> = crate::signature::parts(list);
    parts.retain(|p| !p.is_empty());
    if let Some(all) = parts.iter().find(|p| p.starts_with("**")) {
        return Err(format!("callers can pass anything in `{all}`, also something of this name"));
    }
    let at = parts.iter().position(|p| p.starts_with('*'));
    let is_rest = at.is_some_and(|i| parts[i] != "*" && !parts[i].starts_with("**"));
    let at = if is_rest { parts.iter().position(|p| p.starts_with("**")).unwrap_or(parts.len()) } else { at.unwrap_or(parts.len()) };
    all.extend(parts[..at].iter().map(|p| p.to_string()));
    all.push(new);
    all.extend(parts[at..].iter().map(|p| p.to_string()));
    let result = if result.is_empty() { String::new() } else { format!(" -> {result}") };
    Ok((f.name.range(), all.join(", ") + &result))
}

/// The lines of code at another depth. What stands in strings stays as it is.
pub fn shifted(s: &Source, range: TextRange, from: &str, to: &str) -> String {
    let long: Vec<TextRange> = s.parsed.tokens(s.db).in_range(range).iter()
        .filter(|t| matches!(t.kind(), TokenKind::String | TokenKind::FStringMiddle | TokenKind::TStringMiddle))
        .map(|t| t.range()).filter(|r| s.str(*r).contains('\n')).collect();
    let mut out = String::new();
    let mut at = range.start();
    for (n, line) in s.str(range).split_inclusive('\n').enumerate() {
        let is_text = long.iter().any(|r| r.start() < at && at < r.end());
        if n == 0 {
            out.push_str(to);
            out.push_str(line);
        } else if is_text || line.trim().is_empty() {
            out.push_str(line);
        } else {
            out.push_str(to);
            out.push_str(line.strip_prefix(from).unwrap_or(line.trim_start_matches([' ', '\t'])));
        }
        at += text::size(line.len());
    }
    out
}

fn function(s: &Source, code: &Selected, a: &Around, name: &str) -> Result<Edits, String> {
    let all = s.text.as_str();
    let (range, body): (TextRange, &[Stmt]) = match code {
        Selected::Statements(b) => (TextRange::new(b[0].start(), b[b.len() - 1].end()), b),
        Selected::Expression(e) => {
            refuse_no_value(s, e)?;
            if e.is_starred_expr() || e.is_slice_expr() {
                return Err("it is no value of its own".to_string());
            }
            (e.range(), &[])
        }
    };
    if a.is_in_class_body {
        return Err("it is in the body of a class, where functions can't set names".to_string());
    }
    if body.iter().any(|b| matches!(b, Stmt::Import(_) | Stmt::ImportFrom(_))) && a.functions.is_empty() {
        return Err("imports have to stay at the top".to_string());
    }
    let d = does(code);
    if let Some(r) = d.reads_locals {
        return Err(format!("{}: `{}` reads the variables around it", s.place(r.start()), s.str(r)));
    }
    if let Some(r) = d.declares {
        return Err(format!("{}: `{}` is for the whole function", s.place(r.start()), s.str(r)));
    }
    if d.sets_in_expression && matches!(code, Selected::Expression(_)) {
        return Err("it sets a variable with `:=`".to_string());
    }
    let owner = a.functions.last();
    let inner = a.functions.first();
    let receiver = owner.filter(|_| a.class.is_some()).and_then(|f| {
        let is_static = f.decorator_list.iter().any(|d| matches!(&d.expression, Expr::Name(n) if n.id == "staticmethod"));
        f.parameters.iter().next().filter(|_| !is_static).map(|p| p.name().to_string())
    });
    let is_class_method = owner.is_some_and(|f| f.decorator_list.iter().any(|d| matches!(&d.expression, Expr::Name(n) if n.id == "classmethod")) || matches!(f.name.as_str(), "__new__" | "__init_subclass__" | "__class_getitem__"));
    if d.needs_class && receiver.is_none() {
        return Err("`super()` only works in a method".to_string());
    }

    // The names that go in.
    let own = variables(&a.functions);
    let bound: Names = scopes::bound(body).into_iter().map(|(n, _)| n).collect();
    let globals: Names = a.functions.iter().flat_map(|f| direct_globals(&f.body)).collect();
    let frees = match code {
        Selected::Statements(b) => scopes::read(b, all),
        Selected::Expression(e) => scopes::free_in(e, all),
    };
    let is_local = |n: &String| (own.contains(n) || a.inner.contains(n)) && !globals.contains(n);
    let flow = Flow::through(body, all, own.iter().chain(&bound).cloned().collect());
    let needs = |n: &String| match code {
        Selected::Expression(_) => is_local(n),
        // A module's own names are in reach, unless the function gets a variable of that name.
        Selected::Statements(_) => flow.needs.contains(n) && (is_local(n) || a.functions.is_empty() && bound.contains(n)) || frees.iter().any(|f| f.name == *n && f.is_late) && is_local(n) && !bound.contains(n),
    };
    let mut inputs: Vec<String> = Vec::new();
    for f in &frees {
        if needs(&f.name) && !inputs.contains(&f.name) {
            inputs.push(f.name.clone());
        }
    }

    // The names that come out.
    let mut outputs: Vec<String> = Vec::new();
    let ends = flow.ends() || matches!(code, Selected::Expression(_));
    if let Some(at) = flow.leaves_loop {
        return Err(format!("{}: `{}` leaves a loop around it", s.place(at.start()), s.str(at)));
    }
    if ends && let Some(r) = d.returns {
        return Err(format!("{}: `return` ends the function around it only at times", s.place(r.start())));
    }
    if let Some(f) = inner {
        let set: Names = bound.iter().filter(|n| !globals.contains(*n)).cloned().collect();
        if let Some(n) = scopes::declared_outside(&f.body).iter().find(|(n, _)| set.contains(n)) {
            return Err(format!("{}: `{}` belongs to the function around", s.place(n.1.start()), n.0));
        }
        let mut later = Flow::after(&f.body, all, set.clone(), range);
        // Functions defined here can read a variable at any time.
        later.extend(scopes::read(&f.body, all).into_iter().filter(|r| r.is_late && !range.contains_range(r.range)).map(|r| r.name).filter(|n| set.contains(n)));
        for (n, _) in scopes::bound(body) {
            if later.contains(&n) && !outputs.contains(&n) {
                outputs.push(n);
            }
        }
        let parameters: Names = f.parameters.iter().map(|p| p.name().to_string()).collect();
        let here: Names = scopes::bound(&f.body).into_iter().map(|(n, _)| n).filter(|n| !parameters.contains(n)).collect();
        let before = Flow::up_to(&f.body, all, here, range).before.unwrap_or_default();
        for o in outputs.clone() {
            if ends && flow.missing().is_some_and(|m| m.contains(&o)) && !inputs.contains(&o) {
                if before.contains(&o) {
                    return Err(format!("`{o}` gets a value only at times, and is read later"));
                }
                inputs.push(o);
            }
        }
        if let Some(i) = inputs.iter().find(|i| before.contains(*i)) {
            return Err(format!("`{i}` may have no value yet where the code starts"));
        }
    } else {
        let outside: Names = scopes::read(s.body(), all).into_iter().filter(|r| !range.contains_range(r.range)).map(|r| r.name).collect();
        for (n, _) in scopes::bound(body) {
            if !outputs.contains(&n) && (outside.contains(&n) || is_shared(s, "", &n)) {
                outputs.push(n);
            }
        }
        if let Some(o) = outputs.iter().find(|o| ends && flow.missing().is_some_and(|m| m.contains(*o)) && !inputs.contains(o)) {
            return Err(format!("`{o}` gets a value only at times, and is read later"));
        }
    }
    let set_globals: Vec<&String> = globals.iter().filter(|g| bound.contains(*g)).collect();

    // What the function is.
    if let Some(r) = &receiver
        && bound.contains(r)
    {
        return Err(format!("it changes `{r}`"));
    }
    let uses_receiver = d.needs_class || receiver.as_ref().is_some_and(|r| inputs.contains(r));
    if let Some(r) = &receiver {
        inputs.retain(|i| i != r);
    }
    if let Some(c) = a.class {
        if scopes::bound(&c.body).iter().any(|(n, _)| n == name) {
            return Err(format!("the class has a `{name}` already"));
        }
    } else {
        refuse_taken(s, a, name)?;
    }
    if d.yields.is_some() && inner.is_some_and(|f| f.is_async) {
        return Err("an async function can't hand on what another one yields".to_string());
    }
    let is_async = d.awaits.is_some();
    let typed = inner.is_some_and(|f| f.returns.is_some() || f.parameters.iter().any(|p| p.annotation().is_some()));
    let mut parameters: Vec<String> = Vec::new();
    if uses_receiver {
        parameters.extend(receiver.clone());
    }
    for i in &inputs {
        let place = frees.iter().find(|f| f.name == *i).map(|f| f.range);
        let ty = if typed { annotation(s, a, i, place) } else { None };
        parameters.push(ty.map_or_else(|| i.clone(), |t| format!("{i}: {t}")));
    }
    let result = if !typed || d.yields.is_some() {
        None
    } else {
        match code {
            Selected::Expression(e) => type_text(s, e),
            Selected::Statements(_) if !ends => inner.and_then(|f| f.returns.as_ref()).filter(|_| d.returns.is_some()).map(|r| s.str(r.range()).to_string()),
            Selected::Statements(b) => match outputs.as_slice() {
                [] => Some("None".to_string()),
                [one] => last_stored(b, one).and_then(|e| type_text(s, e)),
                _ => None,
            },
        }
    };

    // The text.
    let home = match (a.class, owner) {
        (Some(_), Some(f)) => indent_of(s, f.start()),
        _ => Some(""),
    }.ok_or("the function shares its line with other code")?;
    let unit = unit(s);
    let depth = format!("{home}{unit}");
    let mut new = String::new();
    let line = |t: &str| format!("{t}\n");
    if a.class.is_some() && !uses_receiver {
        new += &line(&format!("{home}@staticmethod"));
    } else if a.class.is_some() && is_class_method {
        new += &line(&format!("{home}@classmethod"));
    }
    let arrow = result.map(|r| format!(" -> {r}")).unwrap_or_default();
    new += &line(&format!("{home}{}def {name}({}){arrow}:", if is_async { "async " } else { "" }, parameters.join(", ")));
    if !set_globals.is_empty() {
        let mut names: Vec<&str> = set_globals.iter().map(|g| g.as_str()).collect();
        names.sort_unstable();
        new += &line(&format!("{depth}global {}", names.join(", ")));
    }
    match code {
        Selected::Statements(b) => {
            let first = b[0].start();
            let from = indent_of(s, first).unwrap_or("");
            // Comments at the end of the last line go along.
            new += &line(&shifted(s, range, from, &depth));
            if ends && !outputs.is_empty() {
                new += &line(&format!("{depth}return {}", outputs.join(", ")));
            }
        }
        Selected::Expression(e) => new += &line(&format!("{depth}return {}", standing(s, e))),
    }
    let caller = match (a.class, &receiver) {
        (Some(_), Some(r)) => format!("{r}.{name}"),
        (Some(c), None) => format!("{}.{name}", c.name),
        _ => name.to_string(),
    };
    let mut call = format!("{caller}({})", inputs.join(", "));
    if d.yields.is_some() {
        call = format!("yield from {call}");
    } else if is_async {
        call = format!("await {call}");
    }
    let (place, call) = match code {
        Selected::Expression(e) => {
            let at = whole(s, e);
            let is_bare = d.yields.is_none() && (!is_async || at != e.range());
            (at, if is_bare { call } else { format!("({call})") })
        }
        Selected::Statements(_) => (range, match () {
            () if !ends && d.returns.is_some() && d.yields.is_some() => format!("return ({call})"),
            () if !ends => format!("return {call}"),
            () if outputs.is_empty() => call,
            () => format!("{} = {call}", outputs.join(", ")),
        }),
    };
    let mut edits: Edits = vec![(place, call)];
    match (a.class, owner) {
        (Some(_), Some(f)) => edits.push((TextRange::empty(s.line_end(f.end())), if all[..s.line_end(f.end()).to_usize()].ends_with('\n') { format!("\n{new}") } else { format!("\n\n{new}") })),
        _ => edits.push((TextRange::empty(above_of(s, a.top)), format!("{new}\n\n"))),
    }
    Ok(edits)
}

/// Names after `global` in the function itself.
fn direct_globals(body: &[Stmt]) -> Vec<String> {
    struct Finder(Vec<String>);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            match node {
                AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::StmtClassDef(_) => return TraversalSignal::Skip,
                AnyNodeRef::StmtGlobal(g) => self.0.extend(g.names.iter().map(|n| n.to_string())),
                _ => {}
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(vec![]);
    body.iter().for_each(|b| f.visit_stmt(b));
    f.0
}

/// One step of indentation in the file.
pub fn unit(s: &Source) -> String {
    let first = s.parsed.tokens(s.db).iter().find(|t| t.kind() == TokenKind::Indent).map(|t| s.str(t.range()).to_string());
    first.filter(|i| !i.is_empty()).unwrap_or_else(|| "    ".to_string())
}

fn last_stored<'a>(body: &'a [Stmt], name: &str) -> Option<&'a Expr> {
    struct Finder<'a, 'n>(&'n str, Option<&'a Expr>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a, '_> {
        fn visit_expr(&mut self, e: &'a Expr) {
            if matches!(e, Expr::Name(n) if n.id == self.0 && n.ctx.is_store()) {
                self.1 = Some(e);
            }
            ruff_python_ast::visitor::source_order::walk_expr(self, e);
        }
    }
    let mut f = Finder(name, None);
    body.iter().for_each(|b| f.visit_stmt(b));
    f.1
}

/// The type of a variable as an annotation: what its parameter says, or what is known of it.
fn annotation(s: &Source, a: &Around, name: &str, place: Option<TextRange>) -> Option<String> {
    for f in &a.functions {
        if let Some(p) = f.parameters.iter().find(|p| p.name().as_str() == name) {
            let is_kept = !scopes::bound(&f.body).iter().any(|(n, _)| n == name);
            let is_plain = p.is_variadic();
            return p.annotation().filter(|_| is_kept && !is_plain).map(|t| s.str(t.range()).to_string());
        }
    }
    let node = covering_node(s.parsed.syntax().into(), place?);
    let e = node.ancestors().find_map(|n| n.as_expr_ref())?;
    let ExprRef::Name(n) = e else { return None };
    type_text(s, &Expr::Name(n.clone()))
}

/// The type of an expression, where it can be written with names that the module has.
fn type_text(s: &Source, e: &Expr) -> Option<String> {
    let ty = e.inferred_type(&s.model)?;
    let shown = ty.display(s.db, &s.model.program_environment()).to_string();
    let shown = match shown.strip_prefix("Literal[") {
        Some(l) if shown.ends_with(']') && !l.contains(',') => match l.chars().next()? {
            '"' | '\'' => "str",
            'b' => "bytes",
            'T' | 'F' => "bool",
            '0'..='9' | '-' => "int",
            _ => return None,
        }.to_string(),
        _ => shown,
    };
    let parsed = ruff_python_parser::parse_expression(&shown).ok()?;
    // Mostly Python evaluates annotations with the function, so the names have to be there by then.
    let waits = crate::certain::annotations_wait(s.db, s.file);
    let is_there = |b: &&Stmt| waits || b.end() <= e.start() && !matches!(b, Stmt::If(i) if s.str(i.test.range()).ends_with("TYPE_CHECKING"));
    let known: FxHashSet<String> = s.body().iter().filter(is_there).flat_map(|b| scopes::bound(std::slice::from_ref(b))).map(|(n, _)| n).collect();
    let names = scopes::free_in(parsed.expr(), &shown);
    let plain = ["int", "str", "bytes", "bool", "float", "list", "dict", "set", "tuple", "frozenset", "None", "complex", "object"];
    let is_simple = shown.chars().all(|c| c.is_alphanumeric() || "_[]|, ".contains(c));
    (is_simple && names.iter().all(|n| plain.contains(&n.name.as_str()) || known.contains(&n.name) && n.name.chars().next().is_some_and(char::is_uppercase))).then_some(shown)
}
