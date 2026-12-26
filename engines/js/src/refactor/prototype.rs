//! Turn a function that builds objects with `new`, and what is put on its `prototype`, into a
//! class. TypeScript 6 had this as a quick fix (`convertFunctionToEs6Class.ts`); this one also knows
//! `util.inherits` and its like, and refuses what a class can't do: being called without `new`, or
//! being used before it stands there.

use super::extract::{above, begins_line};
use super::fixes::at;
use super::project::{Changed, Usages, call_of, edited, name_at, removal};
use super::scope::{self, Facts};
use super::{Edit, File, Refusal, bytes, with_file};
use crate::{Engine, failure, text};
use serde_json::Value;
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, Node};
use tsrs_core::P;

/// Something that a statement next to the function adds to it.
enum Part {
    /// `A.prototype.b = function () {}`, or a member of `A.prototype = { b() {} }`.
    Method { name: P<Node>, value: P<Node>, on_class: bool, statement: P<Node> },
    /// A value in `A.prototype = { b: 1 }`, which a class can't hold.
    Value { name: P<Node>, value: P<Node> },
    /// `util.inherits(A, B)`, `A.prototype = Object.create(B.prototype)`
    Extends(P<Node>),
    /// `A.prototype.constructor = A`, which classes have anyway.
    Said,
}

struct Class {
    name: P<Node>,
    function: P<Node>,
    /// The statement of the function.
    statement: P<Node>,
    parts: Vec<Part>,
    /// Statements that the class makes needless.
    gone: Vec<P<Node>>,
    base: Option<P<Node>>,
    /// `B.call(this, a)`
    super_: Option<P<Node>>,
}

/// Whether the name stands for such a function, and what is in the way.
pub fn offer(f: &mut File, n: P<Node>, function: P<Node>) -> Option<Result<(), Refusal>> {
    if !builds(f, n, function) {
        return None;
    }
    Some(Class::of(f, n, function).map(|_| ()))
}

/// A function with something on its prototype, or that is used with `new`.
pub fn builds(f: &mut File, n: P<Node>, function: P<Node>) -> bool {
    let kind = matches!(function.kind(), Kind::FunctionDeclaration | Kind::FunctionExpression) && matches!(n.parent().map(|p| p.kind()), Some(Kind::FunctionDeclaration | Kind::VariableDeclaration));
    let plain = !ast::is_async_function(function) && !ast::get_function_flags(Some(function)).intersects(ast::FunctionFlags::Generator);
    if !kind || !plain || function.body().is_none() || !f.js {
        return false;
    }
    let Some(symbol) = f.checker.get_symbol_at_location_exported(n) else { return false };
    f.checker.get_references_to_symbol_in_file(f.file, symbol).into_iter().any(|u| {
        u.parent().is_some_and(|p| match p.kind() {
            Kind::PropertyAccessExpression => p.expression() == Some(u) && p.name().is_some_and(|n| n.text() == "prototype"),
            Kind::NewExpression => p.expression() == Some(u),
            _ => false,
        })
    })
}

/// A function of a file that builds objects.
pub struct Found {
    pub name: String,
    pub at: Value,
    pub line: usize,
    /// Why it can't be a class.
    pub why: Option<String>,
}

pub fn all(f: &mut File) -> Vec<Found> {
    let mut names = Vec::new();
    scope::walk(f.file.as_node(), &mut |n| {
        let d = n.kind() == Kind::FunctionDeclaration || n.kind() == Kind::VariableDeclaration && n.initializer().is_some_and(|v| v.kind() == Kind::FunctionExpression);
        names.extend(n.name().filter(|m| d && m.kind() == Kind::Identifier));
        true
    });
    let mut out = Vec::new();
    for n in names {
        let Some(outcome) = super::project::function_of(n).and_then(|function| offer(f, n, function)) else { continue };
        let start = f.start(n);
        out.push(Found { name: n.text().to_owned(), at: text::position(f.text, start), line: f.line(start), why: outcome.err() });
    }
    out
}

