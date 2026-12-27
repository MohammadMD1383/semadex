//! Refactorings that TypeScript does not have and IntelliJ does: a value becomes a parameter or a
//! field, an object is taken apart where it is received, and a class gets an interface.

use std::collections::HashSet;
use super::extract::{Place, above, annotation, begins_line, import_edit, named, no_directive, places, replaceable, shorten, type_text, unique, value};
use super::project::{call_of, is_fixed, is_neutral, name_at, function_of, own_parameters, place, several, usages};
use super::scope::{self, Facts, Selection, visible};
use super::{Edit, File, Refactoring, Refusal, bytes, changes, offset, with_file};
use crate::{Answer, Engine, failure, text};
use serde_json::Value;
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, SymbolFlags};
use tsrs_checker::{ContextFlags, SignatureKind, Type, TypeFlags};
use tsrs_core::P;

pub const PARAMETER: &str = "parameter";

/// What an extracted expression can become besides a constant.
pub fn of_value(f: &mut File, s: &Selection, name: Option<&str>) -> Vec<Refactoring> {
    let Some(e) = value(s).filter(|e| s.first() == *e) else { return Vec::new() };
    let facts = Facts::of(f, s.nodes());
    let mut out = Vec::new();
    let checks = super::extract::checks_for_later(f, s, false);
    if let Some(function) = function_around(e) {
        let default = unique(f, "newParameter", e);
        let n = name.unwrap_or(&default).to_owned();
        let outcome = checks.clone().and_then(|()| named(f, &n, &[e, function])).and_then(|()| parameter(f, &facts, e, function, &n));
        let what = title_of(f, function);
        out.push(Refactoring { title: format!("Extract to parameter{what}"), kind: "refactor.extract.parameter", id: PARAMETER.into(), new_name: Some(n), outcome });
    }
    if let Some(Place::Class { class, member, static_ }) = places(f, s).into_iter().find(|p| matches!(p, Place::Class { .. })) {
        let default = "newField";
        let n = name.unwrap_or(default).to_owned();
        if let Some(edits) = field(f, &facts, e, class, member, static_, &n) {
            let what = title_of(f, class);
            out.push(Refactoring { title: format!("Extract to field{what}"), kind: "refactor.extract.field", id: "field".into(), new_name: Some(n), outcome: checks.and(edits) });
        }
    }
    out
}

fn title_of(f: &File, n: P<Node>) -> String {
    let name = if n.kind() == Kind::Constructor { Some("constructor") } else { n.name().or_else(|| n.parent().and_then(|p| p.name())).map(|n| f.slice(n)) };
    name.map_or(String::new(), |n| format!(" of '{n}'"))
}

// Parameter

/// The nearest function that callers know by a name.
fn function_around(e: P<Node>) -> Option<P<Node>> {
    let mut n = e;
    while let Some(p) = n.parent() {
        let in_body = p.body() == Some(n);
        if ast::is_function_like(p) && in_body {
            let name = if p.kind() == Kind::Constructor { Some(p) } else { p.name().or_else(|| ast::walk_up_parenthesized_expressions(p.parent()).and_then(|v| v.name())) };
            if name.and_then(function_of) == Some(p) {
                return Some(p);
            }
        }
        n = p;
    }
    None
}

