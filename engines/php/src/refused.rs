//! Code that PHP refuses to compile and that neither the parser nor Mago's semantics checker reports:
//! values that can't be written to, comparisons in a row, what a constant may not hold.

use std::collections::HashSet;

use mago_php_version::PHPVersion;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::walker::MutWalker;

const TEMPORARY: &str = "Cannot use temporary expression in write context";
const NULLSAFE: &str = "Can't use nullsafe operator in write context";
const NOT_CONSTANT: &str = "Constant expression contains invalid operations";
const SUPERGLOBALS: [&[u8]; 9] = [b"$GLOBALS", b"$_SERVER", b"$_GET", b"$_POST", b"$_FILES", b"$_COOKIE", b"$_SESSION", b"$_REQUEST", b"$_ENV"];

pub fn check<'arena>(program: &Program<'arena>) -> Vec<(Span, String)> {
    let mut r = Refused { found: Vec::new(), written: HashSet::new(), taken_apart: HashSet::new(), functions: vec![Body::default()] };
    r.declared(program.statements.iter());
    r.walk_program(program, &mut ());
    r.found
}

/// One function body, or the top level of the file.
#[derive(Default)]
struct Body {
    labels: HashSet<Vec<u8>>,
    returns_reference: bool,
}

struct Refused {
    found: Vec<(Span, String)>,
    /// `$a[]` that something is written to.
    written: HashSet<Span>,
    /// Arrays that are the target of an assignment.
    taken_apart: HashSet<Span>,
    functions: Vec<Body>,
}

/// Whether anything in a chain of accesses and calls is `?->`.
fn is_nullsafe(e: &Expression<'_>) -> bool {
    match e {
        Expression::Access(Access::NullSafeProperty(_)) | Expression::Call(Call::NullSafeMethod(_)) => true,
        Expression::Access(Access::Property(p)) => is_nullsafe(p.object),
        Expression::Access(Access::StaticProperty(p)) => is_nullsafe(p.class),
        Expression::Call(Call::Method(c)) => is_nullsafe(c.object),
        Expression::Call(Call::StaticMethod(c)) => is_nullsafe(c.class),
        Expression::ArrayAccess(a) => is_nullsafe(a.array),
        Expression::ArrayAppend(a) => is_nullsafe(a.array),
        _ => false,
    }
}

/// Which comparisons can't follow each other.
fn comparison(o: &BinaryOperator<'_>) -> u8 {
    match o {
        BinaryOperator::Equal(_) | BinaryOperator::NotEqual(_) | BinaryOperator::Identical(_) | BinaryOperator::NotIdentical(_) | BinaryOperator::AngledNotEqual(_) | BinaryOperator::Spaceship(_) => 1,
        BinaryOperator::LessThan(_) | BinaryOperator::LessThanOrEqual(_) | BinaryOperator::GreaterThan(_) | BinaryOperator::GreaterThanOrEqual(_) => 2,
        _ => 0,
    }
}

/// What `instanceof` takes without parentheses.
fn names_class(e: &Expression<'_>) -> bool {
    match e {
        Expression::Variable(_) => true,
        Expression::ArrayAccess(a) => names_class(a.array),
        Expression::Access(Access::Property(p)) => names_class(p.object),
        Expression::Access(Access::NullSafeProperty(p)) => names_class(p.object),
        Expression::Access(Access::StaticProperty(p)) => names_class(p.class) || is_name(p.class),
        Expression::Parenthesized(_) => true,
        _ => is_name(e),
    }
}

fn is_name(e: &Expression<'_>) -> bool {
    matches!(e, Expression::Identifier(_) | Expression::Self_(_) | Expression::Static(_) | Expression::Parent(_) | Expression::ConstantAccess(_))
}

/// `&$a` as `$a`.
fn referred<'x, 'arena>(e: &'x Expression<'arena>) -> Option<&'x Expression<'arena>> {
    match e {
        Expression::UnaryPrefix(UnaryPrefix { operator: UnaryPrefixOperator::Reference(_), operand }) => Some(operand),
        _ => None,
    }
}

fn elements<'x, 'arena>(e: &'x Expression<'arena>) -> Option<&'x TokenSeparatedSequence<'arena, ArrayElement<'arena>>> {
    match e {
        Expression::Array(a) => Some(&a.elements),
        Expression::LegacyArray(a) => Some(&a.elements),
        Expression::List(a) => Some(&a.elements),
        _ => None,
    }
}

