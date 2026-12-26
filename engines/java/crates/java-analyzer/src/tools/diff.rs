//! semadex: what changed in the API of a library between two versions, read from class files.
//!
//! The rules and their severities are those of jdx. "Breaking" means code compiled against the old
//! version can fail to link or run, "suspicious" that it still links but may not compile again or
//! behave the same.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use classfile::access as acc;
use classfile::code::ElementValue;
use classfile::code::{Annotation, CodeClass, CodeField, CodeMethod, Constant};
use classfile::signature::{BaseType, JType};
use serde_json::{json, Value};

use super::{mixins, names, Answer, Archive, Args, Pattern, Tools};

const USAGE: &str = "api-diff OLD NEW [--severity all|suspicious|breaking] [--fail-on none|breaking|any] [--visibility public|all] [--package P]... [--exclude-package P]... [--used-by JAR]... [--limit N]; OLD and NEW are a jar, a folder of classes, a glob or group:artifact:version";

const NOT_NULL: [&str; 2] = ["Lorg/jetbrains/annotations/NotNull;", "NotNull"];
const NULLABLE: [&str; 2] = ["Lorg/jetbrains/annotations/Nullable;", "Nullable"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Breaking,
    Suspicious,
    Info,
}

impl Severity {
    fn name(self) -> &'static str {
        match self {
            Severity::Breaking => "breaking",
            Severity::Suspicious => "suspicious",
            Severity::Info => "info",
        }
    }
}

#[derive(Debug)]
struct Finding {
    severity: Severity,
    rule: &'static str,
    /// Binary name of the type it is about.
    class: String,
    /// Name and descriptor, for a member.
    member: Option<(String, String)>,
    symbol: String,
    detail: String,
    used_by: Vec<String>,
}

/// The classes of one side. `visible` leaves out what callers can't reach.
#[derive(Default)]
struct Api {
    classes: HashMap<String, CodeClass>,
    /// Elements of annotations that may be left out.
    defaults: HashSet<(String, String)>,
    all: bool,
    visible: OnceCell<BTreeSet<String>>,
}

impl Api {
    fn read(archives: &[Archive], all: bool) -> Api {
        let mut api = Api {
            all,
            ..Api::default()
        };
        for a in archives {
            a.each(&mut |mut c, bytes| {
                if c.access & acc::ANNOTATION != 0 {
                    let read = classfile::parse_class(bytes).unwrap_or_default();
                    let with = read
                        .methods
                        .into_iter()
                        .filter(|m| m.has_annotation_default);
                    api.defaults.extend(with.map(|m| (c.name.clone(), m.name)));
                }
                // Only the signatures matter, and code is most of a class.
                for m in &mut c.methods {
                    if m.parameter_names.is_empty() {
                        m.parameter_names = names_in_code(m);
                    }
                    m.code = None;
                }
                c.pool.entries = Vec::new();
                api.classes.entry(c.name.clone()).or_insert(c);
            });
        }
        api
    }

    /// Flags as the source has them. A nested class keeps them in a table of its own.
    fn access(&self, c: &CodeClass) -> u16 {
        let own = c.inner_classes.iter().find(|i| i.inner == c.name);
        own.map_or(c.access, |i| i.access)
    }

    fn shown(&self, access: u16) -> bool {
        access & acc::SYNTHETIC == 0 && (self.all || access & (acc::PUBLIC | acc::PROTECTED) != 0)
    }

    /// Whether callers can write the name. Kotlin gives `internal` functions and files names that
    /// Java can't use, such as `size$okio` and `-Buffer`.
    fn is_named(&self, c: &CodeClass, name: &str) -> bool {
        let kotlin = || c.annotations.iter().any(|a| a.desc == "Lkotlin/Metadata;");
        self.all || !(name.contains('-') || (name.contains('$') && kotlin()))
    }

    fn visible(&self) -> &BTreeSet<String> {
        self.visible.get_or_init(|| {
            let reachable = |c: &CodeClass| {
                let mut c = c;
                loop {
                    let entry = c.inner_classes.iter().find(|i| i.inner == c.name);
                    let hidden = c.enclosing_method.is_some() || (!self.all && is_internal(c));
                    if !self.shown(self.access(c)) || hidden {
                        return false;
                    }
                    let Some(entry) = entry else { return true };
                    // Neither an outer class nor a name: a local or anonymous class.
                    let (Some(outer), Some(_)) = (&entry.outer, &entry.inner_name) else {
                        return false;
                    };
                    match self.classes.get(outer) {
                        Some(o) => c = o,
                        None => return true,
                    }
                }
            };
            let all = self.classes.values().filter(|c| reachable(c));
            all.map(|c| c.name.clone())
                .filter(|n| self.all || !(n.contains('-') || n.ends_with("$DefaultImpls")))
                .collect()
        })
    }

    fn supers<'a>(&'a self, c: &'a CodeClass) -> impl Iterator<Item = &'a String> {
        c.super_name.iter().chain(&c.interfaces)
    }