fn parameter(f: &mut File, facts: &Facts, e: P<Node>, function: P<Node>, name: &str) -> Result<Vec<Edit>, Refusal> {
    replaceable(e)?;
    no_directive(f, e)?;
    is_fixed(f, function)?;
    learnt(f, e)?;
    let literal = match function.kind() {
        Kind::MethodDeclaration => function.parent().filter(|p| p.kind() == Kind::ObjectLiteralExpression),
        Kind::ArrowFunction | Kind::FunctionExpression => Some(function),
        _ => None,
    };
    if literal.is_some_and(|l| f.checker.get_contextual_type_exported(l, ContextFlags::None).is_some()) {
        return Err("the place where the function is given to says what its parameters are".into());
    }
    if !scope::is_pure(e) {
        return Err("a default value is computed when the function begins, and this may give something else then".into());
    }
    let all = function.parameters();
    if all.last().is_some_and(|p| p.as_parameter_declaration().dot_dot_dot_token().is_some()) {
        return Err("nothing can come after a `...` parameter".into());
    }
    for u in &facts.uses {
        let inside = |d: &P<Node>| e.pos() <= d.pos() && d.end() <= e.end();
        let mut own = scope::declarations(f, u.symbol).filter(|d| function.pos() <= d.pos() && d.end() <= function.end() && !inside(d)).peekable();
        if own.peek().is_none() {
            continue;
        }
        let of_function = own.all(|d| {
            let holder = ast::find_ancestor(d, |n| matches!(n.kind(), Kind::Parameter | Kind::TypeParameter));
            holder.and_then(|h| h.parent()) == Some(function)
        });
        if !of_function {
            return Err(format!("`{}` does not exist yet when the function begins", u.node.text()));
        }
        let changed = f.checker.get_references_to_symbol_in_file(f.file, u.symbol).into_iter().any(ast::is_write_access);
        if changed && !u.symbol.flags().intersects(SymbolFlags::TypeParameter) && has_write(f, u) {
            return Err(format!("`{}` is changed in the function", u.node.text()));
        }
    }
    let mut imports = Vec::new();
    let ty = if f.js { String::new() } else { parameter_type(f, e, function, &mut imports)? };
    let text = format!("{name}{ty} = {}", tidy_lines(f, e));
    let own: Vec<P<Node>> = all.to_vec();
    let bare = function.kind() == Kind::ArrowFunction && own.len() == 1 && f.start(own[0]) == f.start(function) && !f.slice(function).starts_with('(');
    let mut edits = match own.last() {
        Some(p) if bare => vec![Edit { at: f.start(*p)..f.end(*p), text: format!("({}, {text})", f.slice(*p)) }],
        Some(p) => {
            let lines = own.len() > 1 && own.windows(2).all(|w| f.line(f.start(w[0])) != f.line(f.start(w[1])));
            let gap = if lines { format!(",\n{}", f.indent(f.start(own[0]))) } else { ", ".into() };
            vec![Edit { at: f.end(*p)..f.end(*p), text: format!("{gap}{text}") }]
        }
        None => {
            let at = function.parameter_list().map_or(f.start(function), |l| offset(l.pos()));
            vec![Edit { at: at..at, text }]
        }
    };
    edits.push(Edit { at: f.start(e)..f.end(e), text: super::extract::in_jsx(f, e, name.to_owned()) });
    edits.extend(import_edit(f, &imports));
    Ok(edits)
}

/// TypeScript tells the parts of a union apart by `a.kind === "b"`, and finds a member by `a["b"]`,
/// only when the literal itself stands there.
fn learnt(f: &mut File, e: P<Node>) -> Result<(), Refusal> {
    let literal = matches!(e.kind(), Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral | Kind::NumericLiteral | Kind::TrueKeyword | Kind::FalseKeyword | Kind::NullKeyword);
    let Some(p) = e.parent().filter(|_| literal) else { return Ok(()) };
    let refuse = Err("TypeScript only learns from the literal itself here".to_owned());
    match p.kind() {
        Kind::CaseClause => refuse,
        Kind::ElementAccessExpression if e.kind() != Kind::NumericLiteral => refuse,
        Kind::BinaryExpression => {
            let b = p.as_binary_expression();
            let other = if b.left == e { b.right.get() } else { b.left };
            let equality = matches!(b.operator_token.kind(), Kind::EqualsEqualsToken | Kind::EqualsEqualsEqualsToken | Kind::ExclamationEqualsToken | Kind::ExclamationEqualsEqualsToken);
            if b.operator_token.kind() == Kind::InKeyword {
                return refuse;
            }
            if !equality {
                return Ok(());
            }
            let other = ast::skip_parentheses(other);
            let union = |f: &mut File, n: P<Node>| {
                let t = f.checker.get_type_at_location(n);
                t.flags().intersects(TypeFlags::Union | TypeFlags::AnyOrUnknown)
            };
            let member = other.kind() == Kind::PropertyAccessExpression && other.expression().is_some_and(|o| union(f, o));
            if other.kind() == Kind::TypeOfExpression || member || union(f, other) { refuse } else { Ok(()) }
        }
        _ => Ok(()),
    }
}

/// More writes than the declaration itself, which counts as one with a default value.
fn has_write(f: &mut File, u: &scope::Use) -> bool {
    let all = f.checker.get_references_to_symbol_in_file(f.file, u.symbol);
    all.into_iter().any(|n| ast::is_write_access(n) && !scope::names(n, u.symbol))
}

fn tidy_lines(f: &File, e: P<Node>) -> String {
    f.moved(&[e], f.start(e)..f.end(e), f.indent(f.start(e)))
}

