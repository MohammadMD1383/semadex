//! Decides which of PHPantom's findings are certain.
//!
//! An agent fixes every error it is shown, so an error has to be a real one: PHP
//! itself would refuse the code or fail on that line whatever the values are.
//! Findings that depend on a value ("may be null") stay visible with a lower severity.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use phpantom_lsp::Backend;
use phpantom_lsp::ci_map::CiMap;
use phpantom_lsp::types::ClassLikeKind;
use crate::guess::{is_guess, may_take_fewer, opening};
use crate::text::message;
use tower_lsp_server::gen_lsp_types::{Code, Diagnostic, DiagnosticSeverity as Severity, Uri};

/// What the rules need to know about the file.
#[derive(Default)]
pub struct FileFacts {
    pub strict_types: bool,
    /// Lower-case names the file asks about with `function_exists`, `class_exists` and so on.
    pub guarded: HashSet<String>,
    /// `extension_loaded`, or a guard whose name is not a literal: any name may be missing.
    pub guards_anything: bool,
    /// A constant is made or asked about whose name is not a literal.
    pub defines_anything: bool,
    /// Another file is included, which can set any variable.
    pub includes: bool,
    /// How often each variable is reported as undefined.
    unknown_variables: HashMap<String, usize>,
    /// Full names by the offset where the file mentions them.
    pub names: HashMap<usize, String>,
}

impl FileFacts {
    /// Takes note of what is only certain when the whole file agrees.
    pub fn see(&mut self, text: &str, found: &[Diagnostic]) {
        for d in found.iter().filter(|d| matches!(&d.code, Some(Code::String(c)) if c == "unknown_variable")) {
            *self.unknown_variables.entry(covered(text, d).to_owned()).or_default() += 1;
        }
    }
}

/// Sets the severity of one finding. `native` are the mismatches with types PHP enforces.
pub fn adjust(b: &Backend, facts: &FileFacts, text: &str, native: &[Diagnostic], d: &mut Diagnostic) {
    let Some(Code::String(code)) = &d.code else { return };
    let new = match code.as_str() {
        "type_mismatch_argument" | "type_mismatch_return" | "type_mismatch_property" => {
            let worst = match native.iter().find(|n| n.code == d.code && n.range.start == d.range.start) {
                Some(n) => {
                    d.message = n.message.clone();
                    // `null` is also what PHPantom has for a variable that a closure or a
                    // reference fills later.
                    match type_mismatch(b, facts, message(n)) {
                        Severity::Warning if is_no_number(message(n)) || only_null(message(n)) && null_is_refused(b, facts, text, d) => Severity::Error,
                        Severity::Error if only_null(message(n)) && !covered(text, d).to_lowercase().ends_with("null") => Severity::Warning,
                        s => s,
                    }
                }
                // Only a docblock says so, and PHP doesn't read those.
                None => match type_mismatch(b, facts, message(d)) {
                    Severity::Error => Severity::Warning,
                    s => s,
                },
            };
            if worst == Severity::Error && (asks_what_it_has(text, d) || of_an_extension(b, d) || doubtful_value(b, text, d) || value_is_guess(b, text, d)) { Severity::Warning } else { worst }
        }
        "unknown_member" if in_a_comment(text, d) => Severity::Information,
        "unknown_member" if !named_class_is_whole(b, d) => Severity::Warning,
        // `$this->fail()` of a class that isn't there may be what ends it.
        "missing_return" if !named_class_is_whole(b, d) => Severity::Warning,
        // Its installed release decides what it has.
        "unknown_member" if named_class(d).is_some_and(|n| b.class_named(n).is_some_and(|c| c.from_unbundled_extension)) => Severity::Warning,
        "unknown_member" => unknown_member(b, text, d),
        // What they are missing may be in a class that isn't there.
        "invalid_class_kind" if depends_on_what_is_there(text, d) => Severity::Warning,
        "invalid_class_kind" | "missing_implementation" if !named_class_is_whole(b, d) => Severity::Information,
        // It fails for some of the values only.
        "missing_return" if ends_with_a_switch(text, d) || ends_with_a_call_of_its_own(text, d) => Severity::Warning,
        // The name often has its type from a docblock.
        "invalid_member_name" => Severity::Warning,
        // Any other mention may set it: later in a loop, or as a by-reference argument.
        // What it is given to isn't known, and may take it by reference.
        "unknown_variable" if d.severity == Some(Severity::Warning) => Severity::Warning,
        "unknown_variable" => {
            let name = covered(text, d);
            if !facts.includes && !has_a_substitute(text, d) && facts.unknown_variables.get(name) == Some(&mentions(text, name)) { Severity::Error } else { Severity::Warning }
        }
        // A closure can be bound to the class it reaches into.
        "inaccessible_member" if rebinds_this(text) => Severity::Warning,
        // To PHP the object just doesn't have it, and reading it gives null and a warning.
        "inaccessible_member" if message(d).contains(" property ") && follows_this(text, d) => Severity::Warning,
        // The test library isn't installed, and what it mocks may be all right.
        "unknown_class" if message(d).starts_with("Cannot check ") && names_a_mock(message(d)) => Severity::Information,
        "unknown_class" | "unknown_function" => {
            let needed = code == "unknown_function" || needs_the_class(text, d);
            let known_package = installed(b, facts, text, code == "unknown_function", d);
            match (needed, known_package) {
                _ if guarded(facts, text, d) || in_a_comment(text, d) => Severity::Information,
                // Of an extension that PHP doesn't come with any more.
                _ if ["mcrypt_", "mdecrypt_"].iter().any(|p| covered(text, d).trim_start_matches('\\').starts_with(p)) => Severity::Warning,
                // A `catch` or `instanceof` for an optional package.
                (false, false) => Severity::Information,
                // What is included may declare it.
                (true, true) if facts.includes && code == "unknown_class" && !full_name(facts, text, d).contains('\\') => Severity::Warning,
                (true, true) if !facts.guards_anything && !is_facade(b, covered(text, d)) => Severity::Error,
                _ => Severity::Warning,
            }
        }
        // The function may be a closure whose signature only a docblock gives.
        "argument_count_mismatch" if mocks(text) || calls_a_variable(text, d) || on_a_result(text, d) || called(text, d).rsplit_once("->").is_some_and(|(r, _)| untyped_property(text, r.trim_end()) || r.trim_end().ends_with("$this") && rebinds_this(text)) => Severity::Warning,
        "argument_count_mismatch" if one_of_several(b, facts, text, d) => Severity::Warning,
        // A library made for several versions of another one asks which it has first.
        "argument_count_mismatch" if asks_what_it_has(text, d) => Severity::Warning,
        "argument_count_mismatch" if text.contains("version_compare(") => Severity::Warning,
        "argument_count_mismatch" if other_signature(b, text, d) || shadows_built_in(b, facts, text, d) => Severity::Warning,
        // A subclass can have another constructor.
        "argument_count_mismatch" if called(text, d).to_lowercase().ends_with("new static") => Severity::Warning,
        // It has another signature for static properties.
        "argument_count_mismatch" if called(text, d).ends_with("->setValue") => Severity::Warning,
        // It has three signatures, and the stubs hold one.
        "unknown_named_argument" if in_a_date_period(text, d) => Severity::Warning,
        // Only for some of the values.
        "unhandled_match" => Severity::Warning,
        // PHPantom believes the line is never reached.
        "scalar_member_access" if message(d).ends_with(" never") || prophesizes(text) => Severity::Information,
        "used_void_result" if prophesizes(text) => Severity::Information,
        // Right about the type it has, but that type often comes from a docblock. Reading a property gives null.
        "scalar_member_access" => {
            let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
            let certain = message(d).starts_with("Cannot call method ") && !message(d).ends_with(" null") && native.iter().any(|n| n.code == d.code && n.range.start == d.range.start);
            if certain && !receiver_is_guess(b, &text[..start]) && !asks_what_it_has(text, d) { Severity::Error } else { Severity::Warning }
        }
        // `null` may be filled in later by what PHPantom doesn't see.
        "invalid_operation" | "invalid_string_conversion" if d.severity == Some(Severity::Error) => {
            if confirmed(native, d) && !value_is_guess(b, text, d) && !other_side_is_guess(b, text, d) && !asks_what_it_has(text, d) { Severity::Error } else { Severity::Warning }
        }
        // A type that only a comment gives is often written without the null, and a test fails anyway.
        "possibly_null" if is_looked_after(text, d) || text.contains("->assert") || text.contains("::assert") || !native.iter().any(|n| n.code == d.code && n.range.start == d.range.start) || value_is_guess(b, text, d) => Severity::Information,
        // Wrong only on the oldest PHP version the project allows.
        "requires_newer_php" => Severity::Warning,
        _ => return,
    };
    d.severity = Some(new);
}

