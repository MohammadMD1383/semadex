//! Quick fixes that TypeScript 7 does not have, after the most used ones of TypeScript 6
//! (`services/codefixes`). Each belongs to error codes and starts from the place of the error.

use super::extract::{import_edit, shorten, type_text};
use super::scope;
use super::{Edit, File, bytes, offset, repairs};
use crate::text;
use serde_json::{Value, json};
use std::ops::Range;
use std::path::Path;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, NodeFlags, Symbol, SymbolFlags};
use tsrs_checker::{ContextFlags, SignatureKind, Type, TypeFlags};
use tsrs_core::P;

pub struct Fix {
    pub title: String,
    pub edits: Vec<Edit>,
    /// What it repairs, as the client sent it.
    pub problem: Value,
    /// The path and text of the file that changes, when it is another one.
    pub other: Option<(String, &'static str)>,
}

pub fn offered(f: &mut File, root: &Path, problems: &Value) -> Vec<Fix> {
    let mut out = Vec::new();
    for d in problems.as_array().into_iter().flatten() {
        if d["source"] == super::lint::SOURCE {
            out.extend(super::lint::fixes(f, root, d));
            continue;
        }
        let range = bytes(f.text, &d["range"]);
        let Some(n) = at(f, &range) else { continue };
        let message = d["message"].as_str().unwrap_or("");
        let code = d["code"].as_i64().unwrap_or(0);
        if code == 2459
            && let Some((title, (path, text, edits))) = repairs::exported(f, message, n)
        {
            out.push(Fix { title, edits, problem: json!([d]), other: Some((path, text)) });
        }
        let mut found = fixes(f, code, message, n, range.clone());
        found.extend(repairs::of(f, code, message, n, &range));
        out.extend(found.into_iter().map(|(title, edits)| Fix { title, edits, problem: json!([d]), other: None }));
    }
    out
}

/// The smallest node around a range.
pub fn at(f: &File, range: &Range<usize>) -> Option<P<Node>> {
    let mut n = f.file.as_node();
    if range.end > f.text.len() {
        return None;
    }
    let inside = |c: &P<Node>| !c.flags().intersects(NodeFlags::Reparsed) && f.start(*c) <= range.start && f.end(*c) >= range.end;
    while let Some(c) = n.iter_children().into_iter().find(inside) {
        n = c;
    }
    Some(n)
}

pub type Found = Vec<(String, Vec<Edit>)>;

pub fn insert(at: usize, text: impl Into<String>) -> Edit {
    Edit { at: at..at, text: text.into() }
}

fn fixes(f: &mut File, code: i64, message: &str, n: P<Node>, range: Range<usize>) -> Found {
    let one = |title: &str, edits: Option<Vec<Edit>>| edits.map(|e| (title.to_owned(), e)).into_iter().collect();
    match code {
        1308 | 2311 | 1103 | 2852 => one("Make the function async", make_async(f, n)),
        1484 | 1205 | 1448 => one("Import or export it as a type", type_only(f, n)),
        2377 => one("Call `super()` first", call_super(f, n)),
        2420 | 2515 | 2653..=2656 | 18052 => abstract_members(f, n, code).map(|e| ("Implement the inherited abstract members".to_owned(), e)).into_iter().collect(),
        2564 => uninitialized(f, n),
        2588 => one("Change `const` to `let`", make_let(f, n)),
        2774 => one("Call the function", Some(vec![insert(range.end, "()")])),
        2801 => one("Add `await`", in_async(n).then(|| vec![insert(range.start, "await ")])),
        2739..=2741 | 2322 | 2345 if !message.contains("Did you mean") => missing_properties(f, n, &range),
        2339 => declare_member(f, n),
        4112 | 4113 | 4117 => {
            let mut out: Found = one("Remove `override`", remove_override(f, n));
            out.extend(spelling(f, n, &range, message));
            out
        }
        4114 | 4116 => one("Add `override`", add_override(f, n)),
        6133 | 6138 | 6192 | 6196 | 6198 | 6199 => unused(f, n, &range),
        1064 => one("Return a `Promise`", promised(f, n)),
        1361 | 1362 => one("Import or export it as a value", as_value(f, n)),
        2304 | 2552 => {
            let mut out = spelling(f, n, &range, message);
            out.extend(declare_function(f, n));
            out
        }
        2352 => one("Convert through `unknown`", through_unknown(f, n)),
        2531..=2533 | 2721..=2723 | 18047..=18049 => only_when_there(f, &range),
        2834 => one("Name the file with its ending", with_ending(f, n)),
        4111 => one("Read it as `[\"..\"]`", as_element(f, n)),
        7006 => as_called(f, n),
        7027 => one("Remove what never runs", Some(vec![gone(f, &range)])),
        7028 => one("Remove the unused label", unlabelled(f, n)),
        _ => spelling(f, n, &range, message),
    }
}

/// Code taken out, with its line when nothing else is on it.
pub fn gone(f: &File, range: &Range<usize>) -> Edit {
    let (start, end) = (f.line_start(range.start), f.line_end(range.end));
    let alone = f.text[start..range.start].trim().is_empty() && f.text[range.end..end].trim().is_empty();
    let next = f.text[end..].find('\n').map_or(f.text.len(), |i| end + i + 1);
    Edit { at: if alone { start..next } else { range.clone() }, text: String::new() }
}

fn promised(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let t = ast::find_ancestor(n, |n| n.parent().is_some_and(|p| ast::is_function_like(p) && p.type_node() == Some(n)))?;
    Some(vec![insert(f.start(t), "Promise<"), insert(f.end(t), ">")])
}

/// Takes the `type` away from the import of a name that is needed when the code runs.
fn as_value(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let symbol = f.checker.get_symbol_at_location_exported(n)?;
    let s = scope::declarations(f, symbol).find(|d| matches!(d.kind(), Kind::ImportSpecifier | Kind::ImportClause | Kind::NamespaceImport))?;
    let without = |from: usize| {
        let at = tsrs_scanner::skip_trivia(f.text, from as u32) as usize;
        f.text[at..].starts_with("type").then(|| vec![Edit { at: at..tsrs_scanner::skip_trivia(f.text, at as u32 + 4) as usize, text: String::new() }])
    };
    let own = f.slice(s).starts_with("type ") && s.kind() == Kind::ImportSpecifier && s.name().is_some_and(|n| f.start(n) != f.start(s));
    if own {
        return without(f.start(s));
    }
    let whole = ast::find_ancestor(s, |n| n.kind() == Kind::ImportDeclaration)?;
    let mut edits = without(f.start(whole) + "import".len())?;
    // The others are types still, and some projects want that said.
    for &o in super::moving::specifiers(whole).iter().filter(|o| **o != s) {
        let name = o.name()?;
        let value = f.checker.get_symbol_at_location_exported(name).map(|s| f.checker.skip_alias(s)).is_some_and(|s| s.flags().intersects(SymbolFlags::Value));
        if !value {
            edits.push(insert(f.start(o), "type "));
        }
    }
    Some(edits)
}

fn through_unknown(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let e = ast::find_ancestor(n, |n| matches!(n.kind(), Kind::AsExpression | Kind::TypeAssertionExpression))?;
    let at = match e.kind() {
        Kind::AsExpression => return Some(vec![insert(f.end(e.expression()?), " as unknown")]),
        _ => f.start(e.expression()?),
    };
    Some(vec![insert(at, "<unknown>")])
}

/// `a.b` where `a` may be missing.
fn only_when_there(f: &mut File, range: &Range<usize>) -> Found {
    let Some(mut n) = at(f, range) else { return Vec::new() };
    while n.parent().is_some_and(|p| f.end(p) == range.end && f.start(p) >= range.start) {
        n = n.parent().expect("just seen");
    }
    let Some(p) = n.parent().filter(|p| matches!(p.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression) && p.expression() == Some(n)) else { return Vec::new() };
    // `a?.b = 1` and `new a?.b()` are not allowed.
    let mut top = p;
    while let Some(up) = top.parent().filter(|u| matches!(u.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression | Kind::NonNullExpression) && u.expression() == Some(top)) {
        top = up;
    }
    if ast::is_write_access(top) || p.kind() == Kind::PropertyAccessExpression && p.name().is_some_and(ast::is_write_access) || top.parent().is_some_and(|u| matches!(u.kind(), Kind::NewExpression | Kind::TaggedTemplateExpression)) {
        return Vec::new();
    }
    let at = f.end(n);
    let edit = match p.kind() {
        Kind::PropertyAccessExpression if f.text[at..].trim_start().starts_with('.') => {
            let dot = at + f.text[at..].find('.').unwrap_or(0);
            insert(dot, "?")
        }
        Kind::ElementAccessExpression | Kind::CallExpression => insert(at, "?."),
        _ => return Vec::new(),
    };
    vec![(format!("Go on only when `{}` is there (`?.`)", f.slice(n)), vec![edit])]
}

fn as_element(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let p = n.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(n))?;
    let object = f.end(p.expression()?);
    let chain = if f.text[object..f.start(n)].contains("?.") { "?." } else { "" };
    let quote = if f.text.matches('\'').count() > f.text.matches('"').count() { '\'' } else { '"' };
    Some(vec![Edit { at: object..f.end(n), text: format!("{chain}[{quote}{}{quote}]", n.text()) }])
}

