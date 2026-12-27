//! Warnings for code that runs but can't do what it was written for: the second of two equal
//! conditions, a comparison with itself, a callback that forgets its result. The names are those of
//! ESLint, so that a project's settings and comments count. TypeScript finds some of them by
//! itself, and these are looked for in plain JavaScript only.

use super::lint::{SOURCE, disabled};
use super::rules;
use super::File;
use crate::text;
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{ContentEq, GetSpan, SourceType, Span};
use oxc_syntax::operator::{AssignmentOperator, BinaryOperator, LogicalOperator, UnaryOperator, UpdateOperator};
use oxc_syntax::scope::ScopeFlags;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use tsrs_checker::TypeFlags;

pub fn warnings(f: &mut File, root: &Path) -> Vec<Value> {
    // Minified code is nobody's to mend.
    if f.file.is_declaration_file() || f.text.len() / f.text.lines().count().max(1) > 300 {
        return Vec::new();
    }
    let path = Path::new(f.file.file_name()).to_owned();
    let path = path.as_path();
    let allocator = Allocator::default();
    let kind = if crate::flow::is_translated(f.text) {
        SourceType::tsx()
    } else {
        let k = SourceType::from_path(path).unwrap_or_default();
        if k.is_javascript() { k.with_jsx(true).with_unambiguous(true) } else { k }
    };
    let read = Parser::new(&allocator, f.text, kind).parse();
    if !read.diagnostics.is_empty() {
        return Vec::new();
    }
    let mut texts = Vec::new();
    let mut v = Finder { texts: &mut texts, source: f.text, js: f.js, found: Vec::new(), unused: None };
    v.visit_program(&read.program);
    let mut found = v.found;
    if found.is_empty() {
        return Vec::new();
    }
    // Others have a `trim`, too.
    let mut texts = texts.into_iter();
    found.retain(|(rule, ..)| !TYPED.contains(rule) || texts.next().is_some_and(|at| has_text_or_many(f, at)));
    let off = disabled(f.text);
    let set = rules::switched_off(path, root);
    found.retain(|(rule, at, _)| {
        let line = f.line(at.start as usize);
        !set.contains(*rule) && !off.iter().any(|(lines, name)| lines.contains(&line) && name.as_deref().is_none_or(|n| n == *rule))
    });
    let diagnostic = |(rule, at, message): (&str, Span, String)| {
        json!({"range": text::range(f.text, at.start as usize, at.end as usize), "severity": 2, "source": SOURCE, "code": rule, "message": message})
    };
    found.into_iter().map(diagnostic).collect()
}

/// Rules about texts, arrays, maps and sets.
const TYPED: [&str; 2] = ["no-ignored-return", "no-collection-size-mischeck"];

fn has_text_or_many(f: &mut File, at: Span) -> bool {
    let Some(n) = super::node_at(f, &(at.start as usize..at.end as usize)) else { return false };
    let t = f.checker.get_type_at_location(n);
    t.flags().intersects(TypeFlags::StringLike) || t.symbol().is_some_and(|s| matches!(s.name(), "Array" | "ReadonlyArray" | "Map" | "Set" | "ReadonlyMap" | "ReadonlySet"))
}

struct Finder<'s> {
    source: &'s str,
    js: bool,
    found: Vec<(&'static str, Span, String)>,
    /// The call whose result nobody takes.
    unused: Option<Span>,
    /// Whose type has to be known for a finding of `TYPED` to be right.
    texts: &'s mut Vec<Span>,
}

/// Whether running something twice can give two results, or do more than give one.
fn acts(e: &Expression) -> bool {
    struct Acts(bool);
    impl<'a> Visit<'a> for Acts {
        fn visit_call_expression(&mut self, _: &CallExpression<'a>) {
            self.0 = true;
        }
        fn visit_new_expression(&mut self, _: &NewExpression<'a>) {
            self.0 = true;
        }
        fn visit_assignment_expression(&mut self, _: &AssignmentExpression<'a>) {
            self.0 = true;
        }
        fn visit_update_expression(&mut self, _: &UpdateExpression<'a>) {
            self.0 = true;
        }
        fn visit_await_expression(&mut self, _: &AwaitExpression<'a>) {
            self.0 = true;
        }
        fn visit_yield_expression(&mut self, _: &YieldExpression<'a>) {
            self.0 = true;
        }
        fn visit_tagged_template_expression(&mut self, _: &TaggedTemplateExpression<'a>) {
            self.0 = true;
        }
    }
    let mut v = Acts(false);
    v.visit_expression(e);
    v.0
}

