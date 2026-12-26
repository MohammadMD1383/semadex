//! Errors PHP raises before it runs a line: what Mago's semantics checker knows, plus
//! rules that need a class's parents or were missing there.

use std::borrow::Cow;
use std::collections::HashSet;

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_names::ResolvedNames;
use mago_names::resolver::NameResolver;
use mago_php_version::PHPVersion;
use mago_reporting::Level;
use mago_semantics::SemanticsChecker;
use mago_span::{HasPosition, HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::parser::parse_file;
use mago_syntax::walker::MutWalker;
use phpantom_lsp::types::{ClassLikeKind, MethodInfo};
use phpantom_lsp::{Backend, ClassInfo, Visibility};
use tower_lsp_server::gen_lsp_types::{Code, Diagnostic, DiagnosticSeverity, Message, Range};

use crate::certainty::FileFacts;
use crate::text::Lines;

/// Checks one file, for [`bugs`](crate::bugs) too, and collects what `certainty` needs to know about it.
pub fn check(b: &Backend, text: &str) -> (Vec<Diagnostic>, FileFacts) {
    let arena = LocalArena::new();
    let file = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(text.as_bytes().to_vec()));
    let program = parse_file(&arena, &file);
    let names = NameResolver::new(&arena).resolve(program);
    let mut own = Checker { b, names: &names, found: Vec::new(), facts: FileFacts::default(), functions: vec![Scope::default()] };
    own.walk_program(program, &mut ());
    own.facts.names = names.iter().map(|(start, _, name, _)| (start as usize, text_of(name).into_owned())).collect();
    // A broken file gets its syntax errors from PHPantom; more would only repeat them.
    if program.has_errors() {
        return (Vec::new(), own.facts);
    }
    let v = b.php_version();
    let version = PHPVersion::new(v.major.into(), v.minor.into(), 0);
    let mut found: Vec<_> = own.found.into_iter().map(|(s, m)| (s, m, DiagnosticSeverity::Error)).collect();
    let issues = SemanticsChecker::new(version).check(&file, program, &names);
    // Some files are for newer versions only than the oldest one the project allows.
    let always: Vec<_> = if issues.is_empty() {
        Vec::new()
    } else {
        SemanticsChecker::new(PHPVersion::PHP86).check(&file, program, &names).iter().map(|i| (i.primary_span(), i.message.clone())).collect()
    };
    for issue in issues.iter() {
        if issue.level == Level::Error
            && let Some(span) = issue.primary_span()
            // PHP 7 reads them as comments, and they are written that way on purpose.
            && !issue.message.starts_with("Attributes are only available")
        {
            let severity = if always.contains(&(Some(span), issue.message.clone())) { DiagnosticSeverity::Error } else { DiagnosticSeverity::Warning };
            found.push((span, issue.message.trim_end_matches('.').replace('`', "'"), severity));
        }
    }
    let told: HashSet<u32> = found.iter().filter(|(.., s)| *s == DiagnosticSeverity::Error).map(|(s, ..)| s.start.offset).collect();
    found.extend(crate::refused::check(program).into_iter().filter(|(s, _)| !told.contains(&s.start.offset)).map(|(s, m)| (s, m, DiagnosticSeverity::Error)));
    let lines = Lines::new(text);
    let bugs = crate::bugs::check(b, text, program, &names, &own.facts).into_iter().chain(crate::compare::check(b, text, program, &names)).chain(crate::embedded::check(text, program)).map(|b| (b.at, b.code, b.message, b.severity));
    let list = found
        .into_iter()
        .map(|(span, message, severity)| (span, "compile_error", message, severity))
        .chain(bugs)
        .map(|(span, code, message, severity)| Diagnostic {
            range: Range { start: lines.position(span.start.offset as usize), end: lines.position(span.end.offset as usize) },
            severity: Some(severity),
            code: Some(Code::String(code.into())),
            source: Some("php".into()),
            message: Message::String(message),
            ..Diagnostic::default()
        })
        .collect();
    (list, own.facts)
}