/// Before `composer install`, most of what isn't found is in a package. That is told once per file.
pub fn without_packages(b: &Backend, facts: &FileFacts, uri: &str, text: &str, found: &mut [Diagnostic]) {
    let missing = |d: &Diagnostic| match &d.code {
        Some(Code::String(c)) if c == "unknown_constant" => matches!(d.severity, Some(Severity::Warning)),
        Some(Code::String(c)) if c == "unknown_class" || c == "unknown_function" => {
            let function = c == "unknown_function";
            // A name of the project's own namespaces is no package's.
            let name = full_name(facts, text, d);
            let is_mapped = b.psr4_mappings().read().iter().any(|m| name.len() > m.prefix.len() && name.is_char_boundary(m.prefix.len()) && name[..m.prefix.len()].eq_ignore_ascii_case(&m.prefix));
            // PHP looks into the global namespace too for a function without one.
            let own = is_mapped && (!function || covered(text, d).contains('\\')) && installed(b, facts, text, function, d);
            !own && matches!(d.severity, Some(Severity::Error | Severity::Warning))
        }
        _ => false,
    };
    let mut rest = found.iter_mut().filter(|d| missing(d)).peekable();
    if rest.peek().is_none() || !lacks_packages(b, uri) {
        return;
    }
    if let Some(first) = rest.next() {
        first.severity = Some(Severity::Warning);
        let told = format!("{}; the packages of composer.json aren't installed, so run `composer install`", message(first));
        first.message = told.into();
    }
    rest.for_each(|d| d.severity = Some(Severity::Information));
}

fn path_of(uri: &str) -> Option<std::path::PathBuf> {
    uri.parse::<Uri>().ok()?.to_file_path().ok()
}

/// Whether a `composer.json` above the file asks for packages and none is installed.
fn lacks_packages(b: &Backend, uri: &str) -> bool {
    let Some(root) = b.workspace_root().read().clone() else { return false };
    let Some(file) = path_of(uri) else { return false };
    let mut asks = false;
    for dir in file.ancestors().skip(1).take_while(|d| d.starts_with(&root)) {
        let Ok(json) = std::fs::read(dir.join("composer.json")) else { continue };
        let Ok(json) = serde_json::from_slice::<serde_json::Value>(&json) else { continue };
        let vendor = json["config"]["vendor-dir"].as_str().unwrap_or("vendor");
        if dir.join(vendor).join("composer/installed.json").exists() {
            return false;
        }
        asks |= ["require", "require-dev"].iter().filter_map(|k| json[k].as_object()).any(|r| r.keys().any(|name| name.contains('/')));
    }
    asks
}

/// Whether a type mismatch can be an error if native types say the same.
pub fn may_be_certain(b: &Backend, d: &Diagnostic) -> bool {
    match &d.code {
        Some(Code::String(c)) if c == "invalid_operation" || c == "invalid_string_conversion" => return d.severity == Some(Severity::Error),
        Some(Code::String(c)) if c == "possibly_null" => return true,
        Some(Code::String(c)) if c == "scalar_member_access" => return message(d).starts_with("Cannot call method "),
        _ => {}
    }
    let facts = FileFacts { strict_types: true, ..FileFacts::default() };
    type_mismatch(b, &facts, message(d)) == Severity::Error
}

/// Whether what may be null is a property that the function mentions before, where it may have been
/// checked or set, or one of several values.
fn is_looked_after(text: &str, d: &Diagnostic) -> bool {
    let value = covered(text, d);
    if value.contains("??") || value.contains("?:") {
        return true;
    }
    if value.starts_with('$') && !value.contains(['-', ':']) {
        return false;
    }
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let named = |i: &usize| text[i + 9..].trim_start_matches([' ', '&']).starts_with(|c: char| c.is_alphabetic() || c == '_');
    let from = text[..start].rmatch_indices("function ").map(|(i, _)| i).find(named).unwrap_or(0);
    text[from..start].contains(value)
}

/// Whether the types PHP itself reads give the same error at the same place.
fn confirmed(native: &[Diagnostic], d: &Diagnostic) -> bool {
    native.iter().any(|n| n.code == d.code && n.range == d.range && n.severity == Some(Severity::Error))
}