    /// Every supertype, and whether all of them could be followed.
    fn ancestors(&self, c: &CodeClass) -> (Vec<String>, bool) {
        let mut out: Vec<String> = Vec::new();
        let mut whole = true;
        let mut queue: Vec<&String> = self.supers(c).collect();
        while let Some(n) = queue.pop() {
            if out.contains(n) {
                continue;
            }
            out.push(n.clone());
            match self.classes.get(n) {
                Some(s) => queue.extend(self.supers(s)),
                None => whole &= n == "java/lang/Object",
            }
        }
        (out, whole)
    }
}

fn kind(access: u16, c: &CodeClass) -> &'static str {
    if access & acc::ANNOTATION != 0 {
        "annotation"
    } else if access & acc::INTERFACE != 0 {
        "interface"
    } else if access & acc::ENUM != 0 {
        "enum"
    } else if c.super_name.as_deref() == Some("java/lang/Record") {
        "record"
    } else {
        "class"
    }
}

/// How far a declaration can be seen.
fn reach(access: u16) -> (u8, &'static str) {
    if access & acc::PUBLIC != 0 {
        (3, "public")
    } else if access & acc::PROTECTED != 0 {
        (2, "protected")
    } else if access & acc::PRIVATE != 0 {
        (0, "private")
    } else {
        (1, "package-private")
    }
}

/// The parameters as the table for debuggers has them, for classes without a list of their own.
fn names_in_code(m: &CodeMethod) -> Vec<Option<String>> {
    let sig = classfile::signature::parse_method_sig(&m.descriptor);
    let (Some(code), Some(sig)) = (&m.code, sig) else {
        return Vec::new();
    };
    let mut slot = u16::from(!m.is_static());
    let mut out = Vec::new();
    for p in &sig.params {
        let here = |v: &&classfile::code::LocalVariable| v.slot == slot && v.start == 0;
        out.push(
            code.local_variables
                .iter()
                .find(here)
                .map(|v| v.name.clone()),
        );
        let wide = matches!(p, JType::Base(BaseType::Long | BaseType::Double));
        slot += 1 + u16::from(wide);
    }
    out
}

/// Whether a Kotlin class is `internal`, which is public to the JVM. Kotlin's record of the class
/// starts with a table of names, then come the fields of the class, the first of them its flags.
fn is_internal(c: &CodeClass) -> bool {
    let Some(meta) = c.annotations.iter().find(|a| a.desc == "Lkotlin/Metadata;") else {
        return false;
    };
    let get = |name: &str| {
        meta.elements
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
    };
    let (Some(ElementValue::Int(1)), Some(ElementValue::Array(d1))) = (get("k"), get("d1")) else {
        return false;
    };
    let text = d1.iter().filter_map(|s| match s {
        ElementValue::Str(s) => Some(s.as_slice()),
        _ => None,
    });
    // One byte to a character, after a zero that says so. Old compilers packed them.
    let bytes: Vec<u8> = text.flatten().map(|c| *c as u8).collect();
    let Some((0, mut rest)) = bytes.split_first().map(|(first, rest)| (*first, rest)) else {
        return false;
    };
    let (mut names, mut shift) = (0usize, 0);
    while let Some((byte, tail)) = rest.split_first() {
        rest = tail;
        names |= usize::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 || shift > 28 {
            break;
        }
    }
    // Field 1, a number, left out when it says public and final. Bits 1 to 3 are the visibility.
    matches!(rest.get(names..), Some([0x08, flags, ..]) if (flags >> 1) & 7 == 0)
}

/// The part of a method descriptor before the return type.
fn erased(desc: &str) -> &str {
    desc.rfind(')').map_or(desc, |i| &desc[..=i])
}

fn has(list: &[Annotation], names: &[&str; 2]) -> bool {
    list.iter().any(|a| {
        a.desc == names[0]
            || a.desc
                .trim_end_matches(';')
                .rsplit('/')
                .next()
                .is_some_and(|n| n == names[1])
    })
}

struct Differ<'a> {
    old: &'a Api,
    new: &'a Api,
    out: Vec<Finding>,
}