fn with_ending(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let n = if n.kind() == Kind::StringLiteral { n } else { return None };
    let here = std::path::Path::new(f.file.file_name());
    let base = here.parent()?.join(n.text());
    let ts_too = f.program.options().allow_importing_ts_extensions.is_true();
    let endings = [("ts", "js"), ("tsx", "js"), ("mts", "mjs"), ("cts", "cjs"), ("js", "js"), ("jsx", "jsx"), ("mjs", "mjs"), ("cjs", "cjs"), ("d.ts", "js")];
    let found = |folder: &str| endings.iter().find(|(source, _)| std::path::PathBuf::from(format!("{}{folder}.{source}", base.display())).is_file());
    let (folder, (source, made)) = ["", "/index"].iter().find_map(|x| Some((*x, found(x)?)))?;
    let end = f.end(n) - 1;
    let ending = if ts_too && *source != "d.ts" { source } else { made };
    Some(vec![insert(end, format!("{folder}.{ending}"))])
}

fn unlabelled(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let l = ast::find_ancestor(n, |n| n.kind() == Kind::LabeledStatement)?;
    Some(vec![Edit { at: f.start(l)..f.start(l.statement()), text: String::new() }])
}

/// The types that a parameter gets in this file.
pub fn as_called(f: &mut File, n: P<Node>) -> Found {
    let find = |f: &mut File| {
        let p = ast::find_ancestor(n, |n| n.kind() == Kind::Parameter)?;
        let name = p.name().filter(|n| n.kind() == Kind::Identifier && p.type_node().is_none())?;
        let function = p.parent()?;
        let i = super::project::own_parameters(function).iter().position(|o| *o == p)?;
        let named = function.name().or_else(|| ast::walk_up_parenthesized_expressions(function.parent()).and_then(|v| v.name()))?;
        let symbol = f.checker.get_symbol_at_location_exported(named)?;
        let mut types: Vec<P<Type>> = Vec::new();
        for u in f.checker.get_references_to_symbol_in_file(f.file, symbol) {
            let Some(call) = super::project::call_of(u) else { continue };
            // `new A` has no list.
            if call.argument_list().is_none() {
                continue;
            }
            let Some(&a) = call.arguments().get(i) else { continue };
            if a.kind() == Kind::SpreadElement {
                return None;
            }
            let t = f.checker.get_type_at_location(a);
            let t = wide(f, t);
            if t.flags().intersects(TypeFlags::Any) {
                return None;
            }
            if !types.contains(&t) {
                types.push(t);
            }
        }
        let mut imports = Vec::new();
        let texts = types.into_iter().map(|t| written(f, t, function, &mut imports)).collect::<Option<Vec<_>>>().filter(|t| !t.is_empty() && t.len() < 5)?;
        let text = texts.iter().map(|t| if t.contains("=>") && texts.len() > 1 { format!("({t})") } else { t.clone() }).collect::<Vec<_>>().join(" | ");
        let bare = f.start(function) == f.start(p) && function.kind() == Kind::ArrowFunction;
        let mut edits = vec![insert(f.end(name), if bare { format!(": {text})") } else { format!(": {text}") })];
        if bare {
            edits.push(insert(f.start(p), "("));
        }
        edits.extend(import_edit(f, &imports));
        Some((format!("Give `{}` the type `{text}`, as calls here do", name.text()), edits))
    };
    find(f).into_iter().collect()
}

