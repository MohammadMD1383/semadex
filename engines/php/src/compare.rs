//! Comparisons whose result the declared types settle: `===` between types that have nothing in
//! common, and tests for a null that can't come.
//!
//! Only what PHP enforces counts: declared parameter, return and property types, literals and
//! operators. A variable has the type of everything that its function assigns to it, wherever
//! that is, so the order in which code runs doesn't matter.

use mago_names::ResolvedNames;
use mago_span::{HasPosition, HasSpan, Span};
use mago_syntax::cst::*;
use phpantom_lsp::Backend;
use phpantom_lsp::types::ClassLikeKind;
use tower_lsp_server::gen_lsp_types::DiagnosticSeverity as Severity;

use crate::bugs::{Bug, bare, text_of};

const NULL: u16 = 1;
const TRUE: u16 = 2;
const FALSE: u16 = 4;
const INT: u16 = 8;
const FLOAT: u16 = 16;
const STRING: u16 = 32;
const ARRAY: u16 = 64;
const OBJECT: u16 = 128;
const BOOL: u16 = TRUE | FALSE;

/// What a value can be.
#[derive(Clone, Default, PartialEq, Debug)]
struct Kinds {
    of: u16,
    /// The one class of an object, if it is known.
    class: Option<String>,
}

impl Kinds {
    fn only(of: u16) -> Self {
        Self { of, class: None }
    }

    fn object(class: Option<String>) -> Self {
        Self { of: OBJECT, class }
    }

    fn or(self, other: Self) -> Self {
        let class = match (self.of & OBJECT != 0, other.of & OBJECT != 0) {
            (true, true) if self.class == other.class => self.class,
            (true, false) => self.class,
            (false, true) => other.class,
            _ => None,
        };
        Self { of: self.of | other.of, class }
    }

    fn without(mut self, kinds: u16) -> Self {
        self.of &= !kinds;
        self
    }

    fn shown(&self) -> String {
        let mut out = Vec::new();
        if self.of & OBJECT != 0 {
            out.push(self.class.as_deref().map_or("object", |c| c.rsplit('\\').next().unwrap_or(c)));
        }
        let bool = if self.of & BOOL == BOOL { "bool" } else if self.of & TRUE != 0 { "true" } else { "false" };
        for (kind, name) in [(STRING, "string"), (INT, "int"), (FLOAT, "float"), (ARRAY, "array"), (BOOL, bool), (NULL, "null")] {
            if self.of & kind != 0 {
                out.push(name);
            }
        }
        out.join("|")
    }
}

/// A place that gives a variable another value.
struct Write<'ast, 'arena> {
    at: u32,
    /// `None` when it isn't known which.
    value: Option<&'ast Expression<'arena>>,
    /// The part of the function after which it has happened.
    inside: Span,
}

/// `$name` handed to something that may take it by reference.
struct Lent<'ast, 'arena> {
    to: Node<'ast, 'arena>,
    index: usize,
    named: bool,
}

/// What a function does with one variable.
#[derive(Default)]
struct Local<'ast, 'arena> {
    parameter: Option<Kinds>,
    writes: Vec<Write<'ast, 'arena>>,
    lent: Vec<Lent<'ast, 'arena>>,
}

#[derive(Default)]
struct Body<'ast, 'arena> {
    locals: std::collections::HashMap<&'arena [u8], Local<'ast, 'arena>>,
    /// Something can change variables without naming them.
    wild: bool,
}

#[derive(Clone, Default)]
struct Class {
    name: Option<String>,
    parent: Option<String>,
    /// The methods of a trait can be replaced by any others.
    is_trait: bool,
}

struct Comparer<'a, 'ast, 'arena> {
    b: &'a Backend,
    text: &'a str,
    names: &'a ResolvedNames<'arena>,
    found: Vec<Bug>,
    namespace: String,
    classes: Vec<Class>,
    bodies: Vec<Body<'ast, 'arena>>,
}