impl Refused {
    fn report(&mut self, at: &impl HasSpan, message: impl Into<String>) {
        self.found.push((at.span(), message.into()));
    }

    /// Something that gets a new value.
    fn target(&mut self, e: &Expression<'_>) {
        if is_nullsafe(e) {
            self.report(e, NULLSAFE);
            return;
        }
        match e {
            Expression::Variable(_) | Expression::Access(Access::StaticProperty(_)) => {}
            Expression::Access(Access::Property(p)) => self.changed(p.object),
            Expression::ArrayAccess(a) => self.changed(a.array),
            Expression::ArrayAppend(a) => {
                self.written.insert(a.span());
                self.changed(a.array);
            }
            Expression::Call(Call::Function(_)) => self.report(e, "Can't use function return value in write context"),
            Expression::Call(_) => self.report(e, "Can't use method return value in write context"),
            _ => self.report(e, "Assignments can only happen to writable values"),
        }
    }

    /// Something that gets a new value inside.
    fn changed(&mut self, e: &Expression<'_>) {
        match e {
            Expression::Variable(_) | Expression::Access(Access::StaticProperty(_)) | Expression::Call(_) => {}
            Expression::Access(Access::Property(p)) => self.changed(p.object),
            Expression::ArrayAccess(a) => self.changed(a.array),
            Expression::ArrayAppend(a) => {
                self.written.insert(a.span());
                self.changed(a.array);
            }
            Expression::Parenthesized(p) => self.changed(p.expression),
            _ => self.report(e, TEMPORARY),
        }
    }

    /// The left side of `=`, and what `foreach` fills.
    fn assigned(&mut self, e: &Expression<'_>) {
        let e = referred(e).unwrap_or(e);
        let Some(all) = elements(e) else {
            self.target(e);
            return;
        };
        self.taken_apart.insert(e.span());
        for e in all.iter() {
            match e {
                ArrayElement::KeyValue(kv) => self.assigned(kv.value),
                ArrayElement::Value(v) => self.assigned(v.value),
                ArrayElement::Variadic(v) => self.report(v, "Spread operator is not supported in assignments"),
                ArrayElement::Missing(_) => {}
            }
        }
    }

    /// `$a[]` where a reference is taken, or may be.
    fn appended(&mut self, e: &Expression<'_>) {
        match e {
            Expression::ArrayAppend(a) => {
                self.written.insert(a.span());
                self.appended(a.array);
            }
            Expression::ArrayAccess(a) => self.appended(a.array),
            Expression::Access(Access::Property(p)) => self.appended(p.object),
            _ => {}
        }
    }

    fn entries(&mut self, at: &impl HasSpan, all: &TokenSeparatedSequence<'_, ArrayElement<'_>>) {
        if self.taken_apart.contains(&at.span()) {
            return;
        }
        for e in all.iter() {
            let value = match e {
                ArrayElement::KeyValue(kv) => kv.value,
                ArrayElement::Value(v) => v.value,
                ArrayElement::Missing(m) => {
                    self.report(m, "Cannot use empty array elements in arrays");
                    continue;
                }
                ArrayElement::Variadic(_) => continue,
            };
            // `[&$a[]]` reads, says PHP, which is told where the walk gets there.
            if let Some(v) = referred(value).filter(|v| !matches!(v, Expression::ArrayAppend(_))) {
                self.target(v);
            }
        }
    }

    fn constant(&mut self, e: &Expression<'_>) {
        // What only newer versions allow is told by what the project's version is.
        if !e.is_constant(&PHPVersion::PHP86, true) {
            self.report(e, NOT_CONSTANT);
        }
    }

    fn arguments(&mut self, all: &ArgumentList<'_>) {
        for a in all.arguments.iter() {
            self.appended(a.value());
        }
    }