/// The name of a property as it is written there, not worked out.
fn name_of(key: &PropertyKey) -> Option<String> {
    let plain = matches!(key, PropertyKey::StaticIdentifier(_) | PropertyKey::StaticStringLiteral(_) | PropertyKey::StaticNumericLiteral(_));
    key.static_name().filter(|_| plain)?.into_cow_str().map(|n| n.into_owned())
}

fn same(a: &Expression, b: &Expression) -> bool {
    a.without_parentheses().content_eq(b.without_parentheses())
}

/// The parts of `a || b || c`.
fn parts<'b, 'a>(e: &'b Expression<'a>, of: LogicalOperator, out: &mut Vec<&'b Expression<'a>>) {
    match e.without_parentheses() {
        Expression::LogicalExpression(l) if l.operator == of => {
            parts(&l.left, of, out);
            parts(&l.right, of, out);
        }
        e => out.push(e),
    }
}

fn is_nan(e: &Expression) -> bool {
    match e.without_parentheses() {
        Expression::Identifier(i) => i.name == "NaN",
        Expression::StaticMemberExpression(m) => m.property.name == "NaN" && matches!(&m.object, Expression::Identifier(o) if o.name == "Number"),
        _ => false,
    }
}

/// Whether a chain with `?.` ends here, so that it can be `undefined`.
fn may_be_missing(e: &Expression) -> bool {
    match e.without_parentheses() {
        Expression::ChainExpression(_) => true,
        Expression::AwaitExpression(a) => may_be_missing(&a.argument),
        _ => false,
    }
}

/// Looks for `return`s of one function, not of those in it.
#[derive(Default)]
struct Returns {
    value: bool,
    /// A loop without an end, or `throw`: the end is not reached.
    throws: bool,
}

impl<'a> Visit<'a> for Returns {
    fn visit_return_statement(&mut self, r: &ReturnStatement<'a>) {
        self.value |= r.argument.is_some();
    }
    fn visit_throw_statement(&mut self, _: &ThrowStatement<'a>) {
        self.throws = true;
    }
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &Class<'a>) {}
}

fn returns_nothing(body: &FunctionBody) -> bool {
    let mut r = Returns::default();
    r.visit_function_body(body);
    !body.statements.is_empty() && !r.value && !r.throws
}

/// `return`, `break` and `continue` that leave a `finally`.
struct Leaves {
    found: Vec<(Span, &'static str)>,
    loops: usize,
    breakable: usize,
    labels: Vec<String>,
}

impl<'a> Visit<'a> for Leaves {
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &Class<'a>) {}
    fn visit_statement(&mut self, s: &Statement<'a>) {
        let is_loop = matches!(s, Statement::ForStatement(_) | Statement::ForInStatement(_) | Statement::ForOfStatement(_) | Statement::WhileStatement(_) | Statement::DoWhileStatement(_));
        let breakable = is_loop || matches!(s, Statement::SwitchStatement(_));
        match s {
            Statement::ReturnStatement(r) => self.found.push((r.span, "return")),
            Statement::ThrowStatement(t) => self.found.push((t.span, "throw")),
            Statement::BreakStatement(b) => {
                if b.label.as_ref().map_or(self.breakable == 0, |l| !self.labels.iter().any(|n| l.name == n.as_str())) {
                    self.found.push((b.span, "break"));
                }
            }
            Statement::ContinueStatement(c) if c.label.as_ref().map_or(self.loops == 0, |l| !self.labels.iter().any(|n| l.name == n.as_str())) => {
                self.found.push((c.span, "continue"));
            }
            _ => {}
        }
        if let Statement::LabeledStatement(l) = s {
            self.labels.push(l.label.name.to_string());
        }
        self.loops += usize::from(is_loop);
        self.breakable += usize::from(breakable);
        walk::walk_statement(self, s);
        self.loops -= usize::from(is_loop);
        self.breakable -= usize::from(breakable);
        if matches!(s, Statement::LabeledStatement(_)) {
            self.labels.pop();
        }
    }
}

impl Finder<'_> {
    fn text(&self, s: Span) -> String {
        let t = self.source.get(s.start as usize..s.end as usize).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
        if t.chars().count() > 50 { format!("{}..", t.chars().take(48).collect::<String>()) } else { t }
    }

