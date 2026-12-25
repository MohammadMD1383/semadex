//! Refactorings of a declaration and all its usages, in every file: safe delete, change signature
//! and inline function. TypeScript has none of them. What needs the usages is checked when one is
//! picked, because finding them can load more projects.

use super::extract::{above, begins_line};
use super::fixes::at;
use super::inline::{parentheses, reads};
use super::scope::{self, Facts, visible};
use super::{Edit, File, Refactoring, Refusal, bytes, changes, offset, with_file};
use crate::{Answer, Engine, commonjs, failure, text};
use serde_json::{Value, json};
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, SymbolFlags};
use tsrs_core::P;

pub const DELETE: &str = "delete";
pub const SIGNATURE: &str = "signature";
pub const INLINE: &str = "inline-function";
pub const OBJECT: &str = "one-object";

pub fn offered(f: &mut File, range: &Range<usize>) -> Vec<Refactoring> {
    let mut out = Vec::new();
    let Some(n) = name_at(f, range) else { return out };
    let what = f.slice(n);
    let add = |title: String, kind, id: &str, new_name, outcome: Result<(), Refusal>| Refactoring { title, kind, id: id.into(), new_name, outcome: outcome.map(|()| Vec::new()) };
    if let Some(function) = function_of(n) {
        if n.kind() != Kind::ConstructorKeyword {
            out.push(add(format!("Inline function '{what}'"), "refactor.inline.function", INLINE, None, body_of(f, n, function).map(|_| ())));
        }
        let parameters = own_parameters(function);
        let now = parameters.iter().map(|p| tidy(f.slice(*p))).collect::<Vec<_>>().join(", ");
        out.push(add(format!("Change signature of '{what}'"), "refactor.rewrite.signature", SIGNATURE, Some(now), Ok(())));
        if parameters.len() > 1 {
            out.push(add(format!("Convert parameters of '{what}' to one object"), "refactor.rewrite.parameters.toDestructured", OBJECT, None, gathered(f, function, None).map(|_| ())));
        }
    }
    if let Some(removable) = deletion(f, n) {
        out.push(add(format!("Safe delete '{what}'"), "refactor.rewrite.delete", DELETE, None, removable.map(|_| ())));
    }
    out
}

/// The name being declared at a place, or `constructor`.
pub fn name_at(f: &mut File, range: &Range<usize>) -> Option<P<Node>> {
    let n = at(f, range)?;
    if n.kind() == Kind::Constructor {
        let start = f.start(n) + f.slice(n).find("constructor")?;
        return (range.start >= start && range.end <= start + "constructor".len()).then_some(n);
    }
    let named = matches!(n.kind(), Kind::Identifier | Kind::PrivateIdentifier | Kind::StringLiteral);
    let p = n.parent()?;
    let declares = !matches!(p.kind(), Kind::ImportSpecifier | Kind::ExportSpecifier | Kind::ImportClause | Kind::NamespaceImport | Kind::JsxAttribute | Kind::PropertyAccessExpression);
    (named && declares && ast::is_declaration(p) && p.name() == Some(n)).then_some(n)
}

