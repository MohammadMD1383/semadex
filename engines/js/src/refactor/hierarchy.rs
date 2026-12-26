//! Members of a class go up: to the class it extends, or to a new one between the two.

use super::extract::{above, begins_line, named, unique};
use super::fixes::at;
use super::moving::{self, Leaving, add_imports, declared_names, has_jsx, is_module, line, removal, specifier, style, take_imports};
use super::project::{name_at, several};
use super::scope::{self, Facts, visible};
use super::{Edit, File, Refactoring, Refusal, bytes, changes, with_file};
use crate::{Answer, Engine, failure, text};
use serde_json::{Value, json};
use std::ops::Range;
use std::path::{Path, PathBuf};
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node};
use tsrs_checker::TypeFlags;
use tsrs_core::P;

pub const UP: &str = "pull-up";

pub struct Chosen {
    pub class: P<Node>,
    pub members: Vec<P<Node>>,
}

impl Chosen {
    pub fn names(&self, f: &File) -> Vec<&'static str> {
        let mut out: Vec<&str> = self.members.iter().filter_map(|m| m.name()).map(|n| f.slice(n)).collect();
        out.dedup();
        out
    }

    pub fn rest(&self) -> Vec<P<Node>> {
        self.class.iter_children().into_iter().filter(|c| !self.members.contains(c)).collect()
    }
}