/// A parameter with the default `"up"` is a `string`, which may be more than its use allows.
fn parameter_type(f: &mut File, e: P<Node>, function: P<Node>, imports: &mut Vec<(String, String)>) -> Result<String, Refusal> {
    let own = f.checker.get_type_at_location(e);
    let wanted = f.checker.get_contextual_type_exported(e, ContextFlags::None).filter(|t| !t.flags().intersects(TypeFlags::AnyOrUnknown));
    let literal = own.flags().intersects(TypeFlags::Literal | TypeFlags::EnumLiteral);
    let empty = own.flags().intersects(TypeFlags::Null | TypeFlags::Undefined);
    let outside = function.parent().unwrap_or(function);
    if literal || empty {
        let wide = f.checker.get_widened_literal_type_exported(own);
        if wanted.is_some_and(|t| t.flags().intersects(TypeFlags::Instantiable)) {
            return Err("the call around it learns its types from this".into());
        }
        if literal && !own.flags().intersects(TypeFlags::BooleanLiteral) {
            chosen_by(f, e, wanted.is_some())?;
        }
        if wanted == Some(own) && !empty {
            return Err(format!("only `{}` is possible here", f.slice(e)));
        }
        let wanted = if empty { wanted } else { wanted.map(|t| f.checker.get_non_nullable_type(t)) };
        if wanted.is_some_and(|t| !f.checker.is_type_assignable_to_exported(own, t)) {
            return Err(format!("`{}` is not what the place says that it takes", f.slice(e)));
        }
        return match wanted {
            // `number` for a `1` needs no word.
            Some(t) if t != wide => {
                let written = type_text(f, t, outside, function).ok_or("the type it needs can't be written there")?;
                Ok(format!(": {}", shorten(f, written.0, function, imports)))
            }
            None if empty => Err("nothing says what else than `null` or `undefined` it could be".into()),
            _ => Ok(String::new()),
        };
    }
    match annotation(f, e, outside, true)? {
        Some((t, _)) => Ok(format!(": {}", shorten(f, t, function, imports))),
        None => Ok(String::new()),
    }
}

/// `create("div")` gives something else than `create("a")`: with overloads or type parameters, the
/// literal itself decides. `known`: the place says what type it takes.
fn chosen_by(f: &mut File, e: P<Node>, known: bool) -> Result<(), Refusal> {
    let Some(p) = e.parent() else { return Ok(()) };
    let call = matches!(p.kind(), Kind::CallExpression | Kind::NewExpression) && p.expression() != Some(e);
    if call {
        let t = p.expression().map(|c| f.checker.get_type_at_location(c));
        let kind = if p.kind() == Kind::NewExpression { SignatureKind::Construct } else { SignatureKind::Call };
        let all = t.map_or(Vec::new(), |t| f.checker.get_signatures_of_type_exported(t, kind).to_vec());
        let generic = all.iter().any(|s| s.declaration().is_some_and(|d| !d.type_parameters().is_empty()));
        if all.len() > 1 || generic {
            return Err("the literal decides what the call around it means".into());
        }
    } else if matches!(p.kind(), Kind::PropertyAssignment | Kind::ArrayLiteralExpression) {
        let in_object = p.kind() == Kind::PropertyAssignment;
        let holder = if in_object { p.parent() } else { Some(p) };
        // For an array where a text would do too, each element seems to be allowed to be any text.
        let unclear = |t: P<Type>| !known || !in_object && t.flags().intersects(TypeFlags::Union);
        if holder.and_then(|h| f.checker.get_contextual_type_exported(h, ContextFlags::None)).is_some_and(unclear) {
            return Err("the literal decides what the object around it is".into());
        }
    }
    Ok(())
}