/// One function body, or the top level of the file.
#[derive(Default)]
struct Scope {
    loops: u64,
    yields: bool,
}

struct Checker<'a, 'arena> {
    b: &'a Backend,
    names: &'a ResolvedNames<'arena>,
    found: Vec<(Span, String)>,
    facts: FileFacts,
    functions: Vec<Scope>,
}

fn text_of(b: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(b)
}

impl<'arena> Checker<'_, 'arena> {
    fn report(&mut self, at: &impl HasSpan, message: impl Into<String>) {
        self.found.push((at.span(), message.into()));
    }

    fn enter_function(&mut self) {
        self.functions.push(Scope::default());
    }

    fn leave_function(&mut self, returns: Option<&FunctionLikeReturnTypeHint<'arena>>) {
        let scope = self.functions.pop().unwrap_or_default();
        if let Some(r) = returns
            && scope.yields
            && !self.allows_generator(&r.hint)
        {
            self.report(&r.hint, "A function that uses yield returns a Generator, which this return type does not allow");
        }
    }

    fn allows_generator(&self, hint: &Hint<'arena>) -> bool {
        match hint {
            Hint::Identifier(id) => {
                let name = self.names.resolve(&id.position()).map_or_else(|| text_of(id.value()).into_owned(), |n| text_of(n).into_owned());
                ["generator", "iterator", "traversable"].contains(&name.trim_start_matches('\\').to_lowercase().as_str())
            }
            Hint::Parenthesized(p) => self.allows_generator(p.hint),
            Hint::Nullable(n) => self.allows_generator(n.hint),
            Hint::Union(u) => self.allows_generator(u.left) || self.allows_generator(u.right),
            Hint::Intersection(i) => self.allows_generator(i.left) && self.allows_generator(i.right),
            Hint::Mixed(_) | Hint::Object(_) | Hint::Iterable(_) => true,
            _ => false,
        }
    }

    fn jump(&mut self, at: Span, word: &str, level: Option<&Expression<'arena>>) {
        let level = match level {
            None => 1,
            Some(Expression::Literal(Literal::Integer(n))) => n.value.unwrap_or(1),
            Some(_) => return,
        };
        let loops = self.functions.last().map_or(0, |s| s.loops);
        if loops == 0 {
            self.report(&at, format!("'{word}' not in the 'loop' or 'switch' context"));
        } else if level > loops {
            self.report(&at, format!("Cannot '{word}' {level} levels, only {loops} here"));
        }
    }

    fn assigned(&mut self, target: &Expression<'arena>) {
        match target {
            Expression::Variable(Variable::Direct(v)) if v.name == b"$this" => self.report(v, "Cannot re-assign $this"),
            Expression::Array(a) => self.destructured(&a.elements, target),
            Expression::LegacyArray(a) => self.destructured(&a.elements, target),
            Expression::List(a) => self.destructured(&a.elements, target),
            _ => {}
        }
    }

    fn destructured(&mut self, elements: &TokenSeparatedSequence<'arena, ArrayElement<'arena>>, at: &Expression<'arena>) {
        let keyed = elements.iter().filter(|e| matches!(e, ArrayElement::KeyValue(_))).count();
        let plain = elements.iter().filter(|e| matches!(e, ArrayElement::Value(_))).count();
        if keyed > 0 && plain > 0 {
            self.report(at, "Cannot mix keyed and unkeyed array entries in assignments");
        }
        for e in elements.iter() {
            match e {
                ArrayElement::KeyValue(kv) => self.assigned(kv.value),
                ArrayElement::Value(v) => self.assigned(v.value),
                _ => {}
            }
        }
    }

    /// A literal default that the type can't hold. `null` makes a parameter nullable.
    fn default_value(&mut self, what: &str, hint: &Hint<'arena>, value: &Expression<'arena>, null_ok: bool) {
        let mut allowed = HashSet::new();
        if !scalar_kinds(hint, &mut allowed) {
            return;
        }
        let kind = match value {
            Expression::Literal(l) => match l {
                Literal::String(_) => "string",
                Literal::Integer(_) => "int",
                Literal::Float(_) => "float",
                Literal::True(_) => "true",
                Literal::False(_) => "false",
                Literal::Null(_) => "null",
            },
            Expression::Array(_) | Expression::LegacyArray(_) => "array",
            _ => return,
        };
        let ok = allowed.contains(kind) || kind == "int" && allowed.contains("float") || kind == "null" && null_ok;
        if !ok {
            self.report(value, format!("Cannot use {kind} as default value for {what}"));
        }
    }

    fn class_named(&self, name: &str) -> Option<std::sync::Arc<ClassInfo>> {
        self.b.fqn_class_index().read().get(name.trim_start_matches('\\')).cloned()
    }

    /// Rules between a class and what it extends.
    fn inheritance(&mut self, class: &Class<'arena>) {
        let Some(parent_id) = class.extends.as_ref().and_then(|e| e.types.iter().next()) else { return };
        let parent_name = self.names.resolve(&parent_id.position()).map_or_else(|| text_of(parent_id.value()).into_owned(), |n| text_of(n).into_owned());
        let Some(parent) = self.class_named(&parent_name) else { return };
        let shown = parent.fqn().to_string();
        match parent.kind {
            ClassLikeKind::Class if parent.is_final => self.report(parent_id, format!("Class {} cannot extend final class {shown}", text_of(class.name.value))),
            ClassLikeKind::Class => {}
            // PHPantom reports the other kinds.
            _ => return,
        }
        let ancestors = self.ancestors(parent);
        for member in &class.members {
            match member {
                ClassLikeMember::Method(m) => self.overriding_method(m, &ancestors),
                ClassLikeMember::Property(p) => self.overriding_property(p, &ancestors),
                _ => {}
            }
        }
    }

    fn ancestors(&self, first: std::sync::Arc<ClassInfo>) -> Vec<std::sync::Arc<ClassInfo>> {
        let mut out = vec![first];
        while out.len() < 50
            && let Some(p) = out[out.len() - 1].parent_class.and_then(|p| self.class_named(&p))
        {
            out.push(p);
        }
        out
    }

    fn overriding_method(&mut self, m: &Method<'arena>, ancestors: &[std::sync::Arc<ClassInfo>]) {
        let name = text_of(m.name.value);
        let found = ancestors.iter().find_map(|c| {
            let theirs = c.methods.iter().find(|t| t.name.eq_ignore_ascii_case(&name) && !t.is_virtual && t.visibility != Visibility::Private)?;
            Some((c.clone(), theirs.clone()))
        });
        let Some((owner, theirs)) = found else { return };
        let there = format!("{}::{}()", owner.fqn(), theirs.name);
        if theirs.is_final {
            return self.report(&m.name, format!("Cannot override final method {there}"));
        }
        let is_static = m.modifiers.iter().any(|x| matches!(x, Modifier::Static(_)));
        if is_static != theirs.is_static {
            let (from, to) = if is_static { ("non-static", "static") } else { ("static", "non-static") };
            return self.report(&m.name, format!("Cannot make {from} method {there} {to}"));
        }
        if rank(&visibility(m.modifiers.iter())) > rank(&theirs.visibility) {
            return self.report(&m.name, format!("Access level to {name}() must be {} or weaker, as in {there}", shown(&theirs.visibility)));
        }
        // PHP doesn't compare constructors, unless they are abstract. Stubs mix the signatures of
        // several PHP versions, so only the project's own and its libraries' are compared.
        if name.eq_ignore_ascii_case("__construct") && !theirs.is_abstract || !self.is_from_a_file(&owner) {
            return;
        }
        if let Some(why) = incompatible(m, &theirs) {
            self.report(&m.name, format!("Declaration of {name}() must be compatible with {there}: {why}"));
        }
    }

    fn is_from_a_file(&self, class: &ClassInfo) -> bool {
        self.b.fqn_uri_index().read().get(&class.fqn()).is_some_and(|u| u.starts_with("file:"))
    }

    fn overriding_property(&mut self, p: &Property<'arena>, ancestors: &[std::sync::Arc<ClassInfo>]) {
        let mine = visibility(p.modifiers().iter());
        for v in p.variables() {
            let name = text_of(v.name).trim_start_matches('$').to_owned();
            let found = ancestors.iter().find_map(|c| {
                let theirs = c.properties.iter().find(|t| t.name.trim_start_matches('$') == name && t.name_offset != 0 && t.visibility != Visibility::Private)?;
                Some((c.fqn(), theirs.visibility))
            });
            if let Some((owner, theirs)) = found
                && rank(&mine) > rank(&theirs)
            {
                self.report(v, format!("Access level to ${name} must be {} or weaker, as in class {owner}", shown(&theirs)));
            }
        }
    }

    /// `function_exists('x')` and its like, which say that `x` may be missing.
    fn existence_guard(&mut self, call: &FunctionCall<'arena>) {
        let Expression::Identifier(id) = call.function else { return };
        let function = text_of(id.value()).trim_start_matches('\\').to_lowercase();
        match function.as_str() {
            "extension_loaded" => self.facts.guards_anything = true,
            "function_exists" | "class_exists" | "interface_exists" | "enum_exists" | "trait_exists" | "is_callable" | "defined" | "define" => {
                let name = match call.argument_list.arguments.iter().next().map(|a| a.value()) {
                    Some(Expression::Literal(Literal::String(s))) => s.value.map(|v| text_of(v).into_owned()),
                    Some(Expression::Access(Access::ClassConstant(c))) => {
                        self.names.resolve(&c.class.position()).map(|v| text_of(v).into_owned())
                    }
                    _ => None,
                };
                match name {
                    // The project's index has those.
                    Some(_) if function == "define" => {}
                    Some(n) => {
                        self.facts.guarded.insert(n.replace("\\\\", "\\").trim_start_matches('\\').to_lowercase());
                    }
                    None if function.starts_with("define") => self.facts.defines_anything = true,
                    None => self.facts.guards_anything = true,
                }
            }
            _ => {}
        }
    }
}

