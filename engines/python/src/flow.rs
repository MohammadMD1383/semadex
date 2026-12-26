//! Which variables have a value where, along the ways that code can take.

use crate::scopes;
use ruff_python_ast::{self as ast, Expr, Pattern, Stmt};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;

pub type Names = FxHashSet<String>;

/// Names without a value at a place. None where the code never arrives.
type Missing = Option<Names>;

pub struct Flow<'t> {
    text: &'t str,
    missing: Missing,
    /// Names that are read while they may have no value.
    pub needs: Names,
    /// Per open loop: what is missing where it is left, and where it starts again.
    loops: Vec<(Missing, Missing)>,
    /// Per open `try`: what may be missing anywhere in it.
    tries: Vec<Names>,
    /// Statements to look at from outside.
    selection: Option<TextRange>,
    /// What may be missing where the selection starts.
    pub before: Missing,
    /// Take these for missing after the selection, and note only reads from there on.
    set: Option<Names>,
    /// A `break` or `continue` for a loop around the code.
    pub leaves_loop: Option<TextRange>,
}

fn join(a: Missing, b: Missing) -> Missing {
    match (a, b) {
        (Some(mut a), Some(b)) => {
            a.extend(b);
            Some(a)
        }
        (a, b) => a.or(b),
    }
}

impl<'t> Flow<'t> {
    fn new(text: &'t str, missing: Names) -> Self {
        Self { text, missing: Some(missing), needs: Names::default(), loops: vec![], tries: vec![], selection: None, before: None, set: None, leaves_loop: None }
    }

    /// Runs code of its own. `all` are the variables that it may need from outside.
    pub fn through(body: &[Stmt], text: &'t str, all: Names) -> Self {
        let mut f = Self::new(text, all);
        f.body(body);
        f
    }

    /// What may have no value where the selection starts, in a function whose variables these are.
    pub fn up_to(body: &[Stmt], text: &'t str, variables: Names, selection: TextRange) -> Self {
        let mut f = Self::new(text, variables);
        f.selection = Some(selection);
        f.body(body);
        f
    }

    /// Which of the names the code reads after the selection before it sets them again.
    pub fn after(body: &[Stmt], text: &'t str, set: Names, selection: TextRange) -> Names {
        let mut f = Self::new(text, Names::default());
        f.selection = Some(selection);
        f.set = Some(set);
        f.body(body);
        f.needs
    }

    /// Whether the end is reached.
    pub fn ends(&self) -> bool {
        self.missing.is_some()
    }

    pub fn missing(&self) -> Option<&Names> {
        self.missing.as_ref()
    }

    fn read(&mut self, names: impl IntoIterator<Item = scopes::Free>) {
        if let Some(m) = &self.missing {
            self.needs.extend(names.into_iter().map(|f| f.name).filter(|n| m.contains(n)));
        }
    }

    fn expr(&mut self, e: &Expr) {
        // What `:=` sets may be skipped, so it doesn't count as set.
        self.read(scopes::free_in(e, self.text));
    }