/// Makes sure that no caller passes something in the place of the new parameter.
pub fn resolve(e: &Engine, action: &Value) -> Answer {
    let data = &action["data"];
    let (uri, name) = (data["uri"].as_str().unwrap_or(""), data["newName"].as_str().unwrap_or(""));
    if !super::is_identifier(name) {
        return Err(failure(format!("`{name}` can't be a name")));
    }
    let gone = || failure("the code has changed since this was offered");
    let (edit, at, count) = with_file(e, uri, |f| {
        let s = Selection::of(f, bytes(f.text, &data["range"])).ok().flatten()?;
        let function = function_around(value(&s)?)?;
        let refactoring = of_value(f, &s, Some(name)).into_iter().find(|r| r.id == PARAMETER)?;
        let n = if function.kind() == Kind::Constructor { None } else { function.name().or_else(|| ast::walk_up_parenthesized_expressions(function.parent()).and_then(|v| v.name())) };
        let at = match n {
            Some(n) => f.start(n),
            None => f.start(function) + f.slice(function).find("constructor")?,
        };
        Some((refactoring.outcome.map(|edits| changes(f, uri, edits)), text::position(f.text, at), own_parameters(function).len()))
    })?
    .ok_or_else(gone)?;
    let edit = edit.map_err(failure)?;
    let (mut passed, mut full) = (Vec::new(), Vec::new());
    for (file, places) in usages(e, uri, &at)?.files {
        with_file(e, &file, |f| {
            for r in places {
                let r = bytes(f.text, &r);
                let Some(n) = super::fixes::at(f, &r) else { continue };
                if n.kind() == Kind::Constructor || function_of(n).is_some() || is_neutral(n) {
                    continue;
                }
                match call_of(n) {
                    Some(c) if c.arguments_or_empty().len() > count || c.arguments_or_empty().iter().any(|a| a.kind() == Kind::SpreadElement) => full.push(place(e, f, n)),
                    Some(_) => {}
                    None => passed.push(place(e, f, n)),
                }
            }
        })?;
    }
    if !passed.is_empty() {
        return Err(failure(format!("it is used without a call at {}, and what calls it there may pass more arguments", several(passed))));
    }
    if !full.is_empty() {
        return Err(failure(format!("more arguments than it has parameters may be passed at {}", several(full))));
    }
    let mut action = action.clone();
    action["edit"] = edit;
    Ok(action)
}

trait Arguments {
    fn arguments_or_empty(&self) -> &'static [P<Node>];
}

impl Arguments for P<Node> {
    /// `new A` has no list at all.
    fn arguments_or_empty(&self) -> &'static [P<Node>] {
        if self.kind() == Kind::NewExpression && self.argument_list().is_none() { &[] } else { self.arguments() }
    }
}

// Field

/// `None` where the value depends on when it is computed.
fn field(f: &mut File, facts: &Facts, e: P<Node>, class: P<Node>, member: P<Node>, static_: bool, name: &str) -> Option<Result<Vec<Edit>, Refusal>> {
    let same_always = scope::is_plain(e) || matches!(e.kind(), Kind::ArrowFunction) && scope::is_pure(e);
    let sensitive = f.checker.is_context_sensitive_exported(e);
    if replaceable(e).is_err() || learnt(f, e).is_err() || !same_always || sensitive || facts.super_ || facts.arguments || facts.this.is_some() {
        return None;
    }
    // Statement by statement in the order of the class; before it, a field has no value.
    let in_field = member.kind() == Kind::PropertyDeclaration || member.kind() == Kind::ClassStaticBlockDeclaration;
    for u in &facts.uses {
        let inside = scope::declarations(f, u.symbol).any(|d| e.pos() <= d.pos() && d.end() <= e.end());
        let fixed = !u.symbol.flags().intersects(SymbolFlags::Variable) || u.symbol.value_declaration().is_some_and(ast::is_var_const);
        if !inside && (!fixed || !visible(f, u.symbol, u.node.text(), class)) {
            return None;
        }
    }
    let owner = if static_ { class.name().map(|n| n.text()) } else { Some("this") };
    let Some(owner) = owner else { return Some(Err("the class has no name to reach a static field by".into())) };
    let of_class = f.checker.get_type_at_location(class);
    let members: Vec<P<Node>> = class.members().iter().copied().filter(|m| m.name().is_some_and(|n| f.slice(n) == name)).collect();
    if !members.is_empty() || f.checker.get_property_of_type_exported(of_class, name).is_some() {
        return Some(Err(format!("the class already has a member `{name}`")));
    }
    let after_super = ast::find_ancestor(e, |n| n.kind() == Kind::Constructor && n.parent() == Some(class)).is_some();
    if after_super && ast::get_class_extends_heritage_element(class).is_some() {
        return Some(Err("before `super()` there is no field yet".into()));
    }
    if let Err(r) = no_directive(f, e) {
        return Some(Err(r));
    }
    let words = match (f.js, static_) {
        (true, false) => "",
        (true, true) => "static ",
        (false, false) => "private readonly ",
        (false, true) => "private static readonly ",
    };
    // Above the first member, or above the field that needs it.
    let first = class.members().iter().copied().find(|m| in_field || m.kind() != Kind::SemicolonClassElement)?;
    let start = f.start(first);
    if !begins_line(f, start) {
        return Some(Err("the class is written on one line".into()));
    }
    let (at, indent) = (above(f, first), f.indent(start));
    let gap = if matches!(first.kind(), Kind::PropertyDeclaration) { "" } else { "\n" };
    let code = f.moved(&[e], f.start(e)..f.end(e), indent);
    Some(Ok(vec![
        Edit { at: at..at, text: format!("{indent}{words}{name} = {code}{}\n{gap}", f.semi) },
        Edit { at: f.start(e)..f.end(e), text: super::extract::in_jsx(f, e, format!("{owner}.{name}")) },
    ]))
}