pub fn convert(e: &Engine, uri: &str, start: &Value, usages: &Usages) -> Result<Changed, Value> {
    let gone = || failure("the code has changed since this was offered");
    let mut called = None;
    for (file, places) in &usages.files {
        let bad = with_file(e, file, |f| {
            places.iter().find_map(|p| {
                let u = at(f, &bytes(f.text, p))?;
                let what = misused(f, u)?;
                Some(format!("{} {what}", super::project::place(e, f, u)))
            })
        })?;
        called = called.or(bad);
    }
    if let Some(why) = called {
        return Err(failure(why));
    }
    let edits = with_file(e, uri, |f| {
        let start = text::offset(f.text, start);
        let n = name_at(f, &(start..start)).ok_or_else(gone)?;
        let function = super::project::function_of(n).ok_or_else(gone)?;
        let c = Class::of(f, n, function).map_err(failure)?;
        let edits = c.edits(f).map_err(failure)?;
        Ok::<_, Value>(edited(f, uri, edits))
    })??;
    Ok(vec![edits])
}

/// What a use does that classes don't allow.
fn misused(f: &File, u: P<Node>) -> Option<&'static str> {
    if call_of(u).is_some_and(|c| c.kind() == Kind::CallExpression) {
        return Some("calls it without `new`");
    }
    // `const { A } = require('./a')`, `require('./a').A`: only where the name goes on.
    let mut n = u;
    while let Some(p) = n.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(n)) {
        n = p;
    }
    let p = n.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.expression() == Some(n))?;
    match p.name().map(|n| f.slice(n)) {
        Some("call" | "apply") => Some("calls it on another object, which has to be a class first"),
        Some("super_") => Some("uses `super_`, which classes don't have"),
        Some("prototype") if goes_through(f, p) => Some("may go through its `prototype`, where the methods of a class don't show"),
        _ => None,
    }
}

/// Where a statement starts with its comments. Some projects leave an empty line below them.
fn top(f: &File, s: P<Node>) -> usize {
    let start = f.start(s);
    if !begins_line(f, start) {
        return start;
    }
    let top = above(f, s);
    let before = f.text[..top].trim_end();
    let open = before.rfind("/**").filter(|i| *i > 0 && begins_line(f, *i) && before.ends_with("*/") && !before[*i..before.len() - 2].contains("*/"));
    let near = f.text[before.len()..top].matches('\n').count() == 2;
    match open {
        Some(i) if near && f.text[top..start].trim().is_empty() => f.line_start(i),
        _ => top,
    }
}

/// `mixin(b, A.prototype)`, `for (const k in A.prototype)`
fn goes_through(f: &File, prototype: P<Node>) -> bool {
    prototype.parent().is_some_and(|p| match p.kind() {
        Kind::CallExpression | Kind::NewExpression => {
            let known = p.expression().map(|c| f.slice(c)).is_some_and(|c| ["create", "getPrototypeOf", "setPrototypeOf", "defineProperty", "defineProperties", "isPrototypeOf", "getOwnPropertyNames", "getOwnPropertyDescriptor"].iter().any(|k| c.rsplit('.').next() == Some(k)));
            // The first of several is what gets something.
            !known && !(p.arguments().len() > 1 && p.arguments().first() == Some(&prototype))
        }
        Kind::ForInStatement => p.expression() == Some(prototype),
        Kind::SpreadAssignment => true,
        _ => false,
    })
}

fn is_name(n: P<Node>, name: &str) -> bool {
    n.kind() == Kind::Identifier && n.text() == name
}

/// `A.prototype`
fn is_prototype(n: P<Node>, name: &str) -> bool {
    n.kind() == Kind::PropertyAccessExpression && n.name().is_some_and(|m| m.text() == "prototype") && n.expression().is_some_and(|e| is_name(e, name))
}

