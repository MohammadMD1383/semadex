//! More quick fixes of TypeScript 6 that TypeScript 7 does not have: mistakes in how something is
//! written, missing `await`s and types, and names that another file keeps to itself.

use super::extract::import_edit;
use super::fixes::{Found, add_override, at, insert, make_async, type_only, value_at, wide, written};
use super::rewrite::method_to_arrow;
use super::{Edit, File, bytes, offset, scope};
use serde_json::Value;
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node};
use tsrs_checker::{Type, TypeFlags};
use tsrs_core::P;

/// `super.a` as `this.a`: only methods are there through `super`.
fn from_this(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let access = ast::find_ancestor(n, |n| matches!(n.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression))?;
    let of = access.expression().filter(|e| e.kind() == Kind::SuperKeyword)?;
    Some(vec![Edit { at: f.start(of)..f.end(of), text: "this".into() }])
}

/// The repairs for an error, by its code.
pub fn of(f: &mut File, code: i64, message: &str, n: P<Node>, range: &Range<usize>) -> Found {
    let one = |title: &str, edits: Option<Vec<Edit>>| -> Found { edits.map(|e| (title.to_owned(), e)).into_iter().collect() };
    let hint = message.rsplit_once("Did you mean").and_then(|(_, h)| h.split_once('\'')).and_then(|(_, h)| h.rsplit_once('\'')).map(|(h, _)| h).filter(|h| !h.contains("..."));
    let replaced = |text: &str| Some(vec![Edit { at: range.clone(), text: text.into() }]);
    match code {
        1375 | 1431 | 2853 => one("Make the file a module (`export {}`)", Some(vec![as_module(f)])),
        2340 | 2855 => one("Read it from `this`", from_this(f, n)),
        2610 => one("Convert to getter and setter", property(n).and_then(|p| super::rewrite::accessors(f, p).ok())),
        2612 => one("Add `declare`", property(n).map(|p| vec![insert(f.start(p), "declare ")])),
        1329 => one("Call the decorator", decorator(n).map(|e| vec![insert(f.end(e), "()")])),
        1497 => one("Put the decorator in parentheses", decorator(n).map(|e| vec![insert(f.start(e), "("), insert(f.end(e), ")")])),
        1541 | 1542 => one("Say that it is an ECMAScript module", resolution_mode(f, n)),
        17019 | 17020 | 2690 if hint.is_some() => one(&format!("Write `{}`", hint.unwrap_or("")), hint.and_then(replaced)),
        7051 if hint.is_some() => one(&format!("Write `{}`", hint.unwrap_or("")), hint.and_then(replaced)),
        8020 if &f.text[range.clone()] == "*" => one("Write `any`", replaced("any")),
        2713 => one("Read the type with `[\"..\"]`", indexed(f, n)),
        1337 => one("Make it a mapped type", mapped(f, n)),
        2344 => constraint(f, message, n),
        4115 => one("Add `override`", add_override(f, n)),
        2683 => one("Convert to arrow function, which has the `this` around it", with_outer_this(f, n)),
        5086 | 5087 => one("Put the mark at the name", tuple_member(f, n)),
        2355 => one("Return the last value", function_around(n).and_then(|a| last_returned(f, a))),
        2348 => one("Add `new`", ast::find_ancestor(n, |n| n.kind() == Kind::CallExpression).map(|c| vec![insert(f.start(c), "new ")])),
        2554 => parameter(f, n, message),
        2794 => one("Say that the promise gives nothing (`Promise<void>`)", void_promise(f, n)),
        17009 => one("Call `super()` first", super_first(f, n)),
        2845 => one("Use `Number.isNaN`", nan(f, n)),
        1312 => one("Write `:`", colon(f, range)),
        2689 => one("Change `extends` to `implements`", as_implemented(f, n, Kind::ExtendsKeyword)),
        2720 => one("Change `implements` to `extends`", as_implemented(f, n, Kind::ImplementsKeyword)),
        1451 => one("Add `this.`", ast::find_ancestor(n, ast::is_class_like).filter(|_| f.text[range.start..].starts_with('#')).map(|_| vec![insert(range.start, "this.")])),
        1381 | 1382 => one("Write it as a string", replaced(&format!("{{\"{}\"}}", &f.text[range.clone()]))),
        8024 => comment_parameter(f, range),
        1272 => one("Import it as a type", imported(f, n).and_then(|i| type_only(f, i))),
        6205 => one("Remove the type parameters", f.text[range.clone()].starts_with('<').then(|| vec![Edit { at: range.clone(), text: String::new() }])),
        1340 => one("Add `typeof`", ast::find_ancestor(n, |n| n.kind() == Kind::ImportType).map(|i| vec![insert(f.start(i), "typeof ")])),
        2657 => one("Put the elements in a fragment (`<>..</>`)", fragment(f, n)),
        6234 => one("Leave out the `()`", without_call(f, n)),
        1363 => one("Write two imports", two_imports(f, n)),
        1005 if message.starts_with("','") => one("Write `,`", comma(f, range)),
        2304 | 2552 | 18004 => assigned(f, n),
        7005 | 7008 | 7034 => one_or_none(typed_by_values(f, n)),
        7019 => super::fixes::as_called(f, n),
        2412 => one("Let the property be `undefined` too", undefined_too(f, n)),
        2349 | 2351 if namespace(f, n).is_some() => one("Import what the module exports by default", namespace(f, n).map(|i| default_import(f, i))),
        2322 | 2339 | 2345 | 2349 | 2351 | 2356 | 2362 | 2363 | 2365 | 2367 | 2461 | 2488 | 2495 | 2549 | 2736 | 2802 => {
            let mut out = one("Add `await`", awaited(f, code, n, range));
            if out.is_empty() && code == 2322 {
                out = one("Make the function async", as_promise(f, message, n, range));
            }
            if out.is_empty() && message.contains("'void' is not assignable") {
                let function = value_at(f, n, range).or(Some(n)).filter(|v| ast::is_function_like(*v));
                out = one("Return the last value", function.and_then(|a| last_returned(f, a)));
            }
            out
        }
        _ => Vec::new(),
    }
}