/// What a declared name can become.
pub fn of_name(f: &mut File, range: &Range<usize>, name: Option<&str>) -> Vec<Refactoring> {
    let mut out = Vec::new();
    let Some(n) = name_at(f, range) else { return out };
    let Some(d) = n.parent() else { return out };
    if matches!(d.kind(), Kind::Parameter | Kind::VariableDeclaration) && n.kind() == Kind::Identifier {
        if let Some(outcome) = destructured(f, d, n) {
            out.push(Refactoring { title: format!("Destructure '{}'", n.text()), kind: "refactor.rewrite.destructure", id: "destructure".into(), new_name: None, outcome });
        }
        if let Some(outcome) = from_member(f, d, n) {
            out.push(Refactoring { title: "Convert to object destructuring".into(), kind: "refactor.rewrite.destructure", id: "destructure-member".into(), new_name: None, outcome });
        }
    }
    if d.kind() == Kind::ClassDeclaration && n.kind() == Kind::Identifier && !f.js {
        let default = unique(f, &format!("I{}", n.text()), d);
        let i = name.unwrap_or(&default).to_owned();
        let outcome = named(f, &i, &[d]).and_then(|()| interface(f, d, n, &i));
        out.push(Refactoring { title: format!("Extract interface from '{}'", n.text()), kind: "refactor.extract.interface", id: "class-interface".into(), new_name: Some(i), outcome });
    }
    out
}

// Destructuring

/// `None` where nothing reads a member.
fn destructured(f: &mut File, d: P<Node>, n: P<Node>) -> Option<Result<Vec<Edit>, Refusal>> {
    let symbol = f.checker.get_symbol_at_location_exported(n)?;
    let uses: Vec<P<Node>> = f.checker.get_references_to_symbol_in_file(f.file, symbol).into_iter().filter(|u| *u != n).collect();
    let member = |u: P<Node>| u.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.expression() == Some(u));
    if d.kind() == Kind::VariableDeclaration && (d.initializer().is_none() || d.parent().is_none_or(|l| l.kind() != Kind::VariableDeclarationList)) || !uses.iter().any(|u| member(*u).is_some()) {
        return None;
    }
    Some(take_apart(f, d, n, &uses, member))
}

/// Whether the file of a `require` loads the one that asks for it, by way of others too.
fn loads_this(f: &File, module: P<Node>) -> bool {
    let to = |s, m| f.program.get_resolved_module_from_module_specifier(s, m).map(|r| r.resolved_file_name.to_string());
    let mut open: Vec<String> = to(f.file, module).into_iter().collect();
    let mut seen: HashSet<String> = HashSet::new();
    while let Some(file) = open.pop() {
        if file == f.file.file_name() {
            return true;
        }
        if file.contains("/node_modules/") || !seen.insert(file.clone()) {
            continue;
        }
        if let Some(s) = f.program.source_files().iter().find(|s| s.file_name() == file) {
            open.extend(s.imports().iter().filter_map(|m| to(*s, *m)));
        }
    }
    false
}

