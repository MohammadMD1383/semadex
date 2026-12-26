//! Code that PHP runs but that can't do what it was written for: a key given twice, a
//! condition that repeats an earlier one, an exception made and not thrown.
//!
//! Each rule is meant to be right about nearly everything it reports. What always fails when
//! it runs is an error, the rest is a warning.

use mago_names::ResolvedNames;
use mago_span::{HasPosition, HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::walker::MutWalker;
use phpantom_lsp::Backend;
use phpantom_lsp::types::{ClassLikeKind, attribute_target as target};
use std::borrow::Cow;
use std::collections::HashMap;
use tower_lsp_server::gen_lsp_types::DiagnosticSeverity as Severity;

use crate::certainty::FileFacts;
use crate::patterns::{self, Format};

pub struct Bug {
    pub at: Span,
    pub code: &'static str,
    pub message: String,
    pub severity: Severity,
}

pub fn check<'arena>(b: &Backend, text: &str, program: &Program<'arena>, names: &ResolvedNames<'arena>, facts: &FileFacts) -> Vec<Bug> {
    let mut finder = Finder { b, text, names, facts, found: Vec::new(), counters: vec![Vec::new()], this: vec![This::Unknown] };
    finder.walk_program(program, &mut ());
    finder.found
}

/// Functions that only compute a value, all of it from their arguments.
const PURE: &[&str] = &[
    "abs", "array_column", "array_combine", "array_diff", "array_diff_key", "array_fill", "array_fill_keys", "array_flip", "array_intersect",
    "array_intersect_key", "array_is_list", "array_key_exists", "array_key_first", "array_key_last", "array_keys", "array_merge", "array_pad",
    "array_product", "array_replace", "array_reverse", "array_search", "array_slice", "array_sum", "array_unique", "array_values", "base64_encode",
    "basename", "bin2hex", "ceil", "chr", "count", "ctype_alnum", "ctype_alpha", "ctype_digit", "ctype_lower", "ctype_space", "ctype_upper",
    "ctype_xdigit", "dechex", "dirname", "explode", "floor", "fmod", "get_class", "get_parent_class", "gettype", "hexdec", "html_entity_decode",
    "htmlentities", "htmlspecialchars", "implode", "in_array", "intdiv", "intval", "is_a", "is_array", "is_bool", "is_float", "is_int", "is_integer",
    "is_null", "is_numeric", "is_object", "is_resource", "is_scalar", "is_string", "join", "lcfirst", "ltrim", "max", "mb_strlen", "mb_strpos",
    "mb_strtolower", "mb_strtoupper", "mb_substr", "md5", "min", "nl2br", "number_format", "ord", "pathinfo", "preg_quote", "range", "rawurldecode",
    "rawurlencode", "round", "rtrim", "sha1", "sizeof", "sprintf", "sqrt", "str_contains", "str_ends_with", "str_pad", "str_repeat", "str_split",
    "str_starts_with", "strcasecmp", "strcmp", "strip_tags", "stripos", "strlen", "strncasecmp", "strncmp", "strpos", "strrev", "strrpos", "strstr",
    "strtolower", "strtoupper", "strtr", "substr", "substr_count", "trim", "ucfirst", "ucwords", "urldecode", "urlencode", "wordwrap",
];

/// Functions that give the place of what they find, which may be 0, or false.
const PLACE: &[&str] = &["strpos", "stripos", "strrpos", "strripos", "mb_strpos", "mb_stripos", "mb_strrpos", "mb_strripos", "iconv_strpos", "array_search"];

/// What `$this` is in a function.
#[derive(Clone, Copy, PartialEq)]
enum This {
    Unknown,
    /// There is none, for sure.
    Missing(&'static str),
}

struct Finder<'a, 'arena> {
    b: &'a Backend,
    text: &'a str,
    names: &'a ResolvedNames<'arena>,
    facts: &'a FileFacts,
    found: Vec<Bug>,
    /// For each function around, the variables that its `for` loops around count with.
    counters: Vec<Vec<Vec<&'arena [u8]>>>,
    this: Vec<This>,
}

pub fn text_of(b: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(b)
}

/// Without the parentheses around it.
pub fn bare<'x, 'arena>(mut e: &'x Expression<'arena>) -> &'x Expression<'arena> {
    while let Expression::Parenthesized(p) = e {
        e = p.expression;
    }
    e
}

fn variable<'arena>(e: &Expression<'arena>) -> Option<&'arena [u8]> {
    match bare(e) {
        Expression::Variable(Variable::Direct(v)) => Some(v.name),
        _ => None,
    }
}