fn one_or_none(found: Option<(String, Vec<Edit>)>) -> Found {
    found.into_iter().collect()
}

fn as_module(f: &File) -> Edit {
    let end = f.text.trim_end().len();
    let gap = if end == 0 { "" } else { "\n\n" };
    Edit { at: end..f.text.len(), text: format!("{gap}export {{}}{}\n", f.semi) }
}

fn property(n: P<Node>) -> Option<P<Node>> {
    ast::find_ancestor(n, |n| n.kind() == Kind::PropertyDeclaration)
}

fn decorator(n: P<Node>) -> Option<P<Node>> {
    ast::find_ancestor(n, |n| n.kind() == Kind::Decorator)?.expression()
}

fn function_around(n: P<Node>) -> Option<P<Node>> {
    ast::find_ancestor(n, ast::is_function_like)
}

fn resolution_mode(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let import = ast::find_ancestor(n, |n| matches!(n.kind(), Kind::ImportType | Kind::ImportDeclaration | Kind::ExportDeclaration))?;
    let n = ast::find_ancestor(n, |n| n.kind() == Kind::StringLiteral)?;
    let with = "with";
    let text = if import.kind() == Kind::ImportType { format!(", {{ {with}: {{ \"resolution-mode\": \"import\" }} }}") } else { format!(" {with} {{ \"resolution-mode\": \"import\" }}") };
    Some(vec![insert(f.end(n), text)])
}

// Types

/// `A.b.c` as `A["b"]["c"]`.
fn indexed(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let mut whole = ast::find_ancestor(n, |n| n.kind() == Kind::QualifiedName)?;
    while let Some(p) = whole.parent().filter(|p| p.kind() == Kind::QualifiedName) {
        whole = p;
    }
    let mut parts = f.slice(whole).split('.').map(str::trim);
    let first = parts.next()?;
    let rest: String = parts.map(|p| format!("[\"{p}\"]")).collect();
    Some(vec![Edit { at: f.start(whole)..f.end(whole), text: format!("{first}{rest}") }])
}

/// `{ [k: K]: V }` as `{ [k in K]: V }`.
fn mapped(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let signature = ast::find_ancestor(n, |n| n.kind() == Kind::IndexSignature)?;
    let alone = signature.parent().filter(|p| p.kind() == Kind::TypeLiteral && p.members().len() == 1);
    let [p] = alone.and(Some(signature.parameters()))? else { return None };
    Some(vec![Edit { at: f.end(p.name()?)..f.start(p.type_node()?), text: " in ".into() }])
}

/// `T extends X`, where a type wants an `X` and gets a `T`.
fn constraint(f: &mut File, message: &str, n: P<Node>) -> Found {
    let find = |f: &mut File| {
        let wanted = message.split_once("the constraint '")?.1.split_once("'.")?.0;
        let name = ast::find_ancestor(n, |n| n.kind() == Kind::TypeReference)?.as_type_reference_node().type_name;
        let symbol = f.checker.get_symbol_at_location_exported(name)?;
        let d = scope::declarations(f, symbol).next().filter(|d| d.kind() == Kind::TypeParameter && d.as_type_parameter_declaration().constraint().is_none())?;
        let known = wanted.split(|c: char| !crate::text::is_name_char(c)).filter(|w| w.starts_with(char::is_uppercase)).all(|w| f.name_is_known(w, d));
        if wanted.contains("...") || !known {
            return None;
        }
        Some((format!("Let `{}` extend `{wanted}`", name.text()), vec![insert(f.end(d.name()?), format!(" extends {wanted}"))]))
    };
    one_or_none(find(f))
}