impl Differ<'_> {
    fn add(&mut self, severity: Severity, rule: &'static str, class: &str, detail: String) {
        self.out.push(Finding {
            severity,
            rule,
            class: class.to_owned(),
            member: None,
            symbol: names::dotted(class),
            detail,
            used_by: Vec::new(),
        });
    }

    fn on_member(&mut self, severity: Severity, rule: &'static str, m: &Member, detail: String) {
        self.out.push(Finding {
            severity,
            rule,
            class: m.class.to_owned(),
            member: Some((m.name.to_owned(), m.desc.to_owned())),
            symbol: m.symbol(),
            detail,
            used_by: Vec::new(),
        });
    }

    fn run(mut self) -> Vec<Finding> {
        let (old, new) = (self.old, self.new);
        for name in old.visible() {
            let a = &old.classes[name];
            match new.classes.get(name) {
                Some(b) if new.visible().contains(name) => self.types(a, b),
                Some(b) => {
                    let to = reach(new.access(b)).1;
                    self.add(
                        Severity::Breaking,
                        "TYPE_VISIBILITY_NARROWED",
                        name,
                        format!("now {to}"),
                    );
                }
                None => self.add(Severity::Breaking, "TYPE_REMOVED", name, String::new()),
            }
        }
        for name in new.visible() {
            if !old.visible().contains(name) {
                let detail = match old.classes.contains_key(name) {
                    true => "was not visible before".to_owned(),
                    false => String::new(),
                };
                self.add(Severity::Info, "TYPE_ADDED", name, detail);
            }
        }
        self.out
            .sort_by(|a, b| (a.severity, &a.symbol, a.rule).cmp(&(b.severity, &b.symbol, b.rule)));
        self.out
    }

    fn types(&mut self, a: &CodeClass, b: &CodeClass) {
        use Severity::*;
        let (x, y) = (self.old.access(a), self.new.access(b));
        let name = &a.name;
        let (ka, kb) = (kind(x, a), kind(y, b));
        if ka != kb {
            self.add(Breaking, "TYPE_KIND_CHANGED", name, format!("{ka} -> {kb}"));
        } else {
            if x & acc::FINAL == 0 && y & acc::FINAL != 0 && ka != "enum" {
                self.add(Breaking, "TYPE_MADE_FINAL", name, String::new());
            }
            if x & acc::FINAL != 0 && y & acc::FINAL == 0 && ka != "enum" {
                self.add(Info, "FINAL_REMOVED", name, String::new());
            }
            if ka == "class" && x & acc::ABSTRACT == 0 && y & acc::ABSTRACT != 0 {
                self.add(Breaking, "ABSTRACT_ADDED", name, String::new());
            }
            if ka == "class" && x & acc::ABSTRACT != 0 && y & acc::ABSTRACT == 0 {
                self.add(Info, "ABSTRACT_REMOVED", name, String::new());
            }
        }
        if reach(y).0 < reach(x).0 {
            let detail = format!("{} -> {}", reach(x).1, reach(y).1);
            self.add(Breaking, "TYPE_VISIBILITY_NARROWED", name, detail);
        }
        let ((before, _), (after, whole)) = (self.old.ancestors(a), self.new.ancestors(b));
        let mut same_supers = true;
        for s in self
            .old
            .supers(a)
            .filter(|s| !after.contains(s) && *s != "java/lang/Object")
        {
            same_supers = false;
            let note = if whole {
                ""
            } else {
                " (some supertypes are in other libraries, so it may still be there)"
            };
            self.add(Breaking, "SUPERTYPE_REMOVED", name, names::dotted(s) + note);
        }
        for s in self
            .new
            .supers(b)
            .filter(|s| !before.contains(s) && *s != "java/lang/Object")
        {
            same_supers = false;
            self.add(Info, "SUPERTYPE_ADDED", name, names::dotted(s));
        }
        if a.signature != b.signature && same_supers {
            let text = |s: &Option<String>| names::generic(s.as_deref());
            let detail = format!("{} -> {}", text(&a.signature), text(&b.signature));
            self.add(Suspicious, "GENERIC_SIGNATURE_CHANGED", name, detail);
        }
        for (severity, rule, detail) in annotations(&a.annotations, &b.annotations) {
            self.add(severity, rule, name, detail);
        }
        self.members(a, b);
    }

    fn members(&mut self, a: &CodeClass, b: &CodeClass) {
        let list = |api: &Api, c, fields| -> Vec<Member> {
            let shown =
                |m: &Member| api.shown(m.access) && m.name != "<clinit>" && api.is_named(c, m.name);
            all_of(c, fields).filter(shown).collect()
        };
        // Methods are told apart by name and parameters, so another return type is a change of
        // the same method; fields by name.
        let sets = [
            (list(self.old, a, false), list(self.new, b, false)),
            (list(self.old, a, true), list(self.new, b, true)),
        ];
        for (old, new) in sets {
            let mut gone: Vec<&Member> = Vec::new();
            let mut came: Vec<&Member> = new.iter().collect();
            for m in &old {
                match came.iter().position(|n| n.key() == m.key()) {
                    Some(i) => {
                        let n = came.remove(i);
                        self.member(m, n, a, b);
                    }
                    None => gone.push(m),
                }
            }
            // One that went and one that came, alike but for the types, are one changed signature.
            // With several of a kind nothing says which became which.
            let mut left = Vec::new();
            for m in &gone {
                let like =
                    |n: &&&Member| n.name == m.name && n.arity() == m.arity() && !m.is_field();
                let one = |list: &[&Member]| list.iter().filter(like).count() == 1;
                if one(&gone) && one(&came) {
                    let i = came.iter().position(|n| like(&n)).expect("counted");
                    let n = came.remove(i);
                    let detail = format!("{} -> {}", names::params(m.desc), names::params(n.desc));
                    self.on_member(Severity::Breaking, "PARAMETER_TYPE_CHANGED", m, detail);
                } else {
                    left.push(*m);
                }
            }
            for m in left {
                self.removed(m, &mut came, b);
            }
            for n in came {
                self.added(n, a, b);
            }
        }
    }

    fn removed(&mut self, m: &Member, came: &mut Vec<&Member>, b: &CodeClass) {
        use Severity::*;
        // `suspend` is one more parameter to the JVM.
        const CONTINUATION: &str = "Lkotlin/coroutines/Continuation;)";
        let plain = |d: &str| {
            erased(d)
                .strip_suffix(CONTINUATION)
                .map(|d| d.to_owned() + ")")
        };
        let flipped = |n: &&Member| {
            n.name == m.name
                && (plain(n.desc).as_deref() == Some(erased(m.desc))
                    || plain(m.desc).as_deref() == Some(erased(n.desc)))
        };
        if let Some(i) = came.iter().position(flipped) {
            let n = came.remove(i);
            let to = if plain(n.desc).is_some() {
                "is `suspend` now"
            } else {
                "no longer `suspend`"
            };
            return self.on_member(Suspicious, "KOTLIN_SUSPEND_CHANGED", m, to.to_owned());
        }
        if let Some(hidden) = all_of(b, m.is_field()).find(|n| n.key() == m.key()) {
            let detail = format!("{} -> {}", reach(m.access).1, reach(hidden.access).1);
            return self.on_member(Breaking, "MEMBER_VISIBILITY_NARROWED", m, detail);
        }
        if m.access & acc::ENUM != 0 {
            return self.on_member(Breaking, "ENUM_CONSTANT_REMOVED", m, String::new());
        }
        let (ancestors, whole) = self.new.ancestors(b);
        if m.name != "<init>" {
            let holder = ancestors.iter().find(|s| {
                let class = self.new.classes.get(*s);
                class.is_some_and(|c| {
                    all_of(c, m.is_field())
                        .any(|n| n.key() == m.key() && self.new.shown(n.access) && n.desc == m.desc)
                })
            });
            if let Some(s) = holder {
                // It overrode this one before, too, or it moved up now: calls still find it.
                let detail = format!("inherited from {}", names::dotted(s));
                return self.on_member(Suspicious, "MEMBER_MOVED_TO_SUPERTYPE", m, detail);
            }
        }
        let unknown: Vec<String> = ancestors
            .iter()
            .filter(|s| !self.new.classes.contains_key(*s) && *s != "java/lang/Object")
            .map(|s| names::dotted(s))
            .collect();
        let detail = match whole {
            true => String::new(),
            false => format!("unless {} has it", unknown.join(" or ")),
        };
        self.on_member(Breaking, "MEMBER_REMOVED", m, detail);
    }

    fn added(&mut self, n: &Member, a: &CodeClass, b: &CodeClass) {
        use Severity::*;
        if n.access & acc::ABSTRACT != 0 && b.access & acc::ANNOTATION == 0 {
            // An override of an inherited abstract method asks nothing new of implementors.
            let (ancestors, _) = self.old.ancestors(a);
            let known = ancestors.iter().filter_map(|s| self.old.classes.get(s));
            if !known
                .flat_map(|c| all_of(c, false))
                .any(|m| m.key() == n.key())
            {
                let interface = b.access & acc::INTERFACE != 0;
                // Without a constructor to call, nobody outside extends the class.
                let open = |m: &CodeMethod| m.name == "<init>" && self.old.shown(m.access);
                if !interface && !a.methods.iter().any(open) {
                    return self.on_member(Info, "MEMBER_ADDED", n, String::new());
                }
                let rule = if interface {
                    "INTERFACE_METHOD_ADDED"
                } else {
                    "ABSTRACT_METHOD_ADDED"
                };
                return self.on_member(Breaking, rule, n, String::new());
            }
        }
        let default = self
            .new
            .defaults
            .contains(&(n.class.to_owned(), n.name.to_owned()));
        if b.access & acc::ANNOTATION != 0 && !n.is_field() && !default {
            return self.on_member(
                Breaking,
                "ABSTRACT_METHOD_ADDED",
                n,
                "an element without a default".to_owned(),
            );
        }
        self.on_member(Info, "MEMBER_ADDED", n, String::new());
    }

    fn member(&mut self, m: &Member, n: &Member, a: &CodeClass, b: &CodeClass) {
        use Severity::*;
        let (x, y) = (m.access, n.access);
        if reach(y).0 < reach(x).0 {
            let detail = format!("{} -> {}", reach(x).1, reach(y).1);
            self.on_member(Breaking, "MEMBER_VISIBILITY_NARROWED", m, detail);
        }
        if x & acc::STATIC != y & acc::STATIC {
            let rule = if x & acc::STATIC != 0 {
                "STATIC_TO_INSTANCE"
            } else {
                "INSTANCE_TO_STATIC"
            };
            self.on_member(Breaking, rule, m, String::new());
        }
        // Final says nothing about a method that couldn't be overridden before.
        let closed = |c: &CodeClass, api: &Api| api.access(c) & acc::FINAL != 0;
        let matters = m.is_field() || (x & acc::STATIC == 0 && !closed(a, self.old));
        if x & acc::FINAL == 0 && y & acc::FINAL != 0 && matters && m.name != "<init>" {
            self.on_member(Breaking, "MEMBER_MADE_FINAL", m, String::new());
        }
        if x & acc::FINAL != 0 && y & acc::FINAL == 0 && matters && !closed(b, self.new) {
            self.on_member(Info, "FINAL_REMOVED", m, String::new());
        }
        if m.is_field() {
            return self.field(m, n);
        }
        if x & acc::ABSTRACT == 0 && y & acc::ABSTRACT != 0 {
            self.on_member(Breaking, "ABSTRACT_ADDED", m, String::new());
        }
        if x & acc::ABSTRACT != 0 && y & acc::ABSTRACT == 0 {
            self.on_member(Info, "ABSTRACT_REMOVED", m, String::new());
        }
        let mut retyped = false;
        if m.desc != n.desc {
            retyped = true;
            // The compiler leaves a bridge with the old return type for one that got narrower.
            let bridge = b
                .methods
                .iter()
                .any(|o| o.name == m.name && o.descriptor == m.desc);
            let detail = format!("{} -> {}", names::returns(m.desc), names::returns(n.desc));
            let severity = if bridge { Info } else { Breaking };
            self.on_member(severity, "RETURN_TYPE_CHANGED", m, detail);
        }
        if m.signature != n.signature && !retyped {
            let detail = format!(
                "{} -> {}",
                names::generic(m.signature),
                names::generic(n.signature)
            );
            self.on_member(Suspicious, "GENERIC_SIGNATURE_CHANGED", m, detail);
        }
        for e in n.exceptions.iter().filter(|e| !m.exceptions.contains(e)) {
            self.on_member(Suspicious, "CHECKED_EXCEPTION_ADDED", m, names::dotted(e));
        }
        for e in m.exceptions.iter().filter(|e| !n.exceptions.contains(e)) {
            self.on_member(Info, "THROWS_REMOVED", m, names::dotted(e));
        }
        let changes = [
            (
                acc::VARARGS,
                Suspicious,
                "VARARGS_CHANGED",
                "VARARGS_CHANGED",
            ),
            (acc::NATIVE, Suspicious, "NATIVE_ADDED", "NATIVE_REMOVED"),
            (
                acc::SYNCHRONIZED,
                Info,
                "SYNCHRONIZED_ADDED",
                "SYNCHRONIZED_REMOVED",
            ),
        ];
        for (flag, severity, added, gone) in changes {
            if x & flag != y & flag {
                let rule = if y & flag != 0 { added } else { gone };
                self.on_member(severity, rule, m, String::new());
            }
        }
        // Kotlin and careful Java say in annotations what may be null.
        let null = |list: &[Annotation]| match () {
            _ if has(list, &NOT_NULL) => Some("not null"),
            _ if has(list, &NULLABLE) => Some("nullable"),
            _ => None,
        };
        if let (Some(p), Some(q)) = (null(m.annotations), null(n.annotations)) {
            if p != q {
                let detail = format!("result: {p} -> {q}");
                self.on_member(Suspicious, "KOTLIN_NULLABILITY_CHANGED", m, detail);
            }
        }
        for (i, (p, q)) in m
            .param_annotations
            .iter()
            .zip(n.param_annotations)
            .enumerate()
        {
            if let (Some(p), Some(q)) = (null(p), null(q)) {
                if p != q {
                    let detail = format!("parameter {}: {p} -> {q}", i + 1);
                    self.on_member(Suspicious, "KOTLIN_NULLABILITY_CHANGED", m, detail);
                }
            }
        }
        // `f$default` is what callers who leave arguments out call.
        let default = |c: &CodeClass| {
            // The same parameters, after the object it is called on, then which ones are left out.
            let name = format!("{}$default", m.name);
            let own = erased(m.desc).trim_start_matches('(').trim_end_matches(')');
            let this = if m.access & acc::STATIC != 0 {
                String::new()
            } else {
                format!("L{};", c.name)
            };
            let fits = |o: &CodeMethod| {
                let rest = erased(&o.descriptor).strip_prefix(&format!("({this}{own}"));
                let flags = rest.and_then(|r| r.strip_suffix("Ljava/lang/Object;)"));
                o.name == name
                    && flags.is_some_and(|f| !f.is_empty() && f.chars().all(|c| c == 'I'))
            };
            c.methods.iter().any(fits)
        };
        match (default(a), default(b)) {
            (true, false) => {
                self.on_member(Suspicious, "KOTLIN_DEFAULT_ARG_REMOVED", m, String::new())
            }
            (false, true) => self.on_member(Info, "KOTLIN_DEFAULT_ARG_ADDED", m, String::new()),
            _ => {}
        }
        // Kotlin callers may name the arguments.
        let kotlin = b.annotations.iter().any(|a| a.desc == "Lkotlin/Metadata;");
        let renamed: Vec<String> = (m.param_names.iter().zip(n.param_names))
            .filter_map(|(p, q)| Some((p.as_ref()?, q.as_ref()?)))
            .filter(|(p, q)| p != q)
            .map(|(p, q)| format!("{p} -> {q}"))
            .collect();
        if !renamed.is_empty() {
            let (severity, rule) = match kotlin {
                true => (Suspicious, "KOTLIN_PARAMETER_NAME_CHANGED"),
                false => (Info, "PARAMETER_NAME_CHANGED"),
            };
            self.on_member(severity, rule, m, renamed.join(", "));
        }
        for (severity, rule, detail) in annotations(m.annotations, n.annotations) {
            self.on_member(severity, rule, m, detail);
        }
    }

    fn field(&mut self, m: &Member, n: &Member) {
        use Severity::*;
        if m.desc != n.desc {
            let detail = format!(
                "{} -> {}",
                names::descriptor(m.desc),
                names::descriptor(n.desc)
            );
            self.on_member(Breaking, "FIELD_TYPE_CHANGED", m, detail);
        } else if m.signature != n.signature {
            let detail = format!(
                "{} -> {}",
                names::generic(m.signature),
                names::generic(n.signature)
            );
            self.on_member(Suspicious, "GENERIC_SIGNATURE_CHANGED", m, detail);
        }
        if m.access & acc::TRANSIENT != n.access & acc::TRANSIENT {
            self.on_member(Info, "TRANSIENT_CHANGED", m, String::new());
        }
        if m.constant != n.constant {
            let text = |v: &Option<String>| v.clone().unwrap_or_else(|| "not constant".to_owned());
            let detail = format!("{} -> {}", text(&m.constant), text(&n.constant));
            self.on_member(Info, "FIELD_CONSTANT_VALUE_CHANGED", m, detail);
        }
        for (severity, rule, detail) in annotations(m.annotations, n.annotations) {
            self.on_member(severity, rule, m, detail);
        }
    }
}

