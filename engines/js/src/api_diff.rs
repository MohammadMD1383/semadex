//! What changed between two versions of a package, from its declarations: what breaks those who call it, what breaks
//! those who implement or make its types, and where this project uses that.
//!
//! Types are compared as they are written. That tells the same as a type checker for most changes, and in the words of
//! the package. Two copies of a class with private members are never the same type for a checker.

use crate::graph::resolve;
use crate::refactor::{self, File, own_parameters};
use crate::tasks::{answer, count};
use crate::{Answer, Engine, api, failure, text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, Symbol, SymbolFlags, SymbolTable, get_source_file_of_node};
use tsrs_checker::{ContextFlags, TypeFlags};
use tsrs_core::P;

/// How many changes of a kind a text shows.
const SHOWN: usize = 60;
/// How long it looks for the places where the project uses what changed.
const LOOKING: Duration = Duration::from_secs(40);

/// A type as it is written: what to compare, and what to show.
#[derive(Debug, Clone, Default, PartialEq)]
struct Text {
    words: Vec<String>,
    shown: String,
}

#[derive(Debug, Clone)]
struct Parameter {
    name: String,
    of_type: Text,
    optional: bool,
    rest: bool,
}

#[derive(Debug, Clone)]
struct Signature {
    parameters: Vec<Parameter>,
    result: Text,
    shown: String,
}

#[derive(Debug, Clone)]
struct Item {
    kind: &'static str,
    /// Where its name is: the file, the line and the offset.
    at: (PathBuf, usize, usize),
    /// Users of the package can name it.
    exported: bool,
    /// The type that it is written in, for a member.
    within: String,
    signatures: Vec<Signature>,
    /// Of what is no function.
    of_type: Text,
    optional: bool,
    readonly: bool,
    is_abstract: bool,
    /// The type arguments that it needs, and those that it takes.
    arguments: (usize, usize),
}

type Surface = BTreeMap<String, Item>;

/// The words of a type. Names lose what stands before them, as `React.` in `React.ReactNode`, and type parameters get
/// numbers, so that another name for one is no change.
fn words(code: &str, parameters: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let b = code.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let from = i;
        let c = code[i..].chars().next().unwrap_or(' ');
        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }
        if code[i..].starts_with("/*") {
            i = code[i..].find("*/").map_or(b.len(), |e| i + e + 2);
            continue;
        }
        if code[i..].starts_with("//") {
            i = code[i..].find('\n').map_or(b.len(), |e| i + e);
            continue;
        }
        if matches!(c, '"' | '\'' | '`') {
            i += 1;
            while i < b.len() && b[i] != c as u8 {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            while !code.is_char_boundary(i) {
                i += 1;
            }
            let inside = code[from + 1..i].strip_suffix(c).unwrap_or(&code[from + 1..i]);
            out.push(if c == '`' { format!("`{inside}`") } else { format!("\"{inside}\"") });
            continue;
        }
        if text::is_name_char(c) {
            i += code[i..].find(|c: char| !text::is_name_char(c)).unwrap_or(b.len() - i);
            let word = &code[from..i];
            // `import("./a").B` and `A.B` are `B`; `this.a` and `...A` are what they are.
            if out.last().is_some_and(|w| w == ".") && out.len() > 1 {
                out.pop();
                if out.last().is_some_and(|w| w == ")") && let Some(at) = out.iter().rposition(|w| w == "import") {
                    out.truncate(at);
                } else {
                    out.pop();
                }
            }
            out.push(parameters.iter().position(|p| p == word).map_or_else(|| word.to_owned(), |n| format!("${n}")));
            continue;
        }
        for sign in ["...", "=>", "?."] {
            if code[i..].starts_with(sign) {
                i += sign.len();
            }
        }
        if i == from {
            i += c.len_utf8();
        }
        let sign = if &code[from..i] == ";" { "," } else { &code[from..i] };
        // A comma at the end and a line before the first member of a union say nothing.
        if matches!(sign, "}" | "]" | ")" | ">") && out.last().is_some_and(|w| w == ",") {
            out.pop();
        }
        if sign == "|" && out.last().is_none_or(|w| matches!(w.as_str(), "(" | "," | ":" | "<" | "=" | "=>")) {
            continue;
        }
        out.push(sign.to_owned());
    }
    while out.last().is_some_and(|w| w == ",") {
        out.pop();
    }
    without_brackets(out)
}

/// Without the brackets of `A extends ((a) => b) ? ..`, which some printers write and others don't.
fn without_brackets(mut all: Vec<String>) -> Vec<String> {
    let mut i = 0;
    while i < all.len() {
        let opens = all[i] == "(" && (i == 0 || matches!(all[i - 1].as_str(), "(" | "," | ":" | "<" | "=" | "=>" | "extends" | "?" | "|" | "&"));
        let mut depth = 0;
        let end = opens.then(|| {
            all[i..].iter().position(|w| {
                depth += match w.as_str() {
                    "(" => 1,
                    ")" => -1,
                    _ => 0,
                };
                depth == 0
            })
        });
        if let Some(end) = end.flatten().map(|e| i + e)
            && !all.get(end + 1).is_some_and(|w| matches!(w.as_str(), "=>" | "[" | "|" | "&"))
        {
            all.remove(end);
            all.remove(i);
        } else {
            i += 1;
        }
    }
    all
}