/// `B` of `B.prototype`
fn prototype_of(n: P<Node>) -> Option<P<Node>> {
    let is = n.kind() == Kind::PropertyAccessExpression && n.name().is_some_and(|m| m.text() == "prototype");
    if is { n.expression().filter(|e| super::inline::reads(*e)) } else { None }
}

/// The expression that a statement consists of.
fn said(s: P<Node>) -> Option<P<Node>> {
    if s.kind() == Kind::ExpressionStatement { s.expression() } else { None }
}

fn is_method(v: P<Node>) -> bool {
    if v.kind() != Kind::FunctionExpression {
        return false;
    }
    // Its own name would be gone.
    let Some(name) = v.name() else { return true };
    let mut used = false;
    if let Some(b) = v.body() {
        scope::walk(b, &mut |n| {
            used |= is_name(n, name.text());
            !used
        });
    }
    !used
}

impl Class {
    fn of(f: &mut File, n: P<Node>, function: P<Node>) -> Result<Class, Refusal> {
        let d = n.parent().ok_or("it is not declared here")?;
        let statement = if d.kind() == Kind::VariableDeclaration {
            let list = d.parent().filter(|l| l.as_variable_declaration_list().declarations.nodes().len() == 1);
            list.and_then(|l| l.parent()).filter(|s| s.kind() == Kind::VariableStatement).ok_or("it is declared together with other variables")?
        } else {
            d
        };
        let own = d.symbol().map_or(1, |s| scope::declarations(f, s).filter(|d| matches!(d.kind(), Kind::FunctionDeclaration | Kind::VariableDeclaration | Kind::ClassDeclaration)).count());
        if own > 1 {
            return Err("it is declared more than once".into());
        }
        if d.kind() == Kind::VariableDeclaration && function.name().is_some_and(|m| m.text() != n.text()) {
            return Err("the function has another name than its variable".into());
        }
        let name = n.text();
        let symbol = f.checker.get_symbol_at_location_exported(n).ok_or("it is not known")?;
        for u in f.checker.get_references_to_symbol_in_file(f.file, symbol) {
            let line = f.line(f.start(u));
            if ast::is_write_access(u) && u != n && !scope::names(u, symbol) {
                return Err(format!("line {line} assigns something else to it"));
            }
            if let Some(what) = misused(f, u) {
                return Err(format!("line {line} {what}"));
            }
        }
        let around = statement.parent().filter(|p| matches!(p.kind(), Kind::SourceFile | Kind::Block)).ok_or("it is not a statement of its own")?;
        let mut c = Class { name: n, function, statement, parts: Vec::new(), gone: Vec::new(), base: None, super_: None };
        for &s in around.statements() {
            if s != statement {
                c.statement(f, s, name)?;
            }
        }
        for p in &c.parts {
            if let Part::Extends(b) = p {
                if c.base.is_some_and(|o| f.slice(o) != f.slice(*b)) {
                    return Err("it inherits from several functions".into());
                }
                c.base = Some(*b);
            }
        }
        c.body(f)?;
        Ok(c)
    }