/// A function for a call of one that does not exist.
fn declare_function(f: &mut File, n: P<Node>) -> Option<(String, Vec<Edit>)> {
    let call = n.parent().filter(|c| c.kind() == Kind::CallExpression && c.expression() == Some(n) && n.kind() == Kind::Identifier)?;
    let statement = ast::find_ancestor(call, |s| s.parent() == Some(f.file.as_node()))?;
    let mut imports = Vec::new();
    let mut parameters: Vec<String> = Vec::new();
    for (i, &a) in call.arguments().iter().enumerate() {
        if a.kind() == Kind::SpreadElement {
            return None;
        }
        let known = |name: &str| parameters.iter().any(|p| p.split(':').next() == Some(name));
        let name = if a.kind() == Kind::Identifier && a.text() != "undefined" && !known(a.text()) { a.text().to_owned() } else { format!("arg{i}") };
        let t = f.checker.get_type_at_location(a);
        let t = wide(f, t);
        let text = if f.js { None } else { Some(from_inside(f, t, statement, call, &mut imports).unwrap_or_else(|| "unknown".into())) };
        parameters.push(text.map_or(name.clone(), |t| format!("{name}: {t}")));
    }
    let awaited = call.parent().is_some_and(|p| p.kind() == Kind::AwaitExpression);
    let value = if awaited { call.parent()? } else { call };
    let returned = if value.parent().is_some_and(|p| p.kind() == Kind::ExpressionStatement) { "void".to_owned() } else {
        let t = f.checker.get_contextual_type_exported(value, ContextFlags::None).filter(|t| !t.flags().intersects(TypeFlags::AnyOrUnknown));
        t.and_then(|t| from_inside(f, t, statement, call, &mut imports)).unwrap_or_else(|| "unknown".into())
    };
    let returned = match (f.js, awaited) {
        (true, _) => String::new(),
        (_, true) => format!(": Promise<{returned}>"),
        _ => format!(": {returned}"),
    };
    // `T` of the function or class around the call.
    let mut own: Vec<(&str, &str)> = Vec::new();
    let mut said = format!("{}{returned}", parameters.join(", "));
    let around = std::iter::successors(call.parent(), |n| n.parent()).filter(|_| !f.js);
    for t in around.filter(|n| ast::is_function_like(*n) || ast::is_class_like(*n)).flat_map(|n| n.type_parameters().iter().rev().copied()).collect::<Vec<_>>() {
        let Some(name) = t.name().map(|n| n.text()) else { continue };
        if text::mentions(&said, name).next().is_some() && !own.iter().any(|(n, _)| *n == name) {
            // Without the default: the parameters after it would need one too.
            let end = f.end(t.as_type_parameter_declaration().constraint.or(t.name()).unwrap_or(t));
            let text = &f.text[f.start(t)..end];
            said = format!("{said} {text}");
            own.insert(0, (name, text));
        }
    }
    let mut own: Vec<&str> = own.into_iter().map(|(_, text)| text).collect();
    // `make<A>()` says as many as the function has.
    let given = call.type_arguments().len();
    if given > 0 && !f.js {
        let free = ["T", "U", "V", "W", "X", "Y", "Z"].into_iter().filter(|n| text::mentions(&said, n).next().is_none());
        own = free.take(given).collect();
        if own.len() < given || said.len() > parameters.join(", ").len() + returned.len() {
            return None;
        }
    }
    let own = if own.is_empty() { String::new() } else { format!("<{}>", own.join(", ")) };
    let word = if awaited { "async function" } else { "function" };
    let at = f.end(statement);
    let mut edits = vec![insert(at, format!("\n\n{word} {}{own}({}){returned} {{\n{}{TODO}{}\n}}", n.text(), parameters.join(", "), f.unit, f.semi))];
    edits.extend(import_edit(f, &imports));
    Some((format!("Declare function `{}`", n.text()), edits))
}

// Names