fn tidy(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The function that a declared name stands for.
pub fn function_of(n: P<Node>) -> Option<P<Node>> {
    if n.kind() == Kind::Constructor {
        return Some(n);
    }
    let p = n.parent().filter(|p| ast::is_declaration(*p) && p.name() == Some(n))?;
    let is_accessor = matches!(p.kind(), Kind::GetAccessor | Kind::SetAccessor);
    if ast::is_function_like(p) {
        return (!is_accessor).then_some(p);
    }
    let value = match p.kind() {
        Kind::VariableDeclaration | Kind::PropertyDeclaration | Kind::PropertyAssignment => p.initializer().map(ast::skip_parentheses),
        _ => None,
    };
    let value = value.filter(|v| matches!(v.kind(), Kind::ArrowFunction | Kind::FunctionExpression));
    value.or_else(|| {
        let typed = matches!(p.kind(), Kind::VariableDeclaration | Kind::PropertyDeclaration | Kind::PropertySignature);
        p.type_node().filter(|t| typed && t.kind() == Kind::FunctionType)
    })
}

/// Parameters without `this`.
pub fn own_parameters(function: P<Node>) -> Vec<P<Node>> {
    let all = function.parameters().iter().copied();
    all.filter(|p| p.name().is_none_or(|n| n.kind() != Kind::Identifier || n.text() != "this")).collect()
}

// Usages

pub struct Usages {
    /// Files and the places in them, declarations included.
    pub files: Vec<(String, Vec<Value>)>,
}

pub fn usages(e: &Engine, uri: &str, position: &Value) -> Result<Usages, Value> {
    let p = json!({"textDocument": {"uri": uri}, "position": position, "context": {"includeDeclaration": true}});
    e.load_projects_around(&p);
    let found = commonjs::references(e, &p)?;
    let mut files: Vec<(String, Vec<Value>)> = Vec::new();
    for l in found.as_array().into_iter().flatten() {
        let u = l["uri"].as_str().unwrap_or("");
        match files.iter_mut().find(|(f, _)| f == u) {
            Some((_, places)) if places.contains(&l["range"]) => {}
            Some((_, places)) => places.push(l["range"].clone()),
            None => files.push((u.to_owned(), vec![l["range"].clone()])),
        }
    }
    Ok(Usages { files })
}

pub fn place(e: &Engine, f: &File, n: P<Node>) -> String {
    let file = std::path::Path::new(f.file.file_name());
    format!("{}:{}", file.strip_prefix(e.root()).unwrap_or(file).display(), f.line(f.start(n)))
}

pub fn several(mut places: Vec<String>) -> String {
    places.dedup();
    let more = places.len().saturating_sub(5);
    places.truncate(5);
    let list = places.join(", ");
    if more > 0 { format!("{list} and {more} more") } else { list }
}

/// Runs one of the refactorings of this module.
pub fn resolve(e: &Engine, action: &Value) -> Answer {
    let data = &action["data"];
    let (id, uri) = (data["refactoring"].as_str().unwrap_or(""), data["uri"].as_str().unwrap_or(""));
    let gone = || failure("the code has changed since this was offered");
    let start = with_file(e, uri, |f| {
        let n = name_at(f, &bytes(f.text, &data["range"]))?;
        let start = f.start(n) + if n.kind() == Kind::Constructor { f.slice(n).find("constructor")? } else { 0 };
        Some(text::position(f.text, start))
    })?
    .ok_or_else(gone)?;
    let usages = usages(e, uri, &start)?;
    let edits = match id {
        DELETE => delete(e, uri, &start, &usages)?,
        INLINE => inline(e, uri, &start, &usages)?,
        OBJECT => to_object(e, uri, &start, &usages)?,
        _ => signature(e, uri, &start, &usages, data["newName"].as_str().unwrap_or(""))?,
    };
    let edits: serde_json::Map<String, Value> = edits.into_iter().filter(|(_, e)| !e.is_null()).collect();
    let mut action = action.clone();
    action["edit"] = json!({"changes": edits});
    Ok(action)
}

type Changed = Vec<(String, Value)>;

fn edited(f: &File, uri: &str, edits: Vec<Edit>) -> (String, Value) {
    (uri.to_owned(), changes(f, uri, edits)["changes"][uri].take())
}

// Safe delete

/// What to take out with a declaration. `None` where deleting makes no sense.
fn deletion(f: &mut File, n: P<Node>) -> Option<Result<Vec<Edit>, Refusal>> {
    let d = n.parent().filter(|_| n.kind() != Kind::Constructor)?;
    let decorated = d.modifiers().is_some_and(|m| m.nodes().iter().any(|m| m.kind() == Kind::Decorator));
    if decorated {
        return Some(Err("its decorator can use it in ways that are not visible here".into()));
    }
    let impure = |v: Option<P<Node>>| v.is_some_and(|v| !scope::is_pure(v));
    let all = |f: &File, n: P<Node>| {
        let own = n.symbol().map_or_else(Vec::new, |s| scope::declarations(f, s).collect());
        own.into_iter().filter(|d: &P<Node>| d.name().is_some_and(|o| f.slice(o) == f.slice(n.name().unwrap_or(n)))).map(|d| removal(f, d)).collect::<Vec<_>>()
    };
    Some(Ok(match d.kind() {
        Kind::FunctionDeclaration | Kind::ClassDeclaration | Kind::InterfaceDeclaration | Kind::TypeAliasDeclaration | Kind::EnumDeclaration | Kind::ModuleDeclaration => all(f, d),
        Kind::MethodDeclaration | Kind::MethodSignature | Kind::GetAccessor | Kind::SetAccessor | Kind::PropertySignature => all(f, d),
        Kind::PropertyDeclaration if impure(d.initializer()) => return Some(Err("its value does something when it is made".into())),
        Kind::PropertyDeclaration => all(f, d),
        Kind::VariableDeclaration => {
            let list = d.parent().filter(|l| l.kind() == Kind::VariableDeclarationList)?;
            let whole = list.parent().filter(|s| s.kind() == Kind::VariableStatement)?;
            if impure(d.initializer()) {
                return Some(Err("its value does something when it is made".into()));
            }
            let all = list.as_variable_declaration_list().declarations.nodes();
            vec![if all.len() > 1 { element(f, all, d)? } else { removal(f, whole) }]
        }
        _ => return None,
    }))
}

fn element(f: &File, all: &[P<Node>], n: P<Node>) -> Option<Edit> {
    let i = all.iter().position(|&e| e == n)?;
    let at = match all.get(i + 1) {
        Some(&next) => f.start(n)..f.start(next),
        None if i > 0 => f.end(all[i - 1])..f.end(n),
        None => f.start(n)..f.end(n),
    };
    Some(Edit { at, text: String::new() })
}

/// Whole lines, with one of the empty lines around them.
fn removal(f: &File, n: P<Node>) -> Edit {
    let (start, end) = (f.start(n), f.end(n));
    let after = f.text[end..f.line_end(end)].trim();
    if !begins_line(f, start) || !matches!(after, "" | "," | ";") {
        return Edit { at: start..end, text: String::new() };
    }
    let from = above(f, n);
    let next = f.text[end..].find('\n').map_or(f.text.len(), |i| end + i + 1);
    let blank = |at: usize| at < f.text.len() && f.text[at..f.line_end(at)].trim().is_empty();
    let before = f.text[..from].trim_end_matches([' ', '\t', '\r']);
    let alone = before.trim_end().ends_with('{') || before.trim().is_empty() || before.ends_with("\n\n") || before.ends_with("\n\r\n");
    let to = if alone && blank(next) { f.text[next..].find('\n').map_or(f.text.len(), |i| next + i + 1) } else { next };
    Edit { at: from..to, text: String::new() }
}

fn delete(e: &Engine, uri: &str, start: &Value, usages: &Usages) -> Result<Changed, Value> {
    let gone = || failure("the code has changed since this was offered");
    let (own, edits) = with_file(e, uri, |f| {
        let at = text::offset(f.text, start);
        let n = name_at(f, &(at..at))?;
        let d = n.parent()?;
        let own: Vec<Range<usize>> = d.symbol().map_or_else(|| vec![d], |s| scope::declarations(f, s).collect()).into_iter().map(|d| f.start(d)..f.end(d)).collect();
        Some((own, deletion(f, n)?.map(|edits| edited(f, uri, edits))))
    })?
    .ok_or_else(gone)?;
    let edits = edits.map_err(failure)?;
    let mut used = Vec::new();
    for (file, places) in &usages.files {
        used.extend(with_file(e, file, |f| {
            let mut out = Vec::new();
            for p in places {
                let r = bytes(f.text, p);
                if file == uri && own.iter().any(|o| o.start <= r.start && r.end <= o.end) {
                    continue;
                }
                out.extend(at(f, &r).map(|n| place(e, f, n)));
            }
            out
        })?);
    }
    if !used.is_empty() {
        return Err(failure(format!("it is used at {}", several(used))));
    }
    Ok(vec![edits])
}

// Calls

/// The call that a mention of a function belongs to.
pub fn call_of(n: P<Node>) -> Option<P<Node>> {
    let mut callee = n;
    while let Some(p) = callee.parent() {
        let through = match p.kind() {
            Kind::PropertyAccessExpression => p.name() == Some(callee),
            Kind::ParenthesizedExpression | Kind::NonNullExpression => true,
            _ => false,
        };
        if !through {
            return Some(p).filter(|p| matches!(p.kind(), Kind::CallExpression | Kind::NewExpression) && p.expression() == Some(callee));
        }
        callee = p;
    }
    None
}

/// Mentions that say nothing about the parameters.
pub fn is_neutral(n: P<Node>) -> bool {
    let specifier = n.parent().is_some_and(|p| matches!(p.kind(), Kind::ImportSpecifier | Kind::ExportSpecifier | Kind::ImportClause | Kind::ExportAssignment));
    specifier || ast::is_part_of_type_query(n) || ast::is_part_of_type_node(n)
}

// Inline function

/// The expression a call stands for.
fn body_of(f: &mut File, n: P<Node>, function: P<Node>) -> Result<P<Node>, Refusal> {
    let body = function.body().ok_or("it has no body here")?;
    let value = match body.kind() {
        Kind::Block => match body.statements() {
            [s] if s.kind() == Kind::ReturnStatement => s.expression(),
            [s] if s.kind() == Kind::ExpressionStatement => s.expression(),
            _ => None,
        },
        _ => Some(body),
    };
    let value = value.ok_or("only functions that consist of one expression can be inlined")?;
    if function.modifier_flags().intersects(ModifierFlags::Async) || ast::get_function_flags(Some(function)).intersects(ast::FunctionFlags::Generator) {
        return Err("it is async or a generator".into());
    }
    let d = n.parent().ok_or("it is not declared here")?;
    if !matches!(d.kind(), Kind::FunctionDeclaration | Kind::VariableDeclaration) {
        return Err("only functions can be inlined, not methods".into());
    }
    if ast::get_combined_modifier_flags(d).intersects(ModifierFlags::Export) {
        return Err("it is exported".into());
    }
    if d.kind() == Kind::VariableDeclaration && !ast::is_var_const(d) {
        return Err("another function can be assigned to it".into());
    }
    if function.type_node().is_some_and(|t| t.kind() == Kind::TypePredicate) {
        return Err("TypeScript relies on what it says about the type".into());
    }
    let plain = |p: &P<Node>| p.initializer().is_none() && p.name().is_some_and(|n| n.kind() == Kind::Identifier) && p.as_parameter_declaration().dot_dot_dot_token().is_none();
    if function.parameters().len() != own_parameters(function).len() || !function.parameters().iter().all(plain) {
        return Err("only plain parameters can be replaced".into());
    }
    let facts = Facts::of(f, &[value]);
    if facts.this.is_some() || facts.arguments || facts.super_ || facts.new_target {
        return Err("it uses `this` or `arguments`".into());
    }
    if d.symbol().is_some_and(|s| scope::declarations(f, s).count() > 1) {
        return Err("it has overloads".into());
    }
    Ok(value)
}

fn inline(e: &Engine, uri: &str, start: &Value, usages: &Usages) -> Result<Changed, Value> {
    if let Some((other, _)) = usages.files.iter().find(|(f, _)| f != uri) {
        return Err(failure(format!("it is also used in {other}")));
    }
    let gone = || failure("the code has changed since this was offered");
    let edits = with_file(e, uri, |f| {
        let start = text::offset(f.text, start);
        let n = name_at(f, &(start..start)).ok_or_else(gone)?;
        let function = function_of(n).ok_or_else(gone)?;
        let value = body_of(f, n, function).map_err(failure)?;
        inlined(f, n, function, value, usages).map(|edits| edited(f, uri, edits)).map_err(failure)
    })??;
    Ok(vec![edits])
}

fn inlined(f: &mut File, n: P<Node>, function: P<Node>, value: P<Node>, usages: &Usages) -> Result<Vec<Edit>, Refusal> {
    let facts = Facts::of(f, &[value]);
    let d = n.parent().ok_or("it is not declared here")?;
    // Where each parameter stands in the value.
    let mut parameters = Vec::new();
    for p in function.parameters() {
        let symbol = p.name().and_then(|n| f.checker.get_symbol_at_location_exported(n)).ok_or("a parameter has no name")?;
        let uses: Vec<(P<Node>, bool)> = facts.of_symbol(symbol).map(|u| (u.node, u.nested)).collect();
        if facts.of_symbol(symbol).any(|u| u.write) {
            return Err(format!("it changes its parameter `{}`", symbol.name()));
        }
        parameters.push((symbol, uses));
    }
    let returns = !function.body().is_some_and(|b| b.kind() == Kind::Block && b.statements().first().is_some_and(|s| s.kind() == Kind::ExpressionStatement));
    // `x => g(x)`: the arguments happen in the same order, right before `g`.
    let order: Vec<P<Node>> = parameters.iter().flat_map(|(_, u)| u.iter().map(|u| u.0)).collect();
    let forwards = value.kind() == Kind::CallExpression
        && value.expression().is_some_and(reads)
        && value.arguments().iter().all(|a| scope::is_plain(*a))
        && parameters.iter().all(|(_, u)| u.len() == 1 && !u[0].1)
        && order.windows(2).all(|w| w[0].pos() < w[1].pos())
        && order.iter().all(|u| value.arguments().contains(u));
    let mut edits = Vec::new();
    let mut calls = 0;
    for r in usages.files.iter().flat_map(|(_, r)| r) {
        let range = bytes(f.text, r);
        let Some(u) = at(f, &range).filter(|u| *u != n) else { continue };
        let line = f.line(f.start(u));
        let call = call_of(u).filter(|c| c.kind() == Kind::CallExpression && c.expression() == Some(u));
        let call = call.ok_or_else(|| format!("line {line} uses it without calling it"))?;
        if d.pos() <= u.pos() && u.end() <= d.end() {
            return Err("it calls itself".into());
        }
        if !returns && call.parent().is_none_or(|p| p.kind() != Kind::ExpressionStatement) {
            return Err(format!("line {line} uses its result, which is always `undefined`"));
        }
        for x in &facts.uses {
            let inside = scope::declarations(f, x.symbol).any(|d| function.pos() <= d.pos() && d.end() <= function.end());
            let parameter = parameters.iter().any(|(p, _)| scope::same(*p, x.symbol));
            if x.symbol.flags().intersects(SymbolFlags::TypeParameter) && inside {
                return Err("it uses its type parameters".into());
            }
            if !inside && !parameter && !visible(f, x.symbol, x.node.text(), u) {
                return Err(format!("`{}` means something else on line {line}", x.node.text()));
            }
        }
        let arguments = call.arguments();
        if arguments.iter().any(|a| a.kind() == Kind::SpreadElement) || arguments.len() > parameters.len() {
            return Err(format!("the arguments on line {line} don't match the parameters"));
        }
        let from = f.start(value);
        let mut code = f.text[from..f.end(value)].to_owned();
        let mut inner = Vec::new();
        for (i, (symbol, uses)) in parameters.iter().enumerate() {
            let a = arguments.get(i).copied();
            let once = uses.len() == 1 && !uses[0].1 && scope::is_pure(value) && always(uses[0].0, value);
            let pure = a.is_none_or(scope::is_pure);
            if !pure && !once && !forwards {
                return Err(format!("the argument for `{}` on line {line} has to be computed once, and first", symbol.name()));
            }
            if let Some(a) = a.filter(|a| uses.len() > 1 && !scope::is_plain(*a)) {
                return Err(format!("`{}` on line {line} would be made {} times", f.slice(a), uses.len()));
            }
            let literal = a.is_none_or(|a| matches!(a.kind(), Kind::StringLiteral | Kind::NumericLiteral | Kind::TrueKeyword | Kind::FalseKeyword | Kind::NullKeyword));
            if uses.iter().any(|u| u.1) && !literal {
                return Err(format!("`{}` is used by a function inside it, which can run later", symbol.name()));
            }
            for (u, _) in uses {
                let mut text = a.map_or("undefined", |a| f.slice(a)).to_owned();
                let p = u.parent().unwrap_or(*u);
                if a.is_some_and(|a| parentheses(f, *u, p, a)) {
                    text = format!("({text})");
                }
                if p.kind() == Kind::ShorthandPropertyAssignment {
                    text = format!("{}: {text}", f.slice(*u));
                }
                inner.push((f.start(*u) - from..f.end(*u) - from, text));
            }
        }
        // At most one argument that does something, unless they keep their order.
        if !forwards && arguments.iter().filter(|a| !scope::is_pure(**a)).count() > 1 {
            return Err(format!("the arguments on line {line} would be computed in another order"));
        }
        inner.sort_by_key(|i| i.0.start);
        for (r, t) in inner.into_iter().rev() {
            code.replace_range(r, &t);
        }
        let code = f.reindent(&code, &[], f.indent(from), f.indent(f.start(call)));
        let p = call.parent().unwrap_or(call);
        let code = if parentheses(f, call, p, value) { format!("({code})") } else { code };
        let code = format!("{}{code}", f.semicolon_before(call, &code));
        let range = f.start(call)..f.end(call);
        if edits.iter().any(|e: &Edit| e.at.start < range.end && range.start < e.at.end) {
            return Err(format!("line {line} calls it inside its own arguments; inline the variable or call first"));
        }
        edits.push(Edit { at: range, text: code });
        calls += 1;
    }
    if calls == 0 {
        return Err("it is never called; delete it instead".into());
    }
    edits.extend(deletion(f, n).and_then(Result::ok).ok_or("its declaration can't be removed")?);
    Ok(edits)
}

/// Whether evaluating the whole always evaluates this part.
fn always(n: P<Node>, whole: P<Node>) -> bool {
    let sometimes = |p: P<Node>| {
        let logical = p.kind() == Kind::BinaryExpression && matches!(p.as_binary_expression().operator_token.kind(), Kind::AmpersandAmpersandToken | Kind::BarBarToken | Kind::QuestionQuestionToken);
        logical || p.kind() == Kind::ConditionalExpression || ast::is_optional_chain(p)
    };
    let mut p = n;
    while p != whole {
        let Some(up) = p.parent() else { return false };
        if sometimes(up) {
            return false;
        }
        p = up;
    }
    true
}

// Change signature

#[derive(Debug, PartialEq)]
struct Wanted {
    name: String,
    /// As it is written in the declaration.
    text: String,
    /// What callers pass for a new parameter.
    value: Option<String>,
}

/// Cuts at a character that is not inside brackets or quotes.
fn cut(s: &str, mark: char) -> Vec<&str> {
    let (mut out, mut depth, mut quote, mut from, mut previous) = (Vec::new(), 0i32, None, 0, ' ');
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q && previous != '\\' => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`') => quote = Some(c),
            (None, '(' | '[' | '{' | '<') => depth += 1,
            (None, '>') if previous == '=' => {}
            (None, ')' | ']' | '}' | '>') => depth -= 1,
            _ if c == mark && depth == 0 && !(c == '=' && (s[i + 1..].starts_with(['>', '=']) || matches!(previous, '=' | '!' | '<' | '>'))) => {
                out.push(&s[from..i]);
                from = i + c.len_utf8();
            }
            _ => {}
        }
        previous = c;
    }
    out.push(&s[from..]);
    out
}

/// Reads `b, a: number, c: string = "x"`, given the parameters there are now.
fn wanted(list: &str, now: &[(String, String)]) -> Result<Vec<Wanted>, Refusal> {
    let list = list.trim();
    let list = list.strip_prefix('(').and_then(|l| l.strip_suffix(')')).unwrap_or(list);
    let mut out: Vec<Wanted> = Vec::new();
    for part in cut(list, ',').into_iter().map(tidy).filter(|p| !p.is_empty()) {
        let head = cut(cut(&part, '=')[0], ':')[0].trim().trim_end_matches('?');
        let name = if head.starts_with(['{', '[']) { head } else { head.rsplit(' ').next().unwrap_or(head) }.trim_start_matches("...").to_owned();
        if out.iter().any(|o| o.name == name) {
            return Err(format!("`{name}` is there twice"));
        }
        let known = now.iter().find(|(n, _)| *n == name);
        out.push(match known {
            // The name alone keeps the parameter as it is.
            Some((_, text)) => Wanted { text: if part == name { text.clone() } else { part.clone() }, name, value: None },
            None => {
                if !super::is_identifier(&name) {
                    return Err(format!("`{part}` is no parameter; write them as in `a, b: string = \"x\"`"));
                }
                let mut halves = cut(&part, '=');
                let value = (halves.len() > 1).then(|| halves.split_off(1).join("=").trim().to_owned());
                let text = halves[0].trim().to_owned();
                if value.is_none() && !text.contains('?') {
                    return Err(format!("`{name}` is new; say what callers pass for it, as in `{text} = 0`, or make it optional with `?`"));
                }
                Wanted { name, text, value }
            }
        });
    }
    Ok(out)
}