/// `null` for a type without it, where PHP makes no difference between files. It takes `null` for the
/// scalars of its own functions, not for those of the project.
fn null_is_refused(b: &Backend, facts: &FileFacts, text: &str, d: &Diagnostic) -> bool {
    if !covered(text, d).eq_ignore_ascii_case("null") {
        return false;
    }
    if !matches!(&d.code, Some(Code::String(c)) if c == "type_mismatch_argument") {
        return true;
    }
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let mut depth = 0;
    let open = text[..start].bytes().enumerate().rev().take(5000).find_map(|(i, c)| {
        depth += match c {
            b')' | b']' | b'}' => 1,
            b'(' | b'[' | b'{' => -1,
            _ => 0,
        };
        (depth < 0).then_some(i)
    });
    let Some(called) = open.filter(|&i| text.as_bytes()[i] == b'(').map(|i| text[..i].trim_end()) else { return false };
    let from = called.trim_end_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '\\')).len();
    let before = called[..from].trim_end();
    if before.ends_with(['>', ':', '$']) {
        return false;
    }
    let name = facts.names.get(&from).map_or(&called[from..], String::as_str).trim_start_matches('\\');
    if before.to_ascii_lowercase().ends_with("new") {
        return b.file_of_class(name).is_some() && !b.brings_class(name);
    }
    b.file_of_function(name).is_some() && !b.brings_function(name)
}

/// Whether everything given is text that is no number, which PHP takes for an `int` or `float` in no file.
fn is_no_number(message: &str) -> bool {
    let Some((want, got)) = expected_and_given(message) else { return false };
    let numbers = want.trim_start_matches('?').split('|').all(|w| ["int", "float", "null"].contains(&w));
    let text = |g: &str| ['"', '\''].iter().find_map(|q| g.strip_prefix(*q)?.strip_suffix(*q)).is_some_and(|t| !t.contains('\\') && t.trim().parse::<f64>().is_err());
    numbers && split_union(got).into_iter().all(|g| text(g.trim()))
}

/// Neither the class nor a known subclass has the member, and the class has no magic method.
fn unknown_member(b: &Backend, text: &str, d: &Diagnostic) -> Severity {
    // `Method A\\B::c() not found`, `Property A\\B::$c …`, `Constant A\\B::C …`
    let mut words = message(d).split_whitespace();
    let kind = words.next();
    let Some((class, member)) = words.next().and_then(|m| m.rsplit_once("::")) else { return Severity::Warning };
    // A mock has the methods of its class and those of the mocking library.
    let test_double = ["expects()", "method()"].contains(&member) && (text.contains("PHPUnit") || text.to_ascii_lowercase().contains("testcase"));
    if test_double || mocks(text) {
        return Severity::Information;
    }
    // Also named in `use T { __call as other; }`, where PHPantom looks in the wrong class.
    if member.starts_with("__") || is_facade(b, class) {
        return Severity::Warning;
    }
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let receiver = text[..start].trim_end().trim_end_matches("->").trim_end_matches('?').trim_end();
    // `parent::name()` ends in the `__call` of the object.
    let of_this = ["parent::", "self::", "static::"].iter().any(|w| receiver.len() >= w.len() && receiver.is_char_boundary(receiver.len() - w.len()) && receiver[receiver.len() - w.len()..].eq_ignore_ascii_case(w));
    if of_this && rebinds_this(text) {
        return Severity::Warning;
    }
    if of_this && kind == Some("Method") && takes_any_call(&b.fqn_class_index().read(), class) {
        return Severity::Information;
    }
    let receiver = receiver.strip_suffix("::").filter(|r| r.ends_with(')')).unwrap_or(receiver);
    // The class of an array's element is only in docblocks, and closures get another `$this`.
    if class.eq_ignore_ascii_case("Closure") || receiver.ends_with(']') || receiver.ends_with("$this") && rebinds_this(text) || untyped_property(text, receiver) {
        return Severity::Warning;
    }
    // `method_exists($a, 'b')` and the like come before a call that depends on it.
    let bare = member.trim_end_matches("()").trim_start_matches('$');
    if ["method_exists", "property_exists", "is_callable"].iter().any(|f| text.contains(f)) && [format!("'{bare}'"), format!("\"{bare}\"")].iter().any(|q| text.contains(q)) {
        return Severity::Warning;
    }
    // Before the lock below: it takes the same one.
    if !receiver.ends_with("$this") && object_is_guess(b, text, receiver.len()) {
        return Severity::Warning;
    }
    let index = b.fqn_class_index().read();
    let Some(c) = index.get(class) else { return Severity::Warning };
    if contradicts(c, receiver) {
        return Severity::Warning;
    }
    let from = b.fqn_uri_index().read().get(class).map(|u| u.to_string()).unwrap_or_default();
    // The stubs leave out constants that depend on how PHP was built, and polyfills even more.
    if kind == Some("Constant") && (!from.starts_with("file:") || from.contains("polyfill")) {
        return Severity::Warning;
    }
    if kind == Some("Property") {
        // PHP goes on with null, and objects can get properties at run time. What stays is a
        // name on `$this` that nothing declares or sets.
        let own = text[..start].trim_end().ends_with("$this->");
        let name = member.trim_start_matches('$');
        let set = text.match_indices(&format!("->{name}")).any(|(i, m)| {
            let rest = text[i + m.len()..].trim_start();
            rest.starts_with('=') && !rest.starts_with("==") || rest.starts_with('[')
        });
        let extended = || index.iter().any(|(n, s)| !n.eq_ignore_ascii_case(class) && s.parent_class.is_some() && descends(&index, n, class, false));
        return if own && !set && !extended() { Severity::Error } else { Severity::Warning };
    }
    // What is included decides which of them it is.
    if b.is_declared_twice(class) || index.keys().any(|n| b.is_declared_twice(n) && descends(&index, class, n, false)) {
        return Severity::Warning;
    }
    // The class that uses a trait may have it. FFI has what the C code has.
    if c.kind == ClassLikeKind::Trait || class.eq_ignore_ascii_case("FFI") {
        return Severity::Warning;
    }
    // A project can have its own copy of an extension's class, for its other tools.
    if from.starts_with("file:") && b.shares_a_built_in_name(class) {
        return Severity::Warning;
    }
    if c.kind != ClassLikeKind::Interface && !c.is_abstract {
        // The name can also stand for another class there.
        let aliased = path_of(&from).and_then(|p| std::fs::read(p).ok()).is_some_and(|t| t.windows(12).any(|w| w == b"class_alias("));
        return if aliased { Severity::Warning } else { Severity::Error };
    }
    // Not every subclass in a library has been read.
    if from.contains("/vendor/") || !from.starts_with("file:") {
        return Severity::Warning;
    }
    // The object is of some subclass, and one with a magic method takes any name.
    if index.values().any(|s| descends(&index, &s.fqn(), class, false) && takes_any_call(&index, &s.fqn())) { Severity::Warning } else { Severity::Error }
}

