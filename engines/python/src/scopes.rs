//! Which names a piece of code takes from outside, by Python's rules for scopes.

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Pattern, Stmt};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;

/// A name that is read, and that nothing in the code itself binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Free {
    pub name: String,
    pub range: TextRange,
    /// Read when a function runs, not when the code does.
    pub is_late: bool,
    /// Read by type checkers only.
    pub is_type: bool,
}

#[derive(Default)]
struct Scope {
    names: FxHashSet<String>,
    is_class: bool,
    is_function: bool,
}

/// All names that these statements bind in their own scope.
#[derive(Default)]
struct Binds {
    names: Vec<(String, TextRange)>,
    outer: FxHashSet<String>,
    in_comprehension: bool,
}

impl<'a> Visitor<'a> for Binds {
    fn visit_stmt(&mut self, s: &'a Stmt) {
        match s {
            Stmt::FunctionDef(f) => {
                self.names.push((f.name.to_string(), f.name.range()));
                f.decorator_list.iter().for_each(|d| self.visit_expr(&d.expression));
                f.parameters.iter().filter_map(|p| p.default()).for_each(|d| self.visit_expr(d));
            }
            Stmt::ClassDef(c) => {
                self.names.push((c.name.to_string(), c.name.range()));
                c.decorator_list.iter().for_each(|d| self.visit_expr(&d.expression));
                if let Some(a) = &c.arguments {
                    self.visit_arguments(a);
                }
            }
            Stmt::Import(i) => {
                for a in &i.names {
                    let name = a.asname.as_ref().map_or_else(|| a.name.split('.').next().unwrap_or(""), |n| n.as_str());
                    self.names.push((name.to_string(), a.range()));
                }
            }
            Stmt::ImportFrom(i) => {
                for a in i.names.iter().filter(|a| a.name.as_str() != "*") {
                    self.names.push((a.asname.as_ref().unwrap_or(&a.name).to_string(), a.range()));
                }
            }
            Stmt::Global(g) => self.outer.extend(g.names.iter().map(|n| n.to_string())),
            Stmt::Nonlocal(g) => self.outer.extend(g.names.iter().map(|n| n.to_string())),
            _ => visitor::walk_stmt(self, s),
        }
    }

    fn visit_expr(&mut self, e: &'a Expr) {
        match e {
            Expr::Name(n) => {
                if !n.ctx.is_load() && !self.in_comprehension {
                    self.names.push((n.id.to_string(), n.range()));
                }
            }
            Expr::Lambda(_) => {}
            // `:=` in a comprehension binds outside of it.
            Expr::Named(n) => {
                let was = std::mem::take(&mut self.in_comprehension);
                self.visit_expr(&n.target);
                self.in_comprehension = was;
                self.visit_expr(&n.value);
            }
            Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) | Expr::Generator(_) => {
                let was = std::mem::replace(&mut self.in_comprehension, true);
                visitor::walk_expr(self, e);
                self.in_comprehension = was;
            }
            _ => visitor::walk_expr(self, e),
        }
    }

    fn visit_except_handler(&mut self, h: &'a ast::ExceptHandler) {
        let ast::ExceptHandler::ExceptHandler(x) = h;
        if let Some(n) = &x.name {
            self.names.push((n.to_string(), n.range()));
        }
        visitor::walk_except_handler(self, h);
    }

    fn visit_pattern(&mut self, p: &'a Pattern) {
        let name = match p {
            Pattern::MatchAs(m) => m.name.as_ref(),
            Pattern::MatchStar(m) => m.name.as_ref(),
            Pattern::MatchMapping(m) => m.rest(),
            _ => None,
        };
        if let Some(n) = name {
            self.names.push((n.to_string(), n.range()));
        }
        visitor::walk_pattern(self, p);
    }
}

/// What the statements bind where they stand, with places, in order.
pub fn bound(body: &[Stmt]) -> Vec<(String, TextRange)> {
    let mut b = Binds::default();
    b.visit_body(body);
    let Binds { names, outer, .. } = b;
    names.into_iter().filter(|(n, _)| !outer.contains(n)).collect()
}

/// The names that a target of an assignment sets.
pub fn bound_by(e: &Expr) -> Vec<String> {
    let mut b = Binds::default();
    b.visit_expr(e);
    b.names.into_iter().map(|(n, _)| n).collect()
}

pub fn bound_in_pattern(p: &Pattern) -> Vec<String> {
    let mut b = Binds::default();
    b.visit_pattern(p);
    b.names.into_iter().map(|(n, _)| n).collect()
}