fn annotations(a: &[Annotation], b: &[Annotation]) -> Vec<(Severity, &'static str, String)> {
    // Kotlin's own record of the class changes with every edit, and nullness is judged apart.
    let own = |x: &&Annotation| {
        let list = std::slice::from_ref(*x);
        let kotlin = [
            "Lkotlin/Metadata;",
            "Lkotlin/jvm/internal/SourceDebugExtension;",
        ];
        !kotlin.contains(&x.desc.as_str()) && !has(list, &NOT_NULL) && !has(list, &NULLABLE)
    };
    let mut out = Vec::new();
    let deprecated = |x: &Annotation| x.desc == "Ljava/lang/Deprecated;";
    for x in a.iter().filter(own) {
        match b.iter().find(|y| y.desc == x.desc) {
            None if deprecated(x) => {
                out.push((Severity::Info, "DEPRECATED_REMOVED", String::new()))
            }
            None => out.push((Severity::Info, "ANNOTATION_REMOVED", names::annotation(x))),
            Some(y) if x != y => {
                let detail = format!("{} -> {}", names::annotation(x), names::annotation(y));
                out.push((Severity::Info, "ANNOTATION_VALUES_CHANGED", detail));
            }
            _ => {}
        }
    }
    for y in b
        .iter()
        .filter(own)
        .filter(|y| !a.iter().any(|x| x.desc == y.desc))
    {
        let rule = if deprecated(y) {
            "DEPRECATED_ADDED"
        } else {
            "ANNOTATION_ADDED"
        };
        let detail = if deprecated(y) && y.elements.is_empty() {
            String::new()
        } else {
            names::annotation(y)
        };
        out.push((Severity::Info, rule, detail));
    }
    out
}