/// Whether the class, or one it gets methods from, has `__call`, or isn't known.
fn takes_any_call(index: &Classes, class: &str) -> bool {
    let (mut todo, mut seen) = (vec![class.to_owned()], HashSet::new());
    while let Some(n) = todo.pop() {
        if !seen.insert(n.to_lowercase()) {
            continue;
        }
        let Some(c) = index.get(&n) else { return true };
        if c.methods.iter().any(|m| m.name.eq_ignore_ascii_case("__call")) {
            return true;
        }
        todo.extend(c.parent_class.iter().chain(&c.used_traits).map(|a| a.to_string()));
    }
    false
}

/// The file has closures that run with another `$this` than the one around them.
fn rebinds_this(text: &str) -> bool {
    ["->call(", "bindTo(", "Closure::bind(", "macro(", "mixin(", "Artisan::command("].iter().any(|w| text.contains(w))
}

/// `$this->name`.
fn follows_this(text: &str, d: &Diagnostic) -> bool {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let before = text[..start].trim_end();
    before.strip_suffix("->").unwrap_or(before).trim_end().trim_end_matches('?').ends_with("$this") || covered(text, d).starts_with("$this->")
}

/// Whether the lines before ask what is installed: `if (class_exists(A::class)) { … } else { new B(); }`.
fn depends_on_what_is_there(text: &str, d: &Diagnostic) -> bool {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let from = text[..start].rmatch_indices('\n').nth(12).map_or(0, |(i, _)| i);
    ["class_exists(", "interface_exists(", "trait_exists(", "enum_exists(", "version_compare(", "VERSION"].iter().any(|w| text[from..start].contains(w))
}

fn in_a_date_period(text: &str, d: &Diagnostic) -> bool {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let from = text[..start].rfind(';').unwrap_or(0);
    text[from..start].contains("DatePeriod(")
}

/// `$this->name` or `static::$name` of a property this file declares without a type, so a docblock gives its class.
/// A trait can also use what another trait or the class has.
fn untyped_property(text: &str, receiver: &str) -> bool {
    let name = receiver[receiver.rfind(|c: char| !c.is_alphanumeric() && c != '_').map_or(0, |i| i + 1)..].trim();
    let on_this = receiver.trim_end().strip_suffix(name).is_some_and(|r| ["$this->", "$this?->", "static::$", "self::$"].iter().any(|w| r.ends_with(w)));
    let word = |w: &&str| text.contains(&format!("{w} ${name};")) || text.contains(&format!("{w} ${name} ="));
    let elsewhere = || {
        let in_a_trait = text.lines().any(|l| l.trim_start().starts_with("trait "));
        let declares = |l: &str| {
            let visible = ["public ", "protected ", "private ", "var ", "static ", "readonly "].iter().any(|w| l.trim_start().starts_with(w));
            visible && l.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$')).any(|w| w.strip_prefix('$') == Some(name))
        };
        in_a_trait && !text.lines().any(declares)
    };
    on_this && (["public", "protected", "private", "var", "static"].iter().any(word) || elsewhere())
}

/// Whether the receiver is a call of a method of this same class that returns something else:
/// PHPantom keeps the class when it can't tell what a call returns.
fn contradicts(c: &phpantom_lsp::ClassInfo, receiver: &str) -> bool {
    let Some(open) = receiver.ends_with(')').then(|| opening(receiver)).flatten() else { return false };
    let called = receiver[..open].trim_end();
    let name = &called[called.rfind(|c: char| !c.is_alphanumeric() && c != '_').map_or(0, |i| i + 1)..];
    let Some(m) = c.methods.iter().find(|m| m.name.eq_ignore_ascii_case(name)) else { return false };
    let Some(returns) = m.return_type.as_ref().map(ToString::to_string) else { return true };
    let own = c.name.to_string();
    !returns.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$')).any(|w| ["static", "self", "$this", own.as_str()].contains(&w))
}

/// The class that a finding is about.
fn named_class(d: &Diagnostic) -> Option<&str> {
    // `Method A\\B::c() not found`, `Class A\\B must implement …`, `Cannot catch class A\\B, because …`
    if let Some((class, _)) = message(d).strip_prefix("Class ").and_then(|m| m.split_once(" must implement ")) {
        return Some(class);
    }
    let mut words = message(d).split([' ', ',']);
    let name = words.find(|w| w.contains('\\') || w.contains("::")).or_else(|| message(d).split([' ', ',']).skip_while(|w| !w.eq_ignore_ascii_case("class")).nth(1))?;
    name.split("::").next()
}

/// Whether everything above the class that a finding names is known. What isn't may have the member
/// or the interface that seems to be missing.
fn named_class_is_whole(b: &Backend, d: &Diagnostic) -> bool {
    let Some(name) = named_class(d) else { return true };
    let (mut todo, mut seen) = (vec![name.to_owned()], HashSet::new());
    while let Some(n) = todo.pop() {
        if !seen.insert(n.to_lowercase()) {
            continue;
        }
        let Some(c) = b.class_named(&n) else { return false };
        todo.extend(c.parent_class.iter().chain(&c.interfaces).chain(&c.used_traits).map(|a| a.to_string()));
    }
    true
}

/// Whether several files declare the function that is called or the class that is made.
fn one_of_several(b: &Backend, facts: &FileFacts, text: &str, d: &Diagnostic) -> bool {
    let called = called(text, d);
    let start = called.trim_end_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '\\')).len();
    if called[..start].trim_end().ends_with([':', '>', '$']) {
        return false;
    }
    let name = facts.names.get(&start).map_or(&called[start..], String::as_str).trim_start_matches('\\');
    b.is_declared_twice(name)
}

/// `if (method_exists(A::class, 'b')) { new A(1, 2); } else { new A(1); }`: the other releases of `A`
/// have other signatures.
fn asks_what_it_has(text: &str, d: &Diagnostic) -> bool {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let from = text[..start].rmatch_indices('\n').nth(12).map_or(0, |(i, _)| i);
    let near = &text[from..start];
    ["method_exists(", "property_exists("].iter().flat_map(|w| near.match_indices(w)).any(|(i, w)| {
        let asked = near[i + w.len()..].split([',', ':']).next().unwrap_or("").trim();
        let class = asked.rsplit('\\').next().unwrap_or("");
        !class.is_empty() && !class.starts_with('$') && near[i..].contains(&format!("{class}("))
    })
}