pub fn check<'arena>(b: &Backend, text: &str, program: &Program<'arena>, names: &ResolvedNames<'arena>) -> Vec<Bug> {
    // Files without any of these have nothing to compare.
    if !["===", "!==", "??", "?->", "is_null"].iter().any(|w| text.contains(w)) {
        return Vec::new();
    }
    let top = Body { wild: true, ..Body::default() };
    let mut c = Comparer { b, text, names, found: Vec::new(), namespace: String::new(), classes: Vec::new(), bodies: vec![top] };
    c.visit(Node::Program(program));
    c.found
}

impl<'ast, 'arena> Comparer<'_, 'ast, 'arena> {
    fn visit(&mut self, node: Node<'ast, 'arena>) {
        match node {
            Node::Namespace(n) => self.namespace = n.name.as_ref().map(|n| text_of(n.value()).into_owned()).unwrap_or_default(),
            Node::Class(c) => return self.class(node, Some(c.name.value), c.extends.as_ref(), false),
            Node::AnonymousClass(c) => {
                // Its arguments are not inside it, but they are rarely more than names.
                return self.class(node, None, c.extends.as_ref(), false);
            }
            Node::Trait(t) => return self.class(node, Some(t.name.value), None, true),
            Node::Interface(i) => return self.class(node, Some(i.name.value), None, false),
            Node::Enum(e) => return self.class(node, Some(e.name.value), None, false),
            Node::Function(f) => return self.function(node, &f.parameter_list),
            Node::Method(m) => return self.function(node, &m.parameter_list),
            Node::Closure(c) => return self.function(node, &c.parameter_list),
            Node::ArrowFunction(f) => return self.function(node, &f.parameter_list),
            Node::PropertyHook(_) => {
                self.bodies.push(Body { wild: true, ..Body::default() });
                node.visit_children(|c| self.visit(c));
                self.bodies.pop();
                return;
            }
            Node::Binary(b) => self.binary(b),
            Node::NullSafeMethodCall(c) => self.null_safe(c.object, c.question_mark_arrow),
            Node::NullSafePropertyAccess(p) => self.null_safe(p.object, p.question_mark_arrow),
            Node::FunctionCall(c) => self.is_null(c),
            _ => {}
        }
        node.visit_children(|c| self.visit(c));
    }

    fn class(&mut self, node: Node<'ast, 'arena>, name: Option<&[u8]>, extends: Option<&Extends<'arena>>, is_trait: bool) {
        let name = name.map(|n| if self.namespace.is_empty() { text_of(n).into_owned() } else { format!("{}\\{}", self.namespace, text_of(n)) });
        let parent = extends.and_then(|e| e.types.iter().next()).map(|p| self.full(p));
        self.classes.push(Class { name, parent, is_trait });
        node.visit_children(|c| self.visit(c));
        self.classes.pop();
    }

    fn function(&mut self, node: Node<'ast, 'arena>, parameters: &'ast FunctionLikeParameterList<'arena>) {
        let mut body = Body::default();
        for p in parameters.parameters.iter() {
            let mut kinds = p.hint.as_ref().and_then(|h| self.hint(h));
            if p.default_value.as_ref().is_some_and(|d| matches!(bare(d.value), Expression::Literal(Literal::Null(_)))) {
                kinds = kinds.map(|k| k.or(Kinds::only(NULL)));
            }
            if p.ellipsis.is_some() {
                kinds = Some(Kinds::only(ARRAY));
            }
            let local = body.locals.entry(p.variable.name).or_default();
            if p.ampersand.is_some() || kinds.is_none() {
                local.writes.push(Write { at: 0, value: None, inside: node.span() });
            }
            local.parameter = kinds;
        }
        let arrow = matches!(node, Node::ArrowFunction(_));
        let captured: Vec<&[u8]> = match node {
            Node::Closure(c) => c.use_clause.iter().flat_map(|u| u.variables.iter()).map(|v| v.variable.name).collect(),
            _ => Vec::new(),
        };
        for name in captured {
            unknown(&mut body, name, node.span());
        }
        node.visit_children(|c| {
            if !matches!(c, Node::FunctionLikeParameterList(_)) {
                gather(c, node.span(), &mut body);
            }
        });
        // Its other variables are those around it.
        body.wild |= arrow && body.locals.values().any(|l| !l.writes.is_empty());
        self.bodies.push(body);
        node.visit_children(|c| self.visit(c));
        self.bodies.pop();
    }

    fn full(&self, id: &Identifier<'arena>) -> String {
        let name = self.names.resolve(&id.position()).map_or_else(|| text_of(id.value()), |n| text_of(n));
        name.trim_start_matches('\\').to_owned()
    }

    fn current(&self) -> Class {
        self.classes.last().cloned().unwrap_or_default()
    }

    fn hint(&self, h: &Hint<'arena>) -> Option<Kinds> {
        Some(match h {
            Hint::Identifier(id) => Kinds::object(Some(self.full(id))),
            Hint::Parenthesized(p) => self.hint(p.hint)?,
            Hint::Nullable(n) => self.hint(n.hint)?.or(Kinds::only(NULL)),
            Hint::Union(u) => self.hint(u.left)?.or(self.hint(u.right)?),
            Hint::Intersection(_) | Hint::Object(_) => Kinds::object(None),
            Hint::Self_(_) | Hint::Static(_) => Kinds::object(self.current().name),
            Hint::Parent(_) => Kinds::object(self.current().parent),
            Hint::Null(_) | Hint::Void(_) => Kinds::only(NULL),
            Hint::True(_) => Kinds::only(TRUE),
            Hint::False(_) => Kinds::only(FALSE),
            Hint::Bool(_) => Kinds::only(BOOL),
            Hint::Integer(_) => Kinds::only(INT),
            Hint::Float(_) => Kinds::only(FLOAT),
            Hint::String(_) => Kinds::only(STRING),
            Hint::Array(_) => Kinds::only(ARRAY),
            Hint::Callable(_) => Kinds::only(STRING | ARRAY | OBJECT),
            Hint::Iterable(_) => Kinds::only(ARRAY | OBJECT),
            Hint::Never(_) => Kinds::default(),
            Hint::Mixed(_) => return None,
        })
    }

    /// A declared type as PHPantom writes it. `own` is the class that `self` and `static` stand for.
    fn declared(&self, t: &str, own: Option<&str>) -> Option<Kinds> {
        let mut out = Kinds::default();
        let (t, nullable) = t.strip_prefix('?').map_or((t, false), |t| (t, true));
        if nullable {
            out.of |= NULL;
        }
        if t.contains(['&', '<', '{', '(']) {
            return None;
        }
        for part in t.split('|') {
            out = out.or(match part.to_ascii_lowercase().as_str() {
                "null" | "void" => Kinds::only(NULL),
                "true" => Kinds::only(TRUE),
                "false" => Kinds::only(FALSE),
                "bool" => Kinds::only(BOOL),
                "int" => Kinds::only(INT),
                "float" => Kinds::only(FLOAT),
                "string" => Kinds::only(STRING),
                "array" => Kinds::only(ARRAY),
                "iterable" => Kinds::only(ARRAY | OBJECT),
                "callable" => Kinds::only(STRING | ARRAY | OBJECT),
                "object" | "parent" => Kinds::object(None),
                "self" | "static" => Kinds::object(own.map(str::to_owned)),
                "never" => Kinds::default(),
                "mixed" | "resource" | "" => return None,
                _ => Kinds::object(Some(part.trim_start_matches('\\').to_owned())),
            });
        }
        Some(out)
    }

    fn kinds(&self, e: &'ast Expression<'arena>, depth: usize) -> Option<Kinds> {
        if depth > 12 {
            return None;
        }
        let of = |e: &'ast Expression<'arena>| self.kinds(e, depth + 1);
        Some(match e {
            Expression::Parenthesized(p) => of(p.expression)?,
            Expression::Literal(l) => Kinds::only(match l {
                Literal::String(_) => STRING,
                // One too big for an int is a float.
                Literal::Integer(i) => i.value.filter(|v| i64::try_from(*v).is_ok()).map(|_| INT)?,
                Literal::Float(_) => FLOAT,
                Literal::True(_) => TRUE,
                Literal::False(_) => FALSE,
                Literal::Null(_) => NULL,
            }),
            Expression::CompositeString(CompositeString::Interpolated(_) | CompositeString::Document(_)) => Kinds::only(STRING),
            Expression::Array(_) | Expression::LegacyArray(_) => Kinds::only(ARRAY),
            Expression::Closure(_) | Expression::ArrowFunction(_) | Expression::PartialApplication(_) => Kinds::object(Some("Closure".into())),
            Expression::AnonymousClass(_) => Kinds::object(None),
            Expression::Instantiation(i) => Kinds::object(self.named(i.class)),
            Expression::Clone(c) => of(c.object)?,
            Expression::Throw(_) => Kinds::default(),
            Expression::Construct(Construct::Isset(_) | Construct::Empty(_)) => Kinds::only(BOOL),
            Expression::Assignment(a) if matches!(a.operator, AssignmentOperator::Assign(_)) => of(a.rhs)?,
            Expression::Conditional(c) => match c.then {
                Some(then) => of(then)?.or(of(c.r#else)?),
                None => of(c.condition)?.without(NULL | FALSE).or(of(c.r#else)?),
            },
            Expression::UnaryPrefix(u) => match u.operator {
                UnaryPrefixOperator::ErrorControl(_) => of(u.operand)?,
                UnaryPrefixOperator::Not(_) | UnaryPrefixOperator::BoolCast(..) | UnaryPrefixOperator::BooleanCast(..) => Kinds::only(BOOL),
                UnaryPrefixOperator::StringCast(..) | UnaryPrefixOperator::BinaryCast(..) => Kinds::only(STRING),
                UnaryPrefixOperator::IntCast(..) | UnaryPrefixOperator::IntegerCast(..) => Kinds::only(INT),
                UnaryPrefixOperator::FloatCast(..) | UnaryPrefixOperator::DoubleCast(..) | UnaryPrefixOperator::RealCast(..) => Kinds::only(FLOAT),
                UnaryPrefixOperator::ArrayCast(..) => Kinds::only(ARRAY),
                UnaryPrefixOperator::ObjectCast(..) => Kinds::object(None),
                UnaryPrefixOperator::Negation(_) | UnaryPrefixOperator::Plus(_) => match of(u.operand) {
                    Some(k) if k.of == INT => Kinds::only(INT | FLOAT),
                    Some(k) if k.of == FLOAT => k,
                    _ => Kinds::only(INT | FLOAT | OBJECT),
                },
                _ => return None,
            },
            Expression::Binary(b) => self.result(b, depth)?,
            Expression::Variable(Variable::Direct(v)) => self.variable(v, depth)?,
            Expression::Call(c) => self.returned(c, depth)?,
            Expression::Access(Access::Property(p)) => {
                let object = self.receiver(p.object, depth)?;
                self.property(&object, selector(&p.property)?)?
            }
            _ => return None,
        })
    }

    fn result(&self, b: &'ast Binary<'arena>, depth: usize) -> Option<Kinds> {
        use BinaryOperator as O;
        Some(match b.operator {
            O::NullCoalesce(_) => self.kinds(b.lhs, depth + 1)?.without(NULL).or(self.kinds(b.rhs, depth + 1)?),
            O::StringConcat(_) => Kinds::only(STRING),
            O::Spaceship(_) => Kinds::only(INT),
            // GMP and BCMath give objects.
            O::Modulo(_) | O::LeftShift(_) | O::RightShift(_) => Kinds::only(INT | OBJECT),
            O::Subtraction(_) | O::Multiplication(_) | O::Division(_) | O::Exponentiation(_) => Kinds::only(INT | FLOAT | OBJECT),
            O::Addition(_) => Kinds::only(INT | FLOAT | ARRAY | OBJECT),
            O::BitwiseAnd(_) | O::BitwiseOr(_) | O::BitwiseXor(_) => Kinds::only(INT | STRING | OBJECT),
            _ => Kinds::only(BOOL),
        })
    }

    fn variable(&self, v: &DirectVariable<'arena>, depth: usize) -> Option<Kinds> {
        if v.name == b"$this" {
            let class = self.current();
            return Some(Kinds::object(class.name.filter(|_| !class.is_trait)));
        }
        let body = self.bodies.last().filter(|b| !b.wild)?;
        let local = body.locals.get(v.name)?;
        let mut kinds = Kinds::default();
        match &local.parameter {
            Some(p) => kinds = p.clone(),
            None => {
                // Until something is assigned it is null.
                let first = local.writes.iter().min_by_key(|w| w.at)?;
                let here = v.span.start.offset;
                if first.at > here || first.inside.end.offset < here {
                    kinds.of = NULL;
                }
            }
        }
        for w in &local.writes {
            kinds = kinds.or(self.kinds(w.value?, depth + 1)?);
        }
        if local.lent.iter().any(|l| self.takes_reference(l, depth)) {
            return None;
        }
        Some(kinds)
    }

    /// Whether what gets the variable may change it. Yes, if it isn't known.
    fn takes_reference(&self, lent: &Lent<'ast, 'arena>, depth: usize) -> bool {
        if lent.named {
            return true;
        }
        let reference = |parameters: &[phpantom_lsp::types::ParameterInfo]| {
            let p = parameters.get(lent.index).or_else(|| parameters.last().filter(|p| p.is_variadic));
            p.is_some_and(|p| p.is_reference)
        };
        match lent.to {
            Node::FunctionCall(c) => match self.function_named(c) {
                Some(f) => reference(&f.parameters),
                None => true,
            },
            Node::Instantiation(i) => match self.named(i.class) {
                Some(class) => match self.b.declaring_class(&class, "__construct") {
                    Some(c) => c.get_method_ci("__construct").is_none_or(|m| reference(&m.parameters)),
                    None => self.b.class_named(&class).is_none(),
                },
                None => true,
            },
            Node::MethodCall(c) => self.method_of(self.receiver(c.object, depth), &c.method).is_none_or(|(_, m)| reference(&m.parameters)),
            Node::NullSafeMethodCall(c) => self.method_of(self.receiver(c.object, depth), &c.method).is_none_or(|(_, m)| reference(&m.parameters)),
            Node::StaticMethodCall(c) => self.method_of(self.named(c.class), &c.method).is_none_or(|(_, m)| reference(&m.parameters)),
            _ => true,
        }
    }

    fn function_named(&self, c: &FunctionCall<'arena>) -> Option<phpantom_lsp::FunctionInfo> {
        let Expression::Identifier(id) = c.function else { return None };
        let full = self.full(id);
        let written = text_of(id.value());
        let short = written.trim_start_matches('\\');
        let names = if short.contains('\\') || written.starts_with('\\') { vec![full.as_str()] } else { vec![full.as_str(), short] };
        self.b.find_or_load_function(&names)
    }

    /// The class that an expression names, as in `new A` or `A::b()`.
    fn named(&self, e: &Expression<'arena>) -> Option<String> {
        match e {
            Expression::Identifier(id) => Some(self.full(id)),
            Expression::Self_(_) | Expression::Static(_) => self.current().name.filter(|_| !self.current().is_trait),
            Expression::Parent(_) => self.current().parent,
            _ => None,
        }
    }

    /// The one class of the object that a member is taken from.
    fn receiver(&self, e: &'ast Expression<'arena>, depth: usize) -> Option<String> {
        let kinds = self.kinds(e, depth + 1)?;
        kinds.class.filter(|_| kinds.of & !NULL == OBJECT)
    }

    fn method_of(&self, class: Option<String>, name: &ClassLikeMemberSelector<'arena>) -> Option<(std::sync::Arc<phpantom_lsp::ClassInfo>, std::sync::Arc<phpantom_lsp::types::MethodInfo>)> {
        let name = selector(name)?;
        let class = self.b.declaring_class(&class?, &name)?;
        let method = class.methods.iter().find(|m| m.name.eq_ignore_ascii_case(&name))?.clone();
        Some((class, method))
    }

    fn returned(&self, c: &'ast Call<'arena>, depth: usize) -> Option<Kinds> {
        let of_method = |class: Option<String>, name: &ClassLikeMemberSelector<'arena>| {
            let (declaring, m) = self.method_of(class.clone(), name)?;
            if m.is_virtual || declaring.from_unbundled_extension {
                return None;
            }
            let t = m.native_return_type.as_ref()?.to_string();
            // What `self` is in a trait depends on who uses it.
            let own = if t.contains("static") { class } else { (declaring.kind != ClassLikeKind::Trait).then(|| declaring.fqn().to_string()) };
            self.declared(&t, own.as_deref())
        };
        match c {
            Call::Function(c) => {
                let f = self.function_named(c)?;
                // One that PHP 7 lets give false, where that is no reason to check for it.
                if f.return_type.as_ref().is_some_and(|t| t.is_benevolent()) {
                    return None;
                }
                self.declared(&f.native_return_type.as_ref().filter(|_| !f.from_unbundled_extension)?.to_string(), None)
            }
            Call::Method(c) => of_method(self.receiver(c.object, depth), &c.method),
            Call::NullSafeMethod(c) => Some(of_method(self.receiver(c.object, depth), &c.method)?.or(Kinds::only(NULL))),
            Call::StaticMethod(c) => of_method(self.named(c.class), &c.method),
        }
    }

    fn property(&self, class: &str, name: String) -> Option<Kinds> {
        let mut next = Some(class.to_owned());
        for _ in 0..50 {
            let class = self.b.class_named(&next?)?;
            if let Some(p) = class.properties.iter().find(|p| p.name.trim_start_matches('$') == name) {
                return self.declared(&p.native_type_hint.as_ref()?.to_string(), Some(&class.fqn()));
            }
            // It may come from there.
            if !class.used_traits.is_empty() {
                return None;
            }
            next = class.parent_class.map(|p| p.to_string());
        }
        None
    }

    fn shown(&self, at: &impl HasSpan) -> String {
        let s = at.span();
        let one = self.text.get(s.start.offset as usize..s.end.offset as usize).unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
        match one.char_indices().nth(40) {
            Some((i, _)) => format!("{}…", &one[..i]),
            None => one,
        }
    }

    fn binary(&mut self, b: &'ast Binary<'arena>) {
        let same = match b.operator {
            BinaryOperator::Identical(_) => true,
            BinaryOperator::NotIdentical(_) => false,
            BinaryOperator::NullCoalesce(at) => {
                // A typed property may not have been set yet, and `??` asks for that too.
                if matches!(bare(b.lhs), Expression::Call(_) | Expression::Variable(_))
                    && let Some(k) = self.kinds(b.lhs, 0)
                    && k.of != 0
                    && k.of & NULL == 0
                {
                    let message = format!("{} is never null ({}), so what follows ?? is never used", self.shown(b.lhs), k.shown());
                    self.found.push(Bug { at, code: "needless_null_check", message, severity: Severity::Information });
                }
                return;
            }
            _ => return,
        };
        let (Some(l), Some(r)) = (self.kinds(b.lhs, 0), self.kinds(b.rhs, 0)) else { return };
        if l.of == 0 || r.of == 0 || l.of & r.of != 0 {
            return;
        }
        // Before PHP 8 many functions gave false where they fail now, and nothing says which PHP this is for.
        let any_version = self.b.workspace_root().read().as_ref().is_some_and(|r| !r.join("composer.json").exists());
        if any_version && (l.of == FALSE || r.of == FALSE) {
            return;
        }
        let answer = if same { "false" } else { "true" };
        let literal = |e| matches!(bare(e), Expression::Literal(_));
        let never = |e, k: &Kinds, value| format!("{} is never {} ({}), so this is always {answer}", self.shown(e), self.shown(value), k.shown());
        let message = match (literal(b.lhs), literal(b.rhs)) {
            (false, true) => never(b.lhs, &l, b.rhs),
            (true, false) => never(b.rhs, &r, b.lhs),
            _ => format!("{} is {} and {} is {}, so this is always {answer}", self.shown(b.lhs), l.shown(), self.shown(b.rhs), r.shown()),
        };
        self.found.push(Bug { at: b.span(), code: "never_identical", message, severity: Severity::Warning });
    }

    fn is_null(&mut self, c: &'ast FunctionCall<'arena>) {
        let Expression::Identifier(id) = c.function else { return };
        if !text_of(id.value()).trim_start_matches('\\').eq_ignore_ascii_case("is_null") || c.argument_list.arguments.len() != 1 {
            return;
        }
        let Some(value) = c.argument_list.arguments.iter().next().map(|a| a.value()) else { return };
        if let Some(k) = self.kinds(value, 0)
            && k.of != 0
            && k.of & NULL == 0
        {
            let message = format!("{} is never null ({}), so this is always false", self.shown(value), k.shown());
            self.found.push(Bug { at: c.span(), code: "never_identical", message, severity: Severity::Warning });
        }
    }

    fn null_safe(&mut self, object: &'ast Expression<'arena>, at: Span) {
        if let Some(k) = self.kinds(object, 0)
            && k.of != 0
            && k.of & NULL == 0
        {
            let message = format!("{} is never null ({}), so -> does the same", self.shown(object), k.shown());
            self.found.push(Bug { at, code: "needless_null_check", message, severity: Severity::Information });
        }
    }
}

fn selector(s: &ClassLikeMemberSelector<'_>) -> Option<String> {
    match s {
        ClassLikeMemberSelector::Identifier(id) => Some(text_of(id.value).into_owned()),
        _ => None,
    }
}

fn unknown<'arena>(body: &mut Body<'_, 'arena>, name: &'arena [u8], inside: Span) {
    body.locals.entry(name).or_default().writes.push(Write { at: 0, value: None, inside });
}

/// Every variable that is written somewhere in the node gets an unknown value.
fn all_unknown<'arena>(node: Node<'_, 'arena>, inside: Span, body: &mut Body<'_, 'arena>) {
    if let Node::DirectVariable(v) = node {
        unknown(body, v.name, inside);
    }
    node.visit_children(|c| all_unknown(c, inside, body));
}