fn visibility<'x, 'arena: 'x>(modifiers: impl Iterator<Item = &'x Modifier<'arena>>) -> Visibility {
    let mut v = Visibility::Public;
    for m in modifiers {
        match m {
            Modifier::Private(_) => v = Visibility::Private,
            Modifier::Protected(_) => v = Visibility::Protected,
            _ => {}
        }
    }
    v
}

fn rank(v: &Visibility) -> u8 {
    match v {
        Visibility::Public => 0,
        Visibility::Protected => 1,
        Visibility::Private => 2,
    }
}

fn shown(v: &Visibility) -> &'static str {
    match v {
        Visibility::Public => "public",
        Visibility::Protected => "protected",
        Visibility::Private => "private",
    }
}

/// Why PHP refuses the method as an override, when that is certain.
fn incompatible(mine: &Method<'_>, theirs: &MethodInfo) -> Option<String> {
    let params: Vec<_> = mine.parameter_list.parameters.iter().collect();
    let variadic = params.iter().any(|p| p.ellipsis.is_some());
    let required = params.iter().rposition(|p| p.default_value.is_none() && p.ellipsis.is_none()).map_or(0, |i| i + 1);
    let their_required = theirs.parameters.iter().rposition(|p| p.is_required && !p.is_variadic).map_or(0, |i| i + 1);
    if required > their_required {
        return Some(format!("it requires {required} parameters instead of {their_required}"));
    }
    if params.len() < theirs.parameters.len() && !variadic {
        return Some(format!("it takes {} parameters instead of {}", params.len(), theirs.parameters.len()));
    }
    for (p, t) in params.iter().zip(theirs.parameters.iter()) {
        if p.ellipsis.is_some() || t.is_variadic {
            break;
        }
        if p.ampersand.is_some() != t.is_reference {
            return Some(format!("only one of them takes {} by reference", text_of(p.variable.name)));
        }
        let Some(hint) = &p.hint else { continue };
        let mut accepts = HashSet::new();
        let Some(theirs) = t.native_type_hint.as_ref().map(ToString::to_string) else { continue };
        if scalar_kinds(hint, &mut accepts)
            && let Some(given) = scalar_names(&theirs)
            && let Some(lost) = given.iter().find(|g| !accepts.contains(g.as_str()) && !(*g == "null" && p.default_value.is_some()))
        {
            return Some(format!("{} no longer accepts {lost}", text_of(p.variable.name)));
        }
    }
    if let (Some(r), Some(theirs)) = (&mine.return_type_hint, &theirs.native_return_type) {
        let mut returns = HashSet::new();
        if scalar_kinds(&r.hint, &mut returns)
            && let Some(allowed) = scalar_names(&theirs.to_string())
            && let Some(new) = returns.iter().find(|k| !allowed.iter().any(|a| a == *k))
        {
            return Some(format!("it may return {new}"));
        }
    }
    None
}