/// `[a: string?, b: ...string[]]` with the marks where they belong.
fn tuple_member(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let m = ast::find_ancestor(n, |n| n.kind() == Kind::NamedTupleMember)?;
    let (name, t) = (m.name()?, m.type_node()?);
    let mut text = f.slice(t);
    let (mut before, mut after) = ("", "");
    if let Some(rest) = text.strip_prefix("...") {
        (text, before) = (rest.trim_start(), "...");
    }
    if let Some(rest) = text.strip_suffix('?') {
        (text, after) = (rest.trim_end(), "?");
    }
    Some(vec![Edit { at: f.start(m)..f.end(m), text: format!("{before}{}{after}: {text}", f.slice(name)) }])
}

/// `x: any` that nobody wrote, from the values it gets.
fn typed_by_values(f: &mut File, n: P<Node>) -> Option<(String, Vec<Edit>)> {
    let name = ast::find_ancestor(n, |n| n.kind() == Kind::Identifier)?;
    let symbol = f.checker.get_symbol_at_location_exported(name)?;
    let d = scope::declarations(f, symbol).next().filter(|d| matches!(d.kind(), Kind::VariableDeclaration | Kind::PropertyDeclaration) && d.type_node().is_none() && d.initializer().is_none())?;
    let named = d.name().filter(|n| n.kind() == Kind::Identifier && !f.js)?;
    let mut types: Vec<P<Type>> = Vec::new();
    for u in f.checker.get_references_to_symbol_in_file(f.file, symbol) {
        let target = u.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(u)).unwrap_or(u);
        if !ast::is_write_access(u) || u == named {
            continue;
        }
        let set = target.parent().filter(|p| p.kind() == Kind::BinaryExpression && p.as_binary_expression().left == target && p.as_binary_expression().operator_token.kind() == Kind::EqualsToken)?;
        let t = f.checker.get_type_at_location(set.as_binary_expression().right.get());
        let t = wide(f, t);
        if t.flags().intersects(TypeFlags::Any | TypeFlags::Never) {
            return None;
        }
        if !types.contains(&t) {
            types.push(t);
        }
    }
    if types.is_empty() {
        return None;
    }
    let mut imports = Vec::new();
    let t = f.checker.get_union_type_exported(&types);
    let text = written(f, t, d, &mut imports)?;
    let at = d.as_postfix().unwrap_or_else(|| f.end(named));
    let mut edits = vec![insert(at, format!(": {text}"))];
    edits.extend(import_edit(f, &imports));
    Some((format!("Give `{}` the type `{text}`, as its values here have", named.text()), edits))
}

trait Postfix {
    fn as_postfix(&self) -> Option<usize>;
}

impl Postfix for P<Node> {
    /// The end of the `!` or `?` behind the name of a property.
    fn as_postfix(&self) -> Option<usize> {
        if self.kind() != Kind::PropertyDeclaration {
            return None;
        }
        self.as_property_declaration().postfix_token().map(|t| offset(t.end()))
    }
}

/// `a?: string` as `a?: string | undefined`, for a value that is `undefined`.
fn undefined_too(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let access = ast::find_ancestor(n, |n| n.kind() == Kind::PropertyAccessExpression)?;
    let symbol = f.checker.get_symbol_at_location_exported(access.name()?)?;
    let t = scope::declarations(f, symbol).next().filter(|d| matches!(d.kind(), Kind::PropertyDeclaration | Kind::PropertySignature))?.type_node()?;
    let loose = matches!(t.kind(), Kind::FunctionType | Kind::ConstructorType | Kind::ConditionalType | Kind::InferType);
    Some(if loose { vec![insert(f.start(t), "("), insert(f.end(t), ") | undefined")] } else { vec![insert(f.end(t), " | undefined")] })
}

// Functions

/// `async` for a function that has to give a promise and gives something else.
fn as_promise(f: &mut File, message: &str, n: P<Node>, range: &Range<usize>) -> Option<Vec<Edit>> {
    let value = value_at(f, n, range).unwrap_or(n);
    let mut lines = message.lines();
    let to_promise = |l: &str| l.contains("to type 'Promise<");
    if let Some(function) = ast::find_ancestor(value, |v| f.start(v) == range.start && f.end(v) == range.end && ast::is_function_like(v)).or(Some(value).filter(|v| ast::is_function_like(*v))) {
        return lines.nth(1).is_some_and(to_promise).then(|| make_async(f, function.body()?)).flatten();
    }
    let given = |v: P<Node>| v.parent().is_some_and(|p| p.kind() == Kind::ReturnStatement || p.kind() == Kind::ArrowFunction && p.body() == Some(v));
    let given = ast::find_ancestor(value, |v| given(v) || ast::is_statement(v) || ast::is_function_like(v)).is_some_and(|v| given(v) && f.start(v) == f.start(value));
    (given && lines.next().is_some_and(to_promise)).then(|| make_async(f, n)).flatten()
}