fn take_apart(f: &mut File, d: P<Node>, n: P<Node>, uses: &[P<Node>], member: impl Fn(P<Node>) -> Option<P<Node>>) -> Result<Vec<Edit>, Refusal> {
    if d.kind() == Kind::Parameter {
        let p = d.as_parameter_declaration();
        if p.dot_dot_dot_token().is_some() || d.modifiers().is_some() || f.text[f.end(n)..].starts_with('?') {
            return Err("it is optional, a `...` parameter, or also a property".into());
        }
        if d.parent().is_none_or(|p| p.body().is_none()) {
            return Err("it is only declared here".into());
        }
        is_fixed(f, d.parent().unwrap_or(d)).or_else(|r| if r.contains("overloads") { Err(r) } else { Ok(()) })?;
    } else if ast::get_combined_modifier_flags(d).intersects(ModifierFlags::Export) {
        return Err("it is exported".into());
    } else if let Some(m) = d.initializer().filter(|i| ast::is_require_call(*i, true)).and_then(|c| c.arguments().first().copied()) && loads_this(f, m) {
        return Err("that file also loads this one, and may not have given its names yet when this one asks for it".into());
    }
    let t = f.checker.get_type_at_location(n);
    if t.flags().intersects(TypeFlags::Union) {
        return Err("it is one of several types, which TypeScript can only tell apart while they are whole".into());
    }
    let mut names: Vec<&str> = Vec::new();
    let mut edits = Vec::new();
    for &u in uses {
        let line = f.line(f.start(u));
        let Some(p) = member(u) else { return Err(format!("line {line} uses it as a whole")) };
        let name = p.name().filter(|n| n.kind() == Kind::Identifier).ok_or_else(|| format!("line {line} reads a private member"))?;
        if ast::is_optional_chain(p) && f.text[f.end(u)..].trim_start().starts_with("?.") {
            return Err(format!("it may be missing on line {line}"));
        }
        if ast::is_write_access(name) || ast::is_write_access(p) || p.parent().is_some_and(|x| x.kind() == Kind::DeleteExpression) {
            return Err(format!("line {line} changes `{}`", f.slice(p)));
        }
        let symbol = f.checker.get_symbol_at_location_exported(name);
        if super::order::gets(f, name) {
            return Err(format!("`{}` runs code each time it is read", name.text()));
        }
        let called = p.parent().is_some_and(|c| matches!(c.kind(), Kind::CallExpression | Kind::TaggedTemplateExpression) && (if c.kind() == Kind::CallExpression { c.expression() == Some(p) } else { c.as_tagged_template_expression().tag == p }));
        if called && !needs_no_object(d, symbol) {
            return Err(format!("`{}` on line {line} is called on it and may need its object", name.text()));
        }
        if let Some(s) = symbol
            && f.checker.get_references_to_symbol_in_file(f.file, s).into_iter().any(|n| n.parent().is_some_and(|p| p.kind() == Kind::PropertyAccessExpression && ast::is_write_access(p)))
        {
            return Err(format!("`{}` is changed in this file, and a copy would not notice", name.text()));
        }
        if !names.contains(&name.text()) {
            if !super::is_identifier(name.text()) {
                return Err(format!("`{}` can't be the name of a variable", name.text()));
            }
            names.push(name.text());
        }
        let shorthand = p.parent().is_some_and(|x| x.kind() == Kind::PropertyAssignment && x.initializer() == Some(p) && x.name().is_some_and(|k| f.slice(k) == name.text()));
        let whole = if shorthand { p.parent().unwrap_or(p) } else { p };
        edits.push(Edit { at: f.start(whole)..f.end(whole), text: name.text().to_owned() });
    }
    let mut places: Vec<P<Node>> = uses.to_vec();
    places.push(d);
    for n in &names {
        named(f, n, &places)?;
    }
    let bare = d.parent().is_some_and(|a| a.kind() == Kind::ArrowFunction && a.parameters().len() == 1 && f.start(a) == f.start(d));
    let pattern = format!("{{ {} }}", names.join(", "));
    edits.push(Edit { at: f.start(n)..f.end(n), text: if bare { format!("({pattern})") } else { pattern } });
    Ok(edits)
}

/// Whether a function can be called without the object it was taken from. Where only its type is
/// known, that is so for what a component or a hook gets or gives.
fn needs_no_object(d: P<Node>, member: Option<P<ast::Symbol>>) -> bool {
    let Some(of) = member.and_then(|s| s.value_declaration()) else { return false };
    let code = match of.kind() {
        Kind::MethodDeclaration | Kind::FunctionDeclaration => Some(of),
        Kind::PropertyAssignment | Kind::PropertyDeclaration | Kind::VariableDeclaration => of.initializer(),
        Kind::BinaryExpression => Some(of.as_binary_expression().right.get()),
        Kind::PropertyAccessExpression => of.parent().filter(|p| p.kind() == Kind::BinaryExpression).map(|p| p.as_binary_expression().right.get()),
        Kind::MethodSignature => return false,
        _ => None,
    };
    if let Some(code) = code.filter(|c| ast::is_function_like(*c) && c.body().is_some()) {
        return super::statics::own_this(code).is_none() && !of.parent().is_some_and(|c| ast::is_class_like(c) && of.kind() == Kind::MethodDeclaration);
    }
    let hook = |n: P<Node>| {
        let callee = Some(n).filter(|n| n.kind() == Kind::CallExpression).and_then(|n| n.expression());
        let name = callee.and_then(|c| if c.kind() == Kind::Identifier { Some(c) } else { c.name().filter(|_| c.kind() == Kind::PropertyAccessExpression) });
        name.is_some_and(|n| n.text().strip_prefix("use").is_some_and(|r| r.starts_with(|c: char| c.is_ascii_uppercase())))
    };
    d.kind() == Kind::Parameter || d.initializer().is_some_and(hook)
}