/// The types a hint consists of, if all of them are built-in values. `bool` counts as its two values.
fn scalar_kinds(hint: &Hint<'_>, out: &mut HashSet<&'static str>) -> bool {
    match hint {
        Hint::Nullable(n) => {
            out.insert("null");
            scalar_kinds(n.hint, out)
        }
        Hint::Parenthesized(p) => scalar_kinds(p.hint, out),
        Hint::Union(u) => scalar_kinds(u.left, out) && scalar_kinds(u.right, out),
        Hint::Bool(_) => out.insert("true") | out.insert("false") | true,
        Hint::Null(_) => out.insert("null") | true,
        Hint::True(_) => out.insert("true") | true,
        Hint::False(_) => out.insert("false") | true,
        Hint::Integer(_) => out.insert("int") | true,
        Hint::Float(_) => out.insert("float") | true,
        Hint::String(_) => out.insert("string") | true,
        Hint::Array(_) => out.insert("array") | true,
        _ => false,
    }
}

/// [`scalar_kinds`] for a type PHPantom has printed.
fn scalar_names(t: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for part in t.split('|') {
        let part = part.strip_prefix('?').inspect(|_| out.push("null".to_owned())).unwrap_or(part);
        match part.to_lowercase().as_str() {
            "bool" => out.extend(["true".to_owned(), "false".to_owned()]),
            p @ ("null" | "true" | "false" | "int" | "float" | "string" | "array") => out.push(p.to_owned()),
            _ => return None,
        }
    }
    Some(out)
}