    /// Reads what a statement adds to the function.
    fn statement(&mut self, f: &mut File, s: P<Node>, name: &str) -> Result<(), Refusal> {
        let Some(e) = said(s) else { return Ok(()) };
        let mut add = |p: Part| {
            self.parts.push(p);
            self.gone.push(s);
        };
        if e.kind() == Kind::CallExpression {
            // `util.inherits(A, B)`, `Object.setPrototypeOf(A.prototype, B.prototype)`
            let what = e.expression().map(|c| c.name().filter(|_| c.kind() == Kind::PropertyAccessExpression).unwrap_or(c));
            let [a, b] = e.arguments() else { return Ok(()) };
            match what.filter(|w| w.kind() == Kind::Identifier).map(|w| w.text()) {
                Some("inherits") if is_name(*a, name) => add(Part::Extends(*b)),
                Some("setPrototypeOf") if is_prototype(*a, name) => {
                    if let Some(b) = prototype_of(*b) {
                        add(Part::Extends(b));
                    }
                }
                Some("setPrototypeOf") if is_name(*a, name) && scope::is_plain(*b) => add(Part::Extends(*b)),
                _ => {}
            }
            return Ok(());
        }
        if e.kind() != Kind::BinaryExpression || e.as_binary_expression().operator_token.kind() != Kind::EqualsToken {
            return Ok(());
        }
        let b = e.as_binary_expression();
        let (left, value) = (b.left, ast::skip_parentheses(b.right.get()));
        if is_prototype(left, name) {
            return self.whole(f, s, value, name);
        }
        let key = match left.kind() {
            Kind::PropertyAccessExpression => left.name(),
            Kind::ElementAccessExpression => left.as_element_access_expression().argument_expression.into(),
            _ => None,
        };
        let Some(key) = key else { return Ok(()) };
        let Some(on) = left.expression() else { return Ok(()) };
        let on_class = is_name(on, name);
        if !on_class && !is_prototype(on, name) {
            return Ok(());
        }
        let word = matches!(key.kind(), Kind::Identifier | Kind::StringLiteral).then(|| key.text()).unwrap_or("");
        // `[Symbol.iterator]`
        let known = !word.is_empty() && (left.kind() == Kind::PropertyAccessExpression || key.kind() == Kind::StringLiteral) || key.kind() == Kind::PropertyAccessExpression && key.expression().is_some_and(|e| is_name(e, "Symbol"));
        if !on_class && word == "constructor" && is_name(value, name) {
            add(Part::Said);
            return Ok(());
        }
        if matches!(word, "__proto__") {
            let base = if on_class { Some(value).filter(|v| scope::is_plain(*v)) } else { prototype_of(value) };
            if let Some(b) = base {
                add(Part::Extends(b));
            }
            return Ok(());
        }
        // Static members of these names are not for writing.
        let fixed = matches!(word, "prototype" | "constructor");
        let again = self.has(f, key, on_class);
        if known && !fixed && !again && is_method(value) {
            self.parts.push(Part::Method { name: key, value, on_class, statement: s });
            self.gone.push(s);
        }
        Ok(())
    }

    fn has(&self, f: &File, key: P<Node>, class: bool) -> bool {
        self.parts.iter().any(|p| matches!(p, Part::Method { name, on_class, .. } if *on_class == class && f.slice(*name).trim_matches(['\'', '"']) == f.slice(key).trim_matches(['\'', '"'])))
    }