/// The variable whose content an expression like `$a[1][]` is a part of.
fn base<'x, 'arena>(e: &'x Expression<'arena>) -> &'x Expression<'arena> {
    match bare(e) {
        Expression::ArrayAccess(a) => base(a.array),
        Expression::ArrayAppend(a) => base(a.array),
        e => e,
    }
}

/// Notes what a function does with its variables. `inside` is the part of it that runs as a whole.
fn gather<'ast, 'arena>(node: Node<'ast, 'arena>, inside: Span, body: &mut Body<'ast, 'arena>) {
    let mut lend = |arguments: &'ast ArgumentList<'arena>| {
        for (index, a) in arguments.arguments.iter().enumerate() {
            if let Expression::Variable(Variable::Direct(v)) = base(a.value()) {
                let named = matches!(a, Argument::Named(_)) || a.is_unpacked();
                body.locals.entry(v.name).or_default().lent.push(Lent { to: node, index, named });
            }
        }
    };
    match node {
        // Those have variables of their own.
        Node::Function(_) | Node::Class(_) | Node::Interface(_) | Node::Trait(_) | Node::Enum(_) => return,
        Node::AnonymousClass(c) => {
            if let Some(a) = &c.argument_list {
                all_unknown(Node::PartialArgumentList(a), inside, body);
            }
            return;
        }
        Node::Closure(c) => {
            for v in c.use_clause.iter().flat_map(|u| u.variables.iter()).filter(|v| v.ampersand.is_some()) {
                unknown(body, v.variable.name, inside);
            }
            return;
        }
        Node::ExpressionStatement(s) => {
            if let Expression::Assignment(a) = s.expression {
                assign(a, inside, body);
                node_children(Node::Assignment(a), inside, body);
                return;
            }
        }
        // It may not get to run where it stands: after `&&`, in a condition.
        Node::Assignment(a) => assign(a, a.span(), body),
        Node::UnaryPrefix(u) => {
            if matches!(u.operator, UnaryPrefixOperator::Reference(_) | UnaryPrefixOperator::PreIncrement(_) | UnaryPrefixOperator::PreDecrement(_)) {
                all_unknown(Node::Expression(u.operand), inside, body);
            }
        }
        Node::UnaryPostfix(u) => all_unknown(Node::Expression(u.operand), inside, body),
        Node::Foreach(f) => all_unknown(Node::ForeachTarget(&f.target), inside, body),
        Node::TryCatchClause(c) => {
            if let Some(v) = &c.variable {
                unknown(body, v.name, inside);
            }
        }
        Node::Global(_) | Node::Static(_) | Node::Unset(_) => all_unknown(node, inside, body),
        Node::IndirectVariable(_) | Node::NestedVariable(_) | Node::Goto(_) | Node::Label(_) => body.wild = true,
        Node::EvalConstruct(_) | Node::IncludeConstruct(_) | Node::IncludeOnceConstruct(_) | Node::RequireConstruct(_) | Node::RequireOnceConstruct(_) => body.wild = true,
        Node::FunctionCall(c) => {
            let name = match c.function {
                Expression::Identifier(id) => text_of(id.value()).trim_start_matches('\\').to_lowercase(),
                _ => String::new(),
            };
            if ["extract", "parse_str", "mb_parse_str"].contains(&name.as_str()) {
                body.wild = true;
            }
            lend(&c.argument_list);
        }
        Node::MethodCall(c) => lend(&c.argument_list),
        Node::NullSafeMethodCall(c) => lend(&c.argument_list),
        Node::StaticMethodCall(c) => lend(&c.argument_list),
        Node::Instantiation(i) => {
            if let Some(a) = &i.argument_list {
                lend(a);
            }
        }
        // `$a |> f(...)` can't take a reference.
        _ => {}
    }
    node_children(node, inside, body);
}