    fn set_names<'n>(&mut self, names: impl IntoIterator<Item = &'n str>) {
        if let Some(m) = &mut self.missing {
            for n in names {
                m.remove(n);
            }
        }
    }

    fn target(&mut self, e: &Expr) {
        self.expr(e);
        let mut names = Vec::new();
        stored(e, &mut names);
        self.set_names(names);
    }

    fn body(&mut self, body: &[Stmt]) {
        for s in body {
            let is_first = self.selection.is_some_and(|r| r.start() == s.start());
            if is_first {
                self.before = join(self.before.take(), self.missing.clone());
            }
            self.stmt(s);
            if self.selection.is_some_and(|r| r.end() == s.end() && r.start() <= s.start())
                && let Some(set) = self.set.clone()
            {
                self.tries.iter_mut().for_each(|t| t.extend(set.iter().cloned()));
                if let Some(m) = &mut self.missing {
                    m.extend(set);
                }
            }
        }
    }

    fn branch(&mut self, from: &Missing, body: &[Stmt]) -> Missing {
        self.missing = from.clone();
        self.body(body);
        self.missing.take()
    }

    fn repeat(&mut self, is_endless: bool, start: impl Fn(&mut Self), body: &[Stmt], orelse: &[Stmt]) {
        let mut out: Missing = None;
        // Twice, for what one round leaves to the next.
        for _ in 0..2 {
            start(self);
            let entry = self.missing.clone();
            self.loops.push((None, None));
            let end = self.branch(&entry, body);
            let (left, again) = self.loops.pop().unwrap_or_default();
            out = join(out, left);
            if !is_endless {
                let done = self.branch(&entry, orelse);
                out = join(out, done);
            }
            self.missing = join(end, again);
            if self.missing.is_none() {
                break;
            }
        }
        self.missing = out;
    }

    fn stmt(&mut self, s: &Stmt) {
        match s {
            Stmt::If(i) => {
                self.expr(&i.test);
                let mut out = None;
                let mut now = self.missing.clone();
                out = join(out, self.branch(&now, &i.body));
                let mut has_else = false;
                for c in &i.elif_else_clauses {
                    self.missing = now;
                    if let Some(t) = &c.test {
                        self.expr(t);
                    }
                    has_else |= c.test.is_none();
                    now = self.missing.clone();
                    out = join(out, self.branch(&now, &c.body));
                }
                self.missing = if has_else { out } else { join(out, now) };
            }
            Stmt::While(w) => {
                let is_endless = matches!(&*w.test, Expr::BooleanLiteral(b) if b.value) || matches!(&*w.test, Expr::NumberLiteral(_));
                self.repeat(is_endless, |f| f.expr(&w.test), &w.body, &w.orelse);
            }
            Stmt::For(l) => {
                self.expr(&l.iter);
                self.for_loop(l);
            }
            Stmt::Try(t) => {
                let start = self.missing.clone();
                self.tries.push(start.clone().unwrap_or_default());
                self.body(&t.body);
                let mut worst = self.tries.pop().unwrap_or_default();
                worst.extend(self.missing.iter().flatten().cloned());
                self.tries.iter_mut().for_each(|t| t.extend(worst.iter().cloned()));
                let worst: Missing = start.is_some().then_some(worst);
                self.body(&t.orelse);
                let mut out = self.missing.take();
                for ast::ExceptHandler::ExceptHandler(h) in &t.handlers {
                    self.missing = worst.clone();
                    if let Some(e) = &h.type_ {
                        self.expr(e);
                    }
                    self.set_names(h.name.as_ref().map(|n| n.as_str()));
                    self.body(&h.body);
                    // The name is gone after the handler.
                    out = join(out, self.missing.take());
                }
                if !t.finalbody.is_empty() {
                    let arrives = out.is_some();
                    self.missing = worst;
                    self.body(&t.finalbody);
                    let set: Vec<String> = scopes::bound(&t.finalbody).into_iter().map(|(n, _)| n).collect();
                    let ends = self.missing.is_some();
                    self.missing = out.filter(|_| ends && arrives);
                    self.set_names(set.iter().map(String::as_str));
                } else {
                    self.missing = out;
                }
            }
            Stmt::With(w) => {
                for i in &w.items {
                    self.expr(&i.context_expr);
                    if let Some(v) = &i.optional_vars {
                        self.target(v);
                    }
                }
                self.body(&w.body);
            }
            Stmt::Match(m) => {
                self.expr(&m.subject);
                let start = self.missing.clone();
                let (mut out, mut is_complete) = (None, false);
                for c in &m.cases {
                    self.missing = start.clone();
                    let names = scopes::bound_in_pattern(&c.pattern);
                    self.set_names(names.iter().map(String::as_str));
                    if let Some(g) = &c.guard {
                        self.expr(g);
                    }
                    is_complete |= c.guard.is_none() && matches!(&c.pattern, Pattern::MatchAs(a) if a.pattern.is_none());
                    self.body(&c.body);
                    out = join(out, self.missing.take());
                }
                self.missing = if is_complete { out } else { join(out, start) };
            }
            Stmt::Return(_) | Stmt::Raise(_) => {
                self.read(scopes::read(std::slice::from_ref(s), self.text));
                self.missing = None;
            }
            Stmt::Break(b) => self.leave(b.range(), true),
            Stmt::Continue(c) => self.leave(c.range(), false),
            Stmt::Delete(d) => {
                self.read(scopes::read(std::slice::from_ref(s), self.text));
                let gone = d.targets.iter().filter_map(|t| t.as_name_expr()).map(|n| n.id.to_string());
                if let Some(m) = &mut self.missing {
                    m.extend(gone);
                }
            }
            _ => {
                self.read(scopes::read(std::slice::from_ref(s), self.text));
                let set = scopes::bound(std::slice::from_ref(s));
                self.set_names(set.iter().map(|(n, _)| n.as_str()));
            }
        }
    }

    /// The names in its head have no value afterwards when there was nothing to go through.
    fn for_loop(&mut self, l: &ast::StmtFor) {
        let mut out = self.missing.clone();
        for _ in 0..2 {
            self.target(&l.target);
            self.loops.push((None, None));
            self.body(&l.body);
            let (left, again) = self.loops.pop().unwrap_or_default();
            let end = join(self.missing.take(), again);
            out = join(out, end.clone());
            // `else` runs when no `break` did.
            let done = self.branch(&out.clone(), &l.orelse);
            out = join(done, left);
            self.missing = end;
            if self.missing.is_none() {
                break;
            }
        }
        self.missing = out;
    }

    fn leave(&mut self, at: TextRange, is_break: bool) {
        let now = self.missing.take();
        match self.loops.last_mut() {
            Some((left, again)) => {
                let to = if is_break { left } else { again };
                *to = join(to.take(), now);
            }
            None => self.leaves_loop = Some(at),
        }
    }
}