/// Whether what is expected is a class of an extension that PHP doesn't come with, whose signatures
/// differ between releases, or that the project has a copy of for its other tools.
fn of_an_extension(b: &Backend, d: &Diagnostic) -> bool {
    let Some(expected) = message(d).split_once(" expects ").and_then(|(_, m)| m.split([',', '|', ' ']).next()) else { return false };
    let own_copy = || b.shares_a_built_in_name(expected) && b.fqn_uri_index().read().get(expected).is_some_and(|u| u.starts_with("file:"));
    b.class_named(expected).is_some_and(|c| c.from_unbundled_extension) || own_copy()
}

/// The last statement before the end that a finding is on.
fn before_the_end<'a>(text: &'a str, d: &Diagnostic) -> &'a str {
    let end = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let before = &text[..end];
    // The finding covers the brace or stands after it.
    before.trim_end()
}

/// Whether a function ends with a `switch`, which covers all values that its writer knows of.
fn ends_with_a_switch(text: &str, d: &Diagnostic) -> bool {
    let before = before_the_end(text, d);
    let Some(body) = before.strip_suffix('}') else { return false };
    let mut open = 1;
    let Some(start) = body.rfind(|c: char| {
        open += i32::from(c == '}') - i32::from(c == '{');
        open == 0
    }) else { return false };
    let head = body[..start].trim_end();
    opening(head).is_some_and(|i| head[..i].trim_end().ends_with("switch"))
}

/// `$a['b']->c ?? 1`, which PHP reads without a word when there is no `$a`.
fn has_a_substitute(text: &str, d: &Diagnostic) -> bool {
    let mut rest = text[crate::text::offset(text, d.range.end.line, d.range.end.character)..].trim_start();
    loop {
        let next = rest.strip_prefix("?->").or_else(|| rest.strip_prefix("->")).map(|r| r.trim_start_matches(|c: char| c.is_alphanumeric() || c == '_'));
        let next = next.or_else(|| rest.starts_with('[').then(|| closing(rest).map(|i| &rest[i + 1..])).flatten());
        match next {
            Some(n) if n.len() < rest.len() => rest = n.trim_start(),
            _ => return rest.starts_with("??"),
        }
    }
}

/// Where the bracket that begins the text is closed.
fn closing(text: &str) -> Option<usize> {
    let mut depth = 0;
    for (i, c) in text.char_indices() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether a trait or a closure ends with `$this->fail()`, which never comes back but isn't known there.
/// `self::throw_it()` may never come back either, which its name tells.
fn ends_with_a_call_of_its_own(text: &str, d: &Diagnostic) -> bool {
    let before = before_the_end(text, d);
    let last = before.strip_suffix(';').map_or("", |s| s[s.rfind([';', '{', '}']).map_or(0, |i| i + 1)..].trim_start());
    let own = ["$this->", "static::", "self::", "parent::"].iter().any(|w| last.starts_with(w));
    let name = last.split('(').next().unwrap_or_default().to_ascii_lowercase();
    if last.ends_with(')') && ["throw", "fail", "abort", "error", "exit", "redirect", "never"].iter().any(|w| name.contains(w)) {
        return true;
    }
    own && last.ends_with(')') && (message(d).starts_with("Closure ") || text.lines().any(|l| l.trim_start().starts_with("trait ")))
}

/// `@covers ::name` and the like.
fn in_a_comment(text: &str, d: &Diagnostic) -> bool {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let line = text[..start].rsplit('\n').next().unwrap_or_default().trim_start();
    (line.starts_with('*') || line.starts_with("/*")) && text[..start].rfind("/*") > text[..start].rfind("*/")
}

/// A function of a namespace with the name of a built-in one is there for tests: PHP takes it only
/// if its file is loaded.
fn shadows_built_in(b: &Backend, facts: &FileFacts, text: &str, d: &Diagnostic) -> bool {
    let called = called(text, d);
    let before = called.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_');
    let name = &called[before.len()..];
    let Some(full) = facts.names.get(&before.len()).filter(|n| n.contains('\\') && !before.ends_with(['>', ':', '\\', '$'])) else { return false };
    (b.global_functions().read().contains_key(full.as_str()) || b.autoload_function_index().read().contains_key(full.as_str())) && b.stub_function_index_mut().contains_key(name)
}

/// How often `$name` stands in the text.
fn mentions(text: &str, name: &str) -> usize {
    text.match_indices(name).filter(|(i, _)| !text[i + name.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')).count()
}

/// Where the variable or property that ends the text begins.
fn start_of(text: &str) -> usize {
    text.trim_end_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '-' | '>' | '?' | ':' | '\\')).len()
}

/// Whether the type of the object that stands before `end` is a guess.
fn object_is_guess(b: &Backend, text: &str, end: usize) -> bool {
    let object = text[..end].trim_end();
    // Arrays have no types for what is in them.
    if object.ends_with(']') {
        return true;
    }
    // `(new $class)->…`: the class is known at run time.
    if object.ends_with(')') && opening(object).is_some_and(|at| object[at..].trim_start_matches(['(', ' ']).starts_with("new $")) {
        return true;
    }
    let called = if object.ends_with(')') { opening(object).unwrap_or(object.len()) } else { object.len() };
    let from = start_of(object[..called].trim_end());
    is_guess(b, text, from, &object[from..]) || is_union(b, text, &object[from..])
}

/// Whether the object is declared to be one of several classes: the finding is about the first one.
fn is_union(b: &Backend, text: &str, object: &str) -> bool {
    let several = |t: &str| t.split('|').filter(|p| !p.trim().eq_ignore_ascii_case("null")).count() > 1;
    let name = &object[object.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_').len()..];
    if name.is_empty() {
        return false;
    }
    if object.ends_with(&format!("->{name}")) || object.ends_with(&format!("::${name}")) {
        let index = b.fqn_class_index().read();
        return index.values().flat_map(|c| c.properties.iter()).any(|p| p.name.trim_start_matches('$') == name && p.native_type_hint.as_ref().is_some_and(|t| several(&t.to_string())));
    }
    text.match_indices(&format!("${name}")).any(|(i, _)| several(text[..i].trim_end_matches([' ', '&']).rsplit(['(', ',', ' ', '\n']).next().unwrap_or_default()))
}

/// The same for the object whose method the text ends with.
fn receiver_is_guess(b: &Backend, called: &str) -> bool {
    let before = called.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_').trim_end();
    before.strip_suffix("->").is_some_and(|r| object_is_guess(b, r, r.trim_end_matches('?').len()))
}

fn value_is_guess(b: &Backend, text: &str, d: &Diagnostic) -> bool {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    is_guess(b, text, start, covered(text, d))
}

/// Whether an array is added to something that may be an array as well.
fn other_side_is_guess(b: &Backend, text: &str, d: &Diagnostic) -> bool {
    if !message(d).ends_with("cannot be used with `+`") {
        return false;
    }
    let from = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let after = text[from + covered(text, d).len()..].trim_start();
    let other = if let Some(right) = after.strip_prefix("+=").or_else(|| after.strip_prefix('+')) {
        right.split([';', ',', '\n']).next().unwrap_or_default().trim()
    } else {
        let left = text[..from].trim_end().trim_end_matches('=').trim_end_matches('+').trim_end();
        &left[start_of(left)..]
    };
    other.is_empty() || is_guess(b, text, from, other)
}

/// Whether the method called may be another one than the finding is about: the type of the object
/// is a guess, or a class below that type has a method that asks for less.
fn other_signature(b: &Backend, text: &str, d: &Diagnostic) -> bool {
    let called = called(text, d);
    let before = called.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_');
    let method = &called[before.len()..];
    if !before.trim_end().ends_with("->") {
        return false;
    }
    let mut numbers = message(d).split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok());
    let (Some(expected), Some(given)) = (numbers.next(), numbers.next()) else { return false };
    receiver_is_guess(b, called) || given < expected && may_take_fewer(b, method, expected, given)
}

/// Whether a message names what PHPUnit, Mockery or Prophecy make.
fn names_a_mock(message: &str) -> bool {
    ["PHPUnit\\Framework\\MockObject\\", "Mockery\\", "Prophecy\\"].iter().any(|n| message.contains(n))
}

/// Libraries whose doubles answer to more than their class has.
fn mocks(text: &str) -> bool {
    text.contains("Mockery") || text.contains("\\Testing\\Double") || prophesizes(text)
}

/// Each call on such an object gives one that says what the call is to do.
fn prophesizes(text: &str) -> bool {
    text.contains("->prophesize(")
}

/// Laravel makes `DB` and its like at run time.
fn is_facade(b: &Backend, class: &str) -> bool {
    let name = format!("Illuminate\\Support\\Facades\\{}", class.trim_start_matches('\\'));
    b.fqn_class_index().read().contains_key(&name) || b.fqn_uri_index().read().contains_key(&name)
}

/// The text up to the parentheses of the call whose arguments a finding is about.
fn called<'a>(text: &'a str, d: &Diagnostic) -> &'a str {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let inside = covered(text, d);
    // Without arguments the finding is on the parentheses.
    let end = start + if inside.starts_with('(') { 0 } else { inside.find('(').unwrap_or(inside.len()) };
    text[..end].trim_end()
}

