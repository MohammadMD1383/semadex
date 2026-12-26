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
use phpantom_lsp::Backend;
use tower_lsp_server::gen_lsp_types::{Code, Diagnostic, DiagnosticSeverity, Message, Range};

use crate::certainty::FileFacts;
use crate::text::Lines;

/// Checks one file, for [`bugs`](crate::bugs) too, and collects what `certainty` needs to know about it.
pub fn check(b: &Backend, text: &str) -> (Vec<Diagnostic>, FileFacts) {
    let arena = LocalArena::new();
    let file = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(text.as_bytes().to_vec()));
    let program = parse_file(&arena, &file);
    let names = NameResolver::new(&arena).resolve(program);
    let mut own = Checker { names: &names, found: Vec::new(), facts: FileFacts::default(), functions: vec![Scope::default()] };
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
            // The attribute asks PHP not to check another one.
            && !(text.contains("DelayedTargetValidation") && (issue.message.starts_with("Cannot apply `#[") || issue.message.starts_with("Cannot apply #[") || issue.message.contains("is not supported for property hooks")))
            // Mago takes only the first operand of `(void) $a |> f(...)` for what is cast.
            && !(issue.message.contains("'void' cast") || issue.message.contains("`void` cast")) | !starts_line(text, span)
        {
            if let Some((since, needed)) = allowed_since(&issue.message, text, span) {
                if version < since {
                    found.push((span, needed.to_owned(), DiagnosticSeverity::Warning));
                }
                continue;
            }
            // PHP only warns about those, and still calls them.
            let is_refused = !(issue.message.starts_with("Magic method") && issue.message.contains("must be public")) && !issue.message.contains("is not a supported `declare` directive");
            let severity = if is_refused && always.contains(&(Some(span), issue.message.clone())) { DiagnosticSeverity::Error } else { DiagnosticSeverity::Warning };
            found.push((span, issue.message.trim_end_matches('.').replace('`', "'"), severity));
        }
    }
    found.extend(crate::overriding::check(b, program, &names));
    let told: HashSet<(u32, bool)> = found.iter().map(|(s, _, severity)| (s.start.offset, *severity == DiagnosticSeverity::Error)).collect();
    for (at, message, always) in crate::refused::check(program, version) {
        if !told.contains(&(at.start.offset, true)) && (always || !told.contains(&(at.start.offset, false))) {
            found.push((at, message, if always { DiagnosticSeverity::Error } else { DiagnosticSeverity::Warning }));
        }
    }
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

/// Whether nothing but spaces comes before it on its line.
fn starts_line(text: &str, at: Span) -> bool {
    text[..at.start.offset as usize].rsplit('\n').next().is_some_and(|l| l.trim().is_empty())
}

/// One function body, or the top level of the file.
#[derive(Default)]
struct Scope {
    loops: u64,
    yields: bool,
}

struct Checker<'a, 'arena> {
    names: &'a ResolvedNames<'arena>,
    found: Vec<(Span, String)>,
    facts: FileFacts,
    functions: Vec<Scope>,
}

/// What Mago refuses for all versions, and newer ones take.
fn allowed_since(message: &str, text: &str, span: Span) -> Option<(PHPVersion, &'static str)> {
    let code = text.get(span.start.offset as usize..span.end.offset as usize).unwrap_or_default();
    if message.contains("not allowed in a trait") && message.contains("'final'") | message.contains("`final`") {
        return Some((PHPVersion::PHP83, "'final' in a trait 'as' adaptation is only available in PHP 8.3 and above"));
    }
    if message.starts_with("Parameter ") && message.contains("cannot have the") && message.contains("final") {
        return Some((PHPVersion::PHP85, "'final' on a parameter is only available in PHP 8.5 and above"));
    }
    if message.contains("cannot be part of an intersection") && ["self", "parent"].iter().any(|w| message.contains(&format!("`{w}`")) || message.contains(&format!("'{w}'"))) {
        return Some((PHPVersion::PHP86, "'self' and 'parent' in an intersection are only available in PHP 8.6 and above"));
    }
    if (message.contains("constant expression") || message.contains("non-constant")) && code.match_indices('?').any(|(i, _)| code[..i].trim_end().ends_with(['(', ',', ':']) && code[i + 1..].trim_start().starts_with([')', ','])) {
        return Some((PHPVersion::PHP86, "A call with '?' in a constant expression is only available in PHP 8.6 and above"));
    }
    None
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
        let mut level = level;
        while let Some(Expression::Parenthesized(p)) = level {
            level = Some(p.expression);
        }
        let level = match level {
            None => 1,
            Some(Expression::Literal(Literal::Integer(n))) => n.value.unwrap_or(1),
            Some(e) => return self.report(e, format!("'{word}' takes a whole number only")),
        };
        let loops = self.functions.last().map_or(0, |s| s.loops);
        if level == 0 {
            self.report(&at, format!("'{word}' operator accepts only positive integers"));
        } else if loops == 0 {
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

    fn walk_in_construct(&mut self, c: &'ast Construct<'arena>, _: &mut ()) {
        if matches!(c, Construct::Include(_) | Construct::IncludeOnce(_) | Construct::Require(_) | Construct::RequireOnce(_)) {
            self.facts.includes = true;
        }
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