fn signature(e: &Engine, uri: &str, start: &Value, usages: &Usages, list: &str) -> Result<Changed, Value> {
    let gone = || failure("the code has changed since this was offered");
    let (now, wanted) = with_file(e, uri, |f| {
        let start = text::offset(f.text, start);
        let function = name_at(f, &(start..start)).and_then(function_of)?;
        let now: Vec<(String, String)> = own_parameters(function).iter().map(|p| (parameter_name(f, *p), tidy(f.slice(*p)))).collect();
        let wanted = wanted(list, &now);
        Some((now, wanted))
    })?
    .ok_or_else(gone)?;
    let wanted = wanted.map_err(failure)?;
    let same = wanted.len() == now.len() && wanted.iter().zip(&now).all(|(w, n)| w.text == n.1);
    if same {
        let list: Vec<&str> = now.iter().map(|n| n.1.as_str()).collect();
        return Err(failure(format!("give the parameters it should have; now they are `{}`", list.join(", "))));
    }
    everywhere(e, usages, &|f, function| declaration(f, function, &now, &wanted), &|f, call| arguments(f, call, &now, &wanted))
}

type Change<'a> = &'a dyn Fn(&mut File, P<Node>) -> Result<Option<Edit>, Refusal>;

/// Changes every declaration of a function and every call.
fn everywhere(e: &Engine, usages: &Usages, declared: Change, called: Change) -> Result<Changed, Value> {
    let mut out = Vec::new();
    let mut passed_on = Vec::new();
    for (file, places) in &usages.files {
        let (edits, others) = with_file(e, file, |f| {
            let mut edits: Vec<Edit> = Vec::new();
            let mut others = Vec::new();
            for p in places {
                let r = bytes(f.text, p);
                let Some(n) = at(f, &r) else { continue };
                let n = if n.kind() == Kind::Constructor { n } else { ast::find_ancestor(n, |a| f.start(a) == r.start && f.end(a) == r.end).unwrap_or(n) };
                if let Some(function) = function_of(n) {
                    if f.file.is_declaration_file() || file.contains("/node_modules/") {
                        return Err(format!("it is declared in {file}, which is not code of this project"));
                    }
                    edits.extend(declared(f, function)?);
                } else if let Some(call) = call_of(n) {
                    edits.extend(called(f, call)?);
                } else if !is_neutral(n) {
                    others.push(place(e, f, n));
                }
            }
            // One call can be among the arguments of another.
            edits.sort_by_key(|e| (e.at.start, e.at.end));
            if edits.windows(2).any(|w| w[1].at.start < w[0].at.end) {
                return Err("a call stands inside the arguments of another one; put its result in a constant first".to_owned());
            }
            Ok((if edits.is_empty() { None } else { Some(edited(f, file, edits)) }, others))
        })?
        .map_err(failure)?;
        out.extend(edits);
        passed_on.extend(others);
    }
    if !passed_on.is_empty() {
        return Err(failure(format!("it is used without a call at {}, where its parameters matter too", several(passed_on))));
    }
    Ok(out)
}