fn spelling(f: &mut File, mut n: P<Node>, range: &Range<usize>, message: &str) -> Found {
    let mut range = range.clone();
    let Some((_, hint)) = message.rsplit_once("Did you mean ") else { return Vec::new() };
    let hint = hint.trim_start_matches("the static member ").trim_start_matches("the instance member ");
    let Some(new) = hint.strip_prefix('\'').and_then(|h| h.split_once("'?")).map(|(new, _)| new) else { return Vec::new() };
    if matches!(new, "implements" | "new") {
        return Vec::new();
    }
    if new.starts_with('"') {
        // The error stands at the variable that gets the value.
        let Some(v) = value_at(f, n, &range).filter(|v| matches!(v.kind(), Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral)) else { return Vec::new() };
        (n, range) = (v, f.start(v)..f.end(v));
    }
    let old = &f.text[range.clone()];
    let quote = old.chars().next().filter(|c| matches!(c, '\'' | '"' | '`'));
    let text = match quote {
        Some(q) => format!("{q}{}{q}", new.trim_matches('"')),
        None => new.to_owned(),
    };
    if old == text || quote.is_none() && !old.chars().all(crate::text::is_name_char) {
        return Vec::new();
    }
    // The first use of a new variable.
    if quote.is_none() && n.parent().is_some_and(|p| p.kind() != Kind::PropertyAccessExpression) && ast::is_expression_node(n) && ast::is_write_access(n) {
        return Vec::new();
    }
    // `const a = a()`, which only a function in between can mean.
    let own = |p: P<Node>| matches!(p.kind(), Kind::VariableDeclaration | Kind::TypeAliasDeclaration | Kind::InterfaceDeclaration) && p.name().is_some_and(|d| d != n && d.kind() == Kind::Identifier && d.text() == new);
    let around = ast::find_ancestor(n, |p| own(p) || ast::is_function_like(p));
    if quote.is_none() && !n.parent().is_some_and(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(n)) && around.is_some_and(own) {
        return Vec::new();
    }
    let title = format!("Change to {}", if quote.is_some() { text.clone() } else { format!("`{text}`") });
    let Some(p) = n.parent() else { return Vec::new() };
    let edits = match p.kind() {
        Kind::ShorthandPropertyAssignment => {
            // Either the property or the variable is misspelt.
            let known = p.name() == Some(n) && f.name_is_known(old, n);
            vec![Edit { at: range.clone(), text: if known { format!("{text}: {old}") } else { format!("{old}: {text}") } }]
        }
        Kind::ImportSpecifier if p.property_name().is_none() => {
            let symbol = p.name().and_then(|n| f.checker.get_symbol_at_location_exported(n));
            let used = symbol.map_or_else(Vec::new, |s| f.checker.get_references_to_symbol_in_file(f.file, s));
            let mut edits: Vec<Edit> = Vec::new();
            for u in used.into_iter().filter(|u| f.slice(*u) == old) {
                let short = u.parent().is_some_and(|p| p.kind() == Kind::ShorthandPropertyAssignment || p.kind() == Kind::ExportSpecifier && p.property_name().is_none());
                let keep = if u.parent().is_some_and(|p| p.kind() == Kind::ExportSpecifier) { format!("{text} as {old}") } else { format!("{old}: {text}") };
                edits.push(Edit { at: f.start(u)..f.end(u), text: if short { keep } else { text.clone() } });
            }
            if !edits.iter().any(|e| e.at == range) {
                edits.push(Edit { at: range.clone(), text });
            }
            edits
        }
        _ => vec![Edit { at: range.clone(), text }],
    };
    vec![(title, edits)]
}

pub fn type_only(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let s = ast::find_ancestor(n, |n| matches!(n.kind(), Kind::ImportSpecifier | Kind::ExportSpecifier | Kind::ImportClause))?;
    let alone = s.kind() != Kind::ImportClause || s.as_import_clause().named_bindings.is_none();
    alone.then(|| vec![insert(f.start(s), "type ")])
}

fn make_let(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let symbol = f.checker.get_symbol_at_location_exported(n)?;
    let d = scope::declarations(f, symbol).next()?;
    let list = ast::find_ancestor(d, |n| n.kind() == Kind::VariableDeclarationList)?;
    let start = f.start(list);
    f.text[start..].starts_with("const").then(|| vec![Edit { at: start..start + 5, text: "let".into() }])
}

// Functions

/// Where the text of a node starts after its modifiers and decorators.
fn after_modifiers(f: &File, n: P<Node>) -> usize {
    let last = n.modifiers().and_then(|m| m.nodes().last().copied());
    last.map_or_else(|| f.start(n), |m| tsrs_scanner::skip_trivia(f.text, f.end(m) as u32) as usize)
}

pub fn in_async(n: P<Node>) -> bool {
    match ast::get_containing_function(n) {
        Some(f) => f.modifier_flags().intersects(ModifierFlags::Async),
        None => true,
    }
}

pub fn make_async(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let function = ast::get_containing_function(n)?;
    let can = matches!(function.kind(), Kind::FunctionDeclaration | Kind::FunctionExpression | Kind::ArrowFunction | Kind::MethodDeclaration);
    if !can || function.modifier_flags().intersects(ModifierFlags::Async) {
        return None;
    }
    let mut edits = vec![insert(after_modifiers(f, function), "async ")];
    if let Some(t) = function.type_node().filter(|t| t.kind() != Kind::TypePredicate) {
        let of = f.checker.get_type_from_type_node_exported(t);
        let promise = of.symbol().is_some_and(|s| s.name() == "Promise") || of.flags().intersects(TypeFlags::Any);
        if !promise {
            edits.push(insert(f.start(t), "Promise<"));
            edits.push(insert(f.end(t), ">"));
        }
    }
    Some(edits)
}

fn call_super(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let c = ast::find_ancestor(n, |n| n.kind() == Kind::Constructor)?;
    let body = c.body()?;
    let start = f.start(body) + 1;
    let indent = format!("{}{}", f.indent(f.start(c)), f.unit);
    let empty = body.statements().is_empty() && !f.text[start..f.end(body)].contains('\n');
    let close = if empty { format!("\n{}", f.indent(f.start(c))) } else { String::new() };
    Some(vec![insert(start, format!("\n{indent}super(){}{close}", f.semi))])
}

// Classes