/// A method or field, seen alike.
struct Member<'a> {
    class: &'a str,
    name: &'a str,
    desc: &'a str,
    access: u16,
    signature: Option<&'a str>,
    exceptions: &'a [String],
    annotations: &'a [Annotation],
    param_annotations: &'a [Vec<Annotation>],
    param_names: &'a [Option<String>],
    constant: Option<String>,
}

impl Member<'_> {
    fn is_field(&self) -> bool {
        !self.desc.starts_with('(')
    }

    fn key(&self) -> (&str, &str) {
        (
            self.name,
            if self.is_field() {
                ""
            } else {
                erased(self.desc)
            },
        )
    }

    fn arity(&self) -> usize {
        classfile::signature::parse_method_sig(self.desc).map_or(0, |s| s.params.len())
    }

    fn symbol(&self) -> String {
        match self.is_field() {
            true => format!("{}#{}", names::dotted(self.class), self.name),
            false => names::method(self.class, self.name, self.desc),
        }
    }
}

fn methods_of(c: &CodeClass) -> impl Iterator<Item = Member<'_>> {
    c.methods.iter().map(|m| Member {
        class: &c.name,
        name: &m.name,
        desc: &m.descriptor,
        access: m.access,
        signature: m.signature.as_deref(),
        exceptions: &m.exceptions,
        annotations: &m.annotations,
        param_annotations: &m.parameter_annotations,
        param_names: &m.parameter_names,
        constant: None,
    })
}

