//! Code that PHP refuses to compile and that neither the parser nor Mago's semantics checker reports:
//! values that can't be written to, comparisons in a row, what a constant may not hold.

use std::collections::{HashMap, HashSet};

use mago_php_version::PHPVersion;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::walker::MutWalker;

const TEMPORARY: &str = "Cannot use temporary expression in write context";
const NULLSAFE: &str = "Can't use nullsafe operator in write context";
const NOT_CONSTANT: &str = "Constant expression contains invalid operations";
/// Words that can't be a name anywhere but behind `->` and `::`. PHP takes `readonly` as the name of a function.
const KEYWORDS: &str = " __class__ __dir__ __file__ __function__ __halt_compiler __line__ __method__ __namespace__ __property__ __trait__ abstract and array as break callable case catch class clone const continue declare default die do echo else elseif empty enddeclare endfor endforeach endif endswitch endwhile eval exit extends final finally fn for foreach function global goto if implements include include_once instanceof insteadof interface isset list match namespace new or print private protected public require require_once return static switch throw trait try unset use var while xor yield ";
const SINCE: [PHPVersion; 8] = [PHPVersion::PHP74, PHPVersion::PHP80, PHPVersion::PHP81, PHPVersion::PHP82, PHPVersion::PHP83, PHPVersion::PHP84, PHPVersion::PHP85, PHPVersion::PHP86];
const SUPERGLOBALS: [&[u8]; 9] = [b"$GLOBALS", b"$_SERVER", b"$_GET", b"$_POST", b"$_FILES", b"$_COOKIE", b"$_SESSION", b"$_REQUEST", b"$_ENV"];

/// What is wrong, and whether each version of PHP refuses it: older ones don't know the newer syntax.
pub fn check<'arena>(program: &Program<'arena>, version: PHPVersion) -> Vec<(Span, String, bool)> {
    let mut r = Refused { found: Vec::new(), written: HashSet::new(), taken_apart: HashSet::new(), functions: vec![Body::default()], namespace: Vec::new(), imported: HashMap::new(), named: HashSet::new(), version, loops: 0, outer: HashSet::new(), is_nowdoc: false, newer: Vec::new() };
    r.declared(program.statements.iter());
    r.strict_types(program.statements.iter(), true);
    r.outermost(program.statements.iter());
    r.walk_program(program, &mut ());
    r.jumps();
    r.found.into_iter().map(|(at, m)| (at, m, true)).chain(r.newer.into_iter().map(|(at, m)| (at, m, false))).collect()
}

/// One function body, or the top level of the file.
#[derive(Default)]
struct Body {
    /// With the loops that each is in.
    labels: HashMap<Vec<u8>, Vec<u32>>,
    gotos: Vec<(Span, Vec<u8>, Vec<u32>)>,
    loops: Vec<u32>,
    /// Those of them that are `finally` blocks.
    finals: HashSet<u32>,
    statics: HashSet<Vec<u8>>,
    returns_reference: bool,
    /// A function that is no method and no closure: `self` means nothing there.
    has_no_class: bool,
}

struct Refused {
    found: Vec<(Span, String)>,
    /// `$a[]` that something is written to.
    written: HashSet<Span>,
    /// Arrays that are the target of an assignment.
    taken_apart: HashSet<Span>,
    functions: Vec<Body>,
    /// Those of the current namespace.
    namespace: Vec<u8>,
    imported: HashMap<(Symbol, Vec<u8>), Vec<u8>>,
    named: HashSet<(Symbol, Vec<u8>)>,
    version: PHPVersion,
    /// How many were seen, which numbers them.
    loops: u32,
    /// Statements that are in no block and no function.
    outer: HashSet<Span>,
    is_nowdoc: bool,
    /// What the project's version doesn't have yet.
    newer: Vec<(Span, String)>,
}

/// What a `use` brings in. Each kind has names of its own.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Symbol {
    Class,
    Function,
    Constant,
}

impl Symbol {
    fn of(t: Option<&UseType<'_>>) -> Self {
        match t {
            None => Symbol::Class,
            Some(UseType::Function(_)) => Symbol::Function,
            Some(UseType::Const(_)) => Symbol::Constant,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Symbol::Class => "class",
            Symbol::Function => "function",
            Symbol::Constant => "constant",
        }
    }