fn parameter_name(f: &File, p: P<Node>) -> String {
    p.name().map_or_else(String::new, |n| tidy(f.slice(n)))
}

/// Replaces the elements of a list, keeping one per line where it was so.
fn relist(f: &File, all: &[P<Node>], start: usize, list: Vec<String>) -> Edit {
    let (Some(&first), Some(&last)) = (all.first(), all.last()) else {
        return Edit { at: start..start, text: list.join(", ") };
    };
    let lines = all.len() > 1 && all.windows(2).all(|w| f.line(f.start(w[0])) != f.line(f.start(w[1])));
    let gap = if lines { format!(",\n{}", f.indent(f.start(first))) } else { ", ".to_owned() };
    let mut end = f.end(last);
    if list.is_empty() {
        let rest = &f.text[end..];
        end += rest.len() - rest.trim_start().strip_prefix(',').unwrap_or(rest).len();
    }
    Edit { at: f.start(first)..end, text: list.join(&gap) }
}

/// Something else than this declaration says what the parameters are.
pub fn is_fixed(f: &File, function: P<Node>) -> Result<(), Refusal> {
    let line = f.line(f.start(function));
    let overloads = function.symbol().is_some_and(|s| s.declarations().iter().filter(|d| d.parent() == function.parent() && ast::is_function_like(**d)).count() > 1);
    if overloads {
        return Err(format!("it has overloads on line {line}"));
    }
    // `const f: Handler = (a) => ...` has to go on fitting `Handler`.
    let typed = ast::find_ancestor(function, |n| matches!(n.kind(), Kind::VariableDeclaration | Kind::PropertyDeclaration) || ast::is_statement(n)).and_then(|d| match d.kind() {
        Kind::VariableDeclaration | Kind::PropertyDeclaration => d.type_node().filter(|t| *t != function && d.initializer().map(ast::skip_parentheses) == Some(function)),
        _ => None,
    });
    if let Some(t) = typed {
        return Err(format!("line {line} says that it is a `{}`; change that type first", tidy(f.slice(t))));
    }
    let holder = function.parent().filter(|p| function.kind() == Kind::FunctionType && matches!(p.kind(), Kind::VariableDeclaration | Kind::PropertyDeclaration));
    if let Some(v) = holder.and_then(|p| p.initializer()) {
        return Err(format!("line {line} gives it the function `{}`; change that one first", tidy(f.slice(v))));
    }
    Ok(())
}