    /// `A.prototype = ...`, which can't stay: the `prototype` of a class is fixed.
    fn whole(&mut self, f: &mut File, s: P<Node>, value: P<Node>, name: &str) -> Result<(), Refusal> {
        let line = f.line(f.start(s));
        let odd = || format!("line {line} replaces its `prototype` in a way that a class can't");
        if self.parts.iter().any(|p| matches!(p, Part::Method { on_class: false, .. })) {
            return Err(format!("line {line} replaces its `prototype` after something was added to it"));
        }
        self.gone.push(s);
        // `Object.create(B.prototype, { constructor: { value: A } })`
        let create = |v: P<Node>| {
            let is = v.expression().is_some_and(|c| f.slice(c) == "Object.create");
            v.arguments().first().filter(|_| is).and_then(|a| prototype_of(*a))
        };
        if value.kind() == Kind::CallExpression {
            let b = create(value).ok_or_else(odd)?;
            if let [_, more] = value.arguments() {
                let only = more.kind() == Kind::ObjectLiteralExpression && more.properties().iter().all(|p| p.name().is_some_and(|n| n.text() == "constructor"));
                if !only {
                    return Err(odd());
                }
            }
            self.parts.push(Part::Extends(b));
            return Ok(());
        }
        if value.kind() != Kind::ObjectLiteralExpression {
            return Err(odd());
        }
        for &p in value.properties() {
            let key = p.name().filter(|k| matches!(k.kind(), Kind::Identifier | Kind::StringLiteral | Kind::ComputedPropertyName)).ok_or_else(odd)?;
            let word = if key.kind() == Kind::ComputedPropertyName { "" } else { key.text() };
            let v = if p.kind() == Kind::PropertyAssignment { p.initializer().map(ast::skip_parentheses) } else { None };
            match (word, v) {
                ("constructor", Some(v)) if is_name(v, name) => {}
                ("constructor", _) => return Err(odd()),
                ("__proto__", Some(v)) => self.parts.push(Part::Extends(prototype_of(v).ok_or_else(odd)?)),
                _ if self.has(f, key, false) && !matches!(p.kind(), Kind::GetAccessor | Kind::SetAccessor) => return Err(odd()),
                (_, Some(v)) if is_method(v) => self.parts.push(Part::Method { name: key, value: v, on_class: false, statement: p }),
                (_, Some(value)) if key.kind() != Kind::ComputedPropertyName => self.parts.push(Part::Value { name: key, value }),
                _ if matches!(p.kind(), Kind::MethodDeclaration | Kind::GetAccessor | Kind::SetAccessor) => self.parts.push(Part::Method { name: key, value: p, on_class: false, statement: p }),
                (_, None) if p.kind() == Kind::ShorthandPropertyAssignment => self.parts.push(Part::Value { name: key, value: key }),
                _ => return Err(odd()),
            }
        }
        Ok(())
    }

    /// Checks the function's own code, and finds the call of the function it inherits from.
    fn body(&mut self, f: &mut File) -> Result<(), Refusal> {
        let body = self.function.body().ok_or("it has no body")?;
        let name = self.name.text();
        let mut why = None;
        let mut codes = vec![body];
        codes.extend(self.parts.iter().filter_map(|p| if let Part::Method { value, .. } = p { value.body() } else { None }));
        for c in codes {
            scope::walk(c, &mut |n| {
                // `if (!(this instanceof A)) return new A()`
                let guard = n.kind() == Kind::BinaryExpression && n.as_binary_expression().operator_token.kind() == Kind::InstanceOfKeyword && n.as_binary_expression().left.kind() == Kind::ThisKeyword && is_name(n.as_binary_expression().right.get(), name) && self.function.contains(Some(n));
                let callee = n.kind() == Kind::PropertyAccessExpression && matches!(n.name().map(|n| n.text()), Some("callee" | "caller")) && n.expression().is_some_and(|e| is_name(e, "arguments"));
                if guard || n.kind() == Kind::MetaProperty && self.function.contains(Some(n)) {
                    why = Some(format!("line {} lets it be called without `new`", f.line(f.start(n))));
                } else if callee || n.kind() == Kind::WithStatement {
                    why = Some(format!("line {} uses what classes don't allow", f.line(f.start(n))));
                }
                why.is_none()
            });
        }
        if let Some(why) = why {
            return Err(why);
        }
        self.strict(f)?;
        let Some(base) = self.base else { return Ok(()) };
        // `B.call(this, a)` comes first and becomes `super(a)`.
        for &s in body.statements() {
            let call = said(s).filter(|c| c.kind() == Kind::CallExpression);
            let callee = call.and_then(|c| c.expression()).filter(|c| c.kind() == Kind::PropertyAccessExpression && c.expression().is_some_and(|e| f.slice(e) == f.slice(base)));
            let on_this = call.is_some_and(|c| c.arguments().first().is_some_and(|a| a.kind() == Kind::ThisKeyword));
            let how = callee.and_then(|c| c.name()).map(|n| n.text());
            if on_this && (how == Some("call") || how == Some("apply") && call.is_some_and(|c| c.arguments().len() == 2)) {
                self.super_ = Some(s);
                break;
            }
            if Facts::of(f, &[s]).this.is_some() {
                break;
            }
        }
        let Some(s) = self.super_ else {
            return Err(format!("it inherits from `{0}` but doesn't begin with `{0}.call(this)`, and `super()` would run it", f.slice(base)));
        };
        let mut again = 0;
        scope::walk(body, &mut |n| {
            again += usize::from(n.kind() == Kind::PropertyAccessExpression && matches!(n.name().map(|n| n.text()), Some("call" | "apply")) && n.expression().is_some_and(|e| f.slice(e) == f.slice(base)));
            true
        });
        if again > 1 {
            return Err(format!("it calls `{}` more than once", f.slice(base)));
        }
        if Facts::of(f, &[body]).returns.iter().any(|r| r.expression().is_some() || r.pos() < s.pos()) {
            return Err("it returns something else than the new object".into());
        }
        Ok(())
    }