/// Names after `global` or `nonlocal` anywhere in the code.
pub fn declared_outside(body: &[Stmt]) -> Vec<(String, TextRange)> {
    struct Outer(Vec<(String, TextRange)>);
    impl<'a> Visitor<'a> for Outer {
        fn visit_stmt(&mut self, s: &'a Stmt) {
            match s {
                Stmt::Global(g) => self.0.extend(g.names.iter().map(|n| (n.to_string(), n.range()))),
                Stmt::Nonlocal(g) => self.0.extend(g.names.iter().map(|n| (n.to_string(), n.range()))),
                _ => visitor::walk_stmt(self, s),
            }
        }
    }
    let mut o = Outer(vec![]);
    o.visit_body(body);
    o.0
}

struct Frees<'t> {
    text: &'t str,
    scopes: Vec<Scope>,
    late: usize,
    types: usize,
    out: Vec<Free>,
}

/// Names that the statements read and don't bind themselves. What they bind at their own level
/// counts as bound everywhere in them.
pub fn free(body: &[Stmt], text: &str) -> Vec<Free> {
    let own = Scope { names: bound(body).into_iter().map(|(n, _)| n).collect(), ..Scope::default() };
    let mut f = Frees { text, scopes: vec![own], late: 0, types: 0, out: vec![] };
    f.visit_body(body);
    f.out
}

/// The same with nothing bound by the statements themselves: every name that is read from the scope they stand in.
pub fn read(body: &[Stmt], text: &str) -> Vec<Free> {
    let mut f = Frees { text, scopes: vec![Scope::default()], late: 0, types: 0, out: vec![] };
    f.visit_body(body);
    f.out
}

pub fn free_in(e: &Expr, text: &str) -> Vec<Free> {
    let mut f = Frees { text, scopes: vec![Scope::default()], late: 0, types: 0, out: vec![] };
    f.visit_expr(e);
    f.out
}

impl Frees<'_> {
    fn use_of(&mut self, name: &str, range: TextRange) {
        let innermost = self.scopes.len() - 1;
        let is_bound = self.scopes.iter().enumerate().rev().any(|(n, s)| (n == innermost || !s.is_class) && s.names.contains(name));
        if !is_bound {
            self.out.push(Free { name: name.to_string(), range, is_late: self.late > 0, is_type: self.types > 0 });
        }
    }

    fn inside(&mut self, scope: Scope, f: impl FnOnce(&mut Self)) {
        let is_late = scope.is_function;
        self.late += usize::from(is_late);
        self.scopes.push(scope);
        f(self);
        self.scopes.pop();
        self.late -= usize::from(is_late);
    }

    fn annotation(&mut self, e: &Expr) {
        self.types += 1;
        self.visit_expr(e);
        self.types -= 1;
    }

    fn with_type_params(&mut self, t: Option<&ast::TypeParams>, f: impl FnOnce(&mut Self)) {
        let names = t.iter().flat_map(|t| &t.type_params).map(|p| p.name().to_string()).collect();
        self.inside(Scope { names, ..Scope::default() }, |s| {
            if let Some(t) = t {
                s.visit_type_params(t);
            }
            f(s);
        });
    }

    fn comprehension(&mut self, generators: &[ast::Comprehension], parts: &[&Expr]) {
        let mut b = Binds::default();
        generators.iter().for_each(|g| b.visit_expr(&g.target));
        let names = b.names.into_iter().map(|(n, _)| n).collect();
        if let Some(g) = generators.first() {
            self.visit_expr(&g.iter);
        }
        self.inside(Scope { names, ..Scope::default() }, |s| {
            for (n, g) in generators.iter().enumerate() {
                if n > 0 {
                    s.visit_expr(&g.iter);
                }
                s.visit_expr(&g.target);
                g.ifs.iter().for_each(|i| s.visit_expr(i));
            }
            parts.iter().for_each(|p| s.visit_expr(p));
        });
    }
}

fn parameters(p: &ast::Parameters) -> impl Iterator<Item = String> + '_ {
    p.iter().map(|p| p.name().to_string())
}