/// Adds the parameter that a call has a value for.
fn parameter(f: &mut File, n: P<Node>, message: &str) -> Found {
    let find = |f: &mut File| {
        let (expected, got) = message.strip_prefix("Expected ")?.split_once(" arguments, but got ")?;
        let (expected, got): (usize, usize) = (expected.parse().ok()?, got.trim_end_matches('.').parse().ok()?);
        let call = ast::find_ancestor(n, |n| matches!(n.kind(), Kind::CallExpression | Kind::NewExpression))?;
        let arguments = call.arguments();
        if got != expected + 1 || arguments.len() != got || arguments.iter().any(|a| a.kind() == Kind::SpreadElement) {
            return None;
        }
        let d = f.checker.get_resolved_signature_exported(call).declaration()?;
        let same_file = ast::get_source_file_of_node(d).is_some_and(|s| s == f.file);
        if !same_file || d.body().is_none() || super::project::own_parameters(d).len() != expected || d.kind() == Kind::ArrowFunction && !f.slice(d).trim_start_matches("async").trim_start().starts_with(['(', '<']) {
            return None;
        }
        let a = arguments[expected];
        let taken = |f: &mut File, name: &str| d.parameters().iter().any(|p| f.slice(*p).starts_with(name)) || d.body().is_some_and(|b| f.name_is_known(name, b) && f.slice(b).contains(name));
        let name = if a.kind() == Kind::Identifier && a.text() != "undefined" && !taken(f, a.text()) { a.text().to_owned() } else { format!("arg{expected}") };
        // Other calls go on without it.
        let named = d.name().or_else(|| ast::walk_up_parenthesized_expressions(d.parent()).filter(|v| v.kind() == Kind::VariableDeclaration).and_then(|v| v.name()));
        let symbol = named.and_then(|n| f.checker.get_symbol_at_location_exported(n));
        let uses = symbol.map_or(2, |s| f.checker.get_references_to_symbol_in_file(f.file, s).into_iter().filter(|u| super::project::call_of(*u).is_some()).count());
        if d.parameters().last().is_some_and(|p| f.slice(*p).starts_with("...")) {
            return None;
        }
        let shown = d.modifier_flags().intersects(ModifierFlags::Export) || !matches!(d.kind(), Kind::FunctionDeclaration | Kind::ArrowFunction | Kind::FunctionExpression) || symbol.is_none_or(|s| ast::is_external_module(f.file) && s.export_symbol().is_some());
        let optional = if uses > 1 || shown { "?" } else { "" };
        let mut imports = Vec::new();
        let text = if f.js {
            name.clone()
        } else {
            let t = f.checker.get_type_at_location(a);
            let t = wide(f, t);
            format!("{name}{optional}: {}", written(f, t, d, &mut imports)?)
        };
        let edit = match d.parameters().last() {
            Some(p) => insert(f.end(*p), format!(", {text}")),
            None => {
                let from = d.name().map_or(f.start(d), |n| f.end(n));
                insert(from + f.text[from..].find('(')? + 1, text.clone())
            }
        };
        let edits = [edit].into_iter().chain(import_edit(f, &imports)).collect();
        Some((format!("Add the parameter `{text}`"), edits))
    };
    one_or_none(find(f))
}

fn last_returned(f: &mut File, function: P<Node>) -> Option<Vec<Edit>> {
    if ast::is_function_like(function) && matches!(function.kind(), Kind::MethodSignature | Kind::FunctionType) {
        return None;
    }
    let last = function.body().filter(|b| b.kind() == Kind::Block)?.statements().last().copied().filter(|s| s.kind() == Kind::ExpressionStatement)?;
    let value = last.expression()?;
    let t = f.checker.get_type_at_location(value);
    let assigns = value.kind() == Kind::BinaryExpression && ast::is_assignment_operator(value.as_binary_expression().operator_token.kind());
    (!assigns && !t.flags().intersects(TypeFlags::Void | TypeFlags::Undefined | TypeFlags::Never)).then(|| vec![insert(f.start(last), "return ")])
}