fn member(n: P<Node>) -> Option<P<Node>> {
    ast::find_ancestor(n, |n| n.parent().is_some_and(ast::is_class_like) || n.kind() == Kind::Parameter && n.modifiers().is_some())
}

pub fn add_override(f: &File, n: P<Node>) -> Option<Vec<Edit>> {
    let m = member(n)?;
    // `readonly`, `async` and `accessor` come after it.
    let later = |k: Kind| matches!(k, Kind::ReadonlyKeyword | Kind::AsyncKeyword | Kind::AccessorKeyword);
    let before = m.modifiers().and_then(|l| l.nodes().iter().copied().find(|m| later(m.kind())));
    Some(vec![insert(before.map_or_else(|| after_modifiers(f, m), |b| f.start(b)), "override ")])
}

fn remove_override(f: &mut File, n: P<Node>) -> Option<Vec<Edit>> {
    let o = member(n)?.modifiers()?.nodes().iter().copied().find(|m| m.kind() == Kind::OverrideKeyword)?;
    let end = tsrs_scanner::skip_trivia(f.text, f.end(o) as u32) as usize;
    Some(vec![Edit { at: f.start(o)..end, text: String::new() }])
}

fn uninitialized(f: &mut File, n: P<Node>) -> Found {
    let Some(p) = member(n).filter(|p| p.kind() == Kind::PropertyDeclaration) else { return Vec::new() };
    let (Some(name), Some(t)) = (p.name(), p.type_node()) else { return Vec::new() };
    let loose = matches!(t.kind(), Kind::FunctionType | Kind::ConstructorType | Kind::ConditionalType | Kind::InferType);
    let mut undefined = vec![insert(f.end(t), if loose { ") | undefined" } else { " | undefined" })];
    if loose {
        undefined.insert(0, insert(f.start(t), "("));
    }
    vec![
        (format!("Say that `{}` is set elsewhere (`!`)", f.slice(name)), vec![insert(f.end(name), "!")]),
        (format!("Let `{}` be `undefined`", f.slice(name)), undefined),
    ]
}

/// A type as text that works at `place`.
pub fn written(f: &mut File, t: P<Type>, place: P<Node>, imports: &mut Vec<(String, String)>) -> Option<String> {
    let (text, needed) = type_text(f, t, place, place)?;
    needed.is_empty().then(|| shorten(f, text, place, imports))
}

/// The same with the type parameters that exist around `at` only.
fn from_inside(f: &mut File, t: P<Type>, place: P<Node>, at: P<Node>, imports: &mut Vec<(String, String)>) -> Option<String> {
    let (text, _) = type_text(f, t, place, at)?;
    Some(shorten(f, text, place, imports))
}

pub fn wide(f: &mut File, t: P<Type>) -> P<Type> {
    let t = f.checker.get_base_type_of_literal_type_exported(t);
    f.checker.get_widened_literal_type_exported(t)
}

const TODO: &str = "throw new Error(\"Not implemented\")";

fn stub(f: &File, head: &str, indent: &str) -> String {
    let todo = if f.text.matches('\'').count() > f.text.matches('"').count() { TODO.replace('"', "'") } else { TODO.to_owned() };
    format!("{head} {{\n{indent}{}{todo}{}\n{indent}}}", f.unit, f.semi)
}

/// Puts members at the end of a class. `text` makes them from their indentation.
fn add_members(f: &File, class: P<Node>, first: bool, text: impl Fn(&str) -> String) -> Edit {
    let outer = f.indent(f.start(class));
    let members = class.members();
    let indent = members.first().map_or(format!("{outer}{}", f.unit), |m| f.indent(f.start(*m)).to_owned());
    let text = text(&indent);
    match (members.first(), members.last()) {
        (Some(&m), Some(_)) if first => insert(f.start(m), format!("{text}\n{indent}")),
        (Some(_), Some(&m)) => insert(f.end(m), format!("\n\n{indent}{text}")),
        _ => {
            let close = f.end(class) - 1;
            let open = f.text[..close].rfind('{').map_or(close, |i| i + 1);
            let at = if f.text[open..close].trim().is_empty() { open..close } else { close..close };
            Edit { at, text: format!("\n{indent}{text}\n{outer}") }
        }
    }
}