fn fields_of(c: &CodeClass) -> impl Iterator<Item = Member<'_>> {
    c.fields.iter().map(|f: &CodeField| Member {
        class: &c.name,
        name: &f.name,
        desc: &f.descriptor,
        access: f.access,
        signature: f.signature.as_deref(),
        exceptions: &[],
        annotations: &f.annotations,
        param_annotations: &[],
        param_names: &[],
        constant: f.constant_value.as_ref().map(names::constant),
    })
}

fn all_of(c: &CodeClass, fields: bool) -> Box<dyn Iterator<Item = Member<'_>> + '_> {
    match fields {
        true => Box::new(fields_of(c)),
        false => Box::new(methods_of(c)),
    }
}

/// What the classes of a consumer touch.
#[derive(Default)]
struct Consumer {
    /// Class, and everything its constant pool names.
    classes: Vec<Touches>,
}

struct Touches {
    name: String,
    access: u16,
    supers: Vec<String>,
    types: HashSet<String>,
    members: HashSet<(String, String, String)>,
    declares: HashSet<(String, String)>,
    /// What a mixin names; `None` when it is none.
    mixin: Option<Vec<mixins::Target>>,
}

impl Consumer {
    fn read(archives: &[Archive]) -> Consumer {
        let mut out = Consumer::default();
        for a in archives {
            let names = mixins::Names::read(&a.path);
            a.each(&mut |c, _| {
                let mut types = HashSet::new();
                let mut members = HashSet::new();
                let mut mention = |desc: &str| {
                    for part in desc.split('L').skip(1) {
                        // A name may hold an `L` of its own, so take every start.
                        types.extend(part.split(';').next().map(str::to_owned));
                    }
                    let mut rest = desc;
                    while let Some(i) = rest.find('L') {
                        rest = &rest[i + 1..];
                        types.extend(rest.split([';', '<']).next().map(str::to_owned));
                    }
                };
                for i in 0..c.pool.entries.len() as u16 {
                    match c.pool.get(i) {
                        Some(Constant::Class(_)) => {
                            let name = c.pool.class_name(i).unwrap_or("").to_owned();
                            match name.starts_with('[') {
                                true => mention(&name),
                                false => mention(&format!("L{name};")),
                            }
                        }
                        Some(Constant::NameAndType(..)) => {
                            let desc = c.pool.name_and_type(i).map_or("", |n| n.1);
                            mention(desc);
                        }
                        Some(
                            Constant::FieldRef(..)
                            | Constant::MethodRef(..)
                            | Constant::InterfaceMethodRef(..),
                        ) => {
                            if let Some(m) = c.pool.member(i) {
                                members.insert((m.owner, m.name, m.descriptor));
                            }
                        }
                        _ => {}
                    }
                }
                let declared = c
                    .methods
                    .iter()
                    .map(|m| (m.name.clone(), erased(&m.descriptor).to_owned()));
                let declares: HashSet<_> = declared.collect();
                c.methods.iter().for_each(|m| mention(&m.descriptor));
                c.fields.iter().for_each(|f| mention(&f.descriptor));
                c.annotations.iter().for_each(|a| mention(&a.desc));
                let mixin = mixins::targets(&c, &names).map(|(classes, members)| {
                    classes.iter().for_each(|n| mention(&format!("L{n};")));
                    members
                });
                out.classes.push(Touches {
                    mixin,
                    supers: c.super_name.iter().chain(&c.interfaces).cloned().collect(),
                    name: c.name,
                    access: c.access,
                    types,
                    members,
                    declares,
                });
            });
        }
        out
    }