fn declaration(f: &mut File, function: P<Node>, now: &[(String, String)], wanted: &[Wanted]) -> Result<Option<Edit>, Refusal> {
    let own = own_parameters(function);
    let line = f.line(f.start(function));
    if own.len() > now.len() {
        return Err(format!("line {line} declares it with more parameters"));
    }
    is_fixed(f, function)?;
    // An implementation can name them differently, or leave some out at the end.
    let mut list: Vec<Option<String>> = Vec::new();
    for w in wanted {
        let i = now.iter().position(|(n, _)| *n == w.name);
        list.push(match i {
            Some(i) => match own.get(i) {
                Some(p) if w.text == now[i].1 || tidy(f.slice(*p)) != now[i].1 => Some(f.slice(*p).to_owned()),
                Some(_) => Some(w.text.clone()),
                None => None,
            },
            None => Some(w.text.clone()),
        });
    }
    while list.last().is_some_and(Option::is_none) {
        list.pop();
    }
    let list: Vec<String> = list.into_iter().zip(wanted).map(|(own, w)| own.unwrap_or_else(|| w.text.clone())).collect();
    for (i, p) in own.iter().enumerate() {
        if wanted.iter().any(|w| w.name == now[i].0) {
            continue;
        }
        if p.modifiers().is_some() {
            return Err(format!("`{}` is also a property of the class", now[i].0));
        }
        let mut names = Vec::new();
        scope::walk(*p, &mut |n| {
            if matches!(n.kind(), Kind::Parameter | Kind::BindingElement) {
                names.extend(n.name().filter(|n| n.kind() == Kind::Identifier));
            }
            true
        });
        for n in names {
            let Some(symbol) = f.checker.get_symbol_at_location_exported(n) else { continue };
            let used = f.checker.get_references_to_symbol_in_file(f.file, symbol).into_iter().find(|u| !p.contains(Some(*u)));
            if let Some(u) = used {
                return Err(format!("line {} still uses `{}`", f.line(f.start(u)), n.text()));
            }
        }
    }
    if let Some(p) = wanted.iter().filter(|w| !now.iter().any(|(n, _)| *n == w.name)).find(|w| function.body().is_some_and(|b| !f.name_is_free(&w.name, &[b]) && mentions(b, &w.name))) {
        return Err(format!("`{}` already means something on line {line}", p.name));
    }
    let bare = function.kind() == Kind::ArrowFunction && own.len() == 1 && f.start(own[0]) == f.start(function) && !f.slice(function).starts_with('(');
    let start = function.parameter_list().map_or(f.start(function), |l| offset(l.pos()));
    let this = function.parameters().len() > own.len();
    let mut edit = relist(f, &own, start, list);
    if bare {
        edit.text = format!("({})", edit.text);
    } else if this && own.is_empty() {
        let end = function.parameters().last().map_or(start, |p| f.end(*p));
        edit = Edit { at: end..end, text: format!(", {}", edit.text) };
    }
    Ok((f.text[edit.at.clone()] != edit.text).then_some(edit))
}