    fn add(&mut self, rule: &'static str, at: Span, message: String) {
        self.found.push((rule, at, message));
    }

    fn line(&self, at: Span) -> usize {
        self.source[..at.start as usize].matches('\n').count() + 1
    }

    /// `if (a = b)`, without the second parentheses that say it is meant.
    fn condition(&mut self, test: &Expression, before: u32) {
        let asked = match test {
            Expression::AssignmentExpression(a) => Some(a),
            _ => None,
        };
        // What a call gives is often kept and asked for at once.
        let plain = |e: &Expression| matches!(e, Expression::Identifier(_) | Expression::BooleanLiteral(_) | Expression::NullLiteral(_) | Expression::StringLiteral(_) | Expression::NumericLiteral(_));
        if let Some(a) = asked.filter(|a| plain(&a.right)).filter(|a| a.operator == AssignmentOperator::Assign && self.source[before as usize..a.span.start as usize].matches('(').count() < 2) {
            self.add("no-cond-assign", a.span, format!("this sets `{}` and asks for its new value; `===` compares, and a second pair of parentheses says that it is meant", self.text(a.left.span())));
        }
    }

    /// Two properties with one name, of which the first is lost.
    fn keys(&mut self, o: &ObjectExpression) {
        let mut seen: HashSet<(String, u8)> = HashSet::new();
        for p in &o.properties {
            let (key, kind) = match p {
                ObjectPropertyKind::ObjectProperty(p) => (&p.key, 0),
                ObjectPropertyKind::MethodProperty(m) => (&m.key, match m.kind {
                    ObjectMethodKind::Get => 1,
                    ObjectMethodKind::Set => 2,
                    _ => 0,
                }),
                ObjectPropertyKind::SpreadProperty(_) => {
                    // What comes after can be meant to win.
                    seen.clear();
                    continue;
                }
            };
            let Some(name) = name_of(key) else { continue };
            if name != "__proto__" && !seen.insert((name.clone(), kind)) {
                self.add("no-dupe-keys", key.span(), format!("`{name}` is in this object already, and the last one wins"));
            }
        }
    }

    fn branches(&mut self, s: &IfStatement) {
        // What was asked before, each as its alternatives.
        let mut before: Vec<(&Expression, usize)> = Vec::new();
        let mut now = s;
        loop {
            let mut any = Vec::new();
            parts(&now.test, LogicalOperator::Or, &mut any);
            // Each alternative is known to be false, or a stricter form of one that is.
            let known = |e: &&Expression| {
                let mut all = Vec::new();
                parts(e, LogicalOperator::And, &mut all);
                before.iter().find(|(b, _)| all.iter().any(|a| same(a, b))).map(|(_, l)| *l)
            };
            let lines: Vec<Option<usize>> = any.iter().map(known).collect();
            if !before.is_empty() && lines.iter().all(Option::is_some) && !acts(&now.test) {
                self.add("no-dupe-else-if", now.test.span(), format!("this can't be true here, since line {} asks for it already", lines[0].unwrap_or(0)));
            }
            if acts(&now.test) {
                break;
            }
            before.extend(any.into_iter().map(|e| (e, self.line(e.span()))));
            match &now.alternate {
                Some(Statement::IfStatement(next)) => now = next,
                _ => break,
            }
        }
        // `if (a) { x } else { x }`
        let mut blocks = vec![&s.consequent];
        let mut now = s;
        while let Some(a) = &now.alternate {
            match a {
                Statement::IfStatement(next) => {
                    blocks.push(&next.consequent);
                    now = next;
                }
                a => {
                    blocks.push(a);
                    let is_empty = matches!(a, Statement::BlockStatement(b) if b.body.is_empty());
                    if !is_empty && blocks[1..].iter().all(|b| b.content_eq(blocks[0])) {
                        self.add("no-all-duplicated-branches", s.test.span(), "all branches do the same, whatever this is".to_owned());
                    }
                    return;
                }
            }
        }
    }
}