/// `$f(1)` or `($this->f)(1)`, not `$a->f(1)`.
fn calls_a_variable(text: &str, d: &Diagnostic) -> bool {
    let called = called(text, d);
    let name = called.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_');
    name.ends_with('$') || called.ends_with(')')
}

/// `a()->f(1)`: what a call returns is often only in a docblock, or in a magic method's.
fn on_a_result(text: &str, d: &Diagnostic) -> bool {
    follows_a_call(called(text, d))
}

/// Whether the text ends as `a()->name`.
fn follows_a_call(called: &str) -> bool {
    let before = called.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_').trim_end();
    let Some(receiver) = before.strip_suffix("->").map(|r| r.trim_end_matches('?').trim_end()) else { return false };
    // Not `(new A)->name`.
    receiver.ends_with(')') && !opening(receiver).is_some_and(|i| receiver[i + 1..].trim_start().starts_with("new "))
}

/// Whether the type of what is passed or returned, or of what takes it, is a guess.
fn doubtful_value(b: &Backend, text: &str, d: &Diagnostic) -> bool {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let value = covered(text, d);
    let word = |w: &str| value.trim_start_matches("static ").starts_with(w);
    // `value(fn () => 1)`: PHPantom may take the callback for its result.
    let callback = expected_and_given(message(d)).is_some_and(|(_, got)| got.starts_with("Closure") || got.starts_with("(Closure")) && !word("fn") && !word("function") && !word("$");
    // The call this is an argument of.
    let mut depth = 0;
    let open = text[..start].bytes().enumerate().rev().take(5000).find_map(|(i, c)| {
        depth += match c {
            b')' | b']' | b'}' => 1,
            b'(' | b'[' | b'{' => -1,
            _ => 0,
        };
        (depth < 0).then_some(i)
    });
    let call = open.filter(|&i| text.as_bytes()[i] == b'(').map(|i| text[..i].trim_end());
    // It has three signatures, and the stubs hold one.
    callback || call.is_some_and(|c| follows_a_call(c) || receiver_is_guess(b, c)) || call.is_some_and(|c| c.ends_with("DatePeriod"))
}

/// Whether the package a missing name would come from is there at all. If not, `composer install`
/// or an optional dependency is what is missing.
fn installed(b: &Backend, facts: &FileFacts, text: &str, function: bool, d: &Diagnostic) -> bool {
    let name = full_name(facts, text, d);
    let Some((space, _)) = name.rsplit_once('\\') else { return true };
    // PHPStan comes as one archive, which isn't read.
    if name.starts_with("PHPStan\\") {
        return false;
    }
    // Its whole namespace counts: parts of a library are often packages of their own.
    let below = |n: &str| n.len() > space.len() && n.as_bytes()[space.len()] == b'\\' && n.is_char_boundary(space.len()) && n[..space.len()].eq_ignore_ascii_case(space) && !n[space.len() + 1..].contains('\\');
    // The file's own namespace. PHP also looks there for a function that isn't imported.
    if text.contains(&format!("namespace {space};")) || text.contains(&format!("namespace {space} {{")) {
        return true;
    }
    if function {
        return b.global_functions().read().keys().any(below) || b.autoload_function_index().read().keys().any(below);
    }
    let mapped = |m: &phpantom_lsp::composer::Psr4Mapping| m.prefix.trim_end_matches('\\').eq_ignore_ascii_case(space);
    b.psr4_mappings().read().iter().any(mapped) || b.fqn_class_index().read().keys().any(below) || b.fqn_uri_index().read().keys().any(below)
}

pub fn full_name<'a>(facts: &'a FileFacts, text: &'a str, d: &Diagnostic) -> &'a str {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    facts.names.get(&start).map_or_else(|| covered(text, d), String::as_str).trim_start_matches('\\')
}