fn mentions(n: P<Node>, name: &str) -> bool {
    let mut found = false;
    scope::walk(n, &mut |n| {
        found |= n.kind() == Kind::Identifier && n.text() == name;
        !found
    });
    found
}

fn arguments(f: &mut File, call: P<Node>, now: &[(String, String)], wanted: &[Wanted]) -> Result<Option<Edit>, Refusal> {
    let none = call.kind() == Kind::NewExpression && call.argument_list().is_none();
    let own: &[P<Node>] = if none { &[] } else { call.arguments() };
    let line = f.line(f.start(call));
    let rest = now.iter().position(|(_, t)| t.starts_with("..."));
    if own.iter().any(|a| a.kind() == Kind::SpreadElement) {
        return Err(format!("line {line} passes `...`, so it isn't clear which argument is which"));
    }
    if own.len() > now.len() && rest.is_none() {
        return Err(format!("line {line} passes too many arguments"));
    }
    let mut list: Vec<Option<String>> = Vec::new();
    let mut order = Vec::new();
    for w in wanted {
        match now.iter().position(|(n, _)| *n == w.name) {
            Some(i) if rest == Some(i) => {
                for (k, a) in own.iter().enumerate().skip(i) {
                    list.push(Some(f.slice(*a).to_owned()));
                    order.push(k);
                }
            }
            Some(i) => {
                list.push(own.get(i).map(|a| f.slice(*a).to_owned()));
                order.extend(own.get(i).map(|_| i));
            }
            None => list.push(w.value.clone()),
        }
    }
    if let Some((i, _)) = own.iter().enumerate().find(|(i, a)| !order.contains(i) && !scope::is_pure(**a)) {
        return Err(format!("the argument `{}` on line {line} does something, and would be gone", f.slice(own[i])));
    }
    let moved = order.windows(2).any(|w| w[0] > w[1]);
    if moved && own.iter().filter(|a| !scope::is_pure(**a)).count() > 1 {
        return Err(format!("the arguments on line {line} would be computed in another order"));
    }
    while list.last().is_some_and(Option::is_none) {
        list.pop();
    }
    let list: Vec<String> = list.into_iter().map(|a| a.unwrap_or_else(|| "undefined".into())).collect();
    if none {
        return Ok((!list.is_empty()).then(|| Edit { at: f.end(call)..f.end(call), text: format!("({})", list.join(", ")) }));
    }
    let start = call.argument_list().map_or(f.end(call) - 1, |l| offset(l.pos()));
    let edit = relist(f, own, start, list);
    Ok((f.text[edit.at.clone()] != edit.text).then_some(edit))
}