/// `this` in a function that a method hands on.
fn with_outer_this(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let function = ast::find_ancestor(n, |n| ast::is_function_like(n) && n.kind() != Kind::ArrowFunction).filter(|a| a.kind() == Kind::FunctionExpression)?;
    let mut outer = function.parent()?;
    while !matches!(outer.kind(), Kind::FunctionDeclaration | Kind::FunctionExpression | Kind::SourceFile) {
        if ast::is_class_element(outer) {
            let plain = function.parent().is_some_and(|p| matches!(p.kind(), Kind::CallExpression | Kind::NewExpression | Kind::PropertyAssignment | Kind::VariableDeclaration | Kind::ReturnStatement) && p.name() != Some(function));
            let called = function.parent().is_some_and(|p| p.kind() == Kind::CallExpression && p.expression() == Some(function));
            let text = method_to_arrow(f, function).ok().filter(|_| plain && !called)?;
            return Some(vec![Edit { at: f.start(function)..f.end(function), text }]);
        }
        outer = outer.parent()?;
    }
    None
}

fn void_promise(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let new = ast::find_ancestor(n, |n| n.kind() == Kind::NewExpression && n.expression().is_some_and(|e| e.kind() == Kind::Identifier && e.text() == "Promise"))?;
    let name = new.expression()?;
    let end = f.end(name);
    let open = f.text[end..f.end(new)].find('(')?;
    Some(vec![Edit { at: end..end + open, text: "<void>".into() }])
}

fn super_first(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let body = ast::find_ancestor(n, |n| n.kind() == Kind::Constructor)?.body()?;
    let is_super = |s: &P<Node>| s.kind() == Kind::ExpressionStatement && s.expression().is_some_and(|e| e.kind() == Kind::CallExpression && e.expression().is_some_and(|e| e.kind() == Kind::SuperKeyword));
    let call = body.statements().iter().copied().find(is_super)?;
    let first = body.statements().iter().copied().find(|s| s.kind() != Kind::ExpressionStatement || s.expression().is_none_or(|e| e.kind() != Kind::StringLiteral))?;
    let mut free = true;
    let mut names = Vec::new();
    scope::walk(call, &mut |n| {
        free &= n.kind() != Kind::ThisKeyword;
        if n.kind() == Kind::Identifier {
            names.push(n);
        }
        true
    });
    for n in names {
        let symbol = f.checker.get_symbol_at_location_exported(n);
        // What the constructor declares before the call.
        let own = symbol.is_some_and(|s| scope::declarations(f, s).any(|d| f.start(d) >= f.start(body) && f.start(d) < f.start(call)));
        free &= !own;
    }
    if !free || first == call {
        return None;
    }
    let start = f.line_start(f.start(call));
    let alone = f.text[start..f.start(call)].trim().is_empty();
    let next = f.text[f.end(call)..].find('\n').map_or(f.end(call), |i| f.end(call) + i + 1);
    let gone = if alone && f.text[f.end(call)..next].trim().is_empty() { start..next } else { f.start(call)..f.end(call) };
    Some(vec![insert(f.start(first), format!("{}\n{}", f.slice(call), f.indent(f.start(first)))), Edit { at: gone, text: String::new() }])
}

// Values

fn promise(f: &mut File, n: P<Node>) -> bool {
    let t = f.checker.get_type_at_location(n);
    !t.flags().intersects(TypeFlags::Any) && f.checker.get_promised_type_of_promise(t).is_some()
}

/// `await` for the promise that something else stands instead of.
fn awaited(f: &mut File, code: i64, n: P<Node>, range: &Range<usize>) -> Option<Vec<Edit>> {
    if !super::fixes::in_async(n) || ast::get_containing_function(n).is_none() && !ast::is_external_module(f.file) {
        return None;
    }
    let whole = |f: &File, mut n: P<Node>| {
        while let Some(p) = n.parent().filter(|p| f.start(*p) >= range.start && f.end(*p) <= range.end) {
            n = p;
        }
        n
    };
    let mut found = Vec::new();
    match code {
        2339 | 2549 => found.extend(n.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(n)).and_then(|p| p.expression())),
        2349 | 2351 => found.push(whole(f, n)),
        2365 | 2367 | 2362 | 2363 | 2356 => match whole(f, n) {
            b if b.kind() == Kind::BinaryExpression => found.extend([b.as_binary_expression().left, b.as_binary_expression().right.get()]),
            other => found.push(other),
        },
        _ => {
            let value = value_at(f, n, range).unwrap_or_else(|| whole(f, n));
            // Its own type has to fit once it is there.
            let target = f.checker.get_contextual_type_exported(value, tsrs_checker::ContextFlags::None);
            let t = f.checker.get_type_at_location(value);
            if let (Some(target), Some(t)) = (target, f.checker.get_promised_type_of_promise(t))
                && !f.checker.is_type_assignable_to_exported(t, target)
            {
                return None;
            }
            found.push(value);
        }
    }
    let mut edits = Vec::new();
    for e in found {
        if !ast::is_expression_node(e) || e.kind() == Kind::AwaitExpression || !promise(f, e) {
            continue;
        }
        let tight = matches!(e.kind(), Kind::Identifier | Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression | Kind::NewExpression | Kind::ParenthesizedExpression | Kind::ThisKeyword);
        let under = e.parent().is_some_and(|p| matches!(p.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression | Kind::NewExpression) && p.expression() == Some(e));
        let (mut before, mut after) = (String::from("await "), String::new());
        if !tight {
            before.push('(');
            after.push(')');
        }
        if under {
            before.insert(0, '(');
            after.push(')');
            // `(` would go on with the line before.
            let begins = f.text[..f.start(e)].trim_end_matches([' ', '\t']).ends_with('\n');
            if begins && f.semi.is_empty() {
                before.insert(0, ';');
            }
        }
        edits.push(insert(f.start(e), before));
        if !after.is_empty() {
            edits.push(insert(f.end(e), after));
        }
    }
    (!edits.is_empty()).then_some(edits)
}