fn stored<'a>(e: &'a Expr, out: &mut Vec<&'a str>) {
    match e {
        Expr::Name(n) => out.push(n.id.as_str()),
        Expr::Tuple(t) => t.elts.iter().for_each(|e| stored(e, out)),
        Expr::List(t) => t.elts.iter().for_each(|e| stored(e, out)),
        Expr::Starred(s) => stored(&s.value, out),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(n: &Names) -> String {
        let mut all: Vec<&str> = n.iter().map(String::as_str).collect();
        all.sort_unstable();
        all.join(" ")
    }

    fn needs(text: &str) -> String {
        let parsed = ruff_python_parser::parse_module(text).unwrap();
        let f = Flow::through(&parsed.syntax().body, text, "abcxyz".chars().map(String::from).collect());
        sorted(&f.needs) + if f.ends() { "" } else { " end" }
    }

    #[test]
    fn knows_what_is_needed_first() {
        assert_eq!(needs("x = a\ny = x\n"), "a");
        assert_eq!(needs("if a: x = 1\nprint(x)\n"), "a x");
        assert_eq!(needs("if a: x = 1\nelse: x = 2\nprint(x)\n"), "a");
        assert_eq!(needs("if a: x = 1\nelse: raise a\nprint(x)\n"), "a");
        assert_eq!(needs("for x in a: y = x\nprint(y)\n"), "a y");
        assert_eq!(needs("while True:\n  x = 1\n  if a: break\nprint(x)\n"), "a");
        assert_eq!(needs("for x in []:\n  if a: print(y)\n  y = 1\n"), "a y");
        assert_eq!(needs("try: x = a()\nexcept E: x = 1\nprint(x)\n"), "a");
        assert_eq!(needs("try: x = a()\nexcept E: print(x)\n"), "a x");
        assert_eq!(needs("match a:\n  case [x, *y]: b = x\n  case _: b = 1\nprint(b)\n"), "a");
        assert_eq!(needs("if a: return 1\nelse: return x\n"), "a x end");
        assert_eq!(needs("with a as x: print(x)\nx\n"), "a");
        assert_eq!(needs("x += 1\n"), "x");
    }

    #[test]
    fn knows_what_is_needed_later() {
        let after = |text: &str| {
            let start = text.find('<').unwrap();
            let end = text.find('>').unwrap() - 1;
            let text = text.replace(['<', '>'], "");
            let parsed = ruff_python_parser::parse_module(&text).unwrap();
            let range = TextRange::new(crate::text::size(start), crate::text::size(end));
            sorted(&Flow::after(&parsed.syntax().body, &text, "xy".chars().map(String::from).collect(), range))
        };
        assert_eq!(after("<x = 1>\ny = 2\nprint(x, y)\n"), "x");
        assert_eq!(after("for i in a:\n  print(x)\n  <x = 1>\n"), "x");
        assert_eq!(after("for i in a:\n  x = 0\n  print(x)\n  <x = 1>\n"), "");
        assert_eq!(after("try:\n  <x = 1>\n  x = 2\nfinally: print(x)\n"), "x");
        assert_eq!(after("if a:\n  <x = 1>\nelse: print(x)\n"), "");
        assert_eq!(after("while x:\n  <x = 1>\n"), "x");
    }
}