    /// Classes of the consumer that a change can reach.
    fn sites(&self, f: &Finding, old: &Api, new: &Api) -> Vec<String> {
        let by_name: HashMap<&str, &Touches> =
            self.classes.iter().map(|c| (c.name.as_str(), c)).collect();
        let is_a = |class: &str, of: &str| {
            let mut seen: Vec<String> = vec![class.to_owned()];
            let mut i = 0;
            while i < seen.len() {
                if seen[i] == of {
                    return true;
                }
                let mut ups: Vec<String> = Vec::new();
                if let Some(c) = by_name.get(seen[i].as_str()) {
                    ups.extend(c.supers.iter().cloned());
                }
                for api in [old, new] {
                    if let Some(c) = api.classes.get(&seen[i]) {
                        ups.extend(api.supers(c).cloned());
                    }
                }
                ups.retain(|u| !seen.contains(u));
                ups.dedup();
                seen.extend(ups);
                i += 1;
            }
            false
        };
        let touches = |c: &Touches| match &f.member {
            None => c.types.contains(&f.class),
            Some((name, desc)) => {
                let key = |d: &str| {
                    if d.starts_with('(') {
                        erased(d).to_owned()
                    } else {
                        d.to_owned()
                    }
                };
                let called = c
                    .members
                    .iter()
                    .any(|(owner, n, d)| n == name && key(d) == key(desc) && is_a(owner, &f.class));
                let mixed = c.mixin.iter().flatten().any(|t| {
                    let same = |d: &String| key(d) == key(desc);
                    t.name == *name && t.desc.as_ref().is_none_or(same) && is_a(&t.owner, &f.class)
                });
                let below = name != "<init>" && c.name != f.class && is_a(&c.name, &f.class);
                let mine = c.declares.contains(&(name.clone(), key(desc)));
                let missing = matches!(
                    f.rule,
                    "INTERFACE_METHOD_ADDED" | "ABSTRACT_METHOD_ADDED" | "ABSTRACT_ADDED"
                ) && c.access & (acc::ABSTRACT | acc::INTERFACE) == 0
                    && !mine;
                called || mixed || (below && (mine || missing))
            }
        };
        let found = self.classes.iter().filter(|c| touches(c));
        let mut out: Vec<String> = found.map(|c| names::dotted(&c.name)).collect();
        out.sort();
        out
    }
}