fn nan(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let b = ast::find_ancestor(n, |n| n.kind() == Kind::BinaryExpression)?;
    let (left, right) = (b.as_binary_expression().left, b.as_binary_expression().right.get());
    let is_nan = |n: P<Node>| matches!(f.slice(n), "NaN" | "Number.NaN");
    let value = if is_nan(right) { left } else { is_nan(left).then_some(right)? };
    let not = matches!(b.as_binary_expression().operator_token.kind(), Kind::ExclamationEqualsToken | Kind::ExclamationEqualsEqualsToken);
    Some(vec![Edit { at: f.start(b)..f.end(b), text: format!("{}Number.isNaN({})", if not { "!" } else { "" }, f.slice(ast::skip_parentheses(value))) }])
}

fn colon(f: &File, range: &Range<usize>) -> Option<Vec<Edit>> {
    let at = range.start + f.text[range.start..].find('=')?;
    let before = f.text[..at].trim_end().len();
    f.text[range.start..at].chars().all(|c| c != '\n').then(|| vec![Edit { at: before..at + 1, text: ":".into() }])
}

fn comma(f: &File, range: &Range<usize>) -> Option<Vec<Edit>> {
    let before = f.text[..range.start].trim_end().len();
    // `f(a type T = ..`: it is the end of the call that is missing.
    let word = f.text[..before].rsplit(|c| !crate::text::is_name_char(c)).next();
    if !f.text[before..range.start].contains('\n') && matches!(word, Some("type" | "interface" | "namespace" | "module" | "declare" | "abstract" | "async" | "enum" | "class")) {
        return None;
    }
    let edit = if &f.text[range.clone()] == ";" { Edit { at: range.clone(), text: ",".into() } } else { insert(before, ",") };
    // Something else can be wrong. Then there are other errors at this place.
    let path = std::path::Path::new(f.file.file_name());
    let mut text = f.text.to_owned();
    text.replace_range(edit.at.clone(), ",");
    let (old, new) = (crate::syntax::errors(path, f.text), crate::syntax::errors(path, &text));
    let place = |e: &Value| bytes(&text, &e["range"]).start;
    let next = range.end + f.text[range.end..].find('\n').unwrap_or(0);
    (new.len() < old.len() && new.iter().all(|e| place(e) > next)).then(|| vec![edit])
}

fn without_call(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let call = ast::find_ancestor(n, |n| n.kind() == Kind::CallExpression).filter(|c| c.arguments().is_empty())?;
    Some(vec![Edit { at: f.end(call.expression()?)..f.end(call), text: String::new() }])
}

fn fragment(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let element = |n: P<Node>| matches!(n.kind(), Kind::JsxElement | Kind::JsxSelfClosingElement | Kind::JsxFragment | Kind::JsxOpeningElement | Kind::JsxOpeningFragment);
    let mut whole = ast::find_ancestor(n, |n| n.kind() == Kind::BinaryExpression)?;
    while let Some(p) = whole.parent().filter(|p| p.kind() == Kind::BinaryExpression) {
        whole = p;
    }
    let mut left = whole;
    // The parser puts a comma that is not there between the elements.
    while left.kind() == Kind::BinaryExpression {
        let b = left.as_binary_expression();
        if b.operator_token.pos() != b.operator_token.end() || !element(b.right.get()) {
            return None;
        }
        left = b.left;
    }
    let (start, end) = (f.start(whole), f.end(whole));
    let one_line = f.line(start) == f.line(end);
    if !element(left) {
        return None;
    }
    if one_line {
        return Some(vec![insert(start, "<>"), insert(end, "</>")]);
    }
    let indent = f.indent(start);
    let inner = f.text[start..end].replace('\n', &format!("\n{}", f.unit));
    Some(vec![Edit { at: start..end, text: format!("<>\n{indent}{}{inner}\n{indent}</>", f.unit) }])
}