// Parameters to one object

/// A parameter as callers see it.
struct Field {
    name: String,
    optional: bool,
    rest: bool,
}

fn to_object(e: &Engine, uri: &str, start: &Value, usages: &Usages) -> Result<Changed, Value> {
    let fields = with_file(e, uri, |f| {
        let start = text::offset(f.text, start);
        let function = name_at(f, &(start..start)).and_then(function_of)?;
        Some(own_parameters(function).into_iter().map(|p| Field { name: parameter_name(f, p), optional: is_optional(p), rest: is_rest(p) }).collect::<Vec<_>>())
    })?
    .ok_or_else(|| failure("the code has changed since this was offered"))?;
    everywhere(e, usages, &|f, function| gathered(f, function, Some(&fields)).map(Some), &|f, call| as_object(f, call, &fields))
}

fn is_rest(p: P<Node>) -> bool {
    p.as_parameter_declaration().dot_dot_dot_token().is_some()
}

fn is_optional(p: P<Node>) -> bool {
    p.initializer().is_some() || p.question_token().is_some() || is_rest(p)
}

/// The parameters of a declaration as one. `fields` has the names that callers use.
fn gathered(f: &mut File, function: P<Node>, fields: Option<&[Field]>) -> Result<Edit, Refusal> {
    let own = own_parameters(function);
    let line = f.line(f.start(function));
    is_fixed(f, function)?;
    if fields.is_some_and(|n| n.len() != own.len()) {
        return Err(format!("line {line} declares it with another number of parameters"));
    }
    if own.len() < function.parameters().len() {
        return Err("it has a `this` parameter".into());
    }
    if function.type_node().is_some_and(|t| t.kind() == Kind::TypePredicate) {
        return Err("its return type is about a parameter, which has to stay one".into());
    }
    if Facts::of(f, function.body().as_slice()).arguments {
        return Err("it uses `arguments`".into());
    }
    let inside = &f.text[f.start(own[0])..f.end(own[own.len() - 1])];
    if inside.contains("typeof ") {
        return Err("the type of one parameter is taken from another".into());
    }
    let lines = own.windows(2).all(|w| f.line(f.start(w[0])) != f.line(f.start(w[1])));
    for w in own.windows(2) {
        if f.text[f.end(w[0])..f.start(w[1])].contains('/') {
            return Err("there are comments between the parameters".into());
        }
    }
    let has_body = function.body().is_some();
    let (mut names, mut types) = (Vec::new(), Vec::new());
    for (i, &p) in own.iter().enumerate() {
        let name = p.name().filter(|n| n.kind() == Kind::Identifier).ok_or_else(|| format!("`{}` has no name for callers to use", parameter_name(f, p)))?;
        if p.modifiers().is_some() {
            return Err(format!("`{}` is also a property of the class, or decorated", name.text()));
        }
        if fields.is_some_and(|n| n[i].optional != is_optional(p)) {
            return Err(format!("`{}` can be left out in one declaration and not in the one on line {line}", name.text()));
        }
        let outer = fields.map_or(name.text(), |n| n[i].name.as_str()).to_owned();
        let default = match p.initializer() {
            Some(v) => format!(" = {}", f.slice(v)),
            None if is_rest(p) => " = []".into(),
            None => String::new(),
        };
        names.push(format!("{}{default}", if outer == name.text() { outer.clone() } else { format!("{outer}: {}", name.text()) }));
        if f.js {
            continue;
        }
        let of = match p.type_node() {
            Some(t) => f.slice(t).to_owned(),
            None => {
                let t = f.checker.get_type_at_location(p);
                let (text, _) = super::extract::type_text(f, t, function, function).filter(|(t, _)| !t.contains("import(")).ok_or_else(|| format!("the type of `{}` has a name that can't be used here; write it out first", name.text()))?;
                text.trim_end_matches(" | undefined").to_owned()
            }
        };
        types.push(format!("{outer}{}: {of}", if fields.map_or(is_optional(p), |n| n[i].optional) { "?" } else { "" }));
    }
    let indent = f.indent(f.start(own[0])).to_owned();
    let (outer, inner) = (indent.clone(), format!("{indent}{}", f.unit));
    let list = |items: &[String], mark: &str| {
        if lines { format!("{{\n{}{outer}}}", items.iter().map(|t| format!("{inner}{t}{mark}\n")).collect::<String>()) } else { format!("{{ {} }}", items.join(&format!("{} ", if mark.is_empty() { ";" } else { mark }))) }
    };
    let optional = own.iter().enumerate().all(|(i, p)| fields.map_or(is_optional(*p), |n| n[i].optional));
    let mut text = if has_body { list(&names, ",") } else { "options".to_owned() };
    if !f.js {
        let of = list(&types, f.semi);
        text += &if !has_body && optional { format!("?: {of}") } else { format!(": {of}") };
    }
    if has_body && optional {
        text += " = {}";
    }
    // `(a, b,)`
    Ok(Edit { at: f.start(own[0])..f.end(own[own.len() - 1]), text })
}