pub fn offered(f: &mut File, range: &Range<usize>, name: Option<&str>) -> Vec<Refactoring> {
    let mut out = Vec::new();
    let superclass = |outcome, class: &str, n: Option<String>| Refactoring {
        title: format!("Extract superclass from '{class}'"),
        kind: "refactor.extract.superclass",
        id: "superclass".into(),
        new_name: n,
        outcome,
    };
    let Some(chosen) = chosen(f, range) else {
        let class = name_at(f, range).filter(|n| n.kind() == Kind::Identifier && n.parent().is_some_and(|p| p.kind() == Kind::ClassDeclaration));
        out.extend(class.map(|n| superclass(Err("select the members that go into it".into()), n.text(), None)));
        return out;
    };
    let names = chosen.names(f);
    let list = if names.len() > 3 { format!("{} members", names.len()) } else { names.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ") };
    if let Some(base) = base_of(f, chosen.class) {
        let title = format!("Pull {list} up to '{}'", base.name().map_or("", |n| n.text()));
        let outcome = check(f, &chosen, Some(base)).and_then(|()| arrival(f, &chosen, base)).map(|_| Vec::new());
        out.push(Refactoring { title, kind: "refactor.move.up", id: UP.into(), new_name: None, outcome });
    }
    if range.is_empty() {
        return out;
    }
    if let Some(class) = chosen.class.name() {
        let default = unique(f, &format!("{}Base", class.text()), chosen.class);
        let n = name.unwrap_or(&default).to_owned();
        let outcome = named(f, &n, &[chosen.class]).and_then(|()| check(f, &chosen, None)).and_then(|()| extracted(f, &chosen, class, &n));
        out.push(superclass(outcome, class.text(), Some(n)));
    }
    out
}

/// The members in the range, or the one whose name is there, with all overloads and accessors.
pub fn chosen(f: &mut File, range: &Range<usize>) -> Option<Chosen> {
    let is_member = |n: P<Node>| n.parent().is_some_and(|p| p.kind() == Kind::ClassDeclaration) && n.parent().is_some_and(|p| p.members().contains(&n));
    let picked: Vec<P<Node>> = match name_at(f, range).filter(|n| n.kind() != Kind::Constructor).and_then(|n| n.parent()).filter(|m| is_member(*m)) {
        Some(m) => vec![m],
        None if range.is_empty() => return None,
        None => {
            let from = range.start + f.text[range.clone()].len() - f.text[range.clone()].trim_start().len();
            let class = ast::find_ancestor(at(f, &(from..from))?, |n| n.kind() == Kind::ClassDeclaration)?;
            let members = class.members().iter().copied().filter(|m| m.kind() != Kind::SemicolonClassElement);
            members.filter(|m| range.start <= f.start(*m) && f.end(*m) <= range.end).collect()
        }
    };
    let class = picked.first()?.parent()?;
    let key = |m: P<Node>| (m.name().map(|n| f.slice(n)), ast::is_static(m));
    let members = class.members().iter().copied().filter(|m| picked.contains(m) || m.name().is_some() && picked.iter().any(|p| key(*p) == key(*m))).collect();
    Some(Chosen { class, members })
}

fn extended(f: &mut File, class: P<Node>) -> Option<P<Node>> {
    let name = ast::get_class_extends_heritage_element(class)?.expression()?;
    let symbol = f.checker.get_symbol_at_location_exported(name)?;
    let symbol = f.checker.skip_alias(symbol);
    symbol.declarations().iter().copied().find(|d| d.kind() == Kind::ClassDeclaration)
}

/// The class it extends, when that can be changed.
fn base_of(f: &mut File, class: P<Node>) -> Option<P<Node>> {
    let base = extended(f, class)?;
    let file = ast::get_source_file_of_node(base)?;
    let own = !file.is_declaration_file() && !file.file_name().contains("/node_modules/");
    (own && base.name().is_some() && !base.modifier_flags().intersects(ModifierFlags::Ambient)).then_some(base)
}

fn is_field(m: P<Node>) -> bool {
    m.kind() == Kind::PropertyDeclaration
}

/// Whether the members do the same in another class. `base` is the one they go to; without one, a
/// new class takes the place between this and the one it extends.
fn check(f: &mut File, c: &Chosen, base: Option<P<Node>>) -> Result<(), Refusal> {
    let names = c.names(f);
    let class_name = c.class.name().map_or("the class", |n| n.text());
    for &m in &c.members {
        let line = f.line(f.start(m));
        if !matches!(m.kind(), Kind::PropertyDeclaration | Kind::MethodDeclaration | Kind::GetAccessor | Kind::SetAccessor) {
            return Err(format!("line {line} is part of what makes this class; only fields, methods and accessors can go"));
        }
        let Some(n) = m.name().filter(|n| n.kind() != Kind::ComputedPropertyName) else {
            return Err(format!("the name on line {line} is computed"));
        };
        if m.modifier_flags().intersects(ModifierFlags::Abstract) {
            return Err(format!("`{}` is abstract, so every other class below would need it", f.slice(n)));
        }
        if is_field(m) {
            field(f, m, n)?;
        }
    }
    let facts = Facts::of(f, &c.members);
    let inside = |d: P<Node>| c.members.iter().any(|m| m.contains(Some(d)));
    let parameters = c.class.type_parameters();
    for u in &facts.uses {
        let own = scope::declarations(f, u.symbol).any(inside);
        if !own && base.is_some() && u.symbol.declarations().iter().any(|d| parameters.contains(d)) {
            return Err(format!("it uses `{}`, a type that only `{class_name}` has", u.node.text()));
        }
    }
    let hidden = |m: &P<Node>| m.kind() == Kind::Constructor && m.modifier_flags().intersects(ModifierFlags::Private | ModifierFlags::Protected);
    if c.class.members().iter().any(hidden)
        && let Some(u) = facts.uses.iter().find(|u| u.symbol.declarations().contains(&c.class) && !ast::is_part_of_type_node(u.node))
    {
        return Err(format!("line {} uses `{class_name}`, whose constructor only the class itself may call", f.line(f.start(u.node))));
    }
    // `A.b` and `other.b`, which only code of the class may read.
    let mut read = Vec::new();
    for &m in &c.members {
        scope::walk(m, &mut |n| {
            if n.kind() == Kind::PropertyAccessExpression && n.expression().is_some_and(|o| o.kind() != Kind::ThisKeyword) {
                read.extend(n.name());
            }
            true
        });
    }
    for n in read {
        let hidden = |d: &P<Node>| d.parent() == Some(c.class) && !c.members.contains(d) && (n.kind() == Kind::PrivateIdentifier || d.modifier_flags().intersects(ModifierFlags::Private | ModifierFlags::Protected));
        if f.checker.get_symbol_at_location_exported(n).is_some_and(|s| s.declarations().iter().any(hidden)) {
            return Err(format!("line {} uses `{}`, which only `{class_name}` may read", f.line(f.start(n)), n.text()));
        }
    }
    reaches(f, c, base, &names, class_name)?;
    if let Some(b) = base {
        for &m in &c.members {
            let (n, static_) = (m.name().map_or("", |n| n.text()), ast::is_static(m));
            let own = b.members().iter().any(|o| o.name().is_some_and(|k| k.kind() != Kind::ComputedPropertyName && k.text() == n) && ast::is_static(*o) == static_);
            if own || member_type(f, b, n, static_).is_some() {
                return Err(format!("`{}` already has `{n}`", b.name().map_or("", |n| n.text())));
            }
        }
    }
    // What stays and reaches for what goes.
    for r in remaining(c, &names) {
        let member = c.members.iter().find(|m| m.name().is_some_and(|n| f.slice(n) == f.slice(r)));
        let Some(&m) = member else { continue };
        if r.kind() == Kind::PrivateIdentifier {
            return Err(format!("line {} uses `{}`, which only works in the class that declares it", f.line(f.start(r)), r.text()));
        }
        if m.modifier_flags().intersects(ModifierFlags::Readonly) && ast::is_write_access(r) {
            return Err(format!("line {} sets `{}`, which is `readonly` and can only be set by the class that declares it", f.line(f.start(r)), r.text()));
        }
    }
    Ok(())
}

/// A field begins with its value earlier when a class above has it.
fn field(f: &mut File, m: P<Node>, n: P<Node>) -> Result<(), Refusal> {
    let name = f.slice(n);
    let Some(v) = m.initializer() else {
        let after = f.text[f.end(n)..].trim_start();
        let t = f.checker.get_type_at_location(n);
        let may_miss = after.starts_with(['?', '!']) || t.flags().intersects(TypeFlags::AnyOrUnknown | TypeFlags::Undefined);
        let undefined = t.is_union() && t.types().iter().any(|t| t.flags().intersects(TypeFlags::Undefined));
        let ambient = m.modifier_flags().intersects(ModifierFlags::Ambient) || ast::is_static(m);
        let strict = f.program.options().get_strict_option_value(f.program.options().strict_property_initialization);
        if f.js || may_miss || undefined || ambient || !strict {
            return Ok(());
        }
        return Err(format!("`{name}` gets its value in the constructor, which stays"));
    };
    let of_value = Facts::of(f, &[v]);
    let function = matches!(v.kind(), Kind::ArrowFunction | Kind::FunctionExpression);
    if !scope::is_pure(v) || of_value.this.is_some() && !function || ast::is_static(m) && !scope::is_plain(v) {
        return Err(format!("the value of `{name}` would be computed at another time"));
    }
    Ok(())
}

fn member_type(f: &mut File, class: P<Node>, name: &str, static_: bool) -> Option<P<tsrs_checker::Type>> {
    let t = if static_ {
        let symbol = f.checker.get_symbol_at_location_exported(class.name()?)?;
        f.checker.get_type_of_symbol_exported(symbol)
    } else {
        f.checker.get_type_at_location(class)
    };
    let member = f.checker.get_property_of_type_exported(t, name)?;
    Some(f.checker.get_type_of_symbol_exported(member))
}

/// Everything that the members get through `this` and `super` has to be there above.
fn reaches(f: &mut File, c: &Chosen, base: Option<P<Node>>, names: &[&str], class_name: &str) -> Result<(), Refusal> {
    let above = base.or_else(|| base_of(f, c.class));
    // One that can't be changed is still one that can be asked.
    let foreign = if above.is_none() { ast::get_class_extends_heritage_element(c.class) } else { None };
    let mut found = Vec::new();
    for &m in &c.members {
        scope::walk(m, &mut |n| {
            if matches!(n.kind(), Kind::ThisKeyword | Kind::SuperKeyword) {
                found.push((m, n));
            }
            true
        });
    }
    for (m, n) in found {
        if n.kind() == Kind::SuperKeyword {
            if base.is_some() && ast::get_super_container(n, true).is_some_and(|s| c.members.contains(&s)) {
                return Err(format!("line {} uses `super`, which would mean another class", f.line(f.start(n))));
            }
            continue;
        }
        if !c.members.contains(&ast::get_this_container(n, false, false)) {
            continue;
        }
        let Some(p) = n.parent() else { continue };
        let line = f.line(f.start(n));
        let member = match p.kind() {
            Kind::PropertyAccessExpression => p.name(),
            Kind::ElementAccessExpression if p.expression() == Some(n) => Some(p.as_element_access_expression().argument_expression).filter(|a| ast::is_string_literal_like(*a)),
            _ => None,
        };
        let Some(k) = member else {
            // A `return this` goes on to mean the class it is called on.
            let function = ast::find_ancestor(p, ast::is_function_like);
            let chained = matches!(p.kind(), Kind::ReturnStatement) && function.is_some_and(|x| x == m && x.type_node().is_none_or(|t| t.kind() == Kind::ThisType));
            if chained {
                continue;
            }
            return Err(format!("line {line} uses `this` as a whole, which may need more than the class above has"));
        };
        let name = k.text();
        if names.contains(&name) {
            continue;
        }
        let static_ = ast::is_static(m);
        let own = member_type(f, c.class, name, static_);
        let there = match (above, foreign) {
            (Some(a), _) => member_type(f, a, name, static_),
            (None, Some(h)) if !static_ => {
                let t = f.checker.get_type_at_location(h);
                let member = f.checker.get_property_of_type_exported(t, name);
                member.map(|s| f.checker.get_type_of_symbol_exported(s))
            }
            _ => None,
        };
        match (there, own) {
            (None, _) => return Err(format!("line {line} uses `{name}`, which stays in `{class_name}`; select it too")),
            (Some(t), Some(o)) if !f.checker.is_type_assignable_to_exported(t, o) => {
                return Err(format!("`{name}` on line {line} has another type in the class above"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Uses of the members in what stays of the class.
pub fn remaining(c: &Chosen, names: &[&str]) -> Vec<P<Node>> {
    let mut out = Vec::new();
    for n in c.rest() {
        scope::walk(n, &mut |n| {
            let name = matches!(n.kind(), Kind::Identifier | Kind::PrivateIdentifier) && names.contains(&n.text());
            if name && n.parent().is_some_and(|p| matches!(p.kind(), Kind::PropertyAccessExpression | Kind::BindingElement | Kind::BinaryExpression)) {
                out.push(n);
            }
            true
        });
    }
    out
}

// The code

/// The first and last of the members that stand side by side.
fn groups(c: &Chosen) -> Vec<(P<Node>, P<Node>)> {
    let all: Vec<P<Node>> = c.class.members().to_vec();
    let place = |m: P<Node>| all.iter().position(|o| *o == m);
    let mut out: Vec<(P<Node>, P<Node>)> = Vec::new();
    for &m in &c.members {
        match out.last_mut() {
            Some((_, last)) if place(*last).map(|i| i + 1) == place(m) && is_field(*last) == is_field(m) => *last = m,
            _ => out.push((m, m)),
        }
    }
    out
}

pub struct Code {
    fields: Vec<String>,
    methods: Vec<String>,
    pub removed: Vec<Edit>,
}

impl Code {
    pub fn first(&self) -> Option<&str> {
        self.fields.iter().chain(&self.methods).next().map(String::as_str)
    }
}

/// The members as they stand in a class whose members have this indentation.
pub fn code(f: &mut File, c: &Chosen, indent: &str) -> Result<Code, Refusal> {
    let names = c.names(f);
    let used: Vec<&str> = remaining(c, &names).iter().map(|n| n.text()).collect();
    let mut out = Code { fields: Vec::new(), methods: Vec::new(), removed: Vec::new() };
    for (first, last) in groups(c) {
        if !begins_line(f, f.start(first)) {
            return Err("the class is written on one line".into());
        }
        let from = above(f, first);
        let from = from + f.indent(from).len();
        let mut range = from..f.end(last);
        // `a = 1 // Why.`
        let line_end = f.line_end(range.end);
        if f.text[range.end..line_end].trim_start().starts_with("//") {
            range.end = line_end;
        }
        let mut text = f.text[range.clone()].to_owned();
        let mut literal = f.literal_lines(&c.members, &range);
        let hidden = c.members.iter().filter(|m| f.start(first) <= f.start(**m) && f.end(**m) <= f.end(last) && m.name().is_some_and(|n| used.contains(&f.slice(n))));
        let words: Vec<P<Node>> = hidden.filter_map(|m| m.modifiers()).flat_map(|l| l.nodes().iter().copied()).filter(|m| m.kind() == Kind::PrivateKeyword).collect();
        for w in words.into_iter().rev() {
            let at = f.start(w) - range.start;
            text.replace_range(at..at + "private".len(), "protected");
            literal.iter_mut().filter(|l| **l > at).for_each(|l| *l += 2);
        }
        let text = format!("{indent}{}", f.reindent(&text, &literal, f.indent(range.start), indent));
        if is_field(first) { out.fields.push(text) } else { out.methods.push(text) }
        let mut gone = removal(f, first, last);
        gone.at.end = gone.at.end.max(range.end);
        match out.removed.last_mut() {
            Some(before) if f.text[before.at.end..gone.at.start].trim().is_empty() => before.at.end = gone.at.end,
            _ => out.removed.push(gone),
        }
    }
    for gone in &mut out.removed {
        tidy_gap(f, &mut gone.at);
    }
    Ok(out)
}

/// One empty line stays where there was one before and after, and none next to a brace.
fn tidy_gap(f: &File, gone: &mut Range<usize>) {
    let blank = |at: usize| ["\r\n", "\n"].into_iter().find(|g| f.text[at..].starts_with(g)).map(str::len);
    let before = &f.text[..gone.start];
    let opens = before.trim_end().ends_with('{');
    let after_blank = before.ends_with("\n\n") || before.ends_with("\r\n\r\n");
    if let Some(n) = blank(gone.end).filter(|_| opens || after_blank) {
        gone.end += n;
    }
    if after_blank && f.text[gone.end..].trim_start_matches([' ', '\t']).starts_with('}') {
        gone.start -= if before.ends_with("\r\n") { 2 } else { 1 };
    }
}

/// Where members can go in a class.
pub struct Slots {
    pub indent: String,
    /// After the last field, and after the last member.
    fields: Option<usize>,
    methods: usize,
    /// In front of the first member.
    top: usize,
    /// All between the braces, when there is no member.
    empty: Option<(Range<usize>, String)>,
}

pub fn slots(f: &mut File, class: P<Node>) -> Result<Slots, Refusal> {
    let outer = f.indent(f.start(class)).to_owned();
    let members: Vec<P<Node>> = class.members().iter().copied().filter(|m| m.kind() != Kind::SemicolonClassElement).collect();
    let after = |m: P<Node>| {
        let end = f.end(m);
        let line_end = f.line_end(end);
        let rest = f.text[end..line_end].trim_start();
        if rest.starts_with("//") || rest.starts_with("/*") { line_end } else { end }
    };
    let (Some(&first), Some(&last)) = (members.first(), members.last()) else {
        let close = f.end(class) - 1;
        let open = f.text[..close].rfind('{').map_or(close, |i| i + 1);
        if !f.text[open..close].trim().is_empty() {
            return Err("the class above has only comments".into());
        }
        return Ok(Slots { indent: format!("{outer}{}", f.unit), fields: None, methods: close, top: close, empty: Some((open..close, outer)) });
    };
    if !begins_line(f, f.start(first)) {
        return Err("the class above is written on one line".into());
    }
    Ok(Slots {
        indent: f.indent(f.start(first)).to_owned(),
        fields: members.iter().rfind(|m| is_field(**m)).map(|m| after(*m)),
        methods: after(last),
        top: above(f, first),
        empty: None,
    })
}

pub fn insert(s: &Slots, code: &Code) -> Vec<Edit> {
    let (fields, methods) = (code.fields.join("\n"), code.methods.join("\n\n"));
    let both = if fields.is_empty() || methods.is_empty() { format!("{fields}{methods}") } else { format!("{fields}\n\n{methods}") };
    if let Some((at, outer)) = &s.empty {
        return vec![Edit { at: at.clone(), text: format!("\n{both}\n{outer}") }];
    }
    let mut out = Vec::new();
    if s.fields == Some(s.methods) {
        let gap = if fields.is_empty() { "\n\n" } else { "\n" };
        return vec![Edit { at: s.methods..s.methods, text: format!("{gap}{both}") }];
    }
    if !fields.is_empty() {
        out.push(match s.fields {
            Some(at) => Edit { at: at..at, text: format!("\n{fields}") },
            None => Edit { at: s.top..s.top, text: format!("{fields}\n\n") },
        });
    }
    if !methods.is_empty() {
        out.push(Edit { at: s.methods..s.methods, text: format!("\n\n{methods}") });
    }
    out
}

/// A new class above this one.
fn extracted(f: &mut File, c: &Chosen, class_name: P<Node>, name: &str) -> Result<Vec<Edit>, Refusal> {
    let start = f.start(c.class);
    if !begins_line(f, start) {
        return Err("the class does not begin on a line of its own".into());
    }
    let outer = f.indent(start).to_owned();
    let inner = format!("{outer}{}", f.unit);
    let code = code(f, c, &inner)?;
    let old = ast::get_class_extends_heritage_element(c.class);
    let parameters = c.class.type_parameters();
    let used = {
        let mut nodes = c.members.clone();
        nodes.extend(old);
        Facts::of(f, &nodes).uses.iter().any(|u| u.symbol.declarations().iter().any(|d| parameters.contains(d)))
    };
    let list = |l: Vec<&str>| if used { format!("<{}>", l.join(", ")) } else { String::new() };
    let declared = list(parameters.iter().map(|p| f.slice(*p)).collect());
    let passed = list(parameters.iter().filter_map(|p| p.name()).map(|n| n.text()).collect());
    let has = |class: P<Node>, flag: ModifierFlags| class.modifier_flags().intersects(flag);
    let export = if has(c.class, ModifierFlags::Export) { "export " } else { "" };
    let declare = if has(c.class, ModifierFlags::Ambient) { "declare " } else { "" };
    let base = extended(f, c.class);
    let abstract_ = if old.is_some() && (has(c.class, ModifierFlags::Abstract) || base.is_some_and(|b| has(b, ModifierFlags::Abstract))) { "abstract " } else { "" };
    let extends = old.map_or(String::new(), |o| format!(" extends {}", f.slice(o)));
    let text = insert(&Slots { indent: inner.clone(), fields: None, methods: 0, top: 0, empty: Some((0..0, outer.clone())) }, &code).pop().map_or(String::new(), |e| e.text);
    let at = above(f, c.class);
    let mut edits = vec![Edit { at: at..at, text: format!("{outer}{export}{declare}{abstract_}class {name}{declared}{extends} {{{text}}}\n\n") }];
    match old {
        Some(o) => edits.push(Edit { at: f.start(o)..f.end(o), text: format!("{name}{passed}") }),
        None => {
            let end = match parameters.last() {
                Some(p) => f.end(*p) + f.text[f.end(*p)..].find('>').map_or(0, |i| i + 1),
                None => f.end(class_name),
            };
            edits.push(Edit { at: end..end, text: format!(" extends {name}{passed}") });
            edits.extend(super_call(f, c.class));
            // Now that it extends something, these count as members of a class above.
            if f.program.options().no_implicit_override.is_true() {
                let of_object = ["toString", "toLocaleString", "valueOf", "hasOwnProperty", "isPrototypeOf", "propertyIsEnumerable"];
                for &m in c.class.members().iter().filter(|m| !c.members.contains(m) && !ast::is_static(**m) && m.kind() != Kind::Constructor) {
                    if m.name().is_some_and(|n| of_object.contains(&f.slice(n))) {
                        edits.extend(super::fixes::add_override(f, m).into_iter().flatten());
                    }
                }
            }
        }
    }
    edits.extend(code.removed);
    Ok(edits)
}

/// `super()` as the first thing that the constructor does.
fn super_call(f: &File, class: P<Node>) -> Option<Edit> {
    let body = class.members().iter().find(|m| m.kind() == Kind::Constructor && m.body().is_some())?.body()?;
    let first = body.statements().iter().copied().find(|s| !ast::is_prologue_directive(*s));
    let semi = f.semi;
    Some(match first {
        Some(s) if begins_line(f, f.start(s)) => {
            let at = above(f, s);
            Edit { at: at..at, text: format!("{}super(){semi}\n", f.indent(f.start(s))) }
        }
        Some(s) => Edit { at: f.start(s)..f.start(s), text: "super(); ".into() },
        None => {
            let at = f.end(body) - 1;
            let indent = f.indent(f.start(body));
            let same_line = !begins_line(f, at);
            let gap = if same_line { "\n" } else { "" };
            Edit { at: if same_line { at..at } else { f.line_start(at)..at }, text: format!("{gap}{indent}{}super(){semi}\n{indent}", f.unit) }
        }
    })
}

// Up

/// What the members bring to the class above, and what changes here.
struct Arrival {
    /// The file and the name of the class above.
    file: PathBuf,
    base: usize,
    here: Vec<Edit>,
    imports: Vec<String>,
    /// Names that mean something global.
    global: Vec<String>,
}

fn arrival(f: &mut File, c: &Chosen, base: P<Node>) -> Result<Arrival, Refusal> {
    let old = PathBuf::from(f.file.file_name());
    let target = ast::get_source_file_of_node(base).ok_or("the class above is in no file")?;
    let file = PathBuf::from(target.file_name());
    let name = base.name().ok_or("the class above has no name")?;
    let mut out = Arrival { base: tsrs_astnav::get_start_of_node(name, target, false) as usize, here: Vec::new(), imports: Vec::new(), global: Vec::new(), file };
    let inside = Facts::of(f, &c.members);
    let within = |d: P<Node>| c.members.iter().any(|m| m.contains(Some(d)));
    if target == f.file {
        for u in &inside.uses {
            let own = scope::declarations(f, u.symbol).any(within);
            if !own && !visible(f, u.symbol, u.node.text(), base) {
                return Err(format!("`{}` can't be reached from the class above", u.node.text()));
            }
        }
        return Ok(out);
    }
    if !is_module(f.file) || !is_module(target) {
        return Err("the class above is in another file, and one of the two has no `import` or `export`".into());
    }
    if has_jsx(&c.members) && out.file.extension().is_some_and(|e| matches!(e.to_str(), Some("ts" | "mts" | "cts"))) {
        return Err("it has JSX in it, which needs a `.tsx` file".into());
    }
    let statements: Vec<P<Node>> = f.file.statements().nodes().to_vec();
    let mut types: Vec<&str> = Vec::new();
    for u in &inside.uses {
        let own: Vec<P<Node>> = scope::declarations(f, u.symbol).collect();
        let name = u.node.text();
        if own.iter().any(|d| within(*d)) {
            continue;
        }
        if own.is_empty() {
            out.global.push(name.to_owned());
            continue;
        }
        let imported = own.iter().any(|d| matches!(d.kind(), Kind::ImportSpecifier | Kind::ImportClause | Kind::NamespaceImport | Kind::ImportEqualsDeclaration));
        if imported {
            continue;
        }
        let Some(&s) = statements.iter().find(|s| declared_names(**s).iter().any(|n| n.text() == name)) else {
            return Err(format!("it uses `{name}`, which only exists here"));
        };
        if !ast::is_part_of_type_node(u.node) {
            return Err(format!("it uses `{name}` of this file, which itself needs the file of the class above; move `{name}` to another file first"));
        }
        if s.modifier_flags().intersects(ModifierFlags::Default) {
            return Err(format!("it uses `{name}`, the default export of this file"));
        }
        if !types.contains(&name) {
            types.push(name);
        }
    }
    let code: Vec<P<Node>> = statements.iter().copied().filter(|s| s.kind() != Kind::ImportDeclaration && *s != c.class).collect();
    let exports: Vec<P<Node>> = code.iter().copied().filter(|s| s.kind() == Kind::ExportDeclaration).collect();
    let (_, listed) = moving::uses(f, &exports);
    let mut stay = code;
    stay.extend(c.rest());
    let outside = Facts::of(f, &stay);
    let leaving = Leaving { inside: &inside, outside: &outside, listed: &listed, jsx: has_jsx(&c.members), new: &out.file };
    let taken = take_imports(f, &statements, &leaving)?;
    out.here = taken.edits;
    out.imports = taken.imports;
    if !types.is_empty() {
        out.here.extend(moving::exports(f, &statements, &types));
        let style = style(f);
        let list: Vec<String> = types.iter().map(|t| format!("type {t}")).collect();
        out.imports.push(line(f, "import", &list, &specifier(&out.file, &old, style)));
    }
    Ok(out)
}

/// Classes below the one above that have a member of the same name. `own` is where the class is that
/// the members come from.
fn taken_below(e: &Engine, base: (&Path, &str), own: (&str, usize), names: &[String]) -> Result<Vec<String>, Value> {
    let mut files: Vec<PathBuf> = Vec::new();
    for n in names {
        e.load_projects_with(n, true);
        files.extend(e.files_mentioning(n));
    }
    files.sort();
    files.dedup();
    let mut out = Vec::new();
    for file in files {
        let uri = text::uri(&file);
        // A class that extends another one says so, and most files have none.
        if !e.text(&uri).is_some_and(|t| t.contains("extends")) {
            continue;
        }
        let found = with_file(e, &uri, |f| {
            let mut classes = Vec::new();
            scope::walk(f.file.as_node(), &mut |n| {
                if ast::is_class_like(n) {
                    classes.push(n);
                }
                true
            });
            let mut found = Vec::new();
            for c in classes {
                let member = c.members().iter().copied().find(|m| m.name().is_some_and(|n| names.iter().any(|x| x == f.slice(n))));
                let Some(m) = member.filter(|_| (uri.as_str(), c.name().map_or(0, |n| f.start(n))) != own) else { continue };
                let mut above = extended(f, c);
                // A class that extends itself is an error, not a reason to search forever.
                for _ in 0..100 {
                    let Some(a) = above else { break };
                    let is_base = a.name().is_some_and(|n| n.text() == base.1) && ast::get_source_file_of_node(a).is_some_and(|s| Path::new(s.file_name()) == base.0);
                    if is_base {
                        found.push(super::project::place(e, f, m));
                        break;
                    }
                    above = extended(f, a);
                }
            }
            found
        });
        // Files that are in no project have no types.
        out.extend(found.unwrap_or_default());
    }
    Ok(out)
}

pub fn resolve(e: &Engine, action: &Value) -> Answer {
    let data = &action["data"];
    let uri = data["uri"].as_str().unwrap_or("");
    let gone = || failure("the code has changed since this was offered");
    let find = |f: &mut File| -> Result<(Chosen, P<Node>), Value> {
        let c = chosen(f, &bytes(f.text, &data["range"])).ok_or_else(gone)?;
        let base = base_of(f, c.class).ok_or_else(gone)?;
        check(f, &c, Some(base)).map_err(failure)?;
        Ok((c, base))
    };
    let (mut arrival, names, class_at, same) = with_file(e, uri, |f| {
        let (c, base) = find(f)?;
        let a = arrival(f, &c, base).map_err(failure)?;
        let names: Vec<String> = c.names(f).iter().map(|n| n.to_string()).collect();
        let same = ast::get_source_file_of_node(base) == Some(f.file);
        Ok::<_, Value>((a, names, c.class.name().map_or(0, |n| f.start(n)), same))
    })??;
    let target = if same { uri.to_owned() } else { text::uri(&arrival.file) };
    let find_base = |f: &mut File, at: usize| super::fixes::at(f, &(at..at)).and_then(|n| n.parent()).filter(|c| c.kind() == Kind::ClassDeclaration).ok_or_else(gone);
    let (slots, name) = with_file(e, &target, |f| {
        let base = find_base(f, arrival.base)?;
        let hidden = arrival.global.iter().find(|n| !f.name_is_free(n, &[base]));
        if let Some(n) = hidden {
            return Err(failure(format!("`{n}` means something else in the file of the class above")));
        }
        Ok((slots(f, base).map_err(failure)?, base.name().map_or("", |n| n.text()).to_owned()))
    })??;
    let taken = taken_below(e, (&arrival.file, &name), (uri, class_at), &names)?;
    if !taken.is_empty() {
        return Err(failure(format!("another class below the one above has a member of that name, at {}", several(taken))));
    }
    let (here, above) = with_file(e, uri, |f| {
        let (c, _) = find(f)?;
        let code = code(f, &c, &slots.indent).map_err(failure)?;
        let mut above = insert(&slots, &code);
        let mut here = std::mem::take(&mut arrival.here);
        here.extend(code.removed);
        if same {
            here.append(&mut above);
        }
        Ok::<_, Value>((changes(f, uri, here)["changes"][uri].take(), above))
    })??;
    let mut action = action.clone();
    action["edit"] = json!({"changes": {uri: here}});
    if !same {
        let edits = with_file(e, &target, |f| {
            let mut edits = above;
            add_imports(f, &arrival.imports, &mut edits)?;
            Ok::<_, Refusal>(changes(f, &target, edits)["changes"][&target].take())
        })?;
        action["edit"]["changes"][&target] = edits.map_err(failure)?;
    }
    Ok(action)
}