/// `const` or `let` for a name that nothing declares.
fn assigned(f: &mut File, n: P<Node>) -> Found {
    let find = || {
        let p = n.parent().filter(|_| n.kind() == Kind::Identifier)?;
        let name = n.text();
        if matches!(p.kind(), Kind::ForOfStatement | Kind::ForInStatement) && p.initializer() == Some(n) {
            return Some(("const", f.start(n)));
        }
        let set = |p: P<Node>| p.kind() == Kind::BinaryExpression && p.as_binary_expression().operator_token.kind() == Kind::EqualsToken;
        let statement = p.parent().filter(|s| set(p) && p.as_binary_expression().left == n && matches!(s.kind(), Kind::ExpressionStatement | Kind::ForStatement))?;
        if statement.kind() == Kind::ForStatement {
            return (statement.initializer() == Some(p)).then(|| ("let", f.start(n)));
        }
        let (mut writes, mut before) = (0, false);
        let block = statement.parent()?;
        let mut outside = false;
        scope::walk(f.file.as_node(), &mut |u| {
            // It is a type whose keyword has a slip in it.
            outside |= u.kind() == Kind::TypeReference && f.slice(u.as_type_reference_node().type_name) == name;
            if u.kind() == Kind::Identifier && u.text() == name && u != n && !u.parent().is_some_and(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(u)) {
                before |= f.start(u) < f.start(n);
                outside |= !(f.start(block) <= f.start(u) && f.end(u) <= f.end(block));
                writes += usize::from(ast::is_write_access(u));
            }
            true
        });
        (!before && !outside).then_some((if writes == 0 { "const" } else { "let" }, f.start(n)))
    };
    one_or_none(find().map(|(word, at)| (format!("Declare `{}` with `{word}`", n.text()), vec![insert(at, format!("{word} "))])))
}

// Classes

/// Moves a name from one list of what a class builds on to the other.
fn as_implemented(f: &File, n: P<Node>, from: Kind) -> Option<Vec<Edit>> {
    let class = ast::find_ancestor(n, ast::is_class_like)?;
    let list = |k: Kind| ast::get_heritage_elements(class, k);
    let (word, other, to) = if from == Kind::ExtendsKeyword { ("extends", "implements", Kind::ImplementsKeyword) } else { ("implements", "extends", Kind::ExtendsKeyword) };
    let all = list(from);
    let wrong = all.iter().copied().find(|e| f.start(*e) <= f.start(n) && f.end(*e) >= f.end(n)).or((all.len() == 1).then_some(*all.first()?))?;
    let keyword = f.text[..f.start(*all.first()?)].rfind(word)?;
    let there = list(to);
    if from == Kind::ImplementsKeyword {
        if !there.is_empty() || all.len() > 1 {
            return None;
        }
        return Some(vec![Edit { at: keyword..keyword + word.len(), text: other.into() }]);
    }
    match there.first() {
        None => Some(vec![Edit { at: keyword..keyword + word.len(), text: other.into() }]),
        Some(first) => {
            let next = keyword + f.text[keyword..].find("implements")?;
            Some(vec![Edit { at: keyword..next, text: String::new() }, insert(f.start(*first), format!("{}, ", f.slice(wrong)))])
        }
    }
}

// Comments

/// `@param` for a parameter that does not exist.
fn comment_parameter(f: &File, range: &Range<usize>) -> Found {
    let find = || {
        let name = &f.text[range.clone()];
        let start = f.text[..range.start].rfind("/**")?;
        let end = range.end + f.text[range.end..].find("*/")? + 2;
        let after = end + f.text[end..].len() - f.text[end..].trim_start().len();
        let mut n = at(f, &(after..after + 1))?;
        while let Some(p) = n.parent().filter(|p| f.start(*p) == after && p.kind() != Kind::SourceFile) {
            n = p;
        }
        let mut function = None;
        scope::walk(n, &mut |n| {
            if function.is_none() && ast::is_function_like(n) {
                function = Some(n);
            }
            function.is_none()
        });
        let names: Vec<&str> = function?.parameters().iter().filter_map(|p| p.name()).filter(|n| n.kind() == Kind::Identifier).map(|n| n.text()).collect();
        let told = |name: &&&str| {
            f.text[start..end].split("@param").skip(1).any(|t| {
                let line = t.lines().next().unwrap_or("");
                let line = line.rfind('}').map_or(line, |i| &line[i + 1..]);
                line.trim_start().trim_start_matches('[').split(|c: char| !crate::text::is_name_char(c)).next() == Some(**name)
            })
        };
        let left: Vec<&&str> = names.iter().filter(|n| !told(n)).collect();
        if let [only] = left[..] {
            return Some((format!("Rename `{name}` to `{only}`"), vec![Edit { at: range.clone(), text: (*only).to_string() }]));
        }
        // The tag goes, with the lines that belong to it.
        let tag = f.line_start(range.start);
        let rest = &f.text[tag..end];
        if !left.is_empty() || !rest.trim_start_matches([' ', '\t', '*']).starts_with("@param") {
            return None;
        }
        let mut stop = tag;
        for (i, line) in rest.split_inclusive('\n').enumerate() {
            let words = line.trim_start().trim_start_matches('*').trim_start();
            if i > 0 && (words.starts_with('@') || words.starts_with('/') || line.contains("*/")) {
                break;
            }
            stop += line.len();
        }
        (stop < end).then(|| (format!("Remove the comment for `{name}`"), vec![Edit { at: tag..stop, text: String::new() }]))
    };
    one_or_none(find())
}