fn guarded(facts: &FileFacts, text: &str, d: &Diagnostic) -> bool {
    let name = covered(text, d).trim_start_matches('\\').to_lowercase();
    let short = |n: &str| n.rsplit('\\').next().map(str::to_owned);
    facts.guarded.iter().any(|g| *g == name || short(g) == short(&name))
}

/// The text a finding is about.
pub fn covered<'a>(text: &'a str, d: &Diagnostic) -> &'a str {
    let at = |p: &tower_lsp_server::gen_lsp_types::Position| crate::text::offset(text, p.line, p.character);
    text.get(at(&d.range.start)..at(&d.range.end)).unwrap_or("")
}

/// Whether PHP loads the class at this place. A missing class in a type, `catch` or
/// `instanceof` does no harm by itself.
fn needs_the_class(text: &str, d: &Diagnostic) -> bool {
    let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
    let end = crate::text::offset(text, d.range.end.line, d.range.end.character);
    let before = text[..start].trim_end();
    let word = |w: &str| {
        before.len() >= w.len()
            && before.is_char_boundary(before.len() - w.len())
            && before[before.len() - w.len()..].eq_ignore_ascii_case(w)
            && !before[..before.len() - w.len()].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
    };
    let after = text[end..].trim_start();
    word("new") || word("extends") || word("implements") || after.starts_with("::") && !after[2..].trim_start().starts_with("class")
}

fn type_mismatch(b: &Backend, facts: &FileFacts, message: &str) -> Severity {
    let Some((want, got)) = expected_and_given(message) else { return Severity::Information };
    // `@param null $default`, which editors write for a default value.
    if want == "null" {
        return Severity::Information;
    }
    let (want, got) = (kinds(want), kinds(got));
    let (Some(want), Some(got)) = (want, got) else { return Severity::Information };
    let mut worst = Severity::Error;
    for g in &got {
        for w in &want {
            match (w, g) {
                (Kind::Object(w), Kind::Object(g)) => match (w, g) {
                    (Some(w), Some(g)) if unrelated(b, w, g) => {}
                    _ => return Severity::Information,
                },
                // Handles became objects in PHP 8, and the two names are used for each other.
                (Kind::Resource, Kind::Object(_)) | (Kind::Object(_), Kind::Resource) => return Severity::Information,
                _ if w == g => return Severity::Information,
                // PHP's own functions take it, with a deprecation notice.
                (Kind::Bool | Kind::Int | Kind::Float | Kind::String, Kind::Null) if !facts.strict_types => worst = Severity::Warning,
                (Kind::Float, Kind::Int) => return Severity::Information,
                // PHP converts scalars unless the file says otherwise.
                (Kind::Bool | Kind::Int | Kind::Float | Kind::String, Kind::Bool | Kind::Int | Kind::Float | Kind::String)
                    if !facts.strict_types =>
                {
                    worst = Severity::Warning;
                }
                (Kind::String, Kind::Object(Some(g))) if !facts.strict_types && may_be_text(b, g) => {
                    return Severity::Information;
                }
                _ => {}
            }
        }
    }
    worst
}

fn only_null(message: &str) -> bool {
    expected_and_given(message).is_some_and(|(_, got)| got == "null")
}

/// `… expects X, got Y (Z does not satisfy X)` as `(X, Y)`.
fn expected_and_given(message: &str) -> Option<(&str, &str)> {
    let (_, rest) = message.split_once(" expects ")?;
    let (want, got) = rest.split_once(", got ")?;
    let mut depth = 0i32;
    let end = got
        .char_indices()
        .find(|&(i, c)| {
            match c {
                '<' | '{' | '(' | '[' if depth > 0 || !got[..i].ends_with(' ') => depth += 1,
                '>' | '}' | ')' | ']' => depth -= 1,
                _ => {}
            }
            depth == 0 && c == ' ' && got[i..].starts_with(" (")
        })
        .map_or(got.len(), |(i, _)| i);
    Some((want, &got[..end]))
}

/// What PHP tells apart at run time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Null,
    Bool,
    Int,
    Float,
    String,
    Array,
    Resource,
    /// With the class name, when there is one.
    Object(Option<String>),
}

/// The kinds a type covers. `None` when that can't be said.
fn kinds(t: &str) -> Option<Vec<Kind>> {
    let mut out = Vec::new();
    for part in split_union(t) {
        one_kind(part.trim(), &mut out)?;
    }
    Some(out)
}