fn on_a_line(code: &str) -> String {
    let mut s = code.lines().map(|l| l.split(" // ").next().unwrap_or(l)).filter(|l| !l.trim_start().starts_with("//")).flat_map(str::split_whitespace).collect::<Vec<_>>().join(" ");
    while let Some(i) = s.find("/*") {
        let end = s[i..].find("*/").map_or(s.len(), |e| i + e + 2);
        s.replace_range(i..end, "");
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ").trim_start_matches("| ").to_owned()
}

fn cut(s: &str) -> String {
    if s.is_empty() {
        return "an object".to_owned();
    }
    if s.chars().count() > 160 { s.chars().take(160).collect::<String>() + "…" } else { s.to_owned() }
}

impl Text {
    fn of(code: &str, parameters: &[String]) -> Text {
        Text { words: words(code, parameters), shown: on_a_line(code) }
    }

    /// The members of a union, none of anything else.
    fn members(&self) -> BTreeSet<Vec<String>> {
        let (mut depth, mut out) = (0, vec![Vec::new()]);
        for w in &self.words {
            match w.as_str() {
                "(" | "[" | "{" | "<" => depth += 1,
                ")" | "]" | "}" | ">" => depth -= 1,
                "|" if depth == 0 => {
                    out.push(Vec::new());
                    continue;
                }
                // `() => A | B` and `A extends B ? C : D | E` end somewhere else.
                "=>" | "extends" | "?" if depth == 0 => return BTreeSet::from([self.words.clone()]),
                _ => {}
            }
            out.last_mut().expect("there is one from the start").push(w.clone());
        }
        out.into_iter().collect()
    }

    /// Whether everything of the other type is of this one, as far as can be seen.
    fn takes(&self, other: &Text) -> bool {
        self.words == other.words || matches!(self.words.as_slice(), [w] if w == "any" || w == "unknown") || matches!(other.words.as_slice(), [w] if w == "any" || w == "never") || other.members().is_subset(&self.members())
    }
}

/// How the calls of one signature fare with another.
fn breaks(old: &Signature, new: &Signature) -> Vec<String> {
    let mut out = Vec::new();
    let of = |s: &Signature, i: usize| -> Option<Parameter> { s.parameters.get(i).cloned().or_else(|| s.parameters.last().filter(|p| p.rest).cloned()) };
    for i in 0..old.parameters.len().max(new.parameters.len()) {
        match (of(old, i), of(new, i)) {
            (None, Some(n)) if !n.optional && !n.rest => out.push(format!("needs `{}: {}`", n.name, cut(&n.of_type.shown))),
            (Some(o), None) => out.push(format!("takes no `{}`", o.name)),
            (Some(o), Some(n)) => {
                if o.optional && !n.optional && !n.rest {
                    out.push(format!("`{}` has to be given", n.name));
                }
                if o.rest == n.rest && !n.of_type.takes(&o.of_type) {
                    out.push(format!("`{}` is `{}`, was `{}`", n.name, cut(&n.of_type.shown), cut(&o.of_type.shown)));
                }
            }
            _ => {}
        }
    }
    if !old.result.takes(&new.result) && old.result.words != ["void"] {
        out.push(format!("returns `{}`, was `{}`", cut(&new.result.shown), cut(&old.result.shown)));
    }
    out
}

#[derive(Debug, Default)]
struct Diff {
    /// By name: what breaks those who use it.
    users: Vec<(String, String)>,
    /// What breaks those who write or make one themselves.
    makers: Vec<(String, String)>,
    added: Vec<String>,
}

fn one(kind: &str) -> String {
    format!("{} {kind}", if kind.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" })
}

const GONE: &str = "is gone";
const NEW: &str = "is new and has to be there";

/// The type that a member belongs to.
fn owner(name: &str) -> Option<&str> {
    name.rsplit_once('.').map(|(o, _)| o)
}

/// Whether a member is told where it comes from.
fn is_inherited(all: &Surface, name: &str) -> bool {
    let Some((of, member)) = name.rsplit_once('.') else { return false };
    let within = &all[name].within;
    !within.is_empty() && of != within && all.contains_key(&format!("{within}.{member}"))
}

fn compare(old: &Surface, new: &Surface) -> Diff {
    let mut out = Diff::default();
    for (name, o) in old.iter().filter(|(name, _)| !is_inherited(old, name)) {
        // Told by what they belong to.
        if owner(name).is_some_and(|w| old.contains_key(w) && !new.contains_key(w)) {
            continue;
        }
        let Some(n) = new.get(name) else {
            if o.exported {
                out.users.push((name.clone(), GONE.into()));
            }
            continue;
        };
        let mut user = |what: String| out.users.push((name.clone(), what));
        // A class can become a constant that makes one, or the other way round, and an interface a type.
        let alike = |k: &str| match k {
            "class" | "constant" | "variable" | "function" => 0,
            "interface" | "type" => 1,
            _ => 2,
        };
        if o.kind != n.kind && alike(o.kind) == alike(n.kind) && (o.signatures.is_empty() || n.signatures.is_empty()) {
            continue;
        }
        if o.kind != n.kind && !(o.signatures.is_empty() == n.signatures.is_empty() && !matches!(n.kind, "type" | "interface")) {
            user(format!("is {}, was {}", one(n.kind), one(o.kind)));
            continue;
        }
        if n.arguments.0 > o.arguments.1 || n.arguments.1 < o.arguments.0 {
            user(format!("takes {}, was {}", count(n.arguments.1, "type argument"), o.arguments.1));
        }
        if !o.signatures.is_empty() && !n.signatures.is_empty() {
            for s in &o.signatures {
                let all: Vec<Vec<String>> = n.signatures.iter().map(|n| breaks(s, n)).collect();
                if all.iter().any(Vec::is_empty) {
                    continue;
                }
                user(match all.as_slice() {
                    [one] if o.signatures.len() == 1 => one.join("; "),
                    _ => format!("has no overload like `{}`", cut(&s.shown)),
                });
            }
        } else if [o, n].iter().any(|i| i.kind == "type" && i.of_type.words.first() == Some(name)) {
            // `type A = pkg.A` only passes it on.
        } else if o.of_type.words != n.of_type.words {
            let what = format!("is `{}`, was `{}`", cut(&n.of_type.shown), cut(&o.of_type.shown));
            let (narrower, wider) = (o.of_type.takes(&n.of_type), n.of_type.takes(&o.of_type));
            if !narrower || n.kind == "type" && !wider {
                user(what.clone());
            }
            if narrower && !wider && n.kind != "type" && !o.readonly {
                out.makers.push((name.clone(), what));
            }
        }
        let mut user = |what: &str| out.users.push((name.clone(), what.to_owned()));
        if n.optional && !o.optional {
            user("can be missing now");
        }
        if n.readonly && !o.readonly {
            user("is read-only now");
        }
        if !n.optional && o.optional {
            out.makers.push((name.clone(), "has to be given now".into()));
        }
    }
    for (name, n) in new.iter().filter(|(name, _)| !old.contains_key(*name) && !is_inherited(new, name)) {
        let Some(o) = owner(name) else {
            if n.exported {
                out.added.push(name.clone());
            }
            continue;
        };
        if !old.contains_key(o) {
            continue;
        }
        let needed = n.is_abstract || !n.optional && matches!(new.get(o).map(|o| o.kind), Some("interface" | "type"));
        if needed && !n.signatures.is_empty() | !n.of_type.words.is_empty() {
            out.makers.push((name.clone(), NEW.into()));
        } else if n.exported {
            out.added.push(name.clone());
        }
    }
    out
}

struct Reader<'a, 'b> {
    f: &'a mut File<'b>,
    /// The folder of the package, or of the types about it.
    inside: PathBuf,
    out: Surface,
    seen: HashSet<(String, usize)>,
    open: VecDeque<(String, P<Symbol>, bool)>,
}

fn is_type(k: Kind) -> bool {
    matches!(k, Kind::InterfaceDeclaration | Kind::ClassDeclaration | Kind::TypeAliasDeclaration | Kind::EnumDeclaration)
}

fn type_parameters(d: P<Node>) -> Vec<P<Node>> {
    let has = is_type(d.kind()) && d.kind() != Kind::EnumDeclaration || d.kind() == Kind::ClassExpression || ast::is_function_like(d);
    if has { d.type_parameters().to_vec() } else { Vec::new() }
}

impl Reader<'_, '_> {
    fn ours(&self, d: P<Node>) -> Option<PathBuf> {
        let file = PathBuf::from(get_source_file_of_node(d)?.file_name());
        file.starts_with(&self.inside).then_some(file)
    }

    /// The file of something that the package offers, also when it is passed on from another one.
    fn offered(&self, d: P<Node>) -> Option<PathBuf> {
        let file = PathBuf::from(get_source_file_of_node(d)?.file_name());
        let everywhere = ["/typescript-lib-", "/node_modules/typescript/", "/@types/node/"].iter().any(|p| file.to_string_lossy().contains(p));
        (file.is_absolute() && !everywhere).then_some(file)
    }

    fn code(&self, n: P<Node>) -> &'static str {
        let Some(file) = get_source_file_of_node(n) else { return "" };
        let start = tsrs_astnav::get_start_of_node(n, file, false) as usize;
        &file.text()[start..n.end().expect_source("a node of a file") as usize]
    }

    fn signature(&self, d: P<Node>, outer: &[String]) -> Signature {
        let mut names = outer.to_vec();
        names.extend(type_parameters(d).iter().filter_map(|p| p.name()).map(|n| n.text().to_owned()));
        let text = |n: Option<P<Node>>| n.map_or_else(|| Text::of("any", &[]), |n| Text::of(self.code(n), &names));
        let one = |p: &P<Node>| {
            let rest = p.as_parameter_declaration().dot_dot_dot_token().is_some();
            let mut of_type = text(p.type_node());
            // `...a: T[]` is any number of `T`.
            if rest && let Some(of) = of_type.shown.strip_suffix("[]") {
                of_type = Text::of(of, &names);
            }
            Parameter { name: p.name().map_or("", |n| self.code(n)).to_owned(), of_type, optional: p.question_token().is_some() || p.initializer().is_some(), rest }
        };
        let parameters: Vec<Parameter> = own_parameters(d).iter().map(one).collect();
        let result = if d.kind() == Kind::Constructor { Text::default() } else { text(d.type_node()) };
        let list = parameters.iter().map(|p| format!("{}{}{}: {}", if p.rest { "..." } else { "" }, p.name, if p.optional && !p.rest { "?" } else { "" }, p.of_type.shown)).collect::<Vec<_>>().join(", ");
        let shown = if result.shown.is_empty() { format!("({list})") } else { format!("({list}) => {}", result.shown) };
        Signature { parameters, result, shown }
    }

    /// One thing with all its declarations. `outer` are the type parameters around it.
    fn item(&mut self, name: &str, all: &[P<Node>], exported: bool, outer: &[String]) {
        let mut item: Option<Item> = None;
        for &d in all {
            let Some(file) = self.offered(d) else { continue };
            let Some(kind) = api::kind(d) else { continue };
            let Some(source) = get_source_file_of_node(d) else { continue };
            let at = tsrs_astnav::get_start_of_node(d.name().unwrap_or(d), source, false) as usize;
            let line = source.text()[..at].matches('\n').count() + 1;
            let flags = if ast::is_declaration(d) { d.modifier_flags() } else { ModifierFlags::empty() };
            let i = item.get_or_insert_with(|| Item {
                kind,
                at: (file, line, at),
                exported,
                within: d.parent().filter(|p| is_type(p.kind())).and_then(|p| p.name()).map_or_else(String::new, |n| n.text().to_owned()),
                signatures: Vec::new(),
                of_type: Text::default(),
                optional: false,
                readonly: false,
                is_abstract: false,
                arguments: (0, 0),
            });
            // A constant and a type of one name are the constant most of the time.
            if api::order(kind) < api::order(i.kind) {
                i.kind = kind;
            }
            i.readonly |= flags.contains(ModifierFlags::Readonly) || d.kind() == Kind::GetAccessor && !all.iter().any(|d| d.kind() == Kind::SetAccessor);
            i.is_abstract |= flags.contains(ModifierFlags::Abstract) && kind != "class";
            let mut names = outer.to_vec();
            let own = type_parameters(d);
            names.extend(own.iter().filter_map(|p| p.name()).map(|n| n.text().to_owned()));
            if is_type(d.kind()) && !own.is_empty() {
                i.arguments = (own.iter().filter(|p| p.as_type_parameter_declaration().default_type().is_none()).count(), own.len());
            }
            match d.kind() {
                k if ast::is_function_like(d) && !matches!(k, Kind::GetAccessor | Kind::SetAccessor) => {
                    let s = self.signature(d, outer);
                    i.signatures.push(s);
                    i.optional |= matches!(k, Kind::MethodSignature | Kind::MethodDeclaration) && d.question_token().is_some();
                }
                Kind::VariableDeclaration | Kind::PropertyDeclaration | Kind::PropertySignature => {
                    i.optional |= d.kind() != Kind::VariableDeclaration && d.question_token().is_some();
                    match d.type_node() {
                        Some(t) if t.kind() == Kind::FunctionType => {
                            let s = self.signature(t, &names);
                            i.signatures.push(s);
                        }
                        Some(t) => i.of_type = Text::of(self.code(t), &names),
                        None => i.of_type = Text::of(d.initializer().map_or("", |v| self.code(v)), &names),
                    }
                }
                Kind::GetAccessor => i.of_type = d.type_node().map(|t| Text::of(self.code(t), &names)).unwrap_or_default(),
                Kind::TypeAliasDeclaration => {
                    let Some(t) = d.type_node() else { continue };
                    if t.kind() == Kind::FunctionType {
                        let s = self.signature(t, &names);
                        i.signatures.push(s);
                    } else if t.kind() != Kind::TypeLiteral {
                        i.of_type = Text::of(self.code(t), &names);
                    }
                }
                Kind::EnumMember => i.of_type = Text::of(d.initializer().map_or("", |v| self.code(v)), &[]),
                _ => {}
            }
            self.named(d);
        }
        if let Some(i) = item {
            self.out.entry(name.to_owned()).or_insert(i);
        }
    }

    /// The types of the package that a declaration speaks of are part of what it offers.
    fn named(&mut self, d: P<Node>) {
        if matches!(d.kind(), Kind::ModuleDeclaration | Kind::SourceFile) {
            return;
        }
        let mut found = Vec::new();
        refactor::walk(d, &mut |n| {
            let name = match n.kind() {
                Kind::TypeReference => Some(n.as_type_reference_node().type_name),
                Kind::ExpressionWithTypeArguments => n.expression(),
                Kind::Block => return false,
                _ => None,
            };
            found.extend(name);
            true
        });
        for n in found {
            let last = if n.kind() == Kind::QualifiedName { n.as_qualified_name().right } else { n };
            let Some(s) = self.f.checker.get_symbol_at_location_exported(last) else { continue };
            let s = self.f.checker.skip_alias(s);
            if s.declarations().iter().any(|d| is_type(d.kind()) && self.ours(*d).is_some()) {
                self.open.push_back((s.name().to_owned(), s, false));
            }
        }
    }

    fn whole(&mut self, name: String, s: P<Symbol>, exported: bool) {
        let all: Vec<P<Node>> = s.declarations().to_vec();
        let Some(&first) = all.iter().find(|d| self.offered(**d).is_some()) else { return };
        let key = (get_source_file_of_node(first).map_or_else(String::new, |f| f.file_name().to_owned()), first.pos().expect_source("a node of a file") as usize);
        // Another name for the same is a name that can go.
        let known = !self.seen.insert(key);
        if known && !exported || self.out.contains_key(&name) {
            return;
        }
        self.item(&name, &all, exported, &[]);
        if known {
            return;
        }
        let outer: Vec<String> = all.iter().map(|d| type_parameters(*d)).max_by_key(Vec::len).unwrap_or_default().iter().filter_map(|p| p.name()).map(|n| n.text().to_owned()).collect();
        let mut members: Vec<P<Symbol>> = Vec::new();
        if s.flags().intersects(SymbolFlags::Class | SymbolFlags::Interface | SymbolFlags::TypeAlias) {
            let written = |d: &P<Node>| d.kind() != Kind::TypeAliasDeclaration || d.type_node().is_some_and(|t| t.kind() == Kind::TypeLiteral);
            if all.iter().all(written) {
                let t = self.f.checker.get_declared_type_of_symbol_exported(s);
                members.extend(self.f.checker.get_properties_of_type_exported(t));
            }
        }
        if s.flags().intersects(SymbolFlags::Class | SymbolFlags::Enum | SymbolFlags::Module) {
            members.extend(s.exports().into_iter().flat_map(|t| SymbolTable::values(&t)));
        }
        // `new X()`, and an interface that is called.
        for d in &all {
            if !matches!(d.kind(), Kind::ClassDeclaration | Kind::InterfaceDeclaration) {
                continue;
            }
            for (kind, title) in [(Kind::Constructor, "constructor"), (Kind::CallSignature, "()"), (Kind::ConstructSignature, "new")] {
                let own: Vec<P<Node>> = d.members().iter().copied().filter(|m| m.kind() == kind && !ast::is_declaration(*m) | !m.modifier_flags().contains(ModifierFlags::Private)).collect();
                let signatures: Vec<Signature> = own.iter().map(|m| self.signature(*m, &outer)).collect();
                let Some(owner) = self.out.get(&name).filter(|_| !signatures.is_empty()).cloned() else { continue };
                own.iter().for_each(|m| self.named(*m));
                let source = get_source_file_of_node(own[0]).expect("a node of a file");
                let at = tsrs_astnav::get_start_of_node(own[0], source, false) as usize;
                let line = source.text()[..at].matches('\n').count() + 1;
                let item = Item { kind: "method", at: (owner.at.0.clone(), line, at), signatures, of_type: Text::default(), arguments: (0, 0), ..owner };
                self.out.entry(format!("{name}.{title}")).or_insert(item).exported = exported;
            }
        }
        for m in members {
            let own = m.name();
            if own == "prototype" || own == "constructor" || own.starts_with('#') || own.contains("__#") || own == "__constructor" {
                continue;
            }
            // `__@iterator@123` is `[Symbol.iterator]`
            let title = own.find('@').filter(|_| !own.contains('/')).map(|i| &own[i + 1..]).map_or_else(|| own.to_owned(), |s| format!("[Symbol.{}]", s.split('@').next().unwrap_or(s)));
            let m = self.f.checker.skip_alias(m);
            let declared: Vec<P<Node>> = m.declarations().to_vec();
            let private = |d: &P<Node>| ast::is_declaration(*d) && !matches!(d.kind(), Kind::SourceFile) && d.modifier_flags().contains(ModifierFlags::Private);
            if declared.is_empty() || declared.iter().any(private) {
                continue;
            }
            if name == "export=" && self.out.contains_key(&title) {
                continue;
            }
            let path = format!("{name}.{title}");
            if declared.iter().any(|d| is_type(d.kind()) || d.kind() == Kind::ModuleDeclaration) {
                if path.matches('.').count() < 4 {
                    self.open.push_back((path, m, exported));
                }
            } else {
                self.item(&path, &declared, exported, &outer);
            }
        }
    }
}

/// Everything that a package offers below one of its names.
fn surface(f: &mut File, from: &str, inside: PathBuf) -> Result<Surface, String> {
    let module = api::module(f, from).ok_or_else(|| format!("`{from}` only declares global names"))?;
    let mut open = VecDeque::new();
    let itself = module.exports().and_then(|x| SymbolTable::get(&x, "export=")).map(|s| f.checker.skip_alias(s));
    for s in f.checker.get_exports_and_properties_of_module(module) {
        let name = s.name();
        if name != "prototype" && !name.starts_with("__") && name != "export=" {
            open.push_back((name.to_owned(), f.checker.skip_alias(s), true));
        }
    }
    // Last, since its members are known by shorter names.
    if let Some(s) = itself {
        open.push_back(("export=".to_owned(), s, true));
    }
    let mut r = Reader { f, inside, out: Surface::new(), seen: HashSet::new(), open };
    while let Some((name, s, exported)) = r.open.pop_front() {
        r.whole(name, s, exported);
    }
    Ok(r.out)
}

/// One version of a package on the disk.
struct Version {
    /// Its own folder.
    dir: PathBuf,
    json: Value,
    /// Where imports are looked up from.
    root: PathBuf,
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

fn npm(dir: &Path, args: &[&str]) -> Result<String, Value> {
    let out = crate::platform::command("npm").current_dir(dir).args(args).stdin(Stdio::null()).output().map_err(|e| failure(format!("npm, which fetches packages: {e}")))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said: Vec<&str> = said.lines().filter_map(|l| l.strip_prefix("npm error ").or_else(|| l.strip_prefix("npm ERR! "))).filter(|l| !l.starts_with("A complete log") && !l.trim().is_empty()).take(4).collect();
    Err(failure(format!("npm {}: {}", args[..2.min(args.len())].join(" "), said.join(" "))))
}

/// Gets a version from the registry of the project, with what its types need, and keeps it.
fn fetch(project: &Path, name: &str, wanted: &str) -> Result<Version, Value> {
    let version = |exact: &str| {
        let root = PathBuf::from(crate::pnp::cache_folder()).join("api").join(format!("{}@{exact}", name.replace('/', "+")));
        let dir = root.join("node_modules").join(name);
        Some(Version { json: read_json(&dir.join("package.json"))?, dir, root })
    };
    // What is there needs no network.
    if let Some(v) = version(wanted) {
        return Ok(v);
    }
    let exact = npm(project, &["view", &format!("{name}@{wanted}"), "version", "--json"])?;
    let exact = match serde_json::from_str(&exact) {
        Ok(Value::String(v)) => v,
        Ok(Value::Array(all)) => all.last().and_then(Value::as_str).unwrap_or_default().to_owned(),
        _ => String::new(),
    };
    if exact.is_empty() {
        return Err(failure(format!("there is no version {wanted} of {name}")));
    }
    let root = PathBuf::from(crate::pnp::cache_folder()).join("api").join(format!("{}@{exact}", name.replace('/', "+")));
    if let Some(v) = version(&exact) {
        return Ok(v);
    }
    let part = root.with_extension(format!("{}.part", std::process::id()));
    let fail = |e: std::io::Error| failure(format!("{}: {e}", part.display()));
    _ = std::fs::remove_dir_all(&part);
    std::fs::create_dir_all(&part).map_err(fail)?;
    let config = json!({"compilerOptions": {"module": "preserve", "moduleResolution": "bundler", "target": "esnext", "strict": true, "jsx": "preserve", "allowJs": true, "skipLibCheck": true, "noEmit": true, "types": []}, "files": []});
    std::fs::write(part.join("tsconfig.json"), config.to_string()).map_err(fail)?;
    std::fs::write(part.join("package.json"), "{\"private\": true}").map_err(fail)?;
    let mut registries = Vec::new();
    for key in ["registry".to_owned()].into_iter().chain(name.split_once('/').map(|(scope, _)| format!("{scope}:registry"))) {
        if let Ok(r) = npm(project, &["config", "get", &key]) && r.starts_with("http") {
            registries.push(format!("--{key}={r}"));
        }
    }
    let install = |what: &str| {
        let mut args = vec!["install", what, "--ignore-scripts", "--no-audit", "--no-fund", "--omit=optional", "--legacy-peer-deps", "--no-package-lock"];
        args.extend(registries.iter().map(String::as_str));
        npm(&part, &args)
    };
    let done = install(&format!("{name}@{exact}"));
    if let Err(e) = done {
        _ = std::fs::remove_dir_all(&part);
        return Err(e);
    }
    let typed = resolve(&part, &part, name).is_some_and(|f| f.to_str().is_some_and(|f| [".d.ts", ".d.mts", ".d.cts"].iter().any(|x| f.ends_with(x))));
    if !typed {
        // Declarations about another major version would tell of changes that are none.
        let major = exact.split('.').next().unwrap_or("");
        _ = install(&format!("@types/{}@{major}", name.trim_start_matches('@').replace('/', "__")));
    }
    _ = std::fs::remove_dir_all(&root);
    std::fs::rename(&part, &root).map_err(fail)?;
    version(&exact).ok_or_else(|| failure(format!("npm installed no {name}")))
}

fn read(e: &Engine, v: &Version, from: &str) -> Result<Surface, Value> {
    let file = resolve(&v.root, &v.root, from).ok_or_else(|| failure(format!("{from} {} has no entry of this name", shown(&v.json))))?;
    let file = crate::platform::canonical(&file).unwrap_or(file);
    // Of the package itself, or of `@types/..`.
    let inside = file.ancestors().skip(1).find(|d| read_json(&d.join("package.json")).is_some_and(|j| j["name"].is_string())).unwrap_or(&v.dir).to_owned();
    let uri = text::uri(&file);
    let opened = e.docs.lock().unwrap().keep_open(&uri, &file).map(|open| e.to_server(&open)).is_some();
    let found = refactor::with_file(e, &uri, |f| surface(f, from, inside));
    if opened && let Some(close) = e.docs.lock().unwrap().release(&uri) {
        e.to_server(&close);
    }
    found?.map_err(failure)
}

fn shown(json: &Value) -> &str {
    json["version"].as_str().unwrap_or("?")
}

/// The names below `exports` by which files can be imported.
fn entries(json: &Value) -> BTreeSet<String> {
    let keys = json["exports"].as_object().into_iter().flatten().map(|(k, _)| k.as_str());
    keys.filter(|k| k.starts_with('.') && !k.ends_with(".json")).map(|k| format!("{}{}", json["name"].as_str().unwrap_or(""), &k[1..])).collect()
}

/// What changed for those who install it.
fn around(old: &Value, new: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let required = |j: &Value| j["type"] != "module" || j["exports"].to_string().contains("\"require\"") || j["exports"].to_string().contains(".cjs");
    if required(old) && !required(new) {
        out.push("is an ES module only: `require` of it needs Node 20.19 or newer".to_owned());
    }
    let node = |j: &Value| j["engines"]["node"].as_str().unwrap_or("any").to_owned();
    if node(old) != node(new) {
        out.push(format!("needs Node {}, was {}", node(new), node(old)));
    }
    let peers = |j: &Value| -> BTreeMap<String, String> { j["peerDependencies"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned())).collect() };
    let (had, has) = (peers(old), peers(new));
    for (n, v) in &has {
        match had.get(n) {
            Some(o) if o != v => out.push(format!("asks for {n} {v} beside it, was {o}")),
            None if new["peerDependenciesMeta"][n]["optional"] != true => out.push(format!("asks for {n} {v} beside it")),
            _ => {}
        }
    }
    let (had, has) = (entries(old), entries(new));
    let gone: Vec<&String> = had.iter().filter(|e| !has.contains(*e)).collect();
    if !has.is_empty() && !had.is_empty() && !gone.is_empty() {
        out.push(format!("can't be imported any more: {}", gone.iter().take(20).map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
    } else if had.is_empty() && !has.is_empty() && !has.iter().any(|e| e.contains('*')) {
        out.push(format!("lets only these be imported: {}", has.iter().take(20).map(String::as_str).collect::<Vec<_>>().join(", ")));
    }
    let programs = |j: &Value| -> BTreeSet<String> { j["bin"].as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect() };
    let gone: Vec<String> = programs(old).difference(&programs(new)).cloned().collect();
    if !gone.is_empty() && !new["bin"].is_string() {
        out.push(format!("no longer has the program {}", gone.join(", ")));
    }
    out
}

/// A file and an offset in it.
type Place = (PathBuf, usize);

/// Where the files of the project name what is declared at some places. All in one go, since the search for the uses of
/// one name takes most of a second in a repository with many projects. False if it had the time to finish.
fn find_uses<'a>(e: &Engine, changed: &BTreeMap<&'a str, Place>) -> (BTreeMap<&'a str, Vec<String>>, bool) {
    let mut used: BTreeMap<&str, Vec<(String, usize)>> = BTreeMap::new();
    let mut by_place: HashMap<&Place, Vec<&'a str>> = HashMap::new();
    changed.iter().for_each(|(n, p)| by_place.entry(p).or_default().push(n));
    let names: HashSet<&str> = changed.keys().map(|n| n.rsplit('.').next().unwrap_or(n)).collect();
    let began = Instant::now();
    for (config, files) in e.projects.lock().unwrap().everything(e.root()) {
        let mut opened: Vec<String> = Vec::new();
        for file in files {
            if began.elapsed() > LOOKING {
                break;
            }
            let Some(source) = std::fs::read_to_string(&file).ok().filter(|t| source_names(t, &names)) else { continue };
            let uri = text::uri(&file);
            // One open file makes tsrs load its project. A file that is in none has to be open itself.
            if opened.is_empty() || config == e.root() {
                let open = e.docs.lock().unwrap().keep_open(&uri, &file);
                if let Some(open) = open {
                    e.to_server(&open);
                    opened.push(uri.clone());
                }
            }
            let look = || refactor::with_file(e, &uri, |f| uses_in(f, &names, &by_place));
            let Ok(Ok(found)) = catch_unwind(AssertUnwindSafe(look)) else { continue };
            let shown = crate::platform::slash(file.strip_prefix(e.root()).unwrap_or(&file));
            for (n, at) in found {
                used.entry(n).or_default().push((shown.clone(), source[..at.min(source.len())].matches('\n').count() + 1));
            }
        }
        for uri in opened {
            let close = e.docs.lock().unwrap().release(&uri);
            close.iter().for_each(|c| e.to_server(c));
        }
    }
    let lines = |mut all: Vec<(String, usize)>| {
        all.sort();
        all.dedup();
        all.into_iter().map(|(f, l)| format!("{f}:{l}")).collect()
    };
    (used.into_iter().map(|(n, all)| (n, lines(all))).collect(), began.elapsed() > LOOKING)
}

fn source_names(source: &str, names: &HashSet<&str>) -> bool {
    source.split(|c| !text::is_name_char(c)).any(|w| names.contains(w))
}

fn uses_in<'a>(f: &mut File, names: &HashSet<&str>, wanted: &HashMap<&Place, Vec<&'a str>>) -> Vec<(&'a str, usize)> {
    let mut found = Vec::new();
    refactor::walk(f.file.as_node(), &mut |n| {
        if n.kind() == Kind::Identifier && names.contains(n.text()) {
            found.push(n);
        }
        true
    });
    let mut out = Vec::new();
    for n in found {
        let mut symbols: Vec<P<Symbol>> = f.checker.get_symbol_at_location_exported(n).map(|s| f.checker.skip_alias(s)).into_iter().collect();
        // `{ name: 1 }` and `{ name } = a` name a member of the type that is wanted there.
        let around = n.parent().filter(|p| matches!(p.kind(), Kind::PropertyAssignment | Kind::ShorthandPropertyAssignment | Kind::MethodDeclaration | Kind::BindingElement | Kind::JsxAttribute));
        if let Some(outer) = around.and_then(|p| p.parent()) {
            let of = match outer.kind() {
                Kind::ObjectLiteralExpression | Kind::JsxAttributes => f.checker.get_contextual_type_exported(outer, ContextFlags::None),
                Kind::ObjectBindingPattern => Some(f.checker.get_type_at_location(outer)),
                _ => None,
            };
            let parts = of.map_or_else(Vec::new, |t| if t.flags().intersects(TypeFlags::Union) { t.types().to_vec() } else { vec![t] });
            symbols.extend(parts.into_iter().filter_map(|t| f.checker.get_property_of_type_exported(t, n.text())));
        }
        for d in symbols.iter().flat_map(|s| s.declarations().iter().copied()) {
            let Some(file) = get_source_file_of_node(d) else { continue };
            let at = tsrs_astnav::get_start_of_node(d.name().unwrap_or(d), file, false) as usize;
            if let Some(all) = wanted.get(&(PathBuf::from(file.file_name()), at)) {
                let here = tsrs_astnav::get_start_of_node(n, f.file, false) as usize;
                out.extend(all.iter().map(|w| (*w, here)));
            }
        }
    }
    out
}

/// `zod/v4@4.1` is `zod/v4`, the package `zod` and `4.1`.
fn parts(arg: &str) -> (&str, &str, Option<&str>) {
    let (from, version) = match arg.rfind('@') {
        Some(i) if i > 0 => (&arg[..i], Some(&arg[i + 1..])),
        _ => (arg, None),
    };
    (from, api::package(from), version.filter(|v| !v.is_empty()))
}

/// `semadex run api-diff PACKAGE[@VERSION] [PACKAGE@VERSION] [--used]`.
pub fn run(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let only_used = args.contains(&"--used");
    let rest: Vec<&str> = args.iter().copied().filter(|a| *a != "--used").collect();
    if let Some(o) = rest.iter().find(|a| a.starts_with("--")) {
        return Err(failure(format!("no option `{o}`; there is --used")));
    }
    let usage = "which package? `api-diff zod` compares the installed version with the newest, `api-diff zod@4.1` with another, `api-diff zod@3 zod@4` any two";
    let (first, second) = match rest.as_slice() {
        [a] => (*a, None),
        [a, b] => (*a, Some(*b)),
        _ => return Err(failure(usage)),
    };
    let (from, name, version) = parts(first);
    let installed = || -> Result<Version, Value> {
        let find = |d: &Path| d.ancestors().take_while(|d| d.starts_with(e.root())).map(|d| d.join("node_modules").join(name)).find(|d| d.join("package.json").is_file()).map(|dir| (d.to_owned(), dir));
        let (root, dir) = find(cwd).or_else(|| api::users(cwd, name).iter().find_map(|d| find(d))).ok_or_else(|| failure(format!("{name} is not installed in {}; name two versions: `api-diff {name}@1 {name}@2`", cwd.display())))?;
        Ok(Version { json: read_json(&dir.join("package.json")).unwrap_or_default(), dir, root })
    };
    let (old, new) = match second {
        None => (installed()?, fetch(e.root(), name, version.unwrap_or("latest"))?),
        Some(second) => {
            let (_, other, v) = parts(second);
            (fetch(e.root(), name, version.unwrap_or("latest"))?, fetch(e.root(), other, v.unwrap_or("latest"))?)
        }
    };
    let (before, after) = (read(e, &old, from)?, read(e, &new, if second.is_some() { parts(second.unwrap_or(first)).0 } else { from })?);
    let diff = compare(&before, &after);
    // Where the project uses what changed. It has to be the version that is installed.
    let looking = second.is_none();
    let place = |n: &str| &before.get(n).or_else(|| before.get(owner(n)?)).expect("it was compared").at;
    // What is new is used nowhere, and whom it breaks can't be told from a name.
    let changed: BTreeMap<&str, Place> = diff.users.iter().chain(&diff.makers).filter(|(n, _)| before.contains_key(n)).map(|(n, _)| (n.as_str(), (place(n).0.clone(), place(n).2))).collect();
    let (used, unfinished) = if looking { find_uses(e, &changed) } else { (BTreeMap::new(), false) };
    let uses = |n: &str| used.get(n).map_or(&[][..], Vec::as_slice);
    let around = around(&old.json, &new.json);
    let mut out = format!("{from} {} -> {}\n", shown(&old.json), shown(&new.json));
    if let Some(i) = before.values().chain(after.values()).find(|i| i.at.0.components().any(|c| c.as_os_str() == "@types")) {
        let file = i.at.0.to_string_lossy();
        let types = file.split("/@types/").nth(1).and_then(|t| t.split('/').next()).unwrap_or("");
        out += &format!("  Its declarations come from @types/{types}, which can lag behind the package\n");
    }
    around.iter().for_each(|a| out += &format!("  {a}\n"));
    let mut group = |title: &str, list: &[(String, String)]| {
        let mut list: Vec<&(String, String)> = list.iter().filter(|(n, _)| !only_used || !uses(n).is_empty()).collect();
        if list.is_empty() {
            return;
        }
        // What the project uses comes first.
        list.sort_by_key(|(n, _)| uses(n).is_empty());
        let here = list.iter().filter(|(n, _)| !uses(n).is_empty()).count();
        out += &format!("\n{title} ({}{}):\n", list.len(), if looking { format!(", {here} used here") } else { String::new() });
        // Many names that say the same go on one line, unless the project uses them.
        let (short, list): (Vec<_>, Vec<_>) = list.into_iter().partition(|(n, what)| uses(n).is_empty() && (what == GONE || what == NEW));
        let (gone, needed): (Vec<_>, Vec<_>) = short.into_iter().partition(|(_, what)| what == GONE);
        let mut last = ("", 0);
        for (n, what) in list.iter().take(SHOWN) {
            // Of many overloads a few tell enough.
            last = if last.0 == n { (n, last.1 + 1) } else { (n, 0) };
            if last.1 > 2 {
                out += if last.1 == 3 { "      and more overloads\n" } else { "" };
                continue;
            }
            let inner = before.get(n).is_some_and(|i| !i.exported);
            out += &format!("  {n}{} {what}\n", if inner { " (not exported)" } else { "" });
            let places = uses(n);
            if !places.is_empty() {
                let more = if places.len() > 4 { format!(" and {} more", places.len() - 4) } else { String::new() };
                out += &format!("      used at {}{more}\n", places[..places.len().min(4)].join(", "));
            }
        }
        if list.len() > SHOWN {
            out += &format!("  … and {} more; --json has all\n", list.len() - SHOWN);
        }
        // Whole things tell more than members.
        let mut names: Vec<&str> = gone.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_by_key(|n| n.contains('.'));
        if !names.is_empty() {
            out += &format!("  gone ({}): {}{}\n", names.len(), names[..names.len().min(SHOWN)].join(", "), if names.len() > SHOWN { ", …" } else { "" });
        }
        let mut members: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (n, _) in &needed {
            let of = owner(n).unwrap_or("");
            members.entry(of).or_default().push(n[of.len()..].trim_start_matches('.'));
        }
        for (of, names) in members.iter().take(SHOWN / 2) {
            out += &format!("  {of} has to have {}\n", names.join(", "));
        }
        if members.len() > SHOWN / 2 {
            out += &format!("  … and {} more types with new members\n", members.len() - SHOWN / 2);
        }
    };
    group("Breaks those who use it", &diff.users);
    group("Breaks those who make, implement or extend it", &diff.makers);
    if !only_used && !diff.added.is_empty() {
        let list = diff.added.iter().take(SHOWN).map(String::as_str).collect::<Vec<_>>().join(", ");
        out += &format!("\nNew ({}): {list}{}\n", diff.added.len(), if diff.added.len() > SHOWN { ", …" } else { "" });
    }
    if diff.users.is_empty() && diff.makers.is_empty() {
        out += &format!("\nNothing in its types breaks code that uses {from}.\n");
    } else if only_used && used.values().all(Vec::is_empty) {
        out += "\nThe project uses nothing of what changed.\n";
    }
    if unfinished {
        out += "\nIt took too long to look for all uses; those of some changes are missing.\n";
    }
    out += "\nTypes are compared as they are written. What a function does can change without them.\n";
    let list = |l: &[(String, String)]| -> Vec<Value> {
        let all = l.iter().filter(|(n, _)| !only_used || !uses(n).is_empty());
        all.map(|(n, what)| json!({"name": n, "change": what, "exported": before.get(n).or_else(|| after.get(n)).is_none_or(|i| i.exported), "used_at": uses(n)})).collect()
    };
    let data = json!({"package": from, "from": old.json["version"], "to": new.json["version"], "package_json": around, "breaks_users": list(&diff.users), "breaks_implementers": list(&diff.makers), "new": diff.added});
    answer(out, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_are_compared_by_their_words() {
        let t = |s: &str| Text::of(s, &["T".into()]);
        assert_eq!(t("React.ReactNode /* a */ | import('./b').B<T>;").words, t("| ReactNode\n | B<T>").words);
        assert_eq!(t("{ a: 1; b: 'x'; }").words, t("{a: 1, b: \"x\"}").words);
        assert!(t("string | number").takes(&t("number")) && !t("number").takes(&t("string | number")) && t("unknown").takes(&t("A")));
        assert!(!t("() => A | B").takes(&t("() => A")));
        assert_eq!(t("A extends ((a: B) => C) ? D : E").words, t("A extends (a: B) => C ? D : E").words);
        assert_ne!(t("(() => A) | B").words, t("() => A | B").words);
        assert_ne!(t("...A[]").words, t("A[]").words);
    }

    #[test]
    fn a_version_belongs_to_the_package() {
        assert_eq!(parts("zod/v4@4.1"), ("zod/v4", "zod", Some("4.1")));
        assert_eq!(parts("@a/b/c"), ("@a/b/c", "@a/b", None));
    }
}