fn as_object(f: &mut File, call: P<Node>, fields: &[Field]) -> Result<Option<Edit>, Refusal> {
    let none = call.kind() == Kind::NewExpression && call.argument_list().is_none();
    let own: &[P<Node>] = if none { &[] } else { call.arguments() };
    let line = f.line(f.start(call));
    if own.is_empty() {
        return if fields.iter().all(|n| n.optional) { Ok(None) } else { Err(format!("line {line} passes no arguments")) };
    }
    let rest = fields.iter().position(|n| n.rest);
    if own.len() > fields.len() && rest.is_none() {
        return Err(format!("line {line} passes too many arguments"));
    }
    if own.iter().enumerate().any(|(i, a)| a.kind() == Kind::SpreadElement && rest.is_none_or(|r| i < r)) {
        return Err(format!("line {line} passes `...`, so it isn't clear which argument is which"));
    }
    let lines = f.line(f.start(own[0])) != f.line(f.start(call)) && own.windows(2).all(|w| f.line(f.end(w[0])) != f.line(f.start(w[1])));
    let indent = f.indent(f.start(own[0]));
    let inner = format!("{indent}{}", f.unit);
    let code = |a: P<Node>| if lines { f.moved(&[a], f.start(a)..f.end(a), &inner) } else { f.slice(a).to_owned() };
    let mut list = Vec::new();
    for (i, n) in fields.iter().enumerate() {
        let value = if n.rest {
            let more: Vec<String> = own.iter().skip(i).map(|a| code(*a)).collect();
            // `...all` alone is the list itself.
            match &more[..] {
                [] => continue,
                [one] if one.starts_with("...") => one[3..].trim().to_owned(),
                _ => format!("[{}]", more.join(", ")),
            }
        } else {
            let Some(a) = own.get(i) else { break };
            code(*a)
        };
        if n.optional && value == "undefined" {
            continue;
        }
        list.push(if value == n.name { value } else { format!("{}: {value}", n.name) });
    }
    let text = if list.is_empty() {
        "{}".into()
    } else if lines {
        format!("{{\n{}{indent}}}", list.iter().map(|l| format!("{inner}{l},\n")).collect::<String>())
    } else {
        format!("{{ {} }}", list.join(", "))
    };
    Ok(Some(Edit { at: f.start(own[0])..f.end(own[own.len() - 1]), text }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_lists_are_read() {
        let now = [("a".to_owned(), "a: Map<string, () => void>".to_owned()), ("b".to_owned(), "b = 1".to_owned())];
        let read = wanted("b, a, c: { x: number, y: '=,' } = { x: 1, y: '=,' }, d?: () => void", &now).unwrap();
        let texts: Vec<(&str, Option<&str>)> = read.iter().map(|w| (w.text.as_str(), w.value.as_deref())).collect();
        let expected = [("b = 1", None), ("a: Map<string, () => void>", None), ("c: { x: number, y: '=,' }", Some("{ x: 1, y: '=,' }")), ("d?: () => void", None)];
        assert_eq!(texts, expected);
        assert!(wanted("a, c: number", &now).unwrap_err().contains("callers"));
        assert_eq!(wanted("", &now).unwrap(), []);
    }
}