macro_rules! loops {
    ($($enter:ident $leave:ident $t:ident),*) => {$(
        fn $enter(&mut self, _: &'ast $t<'arena>, _: &mut ()) {
            if let Some(s) = self.functions.last_mut() { s.loops += 1; }
        }
        fn $leave(&mut self, _: &'ast $t<'arena>, _: &mut ()) {
            if let Some(s) = self.functions.last_mut() { s.loops -= 1; }
        }
    )*};
}

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Checker<'_, 'arena> {
    loops!(walk_in_for walk_out_for For, walk_in_while walk_out_while While, walk_in_do_while walk_out_do_while DoWhile, walk_in_switch walk_out_switch Switch);

    fn walk_in_foreach(&mut self, f: &'ast Foreach<'arena>, _: &mut ()) {
        if let Some(s) = self.functions.last_mut() {
            s.loops += 1;
        }
        match &f.target {
            ForeachTarget::Value(v) => self.assigned(v.value),
            ForeachTarget::KeyValue(kv) => {
                self.assigned(kv.key);
                self.assigned(kv.value);
            }
        }
    }
    fn walk_out_foreach(&mut self, _: &'ast Foreach<'arena>, _: &mut ()) {
        if let Some(s) = self.functions.last_mut() {
            s.loops -= 1;
        }
    }

    fn walk_in_break(&mut self, b: &'ast Break<'arena>, _: &mut ()) {
        self.jump(b.r#break.span, "break", b.level);
    }
    fn walk_in_continue(&mut self, c: &'ast Continue<'arena>, _: &mut ()) {
        self.jump(c.r#continue.span, "continue", c.level);
    }

    fn walk_in_function(&mut self, _: &'ast Function<'arena>, _: &mut ()) {
        self.enter_function();
    }
    fn walk_out_function(&mut self, f: &'ast Function<'arena>, _: &mut ()) {
        self.leave_function(f.return_type_hint.as_ref());
    }
    fn walk_in_closure(&mut self, _: &'ast Closure<'arena>, _: &mut ()) {
        self.enter_function();
    }
    fn walk_out_closure(&mut self, f: &'ast Closure<'arena>, _: &mut ()) {
        self.leave_function(f.return_type_hint.as_ref());
    }
    fn walk_in_arrow_function(&mut self, _: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.enter_function();
    }
    fn walk_out_arrow_function(&mut self, f: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.leave_function(f.return_type_hint.as_ref());
    }
    fn walk_in_method(&mut self, _: &'ast Method<'arena>, _: &mut ()) {
        self.enter_function();
    }
    fn walk_out_method(&mut self, m: &'ast Method<'arena>, _: &mut ()) {
        self.leave_function(m.return_type_hint.as_ref());
    }
    // Property hooks are functions of their own.
    fn walk_in_property_hook(&mut self, _: &'ast PropertyHook<'arena>, _: &mut ()) {
        self.enter_function();
    }
    fn walk_out_property_hook(&mut self, _: &'ast PropertyHook<'arena>, _: &mut ()) {
        self.leave_function(None);
    }

    fn walk_in_yield(&mut self, _: &'ast Yield<'arena>, _: &mut ()) {
        if let Some(s) = self.functions.last_mut() {
            s.yields = true;
        }
    }

    fn walk_in_assignment(&mut self, a: &'ast Assignment<'arena>, _: &mut ()) {
        self.assigned(a.lhs);
    }

    fn walk_in_function_like_parameter(&mut self, p: &'ast FunctionLikeParameter<'arena>, _: &mut ()) {
        if let (Some(hint), Some(default)) = (&p.hint, &p.default_value) {
            // A promoted property may not become nullable this way.
            let null_ok = p.modifiers.iter().next().is_none();
            self.default_value(&format!("parameter {}", text_of(p.variable.name)), hint, default.value, null_ok);
        }
    }

    fn walk_in_plain_property(&mut self, p: &'ast PlainProperty<'arena>, _: &mut ()) {
        let Some(hint) = &p.hint else { return };
        for item in p.items.iter() {
            if let PropertyItem::Concrete(c) = item {
                self.default_value(&format!("property {}", text_of(c.variable.name)), hint, c.value, false);
            }
        }
    }

    fn walk_in_construct(&mut self, c: &'ast Construct<'arena>, _: &mut ()) {
        if matches!(c, Construct::Include(_) | Construct::IncludeOnce(_) | Construct::Require(_) | Construct::RequireOnce(_)) {
            self.facts.includes = true;
        }
    }

    fn walk_in_class(&mut self, c: &'ast Class<'arena>, _: &mut ()) {
        self.inheritance(c);
    }

    fn walk_in_function_call(&mut self, c: &'ast FunctionCall<'arena>, _: &mut ()) {
        self.existence_guard(c);
    }

    fn walk_in_declare(&mut self, d: &'ast Declare<'arena>, _: &mut ()) {
        for item in d.items.iter() {
            if item.name.value.eq_ignore_ascii_case(b"strict_types")
                && matches!(item.value, Expression::Literal(Literal::Integer(i)) if i.value == Some(1))
            {
                self.facts.strict_types = true;
            }
        }
    }
}