fn string<'arena>(e: &Expression<'arena>) -> Option<&'arena str> {
    match e {
        Expression::Literal(Literal::String(s)) => std::str::from_utf8(s.value?).ok(),
        _ => None,
    }
}

fn is_zero(e: &Expression<'_>) -> bool {
    match e {
        Expression::Literal(Literal::Integer(i)) => i.value == Some(0),
        _ => false,
    }
}

fn is_plain(op: &AssignmentOperator) -> bool {
    matches!(op, AssignmentOperator::Assign(_))
}

impl<'arena> Finder<'_, 'arena> {
    fn report(&mut self, at: &impl HasSpan, severity: Severity, code: &'static str, message: impl Into<String>) {
        self.found.push(Bug { at: at.span(), code, message: message.into(), severity });
    }

    fn warn(&mut self, at: &impl HasSpan, code: &'static str, message: impl Into<String>) {
        self.report(at, Severity::Warning, code, message);
    }

    /// The code of a node, on one line.
    fn code(&self, at: &impl HasSpan) -> &str {
        let s = at.span();
        self.text.get(s.start.offset as usize..s.end.offset as usize).unwrap_or_default()
    }

    fn shown(&self, at: &impl HasSpan) -> String {
        let one = self.code(at).split_whitespace().collect::<Vec<_>>().join(" ");
        match one.char_indices().nth(40) {
            Some((i, _)) => format!("{}…", &one[..i]),
            None => one,
        }
    }

    /// The code of a node without the spaces between its words, to compare it with another.
    fn form(&self, at: &impl HasSpan) -> String {
        let mut out = String::new();
        let mut quote = None;
        let mut chars = self.code(at).chars();
        while let Some(c) = chars.next() {
            match quote {
                Some(_) if c == '\\' => {
                    out.push(c);
                    out.extend(chars.next());
                    continue;
                }
                Some(q) => {
                    out.push(c);
                    if c == q {
                        quote = None;
                    }
                    continue;
                }
                None if c == '\'' || c == '"' => quote = Some(c),
                // Between words a space counts.
                None if c.is_whitespace() => {
                    if !out.ends_with(' ') {
                        out.push(' ');
                    }
                    continue;
                }
                None => {}
            }
            if !(c.is_alphanumeric() || c == '_' || c == '$' || c == '\\') && out.ends_with(' ') {
                out.pop();
            }
            out.push(c);
        }
        out
    }

    /// The name of the built-in function that a call goes to, in lower case.
    fn called(&self, e: &Expression<'arena>) -> Option<(String, Vec<&'arena Expression<'arena>>)> {
        let Expression::Call(Call::Function(c)) = e else { return None };
        self.function_called(c)
    }

    fn function_called(&self, c: &FunctionCall<'arena>) -> Option<(String, Vec<&'arena Expression<'arena>>)> {
        let Expression::Identifier(id) = c.function else { return None };
        let name = text_of(id.value());
        let name = name.strip_prefix('\\').unwrap_or(&name);
        if name.contains('\\') || self.names.is_imported(&id.position()) || c.argument_list.arguments.iter().any(|a| !a.is_positional() || a.is_unpacked()) {
            return None;
        }
        Some((name.to_lowercase(), c.argument_list.arguments.iter().map(|a| a.value()).collect()))
    }

    /// Whether an expression has the same value each time and does nothing else.
    fn pure(&self, e: &Expression<'arena>) -> bool {
        match e {
            Expression::Parenthesized(p) => self.pure(p.expression),
            Expression::Literal(_) | Expression::ConstantAccess(_) | Expression::MagicConstant(_) | Expression::Identifier(_) => true,
            Expression::Self_(_) | Expression::Static(_) | Expression::Parent(_) => true,
            Expression::Variable(v) => matches!(v, Variable::Direct(_)),
            Expression::Binary(b) => self.pure(b.lhs) && self.pure(b.rhs),
            Expression::UnaryPrefix(u) => {
                !matches!(u.operator, UnaryPrefixOperator::PreIncrement(_) | UnaryPrefixOperator::PreDecrement(_) | UnaryPrefixOperator::Reference(_)) && self.pure(u.operand)
            }
            Expression::Conditional(c) => self.pure(c.condition) && c.then.is_none_or(|t| self.pure(t)) && self.pure(c.r#else),
            Expression::Array(a) => self.pure_elements(&a.elements),
            Expression::LegacyArray(a) => self.pure_elements(&a.elements),
            Expression::ArrayAccess(a) => self.pure(a.array) && self.pure(a.index),
            Expression::Construct(Construct::Isset(i)) => i.values.iter().all(|v| self.pure(v)),
            Expression::Construct(Construct::Empty(i)) => self.pure(i.value),
            Expression::Access(a) => match a {
                Access::Property(p) => matches!(p.property, ClassLikeMemberSelector::Identifier(_)) && self.pure(p.object),
                Access::NullSafeProperty(p) => matches!(p.property, ClassLikeMemberSelector::Identifier(_)) && self.pure(p.object),
                Access::StaticProperty(p) => matches!(p.property, Variable::Direct(_)) && self.pure(p.class),
                Access::ClassConstant(c) => self.pure(c.class),
            },
            Expression::Call(Call::Function(_)) => self.called(e).is_some_and(|(name, args)| PURE.contains(&name.as_str()) && args.iter().all(|a| self.pure(a))),
            _ => false,
        }
    }

    fn pure_elements(&self, elements: &TokenSeparatedSequence<'arena, ArrayElement<'arena>>) -> bool {
        elements.iter().all(|e| e.get_key().is_none_or(|k| self.pure(k)) && e.get_value().is_some_and(|v| self.pure(v)))
    }

    /// Reports each of `all` that says the same as an earlier one.
    fn repeated<'x>(&mut self, all: impl IntoIterator<Item = &'x Expression<'arena>>, code: &'static str, message: &str)
    where
        'arena: 'x,
    {
        let mut seen = HashMap::new();
        for e in all {
            if !self.pure(e) {
                // It may change what the ones after it are about.
                seen.clear();
                continue;
            }
            let form = self.form(bare(e));
            if let Some(first) = seen.get(&form) {
                let line = self.text[..*first].matches('\n').count() + 1;
                let shown = self.shown(e);
                self.warn(e, code, format!("`{shown}` {message} on line {line}"));
            } else {
                seen.insert(form, e.span().start.offset as usize);
            }
        }
    }

    /// `e` decides where to go next.
    fn branch(&mut self, e: &Expression<'arena>) {
        self.condition(e);
        // `a || $b = 1`. In parentheses, or as a statement of its own, it is meant.
        let mut last = e;
        while let Expression::Binary(Binary { operator: BinaryOperator::And(_) | BinaryOperator::Or(_), rhs, .. }) = last {
            last = rhs;
        }
        if let Expression::Assignment(a) = last
            && is_plain(&a.operator)
            && matches!(a.rhs, Expression::Literal(_))
            && matches!(a.lhs, Expression::Variable(_) | Expression::Access(_))
        {
            self.warn(last, "assignment_in_condition", format!("`{}` assigns; to compare, write `===`", self.shown(last)));
        }
    }

    /// `e` counts as true or false.
    fn condition(&mut self, e: &Expression<'arena>) {
        let e = bare(e);
        if let Some((name, _)) = self.called(e)
            && PLACE.contains(&name.as_str())
        {
            // Often it is known that nothing is found there.
            self.report(e, Severity::Information, "position_as_condition", format!("{name}() gives 0 when it finds something at the start, which counts as false here; `!== false` tells the two apart"));
        }
    }

    fn array(&mut self, elements: &TokenSeparatedSequence<'arena, ArrayElement<'arena>>) {
        let mut seen: HashMap<String, usize> = HashMap::new();
        for e in elements.iter() {
            let Some(key) = e.get_key() else {
                continue;
            };
            // A file in another encoding has lost what tells its keys apart.
            if !self.pure(key) || self.code(key).contains('\u{fffd}') {
                continue;
            }
            // PHP turns `'1'`, `true` and `1.5` into the key 1.
            let form = match bare(key) {
                Expression::Literal(l) => match l {
                    Literal::Integer(i) => i.value.map_or_else(|| self.form(key), |v| v.to_string()),
                    Literal::String(s) => match s.value.map(std::str::from_utf8) {
                        Some(Ok(v)) if v.parse::<i64>().is_ok_and(|n| n.to_string() == v) => v.to_owned(),
                        Some(Ok(v)) => format!("'{v}"),
                        // Bytes that are no text, such as "\xFE".
                        _ => self.form(key),
                    },
                    Literal::True(_) => "1".into(),
                    Literal::False(_) => "0".into(),
                    Literal::Null(_) => "'".into(),
                    Literal::Float(_) => self.form(key),
                },
                k => self.form(k),
            };
            if let Some(first) = seen.insert(form, key.span().start.offset as usize) {
                let line = self.text[..first].matches('\n').count() + 1;
                let shown = self.shown(key);
                self.warn(key, "duplicate_array_key", format!("The key {shown} replaces the one on line {line}"));
            }
        }
    }

    /// `foreach (… as &$v)` leaves `$v` bound to the last element, and the next write to it changes that.
    fn statements(&mut self, all: &[Statement<'arena>]) {
        for (i, s) in all.iter().enumerate() {
            let Statement::Foreach(f) = s else { continue };
            let Expression::UnaryPrefix(UnaryPrefix { operator: UnaryPrefixOperator::Reference(_), operand }) = f.target.value() else { continue };
            let Some(v) = variable(operand) else { continue };
            for later in &all[i + 1..] {
                match later {
                    Statement::Foreach(g) if [Some(g.target.value()), g.target.key()].into_iter().flatten().any(|t| variable(t) == Some(v)) => {
                        let (name, line) = (text_of(v).into_owned(), self.text[..f.span().start.offset as usize].matches('\n').count() + 1);
                        self.warn(g.target.value(), "reference_after_loop", format!("{name} is still a reference to the last element of the loop on line {line}, so this loop overwrites that element; add `unset({name});` between them"));
                        break;
                    }
                    Statement::Foreach(g) if matches!(g.target.value(), Expression::UnaryPrefix(u) if variable(u.operand) == Some(v)) => break,
                    Statement::Unset(u) if u.values.iter().any(|x| variable(x) == Some(v)) => break,
                    // Bound to something else.
                    Statement::Expression(x) if matches!(x.expression, Expression::Assignment(a) if variable(a.lhs) == Some(v) && matches!(a.rhs, Expression::UnaryPrefix(u) if matches!(u.operator, UnaryPrefixOperator::Reference(_)))) => break,
                    Statement::Return(_) => break,
                    _ => {}
                }
            }
        }
    }

    fn alone(&mut self, e: &Expression<'arena>) {
        match e {
            Expression::Instantiation(n) => {
                let Expression::Identifier(id) = n.class else { return };
                let name = self.names.resolve(&id.position()).map_or_else(|| text_of(id.value()).into_owned(), |n| text_of(n).into_owned());
                if self.is_throwable(&name) {
                    self.warn(e, "exception_not_thrown", format!("The exception {} is made and not thrown", text_of(id.value())));
                }
            }
            Expression::Binary(b) => {
                if let BinaryOperator::LowAnd(k) | BinaryOperator::LowOr(k) | BinaryOperator::LowXor(k) = &b.operator
                    && let Expression::Assignment(a) = b.lhs
                    && self.pure(b.rhs)
                {
                    let (word, set) = (text_of(k.value).to_lowercase(), self.shown(a));
                    return self.warn(e, "weak_operator", format!("`{word}` binds weaker than `=`, so this is `({set}) {word} …`; use `{}`", if word == "and" { "&&" } else if word == "or" { "||" } else { "(… xor …)" }));
                }
                if self.pure(e) {
                    self.warn(e, "no_effect", format!("The value of `{}` is not used", self.shown(e)));
                }
            }
            Expression::Call(_) => {
                if let Some((name, args)) = self.called(e)
                    && PURE.contains(&name.as_str())
                    // An argument may do something, but what the function gives is lost anyway.
                    && !args.is_empty()
                {
                    self.warn(e, "no_effect", format!("{name}() only gives a value, and it is not used"));
                }
            }
            _ => {}
        }
    }

    fn is_throwable(&self, name: &str) -> bool {
        let mut next = Some(name.to_owned());
        for _ in 0..30 {
            let Some(class) = next.and_then(|n| self.b.class_named(&n)) else { return false };
            if class.fqn() == "Exception" || class.fqn() == "Error" {
                return true;
            }
            next = class.parent_class.map(|p| p.to_string());
        }
        false
    }

    fn attributes(&mut self, lists: &Sequence<'arena, AttributeList<'arena>>, allowed: u8, what: &str) {
        for a in lists.iter().flat_map(|l| l.attributes.iter()) {
            let Some(name) = self.names.resolve(&a.name.position()).map(|n| text_of(n).into_owned()) else { continue };
            // PHPantom reports the ones that don't exist.
            let Some(class) = self.b.class_named(&name) else { continue };
            let shown = text_of(a.name.value()).into_owned();
            if class.attribute_targets == 0 {
                if class.kind == ClassLikeKind::Class && !self.is_from_stubs(class.fqn().as_ref()) {
                    self.warn(&a.name, "invalid_attribute", format!("{shown} is not an attribute: its class has no #[Attribute]"));
                }
            } else if class.attribute_targets & allowed == 0 {
                let places = [
                    (target::TARGET_CLASS, "classes"),
                    (target::TARGET_FUNCTION, "functions"),
                    (target::TARGET_METHOD, "methods"),
                    (target::TARGET_PROPERTY, "properties"),
                    (target::TARGET_CLASS_CONSTANT, "class constants"),
                    (target::TARGET_PARAMETER, "parameters"),
                ];
                let places: Vec<_> = places.iter().filter(|(bit, _)| class.attribute_targets & bit != 0).map(|(_, n)| *n).collect();
                self.warn(&a.name, "invalid_attribute", format!("The attribute {shown} is for {}, not for {what}", places.join(", ")));
            }
        }
    }

    fn is_from_stubs(&self, name: &str) -> bool {
        !self.b.fqn_uri_index().read().get(name).is_some_and(|u| u.starts_with("file:"))
    }

    fn enter(&mut self, this: This) {
        self.counters.push(Vec::new());
        self.this.push(this);
    }

    fn leave(&mut self) {
        self.counters.pop();
        self.this.pop();
    }

    fn format_call(&mut self, call: &FunctionCall<'arena>, name: &str, args: &[&'arena Expression<'arena>]) {
        let skip = match name {
            "sprintf" | "printf" => 0,
            "fprintf" => 1,
            _ => return,
        };
        let Some(f) = args.get(skip).and_then(|a| string(a)) else { return };
        let given = args.len() - skip - 1;
        match patterns::format(f) {
            Format::Wrong(why) => {
                // PHP 7 let it pass.
                let severity = if self.b.php_version().major >= 8 { Severity::Error } else { Severity::Warning };
                self.report(args[skip], severity, "invalid_format", format!("{name}() can't read this format: {why}"));
            }
            Format::Takes(n) if n > given => self.report(call, Severity::Error, "format_argument_count", format!("The format takes {n} values, but {name}() gets {given}")),
            Format::Takes(n) if n < given => self.warn(args[skip + 1 + n], "format_argument_count", format!("The format takes {n} values, so {name}() doesn't use this one")),
            Format::Takes(_) => {}
        }
    }

    fn date_format(&mut self, at: &Expression<'arena>) {
        let Some(f) = string(at) else { return };
        if ["H:m", "h:m", "G:m", "g:m"].iter().any(|h| f.contains(h)) {
            self.warn(at, "month_as_minutes", "`m` is the month; minutes are `i`");
        }
    }
}