// Imports

/// The import that declares a name.
fn imported(f: &mut File, n: P<Node>) -> Option<P<Node>> {
    let symbol = f.checker.get_symbol_at_location_exported(n)?;
    scope::declarations(f, symbol).find(|d| matches!(d.kind(), Kind::ImportSpecifier | Kind::ImportClause))
}

/// `import * as a`, when `n` calls `a`.
fn namespace(f: &mut File, n: P<Node>) -> Option<P<Node>> {
    let name = Some(n).filter(|n| n.kind() == Kind::Identifier).or_else(|| n.kind().eq(&Kind::CallExpression).then(|| n.expression()).flatten()).filter(|n| n.kind() == Kind::Identifier)?;
    let symbol = f.checker.get_symbol_at_location_exported(name)?;
    scope::declarations(f, symbol).find(|d| d.kind() == Kind::NamespaceImport)
}

fn default_import(f: &File, import: P<Node>) -> Vec<Edit> {
    vec![Edit { at: f.start(import)..f.end(import), text: import.name().map_or("", |n| n.text()).into() }]
}

/// `import type A, { b }`, which is not allowed.
fn two_imports(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let i = ast::find_ancestor(n, |n| n.kind() == Kind::ImportDeclaration)?;
    let clause = i.as_import_declaration().import_clause()?;
    let bindings = clause.as_import_clause().named_bindings?;
    let from = f.slice(i.module_specifier()?);
    let text = format!("import type {} from {from}{}\nimport type {} from {from}{}", f.slice(clause.name()?), f.semi, f.slice(bindings), f.semi);
    Some(vec![Edit { at: f.start(i)..f.end(i), text }])
}

/// A change in another file: its path, its text and the edits.
pub type Elsewhere = (String, &'static str, Vec<Edit>);

/// Exports what another file of the project keeps to itself.
pub fn exported(f: &mut File, message: &str, n: P<Node>) -> Option<(String, Elsewhere)> {
    let name = message.split_once("' declares '").or_else(|| message.split_once("\" declares '")).or_else(|| message.split_once("declares '"))?.1.split_once('\'')?.0;
    let import = ast::find_ancestor(n, |n| matches!(n.kind(), Kind::ImportDeclaration | Kind::ExportDeclaration))?;
    let module = f.checker.get_symbol_at_location_exported(import.module_specifier()?)?;
    let source = module.declarations().iter().copied().find(|d| d.kind() == Kind::SourceFile)?;
    let own = ast::get_source_file_of_node(source)?;
    let file = source.as_source_file();
    if file.is_declaration_file() || file.file_name().contains("/node_modules/") {
        return None;
    }
    let text = file.text();
    let declares = |s: &P<Node>| match s.kind() {
        Kind::FunctionDeclaration | Kind::ClassDeclaration | Kind::InterfaceDeclaration | Kind::TypeAliasDeclaration | Kind::EnumDeclaration => s.name().is_some_and(|n| n.text() == name),
        _ => false,
    };
    let start = |s: P<Node>| tsrs_astnav::get_start_of_node(s, own, false) as usize;
    let all: Vec<P<Node>> = file.statements().nodes().iter().copied().filter(declares).collect();
    let one_variable = |s: &P<Node>| {
        let list = s.kind() == Kind::VariableStatement;
        list && matches!(s.as_variable_statement().declaration_list.as_variable_declaration_list().declarations.nodes(), [v] if v.name().is_some_and(|n| n.kind() == Kind::Identifier && n.text() == name))
    };
    let edits: Vec<Edit> = match file.statements().nodes().iter().copied().find(one_variable) {
        Some(v) => vec![insert(start(v), "export ")],
        None if !all.is_empty() => all.into_iter().map(|s| insert(start(s), "export ")).collect(),
        None => {
            let end = text.trim_end().len();
            vec![insert(end, format!("\n\nexport {{ {name} }}{}", f.semi))]
        }
    };
    let shown = std::path::Path::new(file.file_name()).file_name()?.to_string_lossy().into_owned();
    Some((format!("Export `{name}` from {shown}"), (file.file_name().to_owned(), text, edits)))
}