/// `const a = b.c` is `const { c: a } = b`.
fn from_member(f: &mut File, d: P<Node>, n: P<Node>) -> Option<Result<Vec<Edit>, Refusal>> {
    let value = d.initializer().filter(|v| d.kind() == Kind::VariableDeclaration && v.kind() == Kind::PropertyAccessExpression)?;
    let (object, name) = (value.expression()?, value.name().filter(|n| n.kind() == Kind::Identifier)?);
    if ast::is_optional_chain(value) || object.kind() == Kind::SuperKeyword {
        return None;
    }
    if d.type_node().is_some() {
        return Some(Err("it has a type of its own".into()));
    }
    let pattern = if name.text() == n.text() { format!("{{ {} }}", n.text()) } else { format!("{{ {}: {} }}", name.text(), n.text()) };
    let of = f.checker.get_type_at_location(object);
    if of.flags().intersects(TypeFlags::Never) {
        return None;
    }
    Some(Ok(vec![Edit { at: f.start(n)..f.end(n), text: pattern }, Edit { at: f.end(object)..f.end(value), text: String::new() }]))
}

// Interface

fn interface(f: &mut File, class: P<Node>, n: P<Node>, name: &str) -> Result<Vec<Edit>, Refusal> {
    let start = f.start(class);
    if !begins_line(f, start) {
        return Err("the class does not begin on a line of its own".into());
    }
    let hidden = ModifierFlags::Private | ModifierFlags::Protected | ModifierFlags::Static;
    let indent = f.indent(start);
    let mut imports = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    let mut members: Vec<P<Node>> = Vec::new();
    for &m in class.members() {
        // `constructor(public a: string)`
        if m.kind() == Kind::Constructor {
            members.extend(m.parameters().iter().copied().filter(|p| p.modifier_flags().intersects(ModifierFlags::Public | ModifierFlags::Readonly)));
        }
        members.push(m);
    }
    for m in members {
        let Some(key) = m.name().filter(|k| !matches!(k.kind(), Kind::PrivateIdentifier | Kind::ComputedPropertyName)) else { continue };
        if m.modifier_flags().intersects(hidden) {
            continue;
        }
        let key_text = f.slice(key);
        let optional = if f.text[f.end(key)..].starts_with('?') { "?" } else { "" };
        let readonly = |yes: bool| if yes { "readonly " } else { "" };
        let mut written = |f: &mut File, node: Option<P<Node>>| -> Result<String, Refusal> {
            if let Some(t) = node {
                return Ok(f.slice(t).to_owned());
            }
            let t = f.checker.get_type_at_location(key);
            let t = f.checker.get_widened_literal_type_exported(t);
            let (text, _) = type_text(f, t, class, class).ok_or_else(|| format!("the type of `{key_text}` can't be written here"))?;
            Ok(shorten(f, text, class, &mut imports))
        };
        match m.kind() {
            Kind::PropertyDeclaration | Kind::Parameter => {
                let t = written(f, m.type_node())?;
                lines.push(format!("{}{key_text}{optional}: {t}", readonly(m.modifier_flags().intersects(ModifierFlags::Readonly))));
            }
            Kind::GetAccessor | Kind::SetAccessor if !seen.contains(&key_text) => {
                seen.push(key_text);
                let settable = class.members().iter().any(|o| o.kind() == Kind::SetAccessor && o.name().is_some_and(|k| f.slice(k) == key_text));
                let getter = class.members().iter().copied().find(|o| o.kind() == Kind::GetAccessor && o.name().is_some_and(|k| f.slice(k) == key_text));
                let t = written(f, getter.and_then(|g| g.type_node()))?;
                lines.push(format!("{}{key_text}: {t}", readonly(!settable)));
            }
            Kind::MethodDeclaration => {
                let overloaded = class.members().iter().any(|o| *o != m && o.kind() == Kind::MethodDeclaration && o.body().is_none() && o.name().is_some_and(|k| f.slice(k) == key_text));
                // The implementation of overloads can't be called.
                if overloaded && m.body().is_some() {
                    continue;
                }
                lines.push(method(f, m, key_text, optional, class, &mut imports)?);
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        return Err("it has no public members".into());
    }
    let parameters = class.type_parameters();
    let declared: Vec<&str> = parameters.iter().map(|p| f.slice(*p)).collect();
    let used: Vec<&str> = parameters.iter().filter_map(|p| p.name()).map(|n| n.text()).collect();
    let list = |l: &[&str]| if l.is_empty() { String::new() } else { format!("<{}>", l.join(", ")) };
    let export = if class.modifier_flags().intersects(ModifierFlags::Export) { "export " } else { "" };
    let body: String = lines.iter().map(|l| format!("{indent}{}{l}{}\n", f.unit, f.semi)).collect();
    let at = above(f, class);
    let mut edits = vec![Edit { at: at..at, text: format!("{indent}{export}interface {name}{} {{\n{body}{indent}}}\n\n", list(&declared)) }];
    let implements = format!("{name}{}", list(&used));
    let heritage = class.as_class_declaration().heritage_clauses().map_or(&[][..], |l| l.nodes());
    let clause = heritage.iter().copied().find(|h| h.as_heritage_clause().token == Kind::ImplementsKeyword);
    edits.push(match clause.or(heritage.last().copied()) {
        Some(h) => Edit { at: f.end(h)..f.end(h), text: if clause.is_some() { format!(", {implements}") } else { format!(" implements {implements}") } },
        None => {
            let end = match parameters.last() {
                Some(p) => f.end(*p) + f.text[f.end(*p)..].find('>').map_or(0, |i| i + 1),
                None => f.end(n),
            };
            Edit { at: end..end, text: format!(" implements {implements}") }
        }
    });
    edits.extend(import_edit(f, &imports));
    Ok(edits)
}

/// A method without its body and without what only an implementation has.
fn method(f: &mut File, m: P<Node>, key: &str, optional: &str, class: P<Node>, imports: &mut Vec<(String, String)>) -> Result<String, Refusal> {
    let mut parameters = Vec::new();
    for &p in m.parameters() {
        let d = p.as_parameter_declaration();
        let name = p.name().ok_or("a parameter has no name")?;
        let rest = if d.dot_dot_dot_token().is_some() { "..." } else { "" };
        let may_miss = p.initializer().is_some() || f.text[f.end(name)..].starts_with('?');
        // Something can only be left out when all that follow can.
        let after = m.parameters().iter().skip_while(|o| **o != p).skip(1).all(|o| o.initializer().is_some() || o.name().is_some_and(|n| f.text[f.end(n)..].starts_with('?')) || o.as_parameter_declaration().dot_dot_dot_token().is_some());
        let plain = if name.kind() == Kind::Identifier { f.slice(name).to_owned() } else { format!("arg{}", parameters.len()) };
        let t = match p.type_node() {
            Some(t) => f.slice(t).to_owned(),
            None => {
                let t = f.checker.get_type_at_location(name);
                let t = f.checker.get_widened_literal_type_exported(t);
                let (text, _) = type_text(f, t, class, m).ok_or_else(|| format!("the type of `{plain}` can't be written here"))?;
                shorten(f, text, class, imports)
            }
        };
        parameters.push(if may_miss && after { format!("{rest}{plain}?: {t}") } else if may_miss { format!("{plain}: {t} | undefined") } else { format!("{rest}{plain}: {t}") });
    }
    let result = match m.type_node() {
        Some(t) => f.slice(t).to_owned(),
        None => {
            let signature = f.checker.get_signature_from_declaration_exported(m);
            let t = f.checker.get_return_type_of_signature_exported(signature);
            let (text, _) = type_text(f, t, class, m).ok_or_else(|| format!("the return type of `{key}` can't be written here"))?;
            shorten(f, text, class, imports)
        }
    };
    let own: Vec<&str> = m.type_parameters().iter().map(|p| f.slice(*p)).collect();
    let own = if own.is_empty() { String::new() } else { format!("<{}>", own.join(", ")) };
    Ok(format!("{key}{optional}{own}({}): {result}", parameters.join(", ")))
}