    /// Functions with one name in one file.
    fn declared<'x, 'arena: 'x>(&mut self, all: impl Iterator<Item = &'x Statement<'arena>>) {
        let mut names = HashSet::new();
        for s in all {
            match s {
                Statement::Function(f) if !names.insert(f.name.value.to_ascii_lowercase()) => {
                    self.report(&f.name, format!("Cannot redeclare function {}()", String::from_utf8_lossy(f.name.value)));
                }
                Statement::Namespace(n) => self.declared(n.statements().iter()),
                _ => {}
            }
        }
    }

    fn enter(&mut self, returns_reference: bool) {
        self.functions.push(Body { returns_reference, ..Body::default() });
    }

    fn leave(&mut self) {
        self.functions.pop();
    }
}

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Refused {
    fn walk_in_function(&mut self, f: &'ast Function<'arena>, _: &mut ()) {
        self.enter(f.ampersand.is_some());
    }
    fn walk_out_function(&mut self, _: &'ast Function<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_in_method(&mut self, m: &'ast Method<'arena>, _: &mut ()) {
        self.enter(m.ampersand.is_some());
    }
    fn walk_out_method(&mut self, _: &'ast Method<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_in_property_hook(&mut self, h: &'ast PropertyHook<'arena>, _: &mut ()) {
        self.enter(h.ampersand.is_some());
    }
    fn walk_out_property_hook(&mut self, _: &'ast PropertyHook<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_in_arrow_function(&mut self, f: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.enter(f.ampersand.is_some());
        if f.ampersand.is_some() {
            self.appended(f.expression);
        }
    }
    fn walk_out_arrow_function(&mut self, _: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.leave();
    }

    fn walk_in_closure(&mut self, f: &'ast Closure<'arena>, _: &mut ()) {
        if let Some(u) = &f.use_clause {
            let mut seen = HashSet::new();
            for v in u.variables.iter().map(|v| &v.variable) {
                let shown = String::from_utf8_lossy(v.name);
                if SUPERGLOBALS.contains(&v.name) {
                    self.report(v, "Cannot use auto-global as lexical variable");
                } else if f.parameter_list.parameters.iter().any(|p| p.variable.name == v.name) {
                    self.report(v, format!("Cannot use lexical variable {shown} as a parameter name"));
                } else if !seen.insert(v.name) {
                    self.report(v, format!("Cannot use variable {shown} twice"));
                }
            }
        }
        self.enter(f.ampersand.is_some());
    }
    fn walk_out_closure(&mut self, _: &'ast Closure<'arena>, _: &mut ()) {
        self.leave();
    }

    fn walk_in_yield(&mut self, y: &'ast Yield<'arena>, _: &mut ()) {
        if self.functions.len() == 1 {
            self.report(y, "The 'yield' expression can only be used inside a function");
        }
        match y {
            Yield::Value(v) => v.value.iter().for_each(|v| self.appended(v)),
            Yield::Pair(p) => self.appended(p.value),
            Yield::From(_) => {}
        }
    }

    fn walk_in_return(&mut self, r: &'ast Return<'arena>, _: &mut ()) {
        if let Some(v) = r.value
            && self.functions.last().is_some_and(|f| f.returns_reference)
        {
            self.appended(v);
        }
    }

    fn walk_in_label(&mut self, l: &'ast Label<'arena>, _: &mut ()) {
        if let Some(f) = self.functions.last_mut()
            && !f.labels.insert(l.name.value.to_vec())
        {
            self.report(l, format!("Label '{}' already defined", String::from_utf8_lossy(l.name.value)));
        }
    }

    fn walk_in_binary(&mut self, b: &'ast Binary<'arena>, _: &mut ()) {
        let own = comparison(&b.operator);
        for side in [b.lhs, b.rhs] {
            if let Expression::Binary(other) = side
                && own != 0
                && comparison(&other.operator) == own
            {
                self.report(b, "Comparisons can't follow each other without parentheses");
            }
        }
        if matches!(b.operator, BinaryOperator::Instanceof(_)) && !names_class(b.rhs) {
            self.report(b.rhs, "'instanceof' takes a class name or a variable; put anything else in parentheses");
        }
    }

    fn walk_in_assignment(&mut self, a: &'ast Assignment<'arena>, _: &mut ()) {
        match (&a.operator, a.lhs) {
            (AssignmentOperator::Assign(_), _) => self.assigned(a.lhs),
            (AssignmentOperator::Coalesce(_), Expression::ArrayAppend(_)) => {}
            _ => self.target(a.lhs),
        }
        if let Some(from) = referred(a.rhs) {
            self.appended(from);
            if is_nullsafe(from) {
                self.report(from, "Cannot take reference of a nullsafe chain");
            } else if !matches!(from, Expression::Variable(_) | Expression::Call(_) | Expression::Access(_) | Expression::ArrayAccess(_) | Expression::ArrayAppend(_)) {
                self.report(from, "Only variables, elements, properties and calls can be taken by reference");
            }
        }
    }

    fn walk_in_unary_prefix(&mut self, u: &'ast UnaryPrefix<'arena>, _: &mut ()) {
        if matches!(u.operator, UnaryPrefixOperator::PreIncrement(_) | UnaryPrefixOperator::PreDecrement(_)) {
            self.target(u.operand);
        }
    }
    fn walk_in_unary_postfix(&mut self, u: &'ast UnaryPostfix<'arena>, _: &mut ()) {
        self.target(u.operand);
    }

    fn walk_in_unset(&mut self, u: &'ast Unset<'arena>, _: &mut ()) {
        for v in u.values.iter() {
            let before = self.written.len();
            self.target(v);
            if self.written.len() > before {
                self.report(*v, "Cannot use [] for unsetting");
            }
        }
    }

    fn walk_in_construct(&mut self, c: &'ast Construct<'arena>, _: &mut ()) {
        let Construct::Isset(i) = c else { return };
        for v in i.values.iter() {
            // PHP takes `isset(($a))` too.
            let mut inner = *v;
            while let Expression::Parenthesized(p) = inner {
                inner = p.expression;
            }
            let is_variable = matches!(
                inner,
                Expression::Variable(_)
                    | Expression::ArrayAccess(_)
                    | Expression::ArrayAppend(_)
                    | Expression::Access(Access::Property(_) | Access::NullSafeProperty(_) | Access::StaticProperty(_))
            );
            if !is_variable {
                self.report(*v, "Cannot use isset() on the result of an expression (you can use \"null !== expression\" instead)");
            }
        }
    }

    fn walk_in_foreach(&mut self, f: &'ast Foreach<'arena>, _: &mut ()) {
        let (key, value) = match &f.target {
            ForeachTarget::Value(v) => (None, v.value),
            ForeachTarget::KeyValue(kv) => (Some(kv.key), kv.value),
        };
        self.assigned(value);
        if referred(value).is_some() {
            self.appended(f.expression);
        }
        if let Some(k) = key {
            if elements(k).is_some() {
                self.report(k, "Cannot use list as key element");
            } else {
                self.assigned(k);
            }
        }
    }

    fn walk_in_array(&mut self, a: &'ast Array<'arena>, _: &mut ()) {
        self.entries(a, &a.elements);
    }
    fn walk_in_legacy_array(&mut self, a: &'ast LegacyArray<'arena>, _: &mut ()) {
        self.entries(a, &a.elements);
    }

    fn walk_in_array_append(&mut self, a: &'ast ArrayAppend<'arena>, _: &mut ()) {
        if !self.written.contains(&a.span()) {
            self.report(a, "Cannot use [] for reading");
        }
    }

    fn walk_in_argument_list(&mut self, a: &'ast ArgumentList<'arena>, _: &mut ()) {
        self.arguments(a);
    }

    fn walk_in_function_like_parameter(&mut self, p: &'ast FunctionLikeParameter<'arena>, _: &mut ()) {
        if let Some(d) = &p.default_value {
            self.constant(d.value);
        }
    }
    fn walk_in_enum_case_backed_item(&mut self, c: &'ast EnumCaseBackedItem<'arena>, _: &mut ()) {
        self.constant(c.value);
    }

    fn walk_in_class(&mut self, c: &'ast Class<'arena>, _: &mut ()) {
        let all = c.modifiers.iter().any(|m| matches!(m, Modifier::Readonly(_)));
        for m in c.members.iter() {
            let ClassLikeMember::Property(Property::Plain(p)) = m else { continue };
            if !all && !p.modifiers.iter().any(|m| matches!(m, Modifier::Readonly(_))) {
                continue;
            }
            for i in p.items.iter() {
                if let PropertyItem::Concrete(c) = i {
                    self.report(c.value, format!("Readonly property {} cannot have a default value", String::from_utf8_lossy(c.variable.name)));
                }
            }
        }
    }
}