    fn key(self, name: &[u8]) -> (Self, Vec<u8>) {
        (self, if self == Symbol::Constant { name.to_vec() } else { name.to_ascii_lowercase() })
    }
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

/// Whether some of the arguments of a call are left for later: `f(?, 1)`.
fn has_placeholder(e: &Expression<'_>) -> bool {
    struct Placeholders(bool);
    impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Placeholders {
        fn walk_in_partial_argument_list(&mut self, a: &'ast PartialArgumentList<'arena>, _: &mut ()) {
            self.0 |= a.arguments.iter().any(|a| matches!(a, PartialArgument::Placeholder(_) | PartialArgument::NamedPlaceholder(_)));
        }
    }
    let mut p = Placeholders(false);
    p.walk_expression(e, &mut ());
    p.0
}

/// Whether something in a list that is filled gets a reference: `[&$a] = $b`.
fn takes_references(e: &Expression<'_>) -> bool {
    elements(e).is_some_and(|all| {
        all.iter().any(|e| {
            let value = match e {
                ArrayElement::KeyValue(kv) => kv.value,
                ArrayElement::Value(v) => v.value,
                _ => return false,
            };
            referred(value).is_some() || takes_references(value)
        })
    })
}

fn is_this(e: &Expression<'_>) -> bool {
    matches!(e, Expression::Variable(Variable::Direct(v)) if v.name == b"$this")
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
            Expression::Access(Access::Property(p)) => self.changed_object(p.object),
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
    fn changed_object(&mut self, e: &Expression<'_>) {
        match e {
            Expression::ConstantAccess(_) | Expression::Access(Access::ClassConstant(_)) => self.needs(e, PHPVersion::PHP86, "A change of an object in a constant"),
            Expression::ArrayAccess(a) => self.changed_object(a.array),
            _ => self.changed(e),
        }
    }

    fn changed(&mut self, e: &Expression<'_>) {
        match e {
            Expression::Variable(_) | Expression::Access(Access::StaticProperty(_)) | Expression::Call(_) => {}
            Expression::Access(Access::Property(p)) => self.changed_object(p.object),
            Expression::ArrayAccess(a) => self.changed(a.array),
            Expression::ArrayAppend(a) => {
                self.written.insert(a.span());
                self.changed(a.array);
            }
            Expression::Pipe(_) => {}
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
        if matches!(e, Expression::LegacyArray(_)) {
            self.report(e, "Cannot assign to array(), use [] instead");
        }
        let has_keys = all.iter().any(|e| matches!(e, ArrayElement::KeyValue(_)));
        for element in all.iter() {
            match element {
                ArrayElement::KeyValue(KeyValueArrayElement { value, .. }) | ArrayElement::Value(ValueArrayElement { value, .. }) => {
                    if matches!((e, value), (Expression::List(_), Expression::Array(_)) | (Expression::Array(_), Expression::List(_))) {
                        self.report(value, "Cannot mix [] and list()");
                    }
                    self.assigned(value);
                }
                ArrayElement::Missing(m) if has_keys => self.report(m, "Cannot use empty array entries in keyed array assignment"),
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
        if has_placeholder(e) {
            self.needs(e, PHPVersion::PHP86, "A call with '?' in a constant expression");
        } else if !e.is_constant(&PHPVersion::PHP86, true) {
            self.report(e, NOT_CONSTANT);
        } else if let Some(since) = self.constant_since(e) {
            self.needs(e, since, "This constant expression");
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

    /// `strict_types` counts for a whole file, so nothing may come before it.
    fn strict_types<'x, 'arena: 'x>(&mut self, all: impl Iterator<Item = &'x Statement<'arena>>, mut first: bool) {
        let mut is_tag = false;
        for s in all {
            // PHP leaves out the end of the line after `?>`.
            let after_tag = std::mem::replace(&mut is_tag, matches!(s, Statement::ClosingTag(_)));
            match s {
                Statement::OpeningTag(_) | Statement::ClosingTag(_) => {}
                Statement::Declare(d) => {
                    let strict = d.items.iter().find(|i| i.name.value.eq_ignore_ascii_case(b"strict_types"));
                    if let Some(i) = strict {
                        if !first {
                            self.report(i, "strict_types declaration must be the very first statement in the script");
                        } else if !matches!(d.body, DeclareBody::Statement(Statement::Noop(_))) {
                            self.report(i, "strict_types declaration must not use block mode");
                        }
                    }
                }
                Statement::Namespace(n) => {
                    first = false;
                    self.strict_types(n.statements().iter(), false);
                }
                // A line such as `#!/usr/bin/env php`.
                Statement::Inline(i) if first && (i.value.starts_with(b"#!") || (after_tag && [b"\n".as_slice(), b"\r\n"].contains(&i.value))) => {}
                Statement::Noop(_) => {}
                _ => first = false,
            }
        }
    }

    fn import(&mut self, kind: Symbol, prefix: Option<&Identifier<'_>>, item: &UseItem<'_>) {
        if prefix.is_some() && matches!(item.name, Identifier::FullyQualified(_)) {
            self.report(&item.name, "A name inside of {} can't begin with a backslash");
        }
        let mut full = prefix.map(|p| [p.value().trim_ascii_start(), b"\\"].concat()).unwrap_or_default();
        full.extend_from_slice(item.name.value());
        let full = full.strip_prefix(b"\\").unwrap_or(&full).to_vec();
        let last = full.rsplit(|b| *b == b'\\').next().unwrap_or(&full).to_vec();
        let name = item.alias.as_ref().map_or(last, |a| a.identifier.value.to_vec());
        let shown = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let reserved: [&[u8]; 15] = [b"self", b"static", b"parent", b"bool", b"false", b"float", b"int", b"null", b"string", b"true", b"void", b"never", b"iterable", b"object", b"mixed"];
        if kind == Symbol::Class && reserved.contains(&name.to_ascii_lowercase().as_slice()) {
            return self.report(item, format!("Cannot use {} as {} because '{1}' is a special class name", shown(&full), shown(&name)));
        }
        let key = kind.key(&name);
        if self.named.contains(&key) && !self.is_own(&full, &name) {
            return self.report(item, format!("Cannot use {} as {} because the name is already in use", shown(&full), shown(&name)));
        }
        self.imported.insert(key, full);
    }

    /// Whether the full name is what `name` stands for in this namespace anyway.
    fn is_own(&self, full: &[u8], name: &[u8]) -> bool {
        let own = if self.namespace.is_empty() { name.to_vec() } else { [&self.namespace, b"\\".as_slice(), name].concat() };
        full.eq_ignore_ascii_case(&own)
    }

    fn name(&mut self, kind: Symbol, name: &LocalIdentifier<'_>) {
        let key = kind.key(name.value);
        if self.imported.get(&key).is_some_and(|full| !self.is_own(full, name.value)) {
            self.report(name, format!("Cannot declare {} {} because the name is already in use, by an import", kind.word(), String::from_utf8_lossy(name.value)));
        }
        self.named.insert(key);
    }

    fn keyword(&mut self, name: &LocalIdentifier<'_>, others: &[&str]) {
        let word = String::from_utf8_lossy(name.value).to_ascii_lowercase();
        if KEYWORDS.contains(&format!(" {word} ")) || others.contains(&word.as_str()) {
            self.report(name, format!("'{}' is a word of the language and can't be a name here", String::from_utf8_lossy(name.value)));
        }
    }

    /// `self`, `static` or `parent` in a function outside of classes.
    fn without_class(&mut self, at: &impl HasSpan, word: &str) {
        if self.functions.last().is_some_and(|f| f.has_no_class) {
            self.report(at, format!("Cannot use \"{word}\" when no class scope is active"));
        }
    }

    /// The first version that takes the expression as a constant one, if the project's doesn't.
    fn constant_since(&self, e: &Expression<'_>) -> Option<PHPVersion> {
        if e.is_constant(&self.version, true) { None } else { SINCE.into_iter().find(|v| e.is_constant(v, true)) }
    }

    fn needs(&mut self, at: &impl HasSpan, since: PHPVersion, what: &str) {
        if self.version < since {
            self.newer.push((at.span(), format!("{what} is only available in PHP {}.{} and above", since.major(), since.minor())));
        }
    }

    /// `use` and `const` may only stand outside of blocks, and next to `namespace A { }` nothing may.
    fn outermost<'x, 'arena: 'x>(&mut self, all: impl Iterator<Item = &'x Statement<'arena>>) {
        let all: Vec<_> = all.collect();
        let has_blocks = all.iter().any(|s| matches!(s, Statement::Namespace(n) if matches!(n.body, NamespaceBody::BraceDelimited(_))));
        for s in all {
            match s {
                Statement::Namespace(n) => self.outermost(n.statements().iter()),
                Statement::Use(u) => drop(self.outer.insert(u.span())),
                Statement::Constant(c) => drop(self.outer.insert(c.span())),
                Statement::HaltCompiler(_) => break,
                Statement::OpeningTag(_) | Statement::ClosingTag(_) | Statement::Declare(_) | Statement::Noop(_) => {}
                Statement::Inline(i) if i.value.trim_ascii().is_empty() || i.value.starts_with(b"#!") => {}
                s if has_blocks => self.report(s, "No code may exist outside of namespace {}"),
                _ => {}
            }
        }
    }

    fn enter_loop(&mut self) {
        self.loops += 1;
        let id = self.loops;
        if let Some(f) = self.functions.last_mut() {
            f.loops.push(id);
        }
    }

    fn leave_loop(&mut self) {
        if let Some(f) = self.functions.last_mut() {
            f.loops.pop();
        }
    }

    /// The `goto`s of the function that ends here.
    fn jumps(&mut self) {
        let Some(f) = self.functions.pop() else { return };
        for (at, name, from) in &f.gotos {
            match f.labels.get(name) {
                None => self.report(at, format!("'goto' to undefined label '{}'", String::from_utf8_lossy(name))),
                Some(to) if !from.starts_with(to) => self.report(at, "'goto' into a loop, a switch or a finally block is disallowed"),
                Some(to) if from[to.len()..].iter().any(|l| f.finals.contains(l)) => self.report(at, "'goto' out of a finally block is disallowed"),
                Some(_) => {}
            }
        }
    }

    /// `\u{1F600}` in a text.
    fn escapes(&mut self, at: &impl HasSpan, raw: &[u8]) {
        let mut i = 0;
        while i + 1 < raw.len() {
            if raw[i] != b'\\' {
                i += 1;
                continue;
            }
            if raw[i + 1..].starts_with(b"u{") {
                let digits = raw[i + 3..].iter().take_while(|b| b.is_ascii_hexdigit()).count();
                let number = std::str::from_utf8(&raw[i + 3..i + 3 + digits]).unwrap_or_default().trim_start_matches('0');
                if digits == 0 || raw.get(i + 3 + digits) != Some(&b'}') {
                    return self.report(at, "Invalid UTF-8 codepoint escape sequence: write it as \\u{1F600}");
                }
                if number.len() > 6 || u32::from_str_radix(number, 16).is_ok_and(|n| n > 0x10FFFF) {
                    return self.report(at, "Invalid UTF-8 codepoint escape sequence: Codepoint too large");
                }
            }
            i += 2;
        }
    }

    fn names_in_text(&mut self, parts: &Sequence<'_, StringPart<'_>>) {
        for p in parts {
            if let StringPart::Expression(Expression::Variable(Variable::Indirect(v))) = p {
                self.named_in_text(v.expression);
            }
        }
    }

    /// `${name}` in a text is a variable.
    fn named_in_text(&mut self, e: &Expression<'_>) {
        match e {
            Expression::ArrayAccess(a) => self.named_in_text(a.array),
            Expression::Identifier(i) => drop(self.outer.insert(i.span())),
            Expression::ConstantAccess(c) => drop(self.outer.insert(c.name.span())),
            _ => {}
        }
    }

    /// `break` and `continue` leave the innermost loops, but no `finally`.
    fn left(&mut self, at: &impl HasSpan, level: Option<&Expression<'_>>) {
        let levels = match level {
            Some(Expression::Literal(Literal::Integer(i))) => i.value.unwrap_or(1),
            _ => 1,
        };
        let Some(f) = self.functions.last() else { return };
        let mut open = f.loops.iter().rev();
        let is_out = (0..levels).any(|_| open.next().is_some_and(|l| f.finals.contains(l)));
        if is_out && f.loops.iter().any(|l| !f.finals.contains(l)) {
            self.report(at, "jump out of a finally block is disallowed");
        }
    }

    /// Newer versions have functions with the names of keywords.
    fn called(&mut self, function: &Expression<'_>) {
        let Expression::Identifier(Identifier::Local(i)) = function else { return };
        let since = match i.value.to_ascii_lowercase().as_slice() {
            b"clone" => PHPVersion::PHP85,
            b"exit" | b"die" => PHPVersion::PHP84,
            _ => return,
        };
        self.outer.insert(i.span);
        self.needs(i, since, "This as a function");
    }

    fn printed<'arena>(&mut self, at: &impl HasSpan, values: &TokenSeparatedSequence<'arena, &'arena Expression<'arena>>) {
        if values.is_empty() || values.has_trailing_token() {
            self.report(at, "echo needs an expression here");
        }
    }

    /// What a function that returns a reference gives.
    fn returned(&mut self, e: &Expression<'_>) {
        if is_nullsafe(e) {
            self.report(e, "Cannot take reference of a nullsafe chain");
        }
        self.appended(e);
    }

    fn yielded(&mut self, e: &Expression<'_>) {
        if self.functions.last().is_some_and(|f| f.returns_reference) {
            self.returned(e);
        } else {
            self.appended(e);
        }
    }

    fn enter(&mut self, returns_reference: bool) {
        self.functions.push(Body { returns_reference, ..Body::default() });
    }

    fn leave(&mut self) {
        self.jumps();
    }
}

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Refused {
    fn walk_in_namespace(&mut self, n: &'ast Namespace<'arena>, _: &mut ()) {
        self.namespace = n.name.as_ref().map(|n| n.value().to_vec()).unwrap_or_default();
        self.imported.clear();
        self.named.clear();
        // PHP 8 takes any word there.
        if let Some(Identifier::Local(i)) = &n.name
            && !i.value.eq_ignore_ascii_case(b"namespace")
        {
            self.outer.insert(i.span);
        }
    }
    fn walk_in_goto(&mut self, g: &'ast Goto<'arena>, _: &mut ()) {
        if let Some(f) = self.functions.last_mut() {
            f.gotos.push((g.label.span, g.label.value.to_vec(), f.loops.clone()));
        }
    }
    fn walk_in_break(&mut self, b: &'ast Break<'arena>, _: &mut ()) {
        self.left(b, b.level);
    }
    fn walk_in_continue(&mut self, c: &'ast Continue<'arena>, _: &mut ()) {
        self.left(c, c.level);
    }
    fn walk_in_try_finally_clause(&mut self, _: &'ast TryFinallyClause<'arena>, _: &mut ()) {
        self.enter_loop();
        let id = self.loops;
        if let Some(f) = self.functions.last_mut() {
            f.finals.insert(id);
        }
    }
    fn walk_out_try_finally_clause(&mut self, _: &'ast TryFinallyClause<'arena>, _: &mut ()) {
        self.leave_loop();
    }
    fn walk_in_list(&mut self, l: &'ast List<'arena>, _: &mut ()) {
        if !self.taken_apart.contains(&l.span()) {
            self.report(l, "Cannot use list() as standalone expression");
        }
    }
    fn walk_in_braced_expression_string_part(&mut self, p: &'ast BracedExpressionStringPart<'arena>, _: &mut ()) {
        self.named_in_text(p.expression);
    }
    fn walk_in_interpolated_string(&mut self, s: &'ast InterpolatedString<'arena>, _: &mut ()) {
        self.names_in_text(&s.parts);
    }
    fn walk_in_shell_execute_string(&mut self, s: &'ast ShellExecuteString<'arena>, _: &mut ()) {
        self.names_in_text(&s.parts);
    }
    fn walk_in_function_partial_application(&mut self, c: &'ast FunctionPartialApplication<'arena>, _: &mut ()) {
        self.called(c.function);
    }
    fn walk_in_for(&mut self, _: &'ast For<'arena>, _: &mut ()) {
        self.enter_loop();
    }
    fn walk_out_for(&mut self, _: &'ast For<'arena>, _: &mut ()) {
        self.leave_loop();
    }
    fn walk_in_while(&mut self, _: &'ast While<'arena>, _: &mut ()) {
        self.enter_loop();
    }
    fn walk_out_while(&mut self, _: &'ast While<'arena>, _: &mut ()) {
        self.leave_loop();
    }
    fn walk_in_do_while(&mut self, _: &'ast DoWhile<'arena>, _: &mut ()) {
        self.enter_loop();
    }
    fn walk_out_do_while(&mut self, _: &'ast DoWhile<'arena>, _: &mut ()) {
        self.leave_loop();
    }
    fn walk_in_switch(&mut self, _: &'ast Switch<'arena>, _: &mut ()) {
        self.enter_loop();
    }
    fn walk_out_switch(&mut self, _: &'ast Switch<'arena>, _: &mut ()) {
        self.leave_loop();
    }
    fn walk_out_foreach(&mut self, _: &'ast Foreach<'arena>, _: &mut ()) {
        self.leave_loop();
    }
    fn walk_in_literal_string(&mut self, l: &'ast LiteralString<'arena>, _: &mut ()) {
        if l.kind == LiteralStringKind::DoubleQuoted {
            self.escapes(l, l.raw);
        }
    }
    fn walk_in_document_string(&mut self, d: &'ast DocumentString<'arena>, _: &mut ()) {
        self.names_in_text(&d.parts);
        self.is_nowdoc = d.kind == DocumentKind::Nowdoc;
    }
    fn walk_out_document_string(&mut self, _: &'ast DocumentString<'arena>, _: &mut ()) {
        self.is_nowdoc = false;
    }
    fn walk_in_literal_string_part(&mut self, l: &'ast LiteralStringPart<'arena>, _: &mut ()) {
        if !self.is_nowdoc {
            self.escapes(l, l.raw);
        }
    }
    fn walk_in_attribute_list(&mut self, a: &'ast AttributeList<'arena>, _: &mut ()) {
        // PHP 7 reads it as a comment.
        if a.attributes.is_empty() && self.version >= PHPVersion::PHP80 {
            self.report(a, "An attribute list can't be empty");
        }
    }
    fn walk_in_echo(&mut self, e: &'ast Echo<'arena>, _: &mut ()) {
        self.printed(e, &e.values);
    }
    fn walk_in_echo_tag(&mut self, e: &'ast EchoTag<'arena>, _: &mut ()) {
        self.printed(e, &e.values);
    }
    fn walk_in_partial_argument_list(&mut self, a: &'ast PartialArgumentList<'arena>, _: &mut ()) {
        if let Some(p) = a.arguments.iter().rev().skip(1).find(|a| matches!(a, PartialArgument::VariadicPlaceholder(_))) {
            self.report(p, "'...' must be the last argument");
        }
    }
    fn walk_in_function_call(&mut self, c: &'ast FunctionCall<'arena>, _: &mut ()) {
        self.called(c.function);
        if matches!(c.function, Expression::Literal(Literal::Integer(_) | Literal::Float(_))) {
            self.report(c.function, "A number can't be called");
        }
    }
    fn walk_in_intersection_hint(&mut self, h: &'ast IntersectionHint<'arena>, _: &mut ()) {
        for side in [h.left, h.right] {
            if let Hint::Parenthesized(p) = side {
                self.report(p, "Only an intersection can be part of a union, not the other way round: (A&C)|(B&C)");
            }
        }
        // `A&B&C` is `(A&B)&C`.
        let mut rest = h.left;
        while let Some(before) = match rest {
            Hint::Intersection(i) => Some(i.right),
            other => Some(other),
        } {
            if let (Hint::Identifier(a), Hint::Identifier(b)) = (before, h.right)
                && a.value().eq_ignore_ascii_case(b.value())
            {
                self.report(h.right, format!("Duplicate type {} is redundant", String::from_utf8_lossy(b.value())));
            }
            match rest {
                Hint::Intersection(i) => rest = i.left,
                _ => break,
            }
        }
    }
    fn walk_in_trait_use_alias_adaptation(&mut self, a: &'ast TraitUseAliasAdaptation<'arena>, _: &mut ()) {
        if a.alias.is_none() && a.modifier.is_none() {
            self.report(a, "'as' needs a new name or a visibility");
        }
    }
    fn walk_in_plain_property(&mut self, p: &'ast PlainProperty<'arena>, _: &mut ()) {
        if let Some(Hint::Nullable(n)) = &p.hint
            && matches!(n.hint, Hint::Static(_))
        {
            self.report(n, "Property type cannot be static");
        }
        if p.modifiers.is_empty() && p.var.is_none() {
            self.report(p, "A property needs 'public', 'protected', 'private' or another modifier");
        }
    }
    fn walk_in_static(&mut self, s: &'ast Static<'arena>, _: &mut ()) {
        for i in s.items.iter() {
            let v = i.variable();
            if let StaticItem::Concrete(c) = i {
                let since = if c.value.is_constant(&PHPVersion::PHP86, true) { self.constant_since(c.value) } else { Some(PHPVersion::PHP83) };
                if let Some(since) = since {
                    self.needs(c.value, since.min(PHPVersion::PHP83), "This value of a static variable");
                }
            }
            if self.version >= PHPVersion::PHP83 && self.functions.last_mut().is_some_and(|f| !f.statics.insert(v.name.to_vec())) {
                self.report(v, format!("Duplicate declaration of static variable {}", String::from_utf8_lossy(v.name)));
            }
        }
    }
    fn walk_in_use(&mut self, u: &'ast Use<'arena>, _: &mut ()) {
        if !self.outer.contains(&u.span()) {
            self.report(u, "'use' can only stand outside of functions and blocks");
        }
        let is_empty = match &u.items {
            UseItems::Sequence(l) => l.items.is_empty(),
            UseItems::TypedSequence(l) => l.items.is_empty(),
            UseItems::TypedList(l) => l.items.is_empty(),
            UseItems::MixedList(l) => l.items.is_empty(),
        };
        if is_empty {
            self.report(u, "'use' needs a name");
        }
        match &u.items {
            UseItems::Sequence(l) => l.items.iter().for_each(|i| self.import(Symbol::Class, None, i)),
            UseItems::TypedSequence(l) => l.items.iter().for_each(|i| self.import(Symbol::of(Some(&l.r#type)), None, i)),
            UseItems::TypedList(l) => l.items.iter().for_each(|i| self.import(Symbol::of(Some(&l.r#type)), Some(&l.namespace), i)),
            UseItems::MixedList(l) => l.items.iter().for_each(|i| self.import(Symbol::of(i.r#type.as_ref()), Some(&l.namespace), &i.item)),
        }
    }
    fn walk_in_use_item(&mut self, i: &'ast UseItem<'arena>, _: &mut ()) {
        if let Some(a) = &i.alias {
            self.keyword(&a.identifier, &["readonly"]);
        }
    }
    fn walk_in_identifier(&mut self, i: &'ast Identifier<'arena>, _: &mut ()) {
        if let Identifier::Local(i) = i
            && !self.outer.contains(&i.span)
        {
            self.keyword(i, &[]);
        }
    }
    fn walk_in_constant_access(&mut self, c: &'ast ConstantAccess<'arena>, _: &mut ()) {
        if let Identifier::Local(i) = &c.name
            && i.value.eq_ignore_ascii_case(b"readonly")
            && !self.outer.contains(&i.span)
        {
            self.keyword(i, &["readonly"]);
        }
    }
    fn walk_in_attribute(&mut self, a: &'ast Attribute<'arena>, _: &mut ()) {
        if let Identifier::Local(i) = &a.name
            && i.value.eq_ignore_ascii_case(b"readonly")
        {
            self.keyword(i, &["readonly"]);
        }
    }
    fn walk_in_trait_use(&mut self, t: &'ast TraitUse<'arena>, _: &mut ()) {
        for n in t.trait_names.iter() {
            if let Identifier::Local(i) = n
                && [b"self".as_slice(), b"parent"].contains(&i.value.to_ascii_lowercase().as_slice())
            {
                self.report(i, format!("Cannot use '{}' as trait name, as it is reserved", String::from_utf8_lossy(i.value)));
            }
        }
    }
    fn walk_in_expression(&mut self, e: &'ast Expression<'arena>, _: &mut ()) {
        match e {
            Expression::Throw(t) if !self.outer.contains(&t.span()) => self.needs(t, PHPVersion::PHP80, "'throw' as an expression"),
            Expression::Self_(k) => self.without_class(k, "self"),
            Expression::Static(k) => self.without_class(k, "static"),
            Expression::Parent(k) => self.without_class(k, "parent"),
            _ => {}
        }
    }
    fn walk_in_statement_expression(&mut self, s: &'ast ExpressionStatement<'arena>, _: &mut ()) {
        if let Expression::Throw(t) = s.expression {
            self.outer.insert(t.span());
        }
    }
    fn walk_in_instantiation(&mut self, i: &'ast Instantiation<'arena>, _: &mut ()) {
        if matches!(i.class, Expression::Parenthesized(_)) {
            self.needs(i.class, PHPVersion::PHP80, "An expression after 'new'");
        }
    }
    fn walk_in_literal_integer(&mut self, n: &'ast LiteralInteger<'arena>, _: &mut ()) {
        if n.raw.starts_with(b"0o") || n.raw.starts_with(b"0O") {
            self.needs(n, PHPVersion::PHP81, "The prefix '0o'");
        }
    }
    fn walk_in_class_constant_access(&mut self, c: &'ast ClassConstantAccess<'arena>, _: &mut ()) {
        if matches!(c.constant, ClassLikeConstantSelector::Expression(_)) {
            self.needs(c, PHPVersion::PHP83, "A constant named by an expression");
        }
    }
    fn walk_in_property(&mut self, p: &'ast Property<'arena>, _: &mut ()) {
        if let Some(m) = p.modifiers().iter().find(|m| matches!(m, Modifier::Final(_))) {
            self.needs(m, PHPVersion::PHP84, "'final' on a property");
        }
    }
    fn walk_in_hint(&mut self, h: &'ast Hint<'arena>, _: &mut ()) {
        match h {
            Hint::Self_(k) => self.without_class(k, "self"),
            Hint::Static(k) => self.without_class(k, "static"),
            Hint::Parent(k) => self.without_class(k, "parent"),
            Hint::Identifier(i) if !matches!(i, Identifier::Local(_)) => {
                let shown = String::from_utf8_lossy(i.value()).to_ascii_lowercase();
                let name = shown.strip_prefix("namespace\\").or_else(|| shown.strip_prefix('\\')).unwrap_or_default();
                if ["int", "string", "bool", "float", "iterable", "void", "never", "object", "mixed", "null", "false", "true", "static", "self", "parent"].contains(&name) {
                    self.report(h, format!("Type declaration '{name}' must be unqualified"));
                }
            }
            Hint::Nullable(n) if matches!(n.hint, Hint::Null(_)) => self.report(h, "null cannot be marked as nullable"),
            _ => {}
        }
    }
    fn walk_in_enum_case(&mut self, c: &'ast EnumCase<'arena>, _: &mut ()) {
        let name = c.item.name();
        if name.value.eq_ignore_ascii_case(b"class") {
            self.report(name, "A class constant must not be called 'class'; it is reserved for class name fetching");
        }
    }

    fn walk_in_interface(&mut self, c: &'ast Interface<'arena>, _: &mut ()) {
        self.enter(false);
        for m in c.members.iter() {
            if let ClassLikeMember::Method(m) = m
                && let Some(f) = m.modifiers.iter().find(|m| matches!(m, Modifier::Final(_)))
            {
                self.report(f, format!("Interface method {}::{}() must not be final", String::from_utf8_lossy(c.name.value), String::from_utf8_lossy(m.name.value)));
            }
        }
        self.name(Symbol::Class, &c.name);
    }
    fn walk_in_trait(&mut self, c: &'ast Trait<'arena>, _: &mut ()) {
        self.enter(false);
        self.name(Symbol::Class, &c.name);
    }
    fn walk_in_enum(&mut self, c: &'ast Enum<'arena>, _: &mut ()) {
        self.enter(false);
        self.name(Symbol::Class, &c.name);
    }
    fn walk_in_constant(&mut self, c: &'ast Constant<'arena>, _: &mut ()) {
        if !self.outer.contains(&c.span()) {
            self.report(c, "'const' can only stand outside of functions and blocks, use define()");
        }
        if c.items.len() > 1 && !c.attribute_lists.is_empty() && self.version >= PHPVersion::PHP80 {
            self.report(c, "Cannot apply attributes to multiple constants at once");
        }
        for i in c.items.iter() {
            self.constant(i.value);
            self.keyword(&i.name, &["readonly", "true", "false", "null"]);
            self.name(Symbol::Constant, &i.name);
        }
    }

    fn walk_in_function(&mut self, f: &'ast Function<'arena>, _: &mut ()) {
        self.keyword(&f.name, &[]);
        self.name(Symbol::Function, &f.name);
        self.enter(f.ampersand.is_some());
        self.functions.last_mut().expect("just entered").has_no_class = true;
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
        if h.ampersand.is_some()
            && let PropertyHookBody::Concrete(PropertyHookConcreteBody::Expression(e)) = &h.body
        {
            self.returned(e.expression);
        }
        self.enter(h.ampersand.is_some());
    }
    fn walk_out_property_hook(&mut self, _: &'ast PropertyHook<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_in_arrow_function(&mut self, f: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.enter(f.ampersand.is_some());
        if f.ampersand.is_some() {
            self.returned(f.expression);
        }
    }
    fn walk_out_arrow_function(&mut self, _: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.leave();
    }

    fn walk_in_closure(&mut self, f: &'ast Closure<'arena>, _: &mut ()) {
        if let Some(u) = &f.use_clause {
            if u.variables.is_empty() {
                self.report(u, "'use' needs a variable");
            }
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
        if let (Some(u), Some(body)) = (&f.use_clause, self.functions.last_mut()) {
            body.statics.extend(u.variables.iter().map(|v| v.variable.name.to_vec()));
        }
    }
    fn walk_out_closure(&mut self, _: &'ast Closure<'arena>, _: &mut ()) {
        self.leave();
    }

    fn walk_in_yield(&mut self, y: &'ast Yield<'arena>, _: &mut ()) {
        if self.functions.len() == 1 {
            self.report(y, "The 'yield' expression can only be used inside a function");
        }
        match y {
            Yield::Value(v) => v.value.iter().for_each(|v| self.yielded(v)),
            Yield::Pair(p) => self.yielded(p.value),
            Yield::From(f) => {
                if self.functions.last().is_some_and(|f| f.returns_reference) {
                    self.report(f, "Cannot use \"yield from\" inside a by-reference generator");
                }
            }
        }
    }

    fn walk_in_return(&mut self, r: &'ast Return<'arena>, _: &mut ()) {
        if let Some(v) = r.value
            && self.functions.last().is_some_and(|f| f.returns_reference)
        {
            self.returned(v);
        }
    }

    fn walk_in_label(&mut self, l: &'ast Label<'arena>, _: &mut ()) {
        self.keyword(&l.name, &["readonly"]);
        if let Some(f) = self.functions.last_mut()
            && f.labels.insert(l.name.value.to_vec(), f.loops.clone()).is_some()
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
        if takes_references(a.lhs) {
            if is_nullsafe(a.rhs) {
                self.report(a.rhs, "Cannot take reference of a nullsafe chain");
            } else if matches!(a.rhs, Expression::Array(_) | Expression::LegacyArray(_) | Expression::Literal(_) | Expression::ConstantAccess(_) | Expression::Access(Access::ClassConstant(_))) {
                self.report(a.rhs, "Cannot assign reference to non referenceable value");
            }
        }
        if let Some(Expression::ConstantAccess(_) | Expression::Access(Access::ClassConstant(_))) = referred(a.rhs) {
            self.report(a.rhs, "Cannot assign reference to non referenceable value");
        }
        if elements(a.lhs).is_some() && referred(a.rhs).is_some() {
            self.report(a.rhs, "Write the reference inside the list: [&$a] = $b");
        }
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
        if matches!(u.operator, UnaryPrefixOperator::VoidCast(..)) {
            self.needs(u, PHPVersion::PHP85, "The (void) cast");
        }
        if matches!(u.operator, UnaryPrefixOperator::RealCast(..)) && self.version >= PHPVersion::PHP80 {
            self.report(u, "The (real) cast has been removed, use (float) instead");
        }
    }
    fn walk_in_unary_postfix(&mut self, u: &'ast UnaryPostfix<'arena>, _: &mut ()) {
        self.target(u.operand);
    }

    fn walk_in_unset(&mut self, u: &'ast Unset<'arena>, _: &mut ()) {
        if u.values.is_empty() {
            self.report(u, "unset() needs at least one variable");
        }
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
        if i.values.is_empty() {
            self.report(i, "isset() needs at least one variable");
        }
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
        self.enter_loop();
        self.assigned(value);
        if referred(value).is_some_and(is_this) {
            self.report(value, "Cannot re-assign $this");
        }
        if referred(value).is_some() {
            self.appended(f.expression);
        }
        if let Some(k) = key {
            if referred(k).is_some() {
                self.report(k, "Key element cannot be a reference");
            } else if elements(k).is_some() {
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

    fn walk_out_interface(&mut self, _: &'ast Interface<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_out_trait(&mut self, _: &'ast Trait<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_out_enum(&mut self, _: &'ast Enum<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_out_class(&mut self, _: &'ast Class<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_out_anonymous_class(&mut self, _: &'ast AnonymousClass<'arena>, _: &mut ()) {
        self.leave();
    }
    fn walk_in_anonymous_class(&mut self, c: &'ast AnonymousClass<'arena>, _: &mut ()) {
        for m in c.modifiers.iter() {
            if matches!(m, Modifier::Final(_) | Modifier::Abstract(_)) {
                self.report(m, "Cannot use this modifier on an anonymous class");
            }
        }
        self.enter(false);
    }
    fn walk_in_class(&mut self, c: &'ast Class<'arena>, _: &mut ()) {
        self.enter(false);
        self.name(Symbol::Class, &c.name);
        let all = c.modifiers.iter().any(|m| matches!(m, Modifier::Readonly(_)));
        for m in c.members.iter() {
            let ClassLikeMember::Property(Property::Plain(p)) = m else { continue };
            if !all && !p.modifiers.iter().any(|m| matches!(m, Modifier::Readonly(_))) {
                continue;
            }
            for i in p.items.iter() {
                if let PropertyItem::Concrete(c) = i {
                    self.needs(c.value, PHPVersion::PHP86, "A default value of a readonly property");
                }
            }
        }
    }
}