/// Splits `A|B<C|D>` at the top level only.
fn split_union(t: &str) -> Vec<&str> {
    let (mut depth, mut start, mut quote, mut out) = (0i32, 0, None, Vec::new());
    for (i, c) in t.char_indices() {
        match (quote, c) {
            (Some(q), _) => {
                if c == q {
                    quote = None;
                }
            }
            (None, '\'' | '"') => quote = Some(c),
            (None, '<' | '{' | '(' | '[') => depth += 1,
            (None, '>' | '}' | ')' | ']') => depth -= 1,
            (None, '|') if depth == 0 => {
                out.push(&t[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&t[start..]);
    out
}

fn one_kind(t: &str, out: &mut Vec<Kind>) -> Option<()> {
    if let Some(inner) = t.strip_prefix('?') {
        out.push(Kind::Null);
        return one_kind(inner, out);
    }
    if t.starts_with(['\'', '"']) {
        out.push(Kind::String);
        return Some(());
    }
    if t.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        out.push(if t.contains('.') { Kind::Float } else { Kind::Int });
        return Some(());
    }
    if t.ends_with(']') {
        out.push(Kind::Array);
        return Some(());
    }
    // `A&B`, a conditional type, a template with operators: not worth guessing.
    let base = t.split(['<', '{', '(']).next().unwrap_or(t);
    if base.is_empty() || !base.chars().all(|c| c.is_alphanumeric() || matches!(c, '\\' | '_' | '-')) || has_top_level_space_or_and(t) {
        return None;
    }
    match base.to_ascii_lowercase().as_str() {
        "null" => out.push(Kind::Null),
        "bool" | "boolean" | "true" | "false" => out.push(Kind::Bool),
        "int" | "integer" | "positive-int" | "negative-int" | "non-negative-int" | "non-positive-int" | "non-zero-int" => out.push(Kind::Int),
        "float" | "double" => out.push(Kind::Float),
        "string" => out.push(Kind::String),
        "array" | "list" | "non-empty-array" | "non-empty-list" => out.push(Kind::Array),
        "resource" | "open-resource" | "closed-resource" => out.push(Kind::Resource),
        "object" => out.push(Kind::Object(None)),
        "closure" | "static-closure" => out.push(Kind::Object(Some("Closure".into()))),
        "iterable" => out.extend([Kind::Array, Kind::Object(None)]),
        "callable" => out.extend([Kind::String, Kind::Array, Kind::Object(None)]),
        "array-key" => out.extend([Kind::Int, Kind::String]),
        "numeric" => out.extend([Kind::Int, Kind::Float, Kind::String]),
        "scalar" => out.extend([Kind::Bool, Kind::Int, Kind::Float, Kind::String]),
        "self" | "static" | "parent" => out.push(Kind::Object(None)),
        "mixed" | "never" | "void" | "value-of" | "key-of" | "int-mask" | "int-mask-of" => return None,
        // non-empty-string, class-string, numeric-string, …
        b if b.ends_with("-string") => out.push(Kind::String),
        b if b.contains('-') => return None,
        // `T`, `TValue`: a template, not a class.
        _ if !base.contains('\\') && is_template_name(base) => return None,
        _ => out.push(Kind::Object(Some(base.trim_start_matches('\\').to_owned()))),
    }
    Some(())
}

fn has_top_level_space_or_and(t: &str) -> bool {
    let mut depth = 0i32;
    let mut end = 0;
    for (i, c) in t.char_indices() {
        match c {
            '<' | '{' | '(' | '[' => depth += 1,
            '>' | '}' | ')' | ']' => {
                depth -= 1;
                end = i;
            }
            '&' if depth == 0 => return true,
            // `Closure(int): string` has a space after its parameters.
            ' ' if depth == 0 && end == 0 => return true,
            _ => {}
        }
    }
    false
}

fn is_template_name(n: &str) -> bool {
    let mut c = n.chars();
    c.next().is_some_and(char::is_uppercase) && c.next().is_none_or(char::is_uppercase)
}

type Classes = CiMap<Arc<phpantom_lsp::ClassInfo>>;

/// Whether `from` is `to` or below it, with `unknown` as the answer for a class that isn't known.
pub fn descends(index: &Classes, from: &str, to: &str, unknown: bool) -> bool {
    let (mut todo, mut seen) = (vec![from.to_owned()], HashSet::new());
    while let Some(n) = todo.pop() {
        if n.eq_ignore_ascii_case(to) {
            return true;
        }
        if !seen.insert(n.to_lowercase()) {
            continue;
        }
        let Some(c) = index.get(&n) else {
            if unknown {
                return true;
            }
            continue;
        };
        todo.extend(c.parent_class.iter().chain(&c.interfaces).map(|a| a.to_string()));
    }
    false
}

/// No object can be both: two classes without a line of descent between them.
fn unrelated(b: &Backend, want: &str, got: &str) -> bool {
    let index = b.fqn_class_index().read();
    let (Some(w), Some(g)) = (index.get(want), index.get(got)) else { return false };
    if descends(&index, got, want, true) || descends(&index, want, got, true) {
        return false;
    }
    // A subclass could implement the interface; then only a class that is not meant to be
    // extended settles it. PHP has no such mark but `final`, enums and `stdClass` in practice.
    let concrete = |c: &phpantom_lsp::ClassInfo| c.is_final || c.kind == ClassLikeKind::Enum || c.fqn().eq_ignore_ascii_case("stdClass");
    let class = |c: &phpantom_lsp::ClassInfo| c.kind == ClassLikeKind::Class || c.kind == ClassLikeKind::Enum;
    class(w) && class(g) || concrete(w) || concrete(g)
}

/// Whether an object of this class may have `__toString`.
fn may_be_text(b: &Backend, class: &str) -> bool {
    let index = b.fqn_class_index().read();
    let mut next = Some(class.to_owned());
    for _ in 0..50 {
        let Some(name) = next else { return false };
        let Some(c) = index.get(&name) else { return true };
        if !c.is_final && c.kind == ClassLikeKind::Interface
            || c.methods.iter().any(|m| m.name.eq_ignore_ascii_case("__tostring"))
            || !c.used_traits.is_empty()
        {
            return true;
        }
        next = c.parent_class.map(|p| p.to_string());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn severity(strict_types: bool, message: &str) -> Severity {
        let facts = FileFacts { strict_types, ..FileFacts::default() };
        type_mismatch(&Backend::new_headless(), &facts, message)
    }

    #[test]
    fn a_mismatch_is_an_error_only_when_no_value_fits() {
        let s = |m| severity(true, m);
        assert_eq!(s("Argument 1 ($a) expects int, got string"), Severity::Error);
        assert_eq!(s("Argument 1 ($a) expects string|int, got array{0: string, 1?: int}"), Severity::Error);
        assert_eq!(s("Return expects int, got null"), Severity::Error);
        assert_eq!(s("Return expects int, got int|string"), Severity::Information);
        assert_eq!(s("Argument 1 ($a) expects ?int, got true|int|null (true does not satisfy ?int)"), Severity::Information);
        assert_eq!(s("Return expects list<string>, got list<int|string>"), Severity::Information);
        assert_eq!(s("Return expects non-empty-string, got string"), Severity::Information);
        assert_eq!(s("Argument 1 ($a) expects float, got int"), Severity::Information);
        assert_eq!(s("Argument 1 ($a) expects resource, got CurlHandle"), Severity::Information);
        assert_eq!(s("Argument 1 ($a) expects callable, got string"), Severity::Information);
        assert_eq!(s("Argument 1 ($a) expects T, got string"), Severity::Information);
        assert_eq!(s("Argument 1 ($a) expects A&B, got string"), Severity::Information);
        assert_eq!(s("Argument 1 ($a) expects int, got Closure(int): string"), Severity::Error);
    }

    #[test]
    fn scalars_are_converted_without_strict_types() {
        assert_eq!(severity(false, "Argument 1 ($a) expects string, got int"), Severity::Warning);
        assert_eq!(severity(false, "Argument 1 ($a) expects string, got array<int, string>"), Severity::Error);
        assert_eq!(severity(false, "Argument 1 ($a) expects string, got null"), Severity::Warning);
        assert_eq!(severity(false, "Argument 1 ($a) expects array, got null"), Severity::Error);
    }

    #[test]
    fn the_explanation_is_not_part_of_the_type() {
        assert_eq!(
            expected_and_given("Argument 1 ($a) expects string, got string|array (array does not satisfy string)"),
            Some(("string", "string|array"))
        );
        assert_eq!(expected_and_given("Return expects int, got (Closure(int): string)|null"), Some(("int", "(Closure(int): string)|null")));
    }
}