    /// Classes are strict. Other code may assign to a name that nobody declared.
    fn strict(&self, f: &mut File) -> Result<(), Refusal> {
        let strict = f.file.external_module_indicator().is_some() || f.file.as_node().statements().first().is_some_and(|s| ast::is_prologue_directive(*s) && f.slice(*s).contains("use strict"));
        if strict {
            return Ok(());
        }
        let mut names = Vec::new();
        scope::walk(self.function, &mut |n| {
            if n.kind() == Kind::Identifier && ast::is_write_access(n) && n.parent().is_some_and(|p| p.kind() == Kind::BinaryExpression) {
                names.push(n);
            }
            true
        });
        match names.into_iter().find(|n| !f.name_is_known(n.text(), *n)) {
            Some(n) => Err(format!("line {} makes `{}` a global variable, which classes don't allow", f.line(f.start(n)), n.text())),
            None => Ok(()),
        }
    }

    fn edits(&self, f: &mut File) -> Result<Vec<Edit>, Refusal> {
        let from = self.first_use(f);
        let base_at = self.base.and_then(|b| self.declared_at(f, b));
        let target = from.filter(|t| f.start(*t) < f.start(self.statement));
        // The class stands where the function did, or before what needs it earlier. What it inherits
        // from has to be there by then.
        let inherits_at = self.gone.iter().zip(self.owners()).filter(|(_, e)| *e).map(|(s, _)| *s).next();
        let place = target.unwrap_or(self.statement);
        if let Some(b) = base_at.filter(|b| f.start(*b) > f.start(place)) {
            let after = inherits_at.unwrap_or(b);
            if target.is_some() || from.is_some_and(|t| f.start(t) < f.start(b)) {
                return Err(format!("it is used in line {} before what it inherits from is there", f.line(f.start(from.unwrap_or(after)))));
            }
            return Err(format!("`{}` is declared after it", self.base.map_or("", |b| f.slice(b))));
        }
        let (code, comment) = self.code(f)?;
        let mut after = String::new();
        for p in &self.parts {
            if let Part::Value { name, value } = p {
                let key = if name.kind() == Kind::StringLiteral { format!("[{}]", f.slice(*name)) } else { format!(".{}", f.slice(*name)) };
                after += &format!("\n{}{}.prototype{key} = {}{}", f.indent(f.start(self.statement)), self.name.text(), f.slice(*value), f.semi);
            }
        }
        let without = |f: &File, s: P<Node>| {
            let mut e = removal(f, s);
            e.at.start = e.at.start.min(top(f, s));
            e
        };
        let mut gone: Vec<Edit> = self.gone.iter().map(|s| without(f, *s)).collect();
        let own = comment..f.end(self.statement);
        let mut out = Vec::new();
        match target {
            Some(t) => {
                let start = top(f, t);
                let indent = f.indent(start).to_owned();
                out.push(Edit { at: start..start, text: format!("{indent}{code}{after}\n\n") });
                gone.push(without(f, self.statement));
            }
            None => out.push(Edit { at: own, text: format!("{code}{after}") }),
        }
        // Neighbours may both take the empty line between them.
        gone.sort_by_key(|e| e.at.start);
        gone.dedup_by(|b, a| {
            let both = b.at.start <= a.at.end && b.text.is_empty() && a.text.is_empty();
            if both {
                a.at.end = a.at.end.max(b.at.end);
            }
            both
        });
        for e in &mut gone {
            // No empty line at the end of the file.
            if f.text[e.at.end..].trim().is_empty() {
                let kept = f.text[..e.at.start].trim_end().len();
                e.at.start = f.text[kept..e.at.start].find('\n').map_or(e.at.start, |i| kept + i + 1);
                continue;
            }
            let before = f.text[..e.at.start].replace('\r', "");
            let next = f.line_end(e.at.end.min(f.text.len()));
            if before.ends_with("\n\n") && next < f.text.len() && f.text[e.at.end..next].trim().is_empty() {
                e.at.end = f.text[next..].find('\n').map_or(next, |i| next + i + 1);
            }
        }
        out.extend(gone);
        Ok(out)
    }