impl<'a> Visit<'a> for Finder<'_> {
    fn visit_if_statement(&mut self, s: &IfStatement<'a>) {
        self.condition(&s.test, s.span.start);
        // Only from the first of a chain.
        let before = self.source[..s.span.start as usize].trim_end();
        if !before.ends_with("else") {
            self.branches(s);
        }
        walk::walk_if_statement(self, s);
    }

    fn visit_while_statement(&mut self, s: &WhileStatement<'a>) {
        self.condition(&s.test, s.span.start);
        walk::walk_while_statement(self, s);
    }

    fn visit_for_statement(&mut self, s: &ForStatement<'a>) {
        if let (Some(Expression::BinaryExpression(test)), Some(update)) = (&s.test, &s.update) {
            let counter = match &test.left {
                Expression::Identifier(i) => Some(i.name.as_str()),
                _ => None,
            };
            let up = match test.operator {
                BinaryOperator::LessThan | BinaryOperator::LessEqualThan => Some(true),
                BinaryOperator::GreaterThan | BinaryOperator::GreaterEqualThan => Some(false),
                _ => None,
            };
            let goes = match update {
                Expression::UpdateExpression(u) => match &u.argument {
                    SimpleAssignmentTarget::AssignmentTargetIdentifier(i) => Some((i.name.as_str(), u.operator == UpdateOperator::Increment)),
                    _ => None,
                },
                Expression::AssignmentExpression(a) => match (&a.left, a.operator, &a.right) {
                    (AssignmentTarget::AssignmentTargetIdentifier(i), AssignmentOperator::Addition, Expression::NumericLiteral(_)) => Some((i.name.as_str(), true)),
                    (AssignmentTarget::AssignmentTargetIdentifier(i), AssignmentOperator::Subtraction, Expression::NumericLiteral(_)) => Some((i.name.as_str(), false)),
                    _ => None,
                },
                _ => None,
            };
            if let (Some(counter), Some(up), Some((name, goes))) = (counter, up, goes)
                && name == counter
                && up != goes
            {
                self.add("for-direction", update.span(), format!("`{counter}` goes away from the end that `{}` waits for", self.text(test.span)));
            }
        }
        walk::walk_for_statement(self, s);
    }

    fn visit_switch_statement(&mut self, s: &SwitchStatement<'a>) {
        let mut seen: Vec<&Expression> = Vec::new();
        for c in s.cases.iter().filter_map(|c| c.test.as_ref()) {
            if self.js && is_nan(c) {
                self.add("use-isnan", c.span(), "nothing equals NaN; `Number.isNaN(..)` asks for it".to_owned());
            } else if let Some(first) = seen.iter().find(|o| same(o, c)) {
                self.add("no-duplicate-case", c.span(), format!("line {} has this case already, so this one never runs", self.line(first.span())));
            } else if !acts(c) {
                seen.push(c);
            }
        }
        walk::walk_switch_statement(self, s);
    }

    fn visit_try_statement(&mut self, s: &TryStatement<'a>) {
        if let Some(end) = &s.finalizer {
            let mut v = Leaves { found: Vec::new(), loops: 0, breakable: 0, labels: Vec::new() };
            v.visit_block_statement(end);
            for (at, what) in v.found {
                // To throw one's own error there is often meant.
                if what != "throw" {
                    self.add("no-unsafe-finally", at, format!("this `{what}` in `finally` throws away the error or result of the `try`"));
                }
            }
        }
        walk::walk_try_statement(self, s);
    }

    fn visit_expression_statement(&mut self, s: &ExpressionStatement<'a>) {
        match &s.expression {
            Expression::BinaryExpression(b) if matches!(b.operator, BinaryOperator::StrictEquality | BinaryOperator::Equality) && !acts(&b.left) => {
                self.add("no-unused-expressions", b.span, format!("this compares and drops the answer; `=` sets `{}`", self.text(b.left.span())));
            }
            Expression::CallExpression(c) => {
                self.unused = Some(c.span);
                const PURE: [&str; 9] = ["trim", "trimStart", "trimEnd", "toUpperCase", "toLowerCase", "padStart", "padEnd", "substring", "replaceAll"];
                if let Expression::StaticMemberExpression(m) = &c.callee
                    && PURE.contains(&m.property.name.as_str())
                {
                    self.texts.push(m.object.span());
                    self.add("no-ignored-return", c.span, format!("`{}` changes nothing; it gives a new text, which is dropped here", m.property.name));
                }
            }
            _ => {}
        }
        walk::walk_expression_statement(self, s);
    }

    fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
        if a.operator == AssignmentOperator::Assign {
            let left = a.left.span();
            let own = match (&a.left, a.right.without_parentheses()) {
                (AssignmentTarget::AssignmentTargetIdentifier(l), Expression::Identifier(r)) => l.name == r.name,
                (AssignmentTarget::StaticMemberExpression(l), Expression::StaticMemberExpression(r)) => matches!(l.object, Expression::ThisExpression(_)) && matches!(r.object, Expression::ThisExpression(_)) && l.property.name == r.property.name,
                _ => false,
            };
            if own {
                self.add("no-self-assign", a.span, format!("`{}` is set to itself", self.text(left)));
            }
        }
        walk::walk_assignment_expression(self, a);
    }

    fn visit_logical_expression(&mut self, l: &LogicalExpression<'a>) {
        let mut all = Vec::new();
        parts(&l.right, l.operator, &mut all);
        let mut before = Vec::new();
        parts(&l.left, l.operator, &mut before);
        // `a || b || a`; the outer one is seen first, so only its last part is compared.
        // What runs in between can change it.
        if all.len() == 1
            && !before.iter().any(|b| acts(b))
            && let Some(twice) = before.iter().find(|b| same(b, all[0]))
            // `typeof a == 'object' && a.b && a` gives `a`.
            && !(l.operator == LogicalOperator::And && matches!(twice, Expression::Identifier(_) | Expression::StaticMemberExpression(_)))
            && !matches!(twice, Expression::BooleanLiteral(_) | Expression::NullLiteral(_) | Expression::StringLiteral(_) | Expression::NumericLiteral(_))
        {
            self.add("no-identical-expressions", l.right.span(), format!("`{}` stands on both sides of `{}`", self.text(l.right.span()), l.operator.as_str()));
        }
        walk::walk_logical_expression(self, l);
    }

    fn visit_binary_expression(&mut self, b: &BinaryExpression<'a>) {
        use BinaryOperator as B;
        let equality = matches!(b.operator, B::Equality | B::Inequality | B::StrictEquality | B::StrictInequality);
        let order = matches!(b.operator, B::LessThan | B::LessEqualThan | B::GreaterThan | B::GreaterEqualThan);
        let sums = matches!(b.operator, B::Subtraction | B::Division | B::Remainder | B::BitwiseXOR);
        let literal = |e: &Expression| matches!(e.without_parentheses(), Expression::NumericLiteral(_) | Expression::StringLiteral(_) | Expression::BigIntLiteral(_) | Expression::BooleanLiteral(_) | Expression::NullLiteral(_));
        if (equality || order || sums) && !literal(&b.left) && same(&b.left, &b.right) && !acts(&b.left) {
            // `x !== x` asks for NaN.
            let nan = equality && matches!(b.left.without_parentheses(), Expression::UnaryExpression(_) | Expression::Identifier(_) | Expression::StaticMemberExpression(_) | Expression::ComputedMemberExpression(_));
            if !nan {
                self.add("no-identical-expressions", b.span, format!("`{}` stands on both sides of `{}`", self.text(b.left.span()), b.operator.as_str()));
            }
        }
        if self.js && (equality || order) && (is_nan(&b.left) || is_nan(&b.right)) {
            self.add("use-isnan", b.span, "a comparison with NaN is never true; `Number.isNaN(..)` asks for it".to_owned());
        }
        if self.js && equality {
            const TYPES: [&str; 8] = ["undefined", "object", "boolean", "number", "string", "function", "symbol", "bigint"];
            for (a, c) in [(&b.left, &b.right), (&b.right, &b.left)] {
                if let (Expression::UnaryExpression(u), Expression::StringLiteral(s)) = (a.without_parentheses(), c.without_parentheses())
                    && u.operator == UnaryOperator::Typeof
                    && s.value.as_str().is_some_and(|v| !TYPES.contains(&v) && v != "unknown")
                {
                    self.add("valid-typeof", s.span, format!("`typeof` never gives {}", self.text(s.span)));
                }
            }
            let fresh = |e: &Expression| matches!(e.without_parentheses(), Expression::ObjectExpression(_) | Expression::ArrayExpression(_) | Expression::ArrowFunctionExpression(_) | Expression::RegExpLiteral(_));
            // `a == []` turns both into text.
            if matches!(b.operator, B::StrictEquality | B::StrictInequality) && (fresh(&b.left) || fresh(&b.right)) {
                self.add("no-constant-binary-expression", b.span, "a new object equals no other, so the answer is always the same".to_owned());
            }
        }
        if matches!(b.operator, B::In | B::Instanceof)
            && let Expression::UnaryExpression(u) = &b.left
            && u.operator == UnaryOperator::LogicalNot
        {
            self.add("no-unsafe-negation", b.span, format!("`!` counts for `{}` only; write `!(.. {} ..)`", self.text(u.argument.span()), b.operator.as_str()));
        }
        // `a.length < 0`
        let zero = matches!(&b.right, Expression::NumericLiteral(n) if n.value == 0.0);
        if let Expression::StaticMemberExpression(m) = &b.left
            && zero
            && matches!(m.property.name.as_str(), "length" | "size")
            && matches!(b.operator, B::LessThan | B::GreaterEqualThan)
            && !m.optional
        {
            let answer = b.operator == B::GreaterEqualThan;
            self.texts.push(m.object.span());
            self.add("no-collection-size-mischeck", b.span, format!("a {} is never below 0, so this is always {answer}", m.property.name));
        }
        walk::walk_binary_expression(self, b);
    }

    fn visit_conditional_expression(&mut self, c: &ConditionalExpression<'a>) {
        if same(&c.consequent, &c.alternate) {
            self.add("no-all-duplicated-branches", c.span, format!("both branches are `{}`", self.text(c.consequent.span())));
        }
        walk::walk_conditional_expression(self, c);
    }

    fn visit_object_expression(&mut self, o: &ObjectExpression<'a>) {
        if self.js {
            self.keys(o);
        }
        walk::walk_object_expression(self, o);
    }

    fn visit_class_body(&mut self, b: &ClassBody<'a>) {
        let mut seen: HashSet<(String, bool, u8)> = HashSet::new();
        for m in b.body.iter().filter(|_| self.js) {
            let (key, is_static, kind) = match m {
                ClassElement::MethodDefinition(m) => (&m.key, m.r#static, match m.kind {
                    MethodDefinitionKind::Get => 1,
                    MethodDefinitionKind::Set => 2,
                    _ => 0,
                }),
                _ => continue,
            };
            let Some(name) = name_of(key) else { continue };
            if !seen.insert((name.clone(), is_static, kind)) {
                self.found.push(("no-dupe-class-members", key.span(), format!("this class has a `{name}` already, and the last one wins")));
            }
        }
        walk::walk_class_body(self, b);
    }

    fn visit_new_expression(&mut self, n: &NewExpression<'a>) {
        if matches!(&n.callee, Expression::Identifier(i) if i.name == "Promise") {
            let is_async = match n.arguments.first() {
                Some(Argument::ArrowFunctionExpression(f)) => f.r#async.then_some(f.span),
                Some(Argument::FunctionExpression(f)) => f.r#async.then_some(f.span),
                _ => None,
            };
            if let Some(at) = is_async {
                let at = Span::new(at.start, at.start + 5);
                self.add("no-async-promise-executor", at, "an error in this async function rejects nothing: the promise then never ends".to_owned());
            }
        }
        if self.js && may_be_missing(&n.callee) {
            self.add("no-unsafe-optional-chaining", n.callee.span(), "`?.` can give `undefined` here, which `new` can't call".to_owned());
        }
        walk::walk_new_expression(self, n);
    }

    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        const ALWAYS: [&str; 11] = ["filter", "some", "every", "find", "findIndex", "findLast", "findLastIndex", "reduce", "reduceRight", "flatMap", "toSorted"];
        let unused = self.unused.take() == Some(c.span);
        if let Expression::StaticMemberExpression(m) = &c.callee {
            let name = m.property.name.as_str();
            // It waits for what comes, and takes nothing.
            if matches!(&m.object, Expression::Identifier(o) if o.name == "Promise") {
                self.unused = c.arguments.first().map(GetSpan::span);
            }
            let body = match c.arguments.first() {
                Some(Argument::ArrowFunctionExpression(f)) if !f.r#async => match &f.body {
                    ArrowFunctionBody::FunctionBody(b) => Some((b, f.params.span)),
                    _ => None,
                },
                Some(Argument::FunctionExpression(f)) if !f.r#async && !f.generator => f.body.as_ref().map(|b| (b, f.params.span)),
                _ => None,
            };
            if let Some((body, at)) = body
                && (ALWAYS.contains(&name) || matches!(name, "map" | "sort") && !unused)
                && !(unused && matches!(name, "filter" | "flatMap"))
                && returns_nothing(body)
            {
                self.add("array-callback-return", at, format!("this callback of `{name}` returns nothing"));
            }
            if self.js && matches!(name, "indexOf" | "lastIndexOf") && c.arguments.first().and_then(|a| a.as_expression()).is_some_and(is_nan) {
                self.add("use-isnan", c.span, format!("`{name}` never finds NaN; `includes` does"));
            }
        }
        if self.js && !c.optional && matches!(&c.callee, Expression::ParenthesizedExpression(p) if may_be_missing(&p.expression)) {
            self.add("no-unsafe-optional-chaining", c.callee.span(), "`?.` can give `undefined` here, which can't be called".to_owned());
        }
        walk::walk_call_expression(self, c);
    }

    fn visit_member_expression(&mut self, m: &MemberExpression<'a>) {
        if self.js && !m.optional() && matches!(m.object(), Expression::ParenthesizedExpression(p) if may_be_missing(&p.expression)) {
            self.add("no-unsafe-optional-chaining", m.object().span(), "`?.` can give `undefined` here, which has no members".to_owned());
        }
        walk::walk_member_expression(self, m);
    }

    fn visit_array_expression(&mut self, a: &ArrayExpression<'a>) {
        for e in &a.elements {
            if let ArrayExpressionElement::SpreadElement(s) = e
                && self.js
                && may_be_missing(&s.argument)
            {
                self.add("no-unsafe-optional-chaining", s.span, "`?.` can give `undefined` here, which can't be spread in an array".to_owned());
            }
        }
        walk::walk_array_expression(self, a);
    }

    fn visit_variable_declarator(&mut self, d: &VariableDeclarator<'a>) {
        if self.js
            && matches!(d.id, BindingPattern::ObjectPattern(_) | BindingPattern::ArrayPattern(_))
            && let Some(init) = d.init.as_ref().filter(|i| may_be_missing(i))
        {
            self.add("no-unsafe-optional-chaining", init.span(), "`?.` can give `undefined` here, which can't be taken apart".to_owned());
        }
        walk::walk_variable_declarator(self, d);
    }

    fn visit_reg_exp_literal(&mut self, r: &RegExpLiteral<'a>) {
        let text = r.regex.pattern.text.as_str();
        let empty = text.match_indices("[]").any(|(i, _)| {
            let before = &text[..i];
            let escaped = before.len() - before.trim_end_matches('\\').len();
            // Not within another class, as in `[[]]`.
            let open = before.rfind('[').is_some_and(|o| !before[o..].contains(']') && !before[..o].ends_with('\\'));
            escaped.is_multiple_of(2) && !open
        });
        if empty && !r.regex.flags.contains(RegExpFlags::V) {
            self.add("no-empty-character-class", r.span, "`[]` in it matches nothing".to_owned());
        }
    }
}