fn node_children<'ast, 'arena>(node: Node<'ast, 'arena>, inside: Span, body: &mut Body<'ast, 'arena>) {
    // What is in here may not run, or not to its end.
    let part = matches!(
        node,
        Node::If(_) | Node::IfStatementBody(_) | Node::IfStatementBodyElseClause(_) | Node::IfStatementBodyElseIfClause(_)
            | Node::IfColonDelimitedBody(_) | Node::IfColonDelimitedBodyElseClause(_) | Node::IfColonDelimitedBodyElseIfClause(_)
            | Node::SwitchExpressionCase(_) | Node::SwitchDefaultCase(_) | Node::MatchArm(_) | Node::While(_) | Node::For(_) | Node::Foreach(_)
            | Node::Try(_) | Node::TryCatchClause(_) | Node::ArrowFunction(_) | Node::DoWhile(_)
    );
    let block = matches!(node, Node::Block(_));
    node.visit_children(|c| {
        // The branches of an `if` each are a part of their own.
        let own = part && matches!(c, Node::Statement(_) | Node::Block(_)) || block && inside.end.offset > node.span().end.offset;
        gather(c, if own && !block { c.span() } else if own { node.span() } else { inside }, body);
    });
}

fn assign<'ast, 'arena>(a: &'ast Assignment<'arena>, inside: Span, body: &mut Body<'ast, 'arena>) {
    let refers = matches!(bare(a.rhs), Expression::UnaryPrefix(UnaryPrefix { operator: UnaryPrefixOperator::Reference(_), .. }));
    let at = a.span().end.offset;
    match bare(a.lhs) {
        Expression::Variable(Variable::Direct(v)) => {
            let plain = matches!(a.operator, AssignmentOperator::Assign(_)) && !refers;
            body.locals.entry(v.name).or_default().writes.push(Write { at, value: plain.then_some(a.rhs), inside });
        }
        lhs @ (Expression::Array(_) | Expression::LegacyArray(_) | Expression::List(_)) => all_unknown(Node::Expression(lhs), inside, body),
        lhs => {
            if let Expression::Variable(Variable::Direct(v)) = base(lhs)
                && !std::ptr::eq(base(lhs), lhs)
            {
                unknown(body, v.name, inside);
            }
        }
    }
}