    /// For each statement that goes, whether it says what the class inherits from.
    fn owners(&self) -> Vec<bool> {
        self.gone.iter().map(|s| self.parts.iter().any(|p| matches!(p, Part::Extends(b) if s.contains(Some(*b))))).collect()
    }

    /// The first statement next to the function that needs it when it runs, also through functions.
    fn first_use(&self, f: &mut File) -> Option<P<Node>> {
        let around = self.statement.parent()?;
        let mut waiting = vec![self.name];
        let mut seen: Vec<P<Node>> = Vec::new();
        let mut first: Option<P<Node>> = None;
        while let Some(name) = waiting.pop() {
            let Some(symbol) = f.checker.get_symbol_at_location_exported(name) else { continue };
            for u in f.checker.get_references_to_symbol_in_file(f.file, symbol) {
                let s = around.statements().iter().copied().find(|s| s.contains(Some(u)));
                let Some(s) = s.filter(|s| *s != self.statement && !self.gone.contains(s)) else { continue };
                let inside = ast::find_ancestor(u, |n| n == s || ast::is_function_like(n));
                if inside == Some(s) && s.kind() != Kind::FunctionDeclaration {
                    first = first.filter(|o| f.start(*o) <= f.start(s)).or(Some(s));
                } else if s.kind() == Kind::FunctionDeclaration && let Some(n) = s.name() && !seen.contains(&n) {
                    seen.push(n);
                    waiting.push(n);
                }
            }
        }
        first
    }

    /// The statement that gives a function's name its value.
    fn declared_at(&self, f: &mut File, base: P<Node>) -> Option<P<Node>> {
        let mut root = base;
        while root.kind() == Kind::PropertyAccessExpression {
            root = root.expression()?;
        }
        let symbol = f.checker.get_symbol_at_location_exported(root)?;
        let d = scope::declarations(f, symbol).next()?;
        if d.kind() == Kind::FunctionDeclaration {
            return None;
        }
        let around = self.statement.parent()?;
        around.statements().iter().copied().find(|s| s.contains(Some(d)))
    }