macro_rules! functions {
    ($($enter:ident $leave:ident $t:ident $this:expr),*) => {$(
        fn $enter(&mut self, f: &'ast $t<'arena>, _: &mut ()) {
            #[allow(clippy::redundant_closure_call)]
            let this = ($this)(f);
            self.enter(this);
        }
        fn $leave(&mut self, _: &'ast $t<'arena>, _: &mut ()) { self.leave(); }
    )*};
}

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Finder<'_, 'arena> {
    functions!(
        walk_in_property_hook walk_out_property_hook PropertyHook |_| This::Unknown,
        walk_in_anonymous_class walk_out_anonymous_class AnonymousClass |_| This::Unknown
    );

    fn walk_in_function(&mut self, f: &'ast Function<'arena>, _: &mut ()) {
        self.attributes(&f.attribute_lists, target::TARGET_FUNCTION, "functions");
        self.enter(This::Missing("a function"));
    }
    fn walk_out_function(&mut self, _: &'ast Function<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_in_method(&mut self, m: &'ast Method<'arena>, _: &mut ()) {
        self.attributes(&m.attribute_lists, target::TARGET_METHOD, "methods");
        let is_static = m.modifiers.iter().any(|x| matches!(x, Modifier::Static(_)));
        self.enter(if is_static { This::Missing("a static method") } else { This::Unknown });
    }
    fn walk_out_method(&mut self, _: &'ast Method<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_in_closure(&mut self, c: &'ast Closure<'arena>, _: &mut ()) {
        self.attributes(&c.attribute_lists, target::TARGET_FUNCTION, "functions");
        self.enter(if c.r#static.is_some() { This::Missing("a static closure") } else { This::Unknown });
    }
    fn walk_out_closure(&mut self, _: &'ast Closure<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_in_arrow_function(&mut self, c: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.attributes(&c.attribute_lists, target::TARGET_FUNCTION, "functions");
        self.enter(if c.r#static.is_some() { This::Missing("a static closure") } else { This::Unknown });
    }
    fn walk_out_arrow_function(&mut self, _: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.leave();
    }

    fn walk_in_constant_access(&mut self, c: &'ast ConstantAccess<'arena>, _: &mut ()) {
        let written = text_of(c.name.value());
        let full = self.names.resolve(&c.name.position()).map_or_else(|| written.clone(), |n| text_of(n));
        let (full, short) = (full.trim_start_matches('\\'), written.trim_start_matches('\\'));
        // Only a name without a namespace is also looked for outside of the file's.
        let names = [full, if short.contains('\\') || written.starts_with('\\') { full } else { short }];
        let guarded = || self.facts.defines_anything || names.iter().any(|n| self.facts.guarded.contains(&n.to_lowercase()));
        if !self.b.constant_exists(&names) && !guarded() {
            self.report(c, Severity::Warning, "unknown_constant", format!("Constant {short} not found"));
        }
    }

    fn walk_in_direct_variable(&mut self, v: &'ast DirectVariable<'arena>, _: &mut ()) {
        if v.name == b"$this"
            && let Some(This::Missing(place)) = self.this.last()
        {
            let place = *place;
            self.report(v, Severity::Error, "this_without_object", format!("There is no $this in {place}"));
        }
    }

    fn walk_in_class(&mut self, c: &'ast Class<'arena>, _: &mut ()) {
        self.attributes(&c.attribute_lists, target::TARGET_CLASS, "classes");
    }
    fn walk_in_interface(&mut self, c: &'ast Interface<'arena>, _: &mut ()) {
        self.attributes(&c.attribute_lists, target::TARGET_CLASS, "classes");
    }
    fn walk_in_trait(&mut self, c: &'ast Trait<'arena>, _: &mut ()) {
        self.attributes(&c.attribute_lists, target::TARGET_CLASS, "classes");
    }
    fn walk_in_enum(&mut self, c: &'ast Enum<'arena>, _: &mut ()) {
        self.attributes(&c.attribute_lists, target::TARGET_CLASS, "classes");
    }
    fn walk_in_class_like_constant(&mut self, c: &'ast ClassLikeConstant<'arena>, _: &mut ()) {
        self.attributes(&c.attribute_lists, target::TARGET_CLASS_CONSTANT, "class constants");
    }
    fn walk_in_enum_case(&mut self, c: &'ast EnumCase<'arena>, _: &mut ()) {
        self.attributes(&c.attribute_lists, target::TARGET_CLASS_CONSTANT, "class constants");
    }
    fn walk_in_property(&mut self, p: &'ast Property<'arena>, _: &mut ()) {
        let lists = match p {
            Property::Plain(p) => &p.attribute_lists,
            Property::Hooked(p) => &p.attribute_lists,
        };
        self.attributes(lists, target::TARGET_PROPERTY, "properties");
    }
    fn walk_in_function_like_parameter(&mut self, p: &'ast FunctionLikeParameter<'arena>, _: &mut ()) {
        let promoted = p.modifiers.iter().next().is_some() || p.hooks.is_some();
        self.attributes(&p.attribute_lists, target::TARGET_PARAMETER | if promoted { target::TARGET_PROPERTY } else { 0 }, "parameters");
    }

    fn walk_in_program(&mut self, p: &'ast Program<'arena>, _: &mut ()) {
        self.statements(p.statements.as_slice());
    }
    fn walk_in_block(&mut self, b: &'ast Block<'arena>, _: &mut ()) {
        self.statements(b.statements.as_slice());
    }

    fn walk_in_statement_expression(&mut self, s: &'ast ExpressionStatement<'arena>, _: &mut ()) {
        self.alone(s.expression);
    }

    fn walk_in_array(&mut self, a: &'ast Array<'arena>, _: &mut ()) {
        self.array(&a.elements);
    }
    fn walk_in_legacy_array(&mut self, a: &'ast LegacyArray<'arena>, _: &mut ()) {
        self.array(&a.elements);
    }

    fn walk_in_if(&mut self, i: &'ast If<'arena>, _: &mut ()) {
        self.branch(i.condition);
        let more: Vec<&Expression<'arena>> = match &i.body {
            IfBody::Statement(b) => b.else_if_clauses.iter().map(|c| c.condition).collect(),
            IfBody::ColonDelimited(b) => b.else_if_clauses.iter().map(|c| c.condition).collect(),
        };
        for c in &more {
            self.branch(c);
        }
        // `else if` is an `if` in an `else`.
        let mut all = vec![i.condition];
        all.extend(more);
        let mut last = i;
        while let IfBody::Statement(b) = &last.body
            && let Some(e) = &b.else_clause
            && let Statement::If(next) = e.statement
        {
            all.push(next.condition);
            if let IfBody::Statement(b) = &next.body {
                all.extend(b.else_if_clauses.iter().map(|c| c.condition));
            }
            last = next;
        }
        self.repeated(all, "duplicate_condition", "is never true here: it was checked");
        if let IfBody::Statement(b) = &i.body {
            if let Statement::Noop(at) = b.statement
                && b.else_clause.is_none()
                && b.else_if_clauses.iter().next().is_none()
            {
                self.warn(at, "empty_if", "This `;` ends the `if`, so what follows runs always");
            }
            if let Some(e) = &b.else_clause
                && b.else_if_clauses.iter().next().is_none()
                && !matches!(e.statement, Statement::Block(b) if b.statements.iter().next().is_none())
                && self.form(b.statement) == self.form(e.statement)
            {
                self.warn(&i.r#if, "same_branches", "Both branches of this `if` do the same");
            }
        }
    }

    fn walk_in_while(&mut self, w: &'ast While<'arena>, _: &mut ()) {
        self.branch(w.condition);
    }
    fn walk_in_do_while(&mut self, w: &'ast DoWhile<'arena>, _: &mut ()) {
        self.branch(w.condition);
    }

    fn walk_in_for(&mut self, f: &'ast For<'arena>, _: &mut ()) {
        if let Some(c) = f.conditions.iter().last() {
            self.condition(c);
        }
        let around = self.counters.last().cloned().unwrap_or_default();
        for e in f.initializations.iter() {
            if let Expression::Assignment(a) = e
                && let Some(v) = variable(a.lhs)
                && around.iter().flatten().any(|o| *o == v)
            {
                self.warn(a.lhs, "loop_variable_reused", format!("The loop around this one counts with {} too", text_of(v)));
            }
        }
        let mut counts = Vec::new();
        for e in f.increments.iter() {
            counts.extend(match e {
                Expression::UnaryPrefix(u) => variable(u.operand),
                Expression::UnaryPostfix(u) => variable(u.operand),
                Expression::Assignment(a) => variable(a.lhs),
                _ => None,
            });
        }
        if let Some(l) = self.counters.last_mut() {
            l.push(counts);
        }
    }
    fn walk_out_for(&mut self, _: &'ast For<'arena>, _: &mut ()) {
        if let Some(l) = self.counters.last_mut() {
            l.pop();
        }
    }

    fn walk_in_foreach(&mut self, f: &'ast Foreach<'arena>, _: &mut ()) {
        let value = match f.target.value() {
            Expression::UnaryPrefix(u) => u.operand,
            v => v,
        };
        let Some(v) = variable(value) else { return };
        let name = text_of(v).into_owned();
        if f.target.key().and_then(variable) == Some(v) {
            self.warn(value, "loop_variable_reused", format!("{name} is both the key and the value"));
        } else if self.counters.last().is_some_and(|l| l.iter().flatten().any(|o| *o == v)) {
            self.warn(value, "loop_variable_reused", format!("The loop around this one counts with {name}"));
        }
    }

    fn walk_in_switch(&mut self, s: &'ast Switch<'arena>, _: &mut ()) {
        self.repeated(s.body.cases().iter().filter_map(SwitchCase::expression), "duplicate_case", "is never reached: it is a case");
    }

    fn walk_in_match(&mut self, m: &'ast Match<'arena>, _: &mut ()) {
        let mut all = Vec::new();
        for arm in m.arms.iter() {
            if let MatchArm::Expression(a) = arm {
                all.extend(a.conditions.iter().copied());
            }
        }
        self.repeated(all, "duplicate_case", "is never reached: it is a case");
    }

    fn walk_in_conditional(&mut self, c: &'ast Conditional<'arena>, _: &mut ()) {
        if let Some(then) = c.then {
            self.condition(c.condition);
            if self.pure(then) && self.form(bare(then)) == self.form(bare(c.r#else)) {
                self.warn(then, "same_branches", format!("Both results of this condition are `{}`", self.shown(then)));
            }
        }
    }

    fn walk_in_unary_prefix(&mut self, u: &'ast UnaryPrefix<'arena>, _: &mut ()) {
        if matches!(u.operator, UnaryPrefixOperator::Not(_)) {
            self.condition(u.operand);
        }
    }

    fn walk_in_assignment(&mut self, a: &'ast Assignment<'arena>, _: &mut ()) {
        let AssignmentOperator::Assign(op) = &a.operator else { return };
        if self.pure(a.lhs) && !matches!(a.lhs, Expression::Array(_) | Expression::List(_)) && self.form(a.lhs) == self.form(bare(a.rhs)) {
            self.warn(a, "self_assignment", format!("`{}` is assigned to itself", self.shown(a.lhs)));
        }
        let end = op.end.offset as usize;
        if let Expression::UnaryPrefix(u) = a.rhs
            && let Some(rest) = self.text.get(end..)
            && let Some(sign @ ('+' | '-' | '!')) = rest.chars().next()
            && rest[1..].starts_with([' ', '\t'])
            && !matches!(u.operator, UnaryPrefixOperator::PreIncrement(_) | UnaryPrefixOperator::PreDecrement(_))
        {
            let meant = if sign == '!' { "!=".to_owned() } else { format!("{sign}=") };
            self.warn(a, "mistyped_operator", format!("`={sign}` is `=` and `{sign}`; for the operator write `{meant}`"));
        }
    }

    fn walk_in_binary(&mut self, b: &'ast Binary<'arena>, _: &mut ()) {
        use BinaryOperator as O;
        let whole = Expression::Binary(b.clone());
        match &b.operator {
            O::And(_) | O::Or(_) => {
                self.condition(b.lhs);
                self.condition(b.rhs);
                for side in [b.lhs, b.rhs] {
                    if string(side).is_some_and(|s| !s.is_empty()) {
                        self.warn(side, "constant_condition", format!("{} is always true here; compare it with something", self.shown(side)));
                    }
                }
            }
            O::Division(_) | O::Modulo(_) if is_zero(b.rhs) => {
                let severity = if matches!(b.operator, O::Modulo(_)) || self.b.php_version().major >= 8 { Severity::Error } else { Severity::Warning };
                self.report(b.rhs, severity, "division_by_zero", "Division by zero");
            }
            _ => {}
        }
        // `$a !== $a` asks for NAN.
        let same_is_wrong = matches!(
            b.operator,
            O::And(_) | O::Or(_) | O::LowAnd(_) | O::LowOr(_) | O::LowXor(_) | O::Equal(_) | O::Identical(_) | O::LessThan(_) | O::LessThanOrEqual(_) | O::GreaterThan(_) | O::GreaterThanOrEqual(_) | O::Spaceship(_) | O::Subtraction(_) | O::Division(_) | O::Modulo(_) | O::NullCoalesce(_) | O::BitwiseAnd(_) | O::BitwiseOr(_) | O::BitwiseXor(_)
        );
        if same_is_wrong && !matches!(bare(b.lhs), Expression::Literal(_)) && self.pure(b.lhs) && self.form(bare(b.lhs)) == self.form(bare(b.rhs)) {
            self.warn(&whole, "same_operands", format!("Both sides are `{}`", self.shown(b.lhs)));
        }
        if b.operator.is_comparison()
            && let Expression::UnaryPrefix(UnaryPrefix { operator: UnaryPrefixOperator::Not(_), operand }) = b.lhs
            && matches!(b.rhs, Expression::Literal(Literal::Integer(_) | Literal::String(_) | Literal::Null(_)))
        {
            self.warn(&whole, "negated_operand", format!("`!` applies to `{}` alone, not to the comparison", self.shown(*operand)));
        }
        if is_zero(b.rhs)
            && let Some((name, _)) = self.called(b.lhs)
            && ["count", "sizeof", "strlen", "mb_strlen"].contains(&name.as_str())
        {
            match b.operator {
                O::LessThan(_) => self.warn(&whole, "constant_condition", format!("{name}() is never less than 0")),
                O::GreaterThanOrEqual(_) => self.warn(&whole, "constant_condition", format!("{name}() is never less than 0, so this is always true")),
                _ => {}
            }
        }
    }

    fn walk_in_function_call(&mut self, c: &'ast FunctionCall<'arena>, _: &mut ()) {
        let Some((name, args)) = self.function_called(c) else { return };
        self.format_call(c, &name, &args);
        match name.as_str() {
            "preg_match" | "preg_match_all" | "preg_replace" | "preg_replace_callback" | "preg_split" | "preg_grep" => {
                if let Some(p) = args.first()
                    && let Some(why) = string(p).and_then(patterns::regex)
                {
                    self.report(*p, Severity::Error, "invalid_regex", format!("{name}() can't read this pattern: {why}"));
                }
            }
            "date" | "gmdate" => {
                if let Some(f) = args.first() {
                    self.date_format(f);
                }
            }
            "explode" if args.first().and_then(|a| string(a)) == Some("") => {
                self.report(args[0], if self.b.php_version().major >= 8 { Severity::Error } else { Severity::Warning }, "empty_separator", "explode() refuses an empty separator; str_split() gives the characters");
            }
            _ => {}
        }
    }

    fn walk_in_method_call(&mut self, c: &'ast MethodCall<'arena>, _: &mut ()) {
        if let ClassLikeMemberSelector::Identifier(m) = &c.method
            && m.value.eq_ignore_ascii_case(b"format")
            && let Some(f) = c.argument_list.arguments.iter().next()
        {
            self.date_format(f.value());
        }
    }

    fn walk_in_try(&mut self, t: &'ast Try<'arena>, _: &mut ()) {
        if let Some(f) = &t.finally_clause
            && let Some(Statement::Return(r)) = f.block.statements.iter().last()
        {
            self.warn(&r.r#return, "return_in_finally", "This `return` replaces what the `try` returns, and drops an exception that nobody caught");
        }
    }
}