/// `(a: string) => void` as the head of a method.
fn as_method(name: &str, function: &str) -> Option<String> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut previous = ' ';
    for (i, c) in function.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q && previous != '\\' => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`') => quote = Some(c),
            (None, '(' | '<' | '[' | '{') => depth += 1,
            (None, '>') if previous == '=' => {
                if depth == 0 {
                    return Some(format!("{name}{}: {}", function[..i - 1].trim_end(), function[i + 1..].trim_start()));
                }
            }
            (None, ')' | '>' | ']' | '}') => depth = depth.checked_sub(1)?,
            _ => {}
        }
        previous = c;
    }
    None
}

fn abstract_members(f: &mut File, n: P<Node>, code: i64) -> Option<Vec<Edit>> {
    // tsrs implements interfaces itself.
    let class = ast::find_ancestor(n, ast::is_class_like).filter(|_| code != 2420)?;
    let symbol = class.symbol()?;
    let own = f.checker.get_declared_type_of_symbol_exported(symbol);
    let mut imports = Vec::new();
    let mut made: Vec<(String, bool)> = Vec::new();
    for p in f.checker.get_properties_of_type_exported(own).to_vec() {
        let flags = tsrs_checker::get_declaration_modifier_flags_from_symbol_exported(p);
        let inherited = p.declarations().iter().all(|d| d.parent() != Some(class));
        if !flags.intersects(ModifierFlags::Abstract) || !inherited {
            continue;
        }
        let name = p.declarations().first().and_then(|d| d.name()).map(|n| ast::get_source_file_of_node(n).map_or_else(String::new, |s| s.text()[tsrs_scanner::skip_trivia(s.text(), offset(n.pos()) as u32) as usize..offset(n.end())].to_owned()))?;
        let t = f.checker.get_type_of_symbol(p);
        let text = written(f, t, class, &mut imports)?;
        let visible = if flags.intersects(ModifierFlags::Protected) { "protected " } else { "" };
        let method = p.flags().intersects(SymbolFlags::Method);
        // Overloads and the like are written as a property.
        match as_method(&name, &text).filter(|_| method && f.checker.get_signatures_of_type_exported(t, SignatureKind::Call).len() == 1) {
            Some(head) => made.push((format!("{visible}{head}"), true)),
            None => made.push((format!("{visible}{name}: {text}{}", f.semi), false)),
        }
    }
    if made.is_empty() {
        return None;
    }
    let edit = add_members(f, class, false, |indent| {
        let all: Vec<String> = made.iter().map(|(head, method)| if *method { stub(f, head, indent) } else { head.clone() }).collect();
        all.join(&format!("\n\n{indent}"))
    });
    Some([edit].into_iter().chain(import_edit(f, &imports)).collect())
}

/// Declares `x.name` in the class or interface of `x`, when it is in this file.
fn declare_member(f: &mut File, n: P<Node>) -> Found {
    let Some(access) = n.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(n)) else { return Vec::new() };
    let Some(object) = access.expression().filter(|_| !f.js && n.kind() == Kind::Identifier) else { return Vec::new() };
    let t = f.checker.get_type_at_location(object);
    let Some(symbol) = t.symbol() else { return Vec::new() };
    let on_class = |d: &P<Node>| ast::is_class_like(*d) || d.kind() == Kind::InterfaceDeclaration;
    let Some(owner) = scope::declarations(f, symbol).find(on_class) else { return Vec::new() };
    let name = n.text();
    // `Class.name`, not `instance.name`.
    let static_ = ast::is_class_like(owner) && f.checker.get_type_of_symbol(symbol) == t;
    let class = ast::is_class_like(owner);
    let mut imports = Vec::new();
    // As an interface or a base class has it.
    let clauses = if class { ast::get_heritage_elements(owner, Kind::ImplementsKeyword) } else { Default::default() };
    let promised = clauses.iter().find_map(|&c| {
        let of = f.checker.get_type_from_type_node_exported(c);
        f.checker.get_type_of_property_of_type_exported(of, name)
    });
    let promised = promised.filter(|_| !static_);
    let mut head = String::new();
    if promised.is_none() && class && object.kind() == Kind::ThisKeyword {
        head += "private ";
    }
    if static_ {
        head += "static ";
    }
    let parent = access.parent();
    let call = parent.filter(|p| p.kind() == Kind::CallExpression && p.expression() == Some(access));
    let (title, edit) = if let Some(call) = call {
        let mut parameters = Vec::new();
        for (i, a) in call.arguments().iter().enumerate() {
            let t = f.checker.get_type_at_location(*a);
            let t = wide(f, t);
            let own = if a.kind() == Kind::Identifier { a.text().to_owned() } else { format!("arg{i}") };
            let own = if parameters.iter().any(|p: &String| p.starts_with(&format!("{own}:"))) { format!("{own}{i}") } else { own };
            parameters.push(format!("{own}: {}", written(f, t, owner, &mut imports).unwrap_or_else(|| "unknown".into())));
        }
        let result = match call.parent().map(|p| p.kind()) {
            Some(Kind::ExpressionStatement) => "void".to_owned(),
            _ => wanted(f, call, owner, &mut imports).unwrap_or_else(|| "unknown".into()),
        };
        let signature = format!("{head}{name}({}): {result}", parameters.join(", "));
        let edit = add_members(f, owner, false, |indent| if class { stub(f, &signature, indent) } else { format!("{signature}{}", f.semi) });
        (format!("Declare method `{name}`"), edit)
    } else {
        let set = parent.filter(|p| p.kind() == Kind::BinaryExpression && p.as_binary_expression().left == access && p.as_binary_expression().operator_token.kind() == Kind::EqualsToken);
        let t = match set {
            _ if promised.is_some() => promised.and_then(|t| written(f, t, owner, &mut imports)),
            Some(p) => {
                let t = f.checker.get_type_at_location(p.as_binary_expression().right.get());
                let t = wide(f, t);
                written(f, t, owner, &mut imports)
            }
            None => wanted(f, access, owner, &mut imports),
        };
        let text = format!("{head}{name}: {}{}", t.unwrap_or_else(|| "unknown".into()), f.semi);
        (format!("Declare property `{name}`"), add_members(f, owner, true, |_| text.clone()))
    };
    vec![(title, [edit].into_iter().chain(import_edit(f, &imports)).collect())]
}

/// The type that the surroundings of an expression ask for.
fn wanted(f: &mut File, e: P<Node>, place: P<Node>, imports: &mut Vec<(String, String)>) -> Option<String> {
    let t = f.checker.get_contextual_type_exported(e, ContextFlags::None).filter(|t| !t.flags().intersects(TypeFlags::AnyOrUnknown))?;
    written(f, t, place, imports)
}

// Objects

/// The value that is wrong where an error stands at a value or at what it is given to.
pub fn value_at(f: &File, n: P<Node>, range: &Range<usize>) -> Option<P<Node>> {
    if f.start(n) == range.start && f.end(n) == range.end && matches!(n.kind(), Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral) {
        return Some(n);
    }
    let around = ast::find_ancestor(n, |n| {
        n.kind() == Kind::ObjectLiteralExpression && f.start(n) == range.start
            || matches!(n.kind(), Kind::VariableDeclaration | Kind::PropertyDeclaration | Kind::PropertyAssignment | Kind::ReturnStatement)
            || ast::is_statement(n)
    });
    let value = around.and_then(|n| match n.kind() {
        Kind::ObjectLiteralExpression => Some(n),
        Kind::ReturnStatement => n.expression(),
        Kind::VariableDeclaration | Kind::PropertyDeclaration | Kind::PropertyAssignment if n.name().is_some_and(|m| f.start(m) == range.start) => n.initializer(),
        _ => None,
    });
    value.map(ast::skip_parentheses)
}

fn missing_properties(f: &mut File, n: P<Node>, range: &Range<usize>) -> Found {
    let Some(literal) = value_at(f, n, range).filter(|l| l.kind() == Kind::ObjectLiteralExpression) else { return Vec::new() };
    let Some(t) = f.checker.get_contextual_type_exported(literal, ContextFlags::None).filter(|t| !t.flags().intersects(TypeFlags::Union)) else { return Vec::new() };
    let own = f.checker.get_type_at_location(literal);
    let mut added = Vec::new();
    for p in f.checker.get_properties_of_type_exported(t).to_vec() {
        if p.flags().intersects(SymbolFlags::Optional) || f.checker.get_property_of_type_exported(own, p.name()).is_some() {
            continue;
        }
        let name = if is_name(p.name()) { p.name().to_owned() } else { format!("{:?}", p.name()) };
        let value = default_value(f, p);
        added.push(format!("{name}: {value}"));
    }
    if added.is_empty() {
        return Vec::new();
    }
    let title = format!("Add the missing {}", if added.len() == 1 { "property" } else { "properties" });
    let given = literal.properties();
    let edit = match given.last() {
        Some(&last) => {
            let several = f.line(f.start(literal)) != f.line(f.end(literal));
            let indent = f.indent(f.start(last));
            let gap = if several { format!(",\n{indent}") } else { ", ".into() };
            insert(f.end(last), format!("{gap}{}", added.join(&gap)))
        }
        None => {
            let outer = f.indent(f.start(literal));
            let indent = format!("\n{outer}{}", f.unit);
            let lines: String = added.iter().map(|a| format!("{indent}{a},")).collect();
            Edit { at: f.start(literal) + 1..f.end(literal) - 1, text: format!("{lines}\n{outer}") }
        }
    };
    vec![(title, vec![edit])]
}

fn is_name(n: &str) -> bool {
    !n.is_empty() && n.chars().all(crate::text::is_name_char) && !n.starts_with(|c: char| c.is_numeric())
}

/// A value to start from. `undefined` where there is no obvious one, which `check` then reports.
fn default_value(f: &mut File, p: P<Symbol>) -> String {
    let t = f.checker.get_type_of_symbol(p);
    let text = f.checker.type_to_string_exported(t);
    let flags = t.flags();
    match text.as_str() {
        "string" => return "\"\"".into(),
        "number" => return "0".into(),
        "bigint" => return "0n".into(),
        "boolean" => return "false".into(),
        _ => {}
    }
    if flags.intersects(TypeFlags::StringLiteral | TypeFlags::NumberLiteral | TypeFlags::BooleanLiteral) && !flags.intersects(TypeFlags::EnumLiteral) {
        return text.to_string();
    }
    if text.split(" | ").any(|t| t == "null") {
        return "null".into();
    }
    if f.checker.is_array_type_exported(t) {
        return "[]".into();
    }
    if f.checker.get_signatures_of_type_exported(t, SignatureKind::Call).len() == 1 {
        return format!("() => {{ {TODO}{} }}", f.semi);
    }
    "undefined".into()
}

// Unused code

fn unused(f: &mut File, n: P<Node>, range: &Range<usize>) -> Found {
    let mut d = n;
    // The error can stand at the whole import or at one name.
    while f.start(d) >= range.start && !is_removable(d) || d.kind() == Kind::Identifier {
        let Some(p) = d.parent() else { return Vec::new() };
        d = p;
    }
    // Assigned, though never read: the assignments would lose their variable.
    let written = |f: &mut File, d: P<Node>| {
        let symbol = d.name().and_then(|n| f.checker.get_symbol_at_location_exported(n));
        symbol.is_some_and(|s| f.checker.get_references_to_symbol_in_file(f.file, s).into_iter().any(|u| !scope::names(u, s) && ast::is_write_access(u)))
    };
    if matches!(d.kind(), Kind::VariableDeclaration | Kind::BindingElement | Kind::PropertyDeclaration) && written(f, d) {
        return Vec::new();
    }
    let name = d.name().filter(|n| n.kind() == Kind::Identifier).map_or("", |n| n.text());
    let title = if name.is_empty() { "Remove what is unused".to_owned() } else { format!("Remove unused `{name}`") };
    let edit = match d.kind() {
        Kind::Parameter if name != "this" && !name.is_empty() && !name.starts_with('_') => {
            // Removing it would move the other arguments.
            return vec![(format!("Rename unused `{name}` to `_{name}`"), rename_parameter(f, d, name))];
        }
        Kind::ImportDeclaration => Some(statement(f, d)),
        Kind::ImportSpecifier | Kind::ImportClause | Kind::NamespaceImport => import(f, d),
        Kind::VariableDeclaration => variable(f, d),
        Kind::BindingElement => binding(f, d),
        Kind::FunctionDeclaration => first_and_last_overload(f, d),
        Kind::ClassDeclaration | Kind::InterfaceDeclaration | Kind::TypeAliasDeclaration | Kind::EnumDeclaration => Some(statement(f, d)),
        Kind::TypeParameter => type_parameter(f, d),
        Kind::PropertyDeclaration if d.initializer().is_none_or(scope::is_pure) => Some(statement(f, d)),
        Kind::MethodDeclaration => Some(statement(f, d)),
        _ => None,
    };
    edit.map(|e| (title, vec![e])).into_iter().collect()
}

fn type_parameter(f: &File, d: P<Node>) -> Option<Edit> {
    let all = d.parent().filter(|p| p.kind() != Kind::MappedType && p.kind() != Kind::InferType)?.type_parameters();
    if all.len() > 1 {
        return element(f, all, d);
    }
    let start = f.text[..f.start(d)].rfind('<')?;
    let end = f.end(d) + f.text[f.end(d)..].find('>')? + 1;
    Some(Edit { at: start..end, text: String::new() })
}

fn is_removable(n: P<Node>) -> bool {
    use Kind::*;
    let kinds = [
        TypeParameter, Parameter, ImportDeclaration, ImportSpecifier, ImportClause, NamespaceImport, VariableDeclaration, BindingElement, FunctionDeclaration,
        ClassDeclaration, InterfaceDeclaration, TypeAliasDeclaration, EnumDeclaration, PropertyDeclaration, MethodDeclaration,
    ];
    kinds.contains(&n.kind()) || ast::is_statement(n)
}

fn rename_parameter(f: &mut File, d: P<Node>, name: &str) -> Vec<Edit> {
    d.name().map(|n| Edit { at: f.start(n)..f.end(n), text: format!("_{name}") }).into_iter().collect()
}

/// Removes a statement or member with the comments that belong to it and its line.
fn statement(f: &File, n: P<Node>) -> Edit {
    let (start, end) = (f.start(n), f.end(n));
    let from = super::extract::above(f, n);
    if !super::extract::begins_line(f, start) || !f.text[end..f.line_end(end)].trim().is_empty() {
        return Edit { at: start..end, text: String::new() };
    }
    let next = (f.line_end(end)..f.text.len()).find(|&i| f.text.as_bytes()[i] == b'\n').map_or(f.text.len(), |i| i + 1);
    // One of the empty lines around it is enough.
    let alone = f.text[..from].ends_with("\n\n") || from == 0;
    let to = if alone && f.text[next..].starts_with('\n') { next + 1 } else { next };
    Edit { at: from..to, text: String::new() }
}

fn first_and_last_overload(f: &File, n: P<Node>) -> Option<Edit> {
    let first = super::extract::first_overload(n);
    let last = n.symbol()?.declarations().last().copied()?;
    let (a, b) = (statement(f, first), statement(f, last));
    Some(Edit { at: a.at.start..b.at.end, text: String::new() })
}

/// Removes an element of a list with its comma.
fn element(f: &File, all: &[P<Node>], n: P<Node>) -> Option<Edit> {
    let i = all.iter().position(|&e| e == n)?;
    let at = match (i, all.get(i + 1)) {
        (_, Some(&next)) => f.start(n)..f.start(next),
        (0, None) => f.start(n)..f.end(n),
        (_, None) => f.end(all[i - 1])..f.end(n),
    };
    Some(Edit { at, text: String::new() })
}

pub fn import(f: &File, n: P<Node>) -> Option<Edit> {
    let whole = ast::find_ancestor(n, |n| n.kind() == Kind::ImportDeclaration)?;
    let clause = whole.import_clause()?;
    let named = clause.as_import_clause().named_bindings;
    let comma = |a: usize, b: usize| Some(Edit { at: a..b, text: String::new() });
    match n.kind() {
        // The default import; what is in braces stays.
        Kind::ImportClause => match (clause.name(), named) {
            (Some(d), Some(b)) => comma(f.start(d), f.start(b)),
            _ => Some(statement(f, whole)),
        },
        Kind::ImportSpecifier if named?.elements().len() > 1 => element(f, named?.elements(), n),
        _ => match clause.name() {
            Some(d) => comma(f.end(d), f.end(named?)),
            None => Some(statement(f, whole)),
        },
    }
}

fn variable(f: &File, n: P<Node>) -> Option<Edit> {
    let list = n.parent().filter(|l| l.kind() == Kind::VariableDeclarationList)?;
    let whole = list.parent().filter(|s| s.kind() == Kind::VariableStatement)?;
    let all = list.as_variable_declaration_list().declarations.nodes();
    match n.initializer().filter(|i| !scope::is_pure(*i)) {
        None if all.len() > 1 => element(f, all, n),
        None => Some(statement(f, whole)),
        // What it does still has to happen.
        Some(i) if all.len() == 1 && !f.text[f.start(i)..].starts_with(['{', '(', '[', '`', '/', '+', '-']) && !matches!(i.kind(), Kind::FunctionExpression | Kind::ClassExpression) => {
            Some(Edit { at: f.start(whole)..f.start(i), text: String::new() })
        }
        Some(_) => None,
    }
}

fn binding(f: &File, n: P<Node>) -> Option<Edit> {
    let p = n.parent()?;
    let all = p.elements();
    let rest = all.iter().any(|e| e.kind() == Kind::BindingElement && e.as_binding_element().dot_dot_dot_token().is_some());
    // With `...rest` it says what `rest` leaves out; in an array it holds a place.
    let last = p.kind() == Kind::ArrayBindingPattern && all.last() == Some(&n);
    if rest || p.kind() == Kind::ArrayBindingPattern && !last || all.len() == 1 || n.initializer().is_some_and(|i| !scope::is_pure(i)) {
        return None;
    }
    element(f, all, n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_types_become_method_heads() {
        assert_eq!(as_method("m", "(a: () => void, b: \"=>\") => string").unwrap(), "m(a: () => void, b: \"=>\"): string");
        assert_eq!(as_method("m", "<T>(a: T) => (b: T) => void").unwrap(), "m<T>(a: T): (b: T) => void");
        assert_eq!(as_method("m", "{ (): void; }"), None);
    }
}