    /// The class, and where the comments before the function start.
    fn code(&self, f: &mut File) -> Result<(String, usize), Refusal> {
        let name = self.name.text();
        let outer = f.indent(f.start(self.statement)).to_owned();
        let inner = format!("{outer}{}", f.unit);
        let start = f.start(self.statement);
        let mut from = start;
        let mut before = String::new();
        let mut members: Vec<String> = Vec::new();
        let body = self.function.body().ok_or("it has no body")?;
        // What a comment says of parameters is about the constructor.
        let mut about = String::new();
        if begins_line(f, start) {
            let top = top(f, self.statement);
            let comment = f.text[top..start].trim_end();
            from = top + comment.len() - comment.trim_start().len();
            before = if comment.is_empty() { String::new() } else { format!("{}\n{outer}", comment.trim_start()) };
            let made = !self.function.parameters().is_empty() || !body.statements().is_empty();
            if made && comment.contains("@param") && comment.trim_start().starts_with("/**") {
                before.clear();
                let lines: Vec<&str> = comment.trim_start().split('\n').filter(|l| !matches!(l.trim().trim_start_matches('*').trim(), "@constructor" | "@class" | "@public" | "@api public")).collect();
                about = format!("{}\n{inner}", f.reindent(&lines.join("\n"), &[], &outer, &inner));
            }
        }
        let head = self.head(f, self.function);
        let mut code = self.moved(f, body, &inner);
        if let (Some(s), Some(base)) = (self.super_, self.base) {
            let call = s.expression().expect("a call");
            let args = call.arguments();
            let apply = call.expression().and_then(|c| c.name()).is_some_and(|n| n.text() == "apply");
            let given = match args.get(1) {
                Some(a) if apply => format!("...{}", f.slice(*a)),
                Some(a) => f.text[f.start(*a)..f.end(args[args.len() - 1])].to_owned(),
                None => String::new(),
            };
            let old = f.reindent(f.slice(call), &[], &outer, &inner);
            if !code.contains(&old) {
                return Err(format!("the call of `{}` is not where it was", f.slice(base)));
            }
            code = code.replacen(&old, &format!("super({})", f.reindent(&given, &[], &outer, &inner)), 1);
        }
        let empty = body.statements().is_empty() && !code.contains("//") && !code.contains("/*");
        if !empty || !self.function.parameters().is_empty() || self.base.is_some() {
            members.push(format!("{about}constructor{head}{code}"));
        }
        for p in &self.parts {
            let Part::Method { name, value, on_class, statement } = p else { continue };
            let s = f.start(*statement);
            let comment = f.text[top(f, *statement)..s].trim();
            let comment = if comment.is_empty() { String::new() } else { format!("{}\n{inner}", f.reindent(comment, &[], f.indent(s), &inner)) };
            let on = if *on_class { "static " } else { "" };
            if value == statement {
                // A method, `get` or `set` of an object.
                members.push(format!("{comment}{}", self.moved(f, *value, &inner)));
                continue;
            }
            let code = self.moved(f, value.body().ok_or("a method has no body")?, &inner);
            let key = if name.kind() == Kind::PropertyAccessExpression { format!("[{}]", f.slice(*name)) } else { f.slice(*name).to_owned() };
            let is_async = if ast::is_async_function(*value) { "async " } else { "" };
            let star = if ast::get_function_flags(Some(*value)).intersects(ast::FunctionFlags::Generator) { "*" } else { "" };
            members.push(format!("{comment}{on}{is_async}{star}{key}{}{code}", self.head(f, *value)));
        }
        let extends = self.base.map_or(String::new(), |b| format!(" extends {}", f.slice(b)));
        let export = if self.statement.modifier_flags().intersects(ast::ModifierFlags::Export) { if self.statement.modifier_flags().intersects(ast::ModifierFlags::Default) { "export default " } else { "export " } } else { "" };
        let members = if members.is_empty() { "{}".to_owned() } else { format!("{{\n{inner}{}\n{outer}}}", members.join(&format!("\n\n{inner}"))) };
        Ok((format!("{before}{export}class {name}{extends} {members}"), from))
    }

    /// `(a, b) ` of a function.
    fn head(&self, f: &File, function: P<Node>) -> String {
        let body = function.body().map_or(f.end(function), |b| f.start(b));
        let from = function.name().map_or(f.start(function), |n| f.end(n));
        let open = f.text[from..body].find('(').map_or(from, |i| from + i);
        format!("{} ", f.text[open..body].trim_end())
    }

    fn moved(&self, f: &File, n: P<Node>, inner: &str) -> String {
        let range: Range<usize> = f.start(n)..f.end(n);
        let literal = f.literal_lines(&[n], &range);
        f.reindent(&f.text[range.clone()], &literal, f.indent(range.start), inner)
    }
}