impl<'a> Visitor<'a> for Frees<'_> {
    fn visit_stmt(&mut self, s: &'a Stmt) {
        match s {
            Stmt::FunctionDef(f) => {
                f.decorator_list.iter().for_each(|d| self.visit_expr(&d.expression));
                f.parameters.iter().filter_map(|p| p.default()).for_each(|d| self.visit_expr(d));
                self.with_type_params(f.type_params.as_deref(), |s| {
                    f.parameters.iter().filter_map(|p| p.annotation()).chain(f.returns.as_deref()).for_each(|a| s.annotation(a));
                    let names = parameters(&f.parameters).chain(bound(&f.body).into_iter().map(|(n, _)| n)).collect();
                    s.inside(Scope { names, is_class: false, is_function: true }, |s| s.visit_body(&f.body));
                });
            }
            Stmt::ClassDef(c) => {
                c.decorator_list.iter().for_each(|d| self.visit_expr(&d.expression));
                self.with_type_params(c.type_params.as_deref(), |s| {
                    if let Some(a) = &c.arguments {
                        s.visit_arguments(a);
                    }
                    let names = bound(&c.body).into_iter().map(|(n, _)| n).collect();
                    s.inside(Scope { names, is_class: true, is_function: false }, |s| s.visit_body(&c.body));
                });
            }
            Stmt::AnnAssign(a) => {
                self.annotation(&a.annotation);
                if let Some(v) = &a.value {
                    // `X: TypeAlias = "Later"`.
                    self.visit_expr(v);
                }
                self.visit_expr(&a.target);
            }
            Stmt::TypeAlias(t) => self.with_type_params(t.type_params.as_deref(), |s| s.annotation(&t.value)),
            Stmt::AugAssign(a) => {
                if let Expr::Name(n) = &*a.target {
                    self.use_of(&n.id, n.range());
                }
                visitor::walk_stmt(self, s);
            }
            _ => visitor::walk_stmt(self, s),
        }
    }

    fn visit_expr(&mut self, e: &'a Expr) {
        match e {
            Expr::Name(n) if n.ctx.is_load() || n.ctx.is_del() => self.use_of(&n.id, n.range()),
            Expr::Lambda(l) => {
                let all = l.parameters.as_deref();
                all.iter().flat_map(|p| p.iter()).filter_map(|p| p.default()).for_each(|d| self.visit_expr(d));
                let names = all.iter().flat_map(|p| parameters(p)).collect();
                self.inside(Scope { names, is_class: false, is_function: true }, |s| s.visit_expr(&l.body));
            }
            Expr::ListComp(c) => self.comprehension(&c.generators, &[&c.elt]),
            Expr::SetComp(c) => self.comprehension(&c.generators, &[&c.elt]),
            Expr::Generator(c) => self.comprehension(&c.generators, &[&c.elt]),
            Expr::DictComp(c) => {
                let mut parts: Vec<&Expr> = vec![&c.value];
                parts.extend(c.key.as_deref());
                self.comprehension(&c.generators, &parts);
            }
            Expr::Call(c) => {
                // `cast("Later", x)`, `TypeVar("T", bound="Later")`.
                let name = match &*c.func {
                    Expr::Name(n) => n.id.as_str(),
                    Expr::Attribute(a) => a.attr.as_str(),
                    _ => "",
                };
                let first_is_type = name == "cast";
                self.visit_expr(&c.func);
                for (n, a) in c.arguments.args.iter().enumerate() {
                    if first_is_type && n == 0 { self.annotation(a) } else { self.visit_expr(a) }
                }
                for k in &c.arguments.keywords {
                    if name == "TypeVar" { self.annotation(&k.value) } else { self.visit_expr(&k.value) }
                }
            }
            // `Literal["word"]` holds no names.
            Expr::Subscript(s) if self.types > 0 && matches!(&*s.value, Expr::Name(n) if n.id == "Literal") => self.visit_expr(&s.value),
            Expr::StringLiteral(l) if self.types > 0 => {
                let Some(inner) = l.as_single_part_string() else { return };
                let content = inner.content_range();
                let Ok(parsed) = ruff_python_parser::parse_expression(&self.text[content]) else { return };
                let mut f = Frees { text: "", scopes: vec![Scope::default()], late: 0, types: 0, out: vec![] };
                f.visit_expr(parsed.expr());
                for n in f.out {
                    self.use_of(&n.name, n.range + content.start());
                }
            }
            _ => visitor::walk_expr(self, e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<String> {
        let parsed = ruff_python_parser::parse_module(text).unwrap();
        let all = free(&parsed.syntax().body, text);
        all.into_iter().map(|f| f.name + if f.is_late { "+" } else { "" } + if f.is_type { ":" } else { "" }).collect()
    }

    #[test]
    fn finds_what_comes_from_outside() {
        assert_eq!(names("def f(a, b=c):\n    d = a\n    return d + e\n"), ["c", "e+"]);
        assert_eq!(names("class A(B):\n    x = 1\n    y = x\n    def f(self): return x\n"), ["B", "x+"]);
        assert_eq!(names("[i for i in xs if i > n]\n"), ["xs", "n"]);
        assert_eq!(names("def f(a: 'T | None') -> Literal['x']: ...\n"), ["T:", "Literal:"]);
        assert_eq!(names("def f[T](a: T) -> U: ...\n"), ["U:"]);
        assert_eq!(names("lambda x: x + y\n"), ["y+"]);
        assert_eq!(names("def f():\n    global n\n    n += 1\n"), ["n+"]);
        assert_eq!(names("match v:\n    case P(x=a) | [a, *b]: a, b\n"), ["v", "P"]);
        assert_eq!(names("try: pass\nexcept E as e: print(e)\n"), ["E", "print"]);
        assert_eq!(names("f'{a!r:>{w}}'\n"), ["a", "w"]);
    }
}