pub fn run(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(args, USAGE);
    let least = args.choice("--severity", &["all", "suspicious", "breaking"])?;
    let gate = args.choice("--fail-on", &["none", "breaking", "any"])?;
    let all = args.choice("--visibility", &["public", "all"])? == "all";
    let (only, not) = (args.values("--package"), args.values("--exclude-package"));
    let consumers = args.values("--used-by");
    let limit = args.limit(200)?;
    let sides = args.done(2, 2)?;
    let open = |given: &str| -> anyhow::Result<Vec<Archive>> {
        cx.find(given)?.into_iter().map(Archive::open).collect()
    };
    let (a, b) = (open(&sides[0])?, open(&sides[1])?);
    let mut archives = Vec::new();
    for c in &consumers {
        archives.extend(open(c)?);
    }
    let consumer = Consumer::read(&archives);
    // Mixins reach what is private. Of that, only what they name is left below.
    let all = all || consumer.classes.iter().any(|c| c.mixin.is_some());
    let (old, new) = (Api::read(&a, all), Api::read(&b, all));
    for (api, given) in [(&old, &sides[0]), (&new, &sides[1])] {
        if api.classes.is_empty() {
            anyhow::bail!("{given} has no classes");
        }
    }
    let mut found = Differ {
        old: &old,
        new: &new,
        out: Vec::new(),
    }
    .run();
    let before = found.len();
    // A package stands for the ones below it as well.
    let within = |package: &str, given: &str| {
        let up = std::iter::successors(Some(package), |p| p.rsplit_once('.').map(|(p, _)| p));
        up.into_iter().any(|p| match given.contains('*') {
            true => Pattern::of(given).matches(p),
            false => p == given,
        })
    };
    found.retain(|f| {
        let package = classfile::package_of(&f.class).replace('/', ".");
        (only.is_empty() || only.iter().any(|o| within(&package, o)))
            && !not.iter().any(|n| within(&package, n))
    });
    if !consumers.is_empty() {
        for f in &mut found {
            f.used_by = consumer.sites(f, &old, &new);
        }
        found.retain(|f| !f.used_by.is_empty());
    }
    let left_out = before - found.len();
    let mut counts: BTreeMap<Severity, usize> = BTreeMap::new();
    found
        .iter()
        .for_each(|f| *counts.entry(f.severity).or_default() += 1);
    let count = |s| counts.get(&s).copied().unwrap_or(0);
    let (breaking, suspicious, info) = (
        count(Severity::Breaking),
        count(Severity::Suspicious),
        count(Severity::Info),
    );
    let ok = match gate {
        "breaking" => breaking == 0,
        "any" => found.is_empty(),
        _ => true,
    };
    found.retain(|f| match least {
        "breaking" => f.severity == Severity::Breaking,
        "suspicious" => f.severity != Severity::Info,
        _ => true,
    });
    let total = found.len();
    let mut text = String::new();
    for f in found.iter().take(limit) {
        let detail = if f.detail.is_empty() {
            String::new()
        } else {
            format!(": {}", f.detail)
        };
        text += &format!("{}  {}  {}{detail}\n", f.severity.name(), f.rule, f.symbol);
        for s in f.used_by.iter().take(3) {
            text += &format!("  used by {s}\n");
        }
        if f.used_by.len() > 3 {
            text += &format!("  and by {} more\n", f.used_by.len() - 3);
        }
    }
    if total > limit {
        text += &format!("{limit} of {total} shown; --limit 0 shows all\n");
    }
    text += &format!("{breaking} breaking, {suspicious} suspicious, {info} informational");
    if left_out > 0 {
        text += &format!("; {left_out} outside of what was asked about");
    }
    let row = |f: &Finding| -> Value {
        let mut v = json!({ "severity": f.severity.name(), "rule": f.rule, "symbol": f.symbol });
        if !f.detail.is_empty() {
            v["detail"] = json!(f.detail);
        }
        if !f.used_by.is_empty() {
            v["usedBy"] = json!(f.used_by);
        }
        v
    };
    let items: Vec<Value> = found.iter().take(limit).map(row).collect();
    let data = json!({
        "items": items, "total": total,
        "breaking": breaking, "suspicious": suspicious, "info": info, "outside": left_out,
    });
    Ok(Answer { ok, text, data })
}
