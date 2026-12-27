//! Rewrites inside one file: forms of functions, `a && a.b` as `a?.b`, a property as a getter and
//! a setter. After TypeScript 6 (`services/refactors/`), but refused where the program would do
//! something else.

use super::convert::closing;
use super::fixes::at;
use super::project::{function_of, name_at};
use super::{promises, scope};
use super::{Edit, File, Refactoring, Refusal};
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, NodeFlags};
use tsrs_checker::TypeFlags;
use tsrs_core::P;

pub fn offered(f: &mut File, range: &Range<usize>) -> Vec<Refactoring> {
    let mut out = Vec::new();
    let mut add = |title: &str, kind, id: &str, outcome| out.push(Refactoring { title: title.into(), kind, id: id.into(), new_name: None, outcome });
    let n = at(f, range);
    if let Some(function) = name_at(f, range).and_then(function_of).or_else(|| n.and_then(|n| keyword_of(f, n, range))) {
        match function.kind() {
            Kind::FunctionDeclaration if function.body().is_some() => add("Convert to arrow function", "refactor.rewrite.function.arrow", "arrow", declaration_to_arrow(f, function)),
            Kind::FunctionExpression => add("Convert to arrow function", "refactor.rewrite.function.arrow", "arrow", expression_to_arrow(f, function)),
            _ => {}
        }
        if !promises::chains(function).is_empty() {
            add("Convert to async function", "refactor.rewrite.function.async", "async", promises::convert(f, function));
        }
        if let Some(v) = variable_of(function) {
            add("Convert to function declaration", "refactor.rewrite.function.named", "function", to_declaration(f, function, v));
        }
    }
    if let Some(n) = n {
        if let Some(outcome) = chain(f, n) {
            add("Convert to optional chain", "refactor.rewrite.expression.optionalChain", "optional-chain", outcome);
        }
        if let Some(p) = n.parent().filter(|p| p.kind() == Kind::PropertyDeclaration && p.name() == Some(n)) {
            add("Convert to getter and setter", "refactor.rewrite.property.generateAccessors", "accessors", accessors(f, p));
        }
    }
    out
}

// Functions

/// The function whose `function` or `=>` is at a place.
fn keyword_of(f: &File, n: P<Node>, range: &Range<usize>) -> Option<P<Node>> {
    let function = ast::find_ancestor(n, ast::is_function_like)?;
    match function.kind() {
        Kind::FunctionExpression | Kind::FunctionDeclaration => {
            let start = f.start(function);
            let end = function.parameters().first().map_or(f.start(function.body()?), |p| f.start(*p));
            (range.start >= start && range.end < end).then_some(function)
        }
        Kind::ArrowFunction => {
            let t = function.as_arrow_function().equals_greater_than_token?;
            (f.start(t) <= range.start && range.end <= f.end(t)).then_some(function)
        }
        _ => None,
    }
}

/// `v` in `const v = () => 1`, when nothing else is in the statement.
fn variable_of(function: P<Node>) -> Option<P<Node>> {
    let v = function.parent().filter(|v| v.kind() == Kind::VariableDeclaration && v.name().is_some_and(|n| n.kind() == Kind::Identifier))?;
    let list = v.parent()?;
    let statement = list.parent()?;
    let alone = statement.kind() == Kind::VariableStatement && list.as_variable_declaration_list().declarations.nodes().len() == 1;
    alone.then_some(v)
}

/// What a function takes from the way it is called, which an arrow function does not have.
pub fn own_context(function: P<Node>) -> Option<&'static str> {
    let mut found = None;
    let mut look = |n: P<Node>| {
        scope::walk(n, &mut |n| {
            match n.kind() {
                Kind::ThisKeyword | Kind::ThisType => found = Some("this"),
                Kind::SuperKeyword => found = Some("super"),
                Kind::MetaProperty if n.name().is_some_and(|n| n.text() == "target") => found = Some("new.target"),
                Kind::Identifier if n.text() == "arguments" && !n.parent().is_some_and(|p| p.name() == Some(n)) => found = Some("arguments"),
                Kind::FunctionDeclaration | Kind::FunctionExpression | Kind::ClassDeclaration | Kind::ClassExpression => return false,
                Kind::MethodDeclaration | Kind::GetAccessor | Kind::SetAccessor => return false,
                _ => {}
            }
            true
        });
    };
    function.parameters().iter().for_each(|p| look(*p));
    if let Some(b) = function.body() {
        look(b);
    }
    if function.parameters().first().is_some_and(|p| p.name().is_some_and(|n| n.text_or_empty() == "this")) {
        found = Some("this");
    }
    found
}

trait TextOrEmpty {
    fn text_or_empty(&self) -> &'static str;
}

impl TextOrEmpty for P<Node> {
    /// `text` fails on patterns such as `{ a }`.
    fn text_or_empty(&self) -> &'static str {
        if self.kind() == Kind::Identifier { self.text() } else { "" }
    }
}

/// Where the parts of a function are: its type parameters and parameters, up to its body.
fn head(f: &File, function: P<Node>) -> Result<Range<usize>, Refusal> {
    let body = f.start(function.body().ok_or("it has no body here")?);
    let from = match function.name() {
        Some(n) if function.kind() != Kind::ArrowFunction => f.end(n),
        _ if function.kind() == Kind::ArrowFunction => f.start(function),
        _ => f.start(function) + f.slice(function).find("function").ok_or("it has no `function`")? + "function".len(),
    };
    Ok(from..body)
}

fn is_async(function: P<Node>) -> bool {
    function.modifier_flags().intersects(ModifierFlags::Async)
}

/// `(a: number): string => {…}` from `function (a: number): string {…}`.
fn arrow_text(f: &File, function: P<Node>) -> Result<String, Refusal> {
    match own_context(function) {
        Some(what) => Err(format!("it uses its own `{what}`")),
        None => as_arrow(f, function),
    }
}

/// The same for a function whose `this` was meant to be the one around it.
pub fn method_to_arrow(f: &File, function: P<Node>) -> Result<String, Refusal> {
    match own_context(function) {
        Some(what) if what != "this" => Err(format!("it uses its own `{what}`")),
        _ => as_arrow(f, function),
    }
}

fn as_arrow(f: &File, function: P<Node>) -> Result<String, Refusal> {
    let what = if function.kind() == Kind::FunctionDeclaration { function.as_function_declaration().asterisk_token() } else { function.as_function_expression().asterisk_token() };
    if what.is_some() {
        return Err("a generator can't be an arrow function".into());
    }
    let head = head(f, function)?;
    let mut parts = f.text[head.clone()].trim().to_owned();
    if let [t] = function.type_parameters()
        && f.file.file_name().ends_with(".tsx")
        && !f.slice(*t).contains(" extends ")
    {
        // `<T>(` would be read as a tag.
        let after = f.end(*t) - head.start - (f.text[head.clone()].len() - f.text[head.clone()].trim_start().len());
        if !parts[after..].trim_start().starts_with(',') {
            parts.insert(after, ',');
        }
    }
    let body = &f.text[head.end..f.end(function)];
    Ok(format!("{}{parts} => {body}", if is_async(function) { "async " } else { "" }))
}

fn uses(f: &mut File, name: P<Node>) -> Vec<P<Node>> {
    let Some(symbol) = f.checker.get_symbol_at_location_exported(name) else { return Vec::new() };
    f.checker.get_references_to_symbol_in_file(f.file, symbol).into_iter().filter(|u| *u != name).collect()
}

/// A use that only a real function allows.
fn as_function(f: &File, uses: &[P<Node>]) -> Result<(), Refusal> {
    for &u in uses {
        let Some(p) = u.parent() else { continue };
        let line = f.line(f.start(u));
        if p.kind() == Kind::NewExpression && p.expression() == Some(u) {
            return Err(format!("line {line} calls it with `new`"));
        }
        if p.kind() == Kind::PropertyAccessExpression && p.name().is_some_and(|n| n.text() == "prototype") {
            return Err(format!("line {line} uses its prototype"));
        }
        if matches!(p.kind(), Kind::ExpressionWithTypeArguments) {
            return Err(format!("line {line} extends it"));
        }
    }
    Ok(())
}

fn declaration_to_arrow(f: &mut File, function: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let name = function.name().ok_or("it has no name")?;
    if function.modifier_flags().intersects(ModifierFlags::Default) {
        return Err("`export default` can't be followed by `const`".into());
    }
    if f.checker.get_symbol_at_location_exported(name).is_some_and(|s| s.declarations().len() > 1) {
        return Err("it has more than one declaration".into());
    }
    let block = function.parent().is_some_and(|p| matches!(p.kind(), Kind::SourceFile | Kind::Block | Kind::ModuleBlock | Kind::CaseClause | Kind::DefaultClause));
    if !block {
        return Err("a `const` can't stand here".into());
    }
    if function.type_node().is_some_and(|t| f.slice(t).starts_with("asserts ")) {
        return Err("a function that asserts needs a declaration".into());
    }
    let uses = uses(f, name);
    as_function(f, &uses)?;
    let start = f.start(function);
    for &u in &uses {
        let p = u.parent().unwrap_or(u);
        let line = f.line(f.start(u));
        if ast::is_write_access(u) {
            return Err(format!("line {line} assigns to it"));
        }
        let in_type = matches!(p.kind(), Kind::TypeQuery | Kind::ExportSpecifier);
        if f.start(u) < start && !in_type {
            return Err(format!("line {line} uses it before this place, where a `const` does not exist yet"));
        }
        let value = p.kind() == Kind::PropertyAccessExpression && p.parent().is_some_and(|b| b.kind() == Kind::BinaryExpression && b.as_binary_expression().left == p);
        if function.contains(Some(u)) && function.type_node().is_none() && !f.js && !value {
            return Err("it calls itself, and has no return type; write that out first".into());
        }
    }
    let text = arrow_text(f, function)?;
    // `export async function`: what stands before the first word of the function itself.
    let words = &f.text[start..f.start(name)];
    let at = words.rfind("async").filter(|_| is_async(function)).or(words.rfind("function")).ok_or("it has no `function`")?;
    if words[at..].contains("/*") || words[at..].contains("//") {
        return Err("there is a comment before its name".into());
    }
    let end = f.end(function);
    let mut edits = vec![Edit { at: start + at..end, text: format!("const {} = {text}{}", name.text(), f.semi) }];
    // Without semicolons the next line must not go on from this one.
    let next = f.text[end..].trim_start();
    if f.semi.is_empty() && next.starts_with(['(', '[', '`', '+', '-', '/']) && !next.starts_with("//") && !next.starts_with("/*") {
        edits[0].text.push(';');
    }
    Ok(edits)
}

fn expression_to_arrow(f: &mut File, function: P<Node>) -> Result<Vec<Edit>, Refusal> {
    if let Some(n) = function.name()
        && !uses(f, n).is_empty()
    {
        return Err(format!("it uses its own name `{}`", n.text()));
    }
    let parent = function.parent().ok_or("it stands nowhere")?;
    if let Some(v) = variable_of(function) {
        let uses = uses(f, v.name().expect("checked"));
        as_function(f, &uses)?;
    }
    if parent.kind() == Kind::NewExpression && parent.expression() == Some(function) {
        return Err("it is called with `new`".into());
    }
    let outer = ast::find_ancestor(parent, |n| n.kind() != Kind::ParenthesizedExpression).unwrap_or(parent);
    if outer.kind() == Kind::NewExpression && outer.expression().is_some_and(|e| ast::skip_parentheses(e) == function) {
        return Err("it is called with `new`".into());
    }
    if outer.kind() == Kind::BinaryExpression && ast::is_assignment_expression(outer, false) {
        let left = f.slice(outer.as_binary_expression().left);
        if left.contains(".prototype") {
            return Err("methods of a prototype are called with `this`".into());
        }
    }
    let mut text = arrow_text(f, function)?;
    if scope::needs_parentheses(function, ast::OperatorPrecedence::Assignment) {
        text = format!("({text})");
    }
    Ok(vec![Edit { at: f.start(function)..f.end(function), text }])
}

fn to_declaration(f: &mut File, function: P<Node>, v: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let name = v.name().ok_or("it has no name")?;
    let list = v.parent().ok_or("it is in no list")?;
    let statement = list.parent().ok_or("it is in no statement")?;
    if v.type_node().is_some() {
        return Err(format!("`{}` has a type of its own, which a declaration can't have", name.text()));
    }
    if !list.flags().intersects(NodeFlags::Const) && uses(f, name).iter().any(|u| ast::is_write_access(*u)) {
        return Err(format!("`{}` gets other values", name.text()));
    }
    if let Some(own) = function.name().filter(|_| function.kind() == Kind::FunctionExpression)
        && own.text() != name.text()
        && !uses(f, own).is_empty()
    {
        return Err(format!("it uses its own name `{}`", own.text()));
    }
    let arrow = function.kind() == Kind::ArrowFunction;
    if let Some(what) = own_context(function).filter(|_| arrow) {
        return Err(format!("it uses `{what}` of the code around it"));
    }
    if let Some(name) = narrowed(f, function) {
        return Err(format!("it relies on what is known about `{name}` at this place, and a declaration also exists before it"));
    }
    let star = if !arrow && function.as_function_expression().asterisk_token().is_some() { "*" } else { "" };
    let head = head(f, function)?;
    let mut parts = f.text[head.clone()].trim().to_owned();
    if arrow {
        let token = function.as_arrow_function().equals_greater_than_token.ok_or("it has no `=>`")?;
        if !f.text[f.end(token)..head.end].trim().is_empty() {
            return Err("there is a comment after `=>`".into());
        }
        parts = f.text[head.start..f.start(token)].trim().to_owned();
        if is_async(function) {
            parts = parts.strip_prefix("async").unwrap_or(&parts).trim_start().to_owned();
        }
        if closing(&parts).is_none() {
            parts = format!("({parts})");
        }
    }
    if !star.is_empty() {
        parts = parts.trim_start_matches('*').trim_start().to_owned();
    }
    // A declaration that never returns is taken to return nothing, unless it says so.
    if function.type_node().is_none() && !f.js && star.is_empty() {
        let signature = f.checker.get_signature_from_declaration_exported(function);
        let t = f.checker.get_return_type_of_signature_exported(signature);
        let text = f.checker.type_to_string_exported(t);
        if matches!(text.as_str(), "never" | "Promise<never>") {
            parts = format!("{parts}: {text}");
        }
    }
    let body = function.body().expect("`head` has seen it");
    let indent = f.indent(f.start(statement));
    let body = if body.kind() == Kind::Block {
        f.text[f.start(body)..f.end(body)].to_owned()
    } else {
        let inner = format!("{indent}{}", f.unit);
        let value = ast::skip_parentheses(body);
        let bare = value.kind() == Kind::ObjectLiteralExpression && f.slice(body).len() == f.slice(value).len() + 2;
        let n = if bare { value } else { body };
        format!("{{\n{inner}return {}{}\n{indent}}}", f.moved(&[n], f.start(n)..f.end(n), &inner), f.semi)
    };
    let words = format!("{}function{star} {}{parts} {body}", if is_async(function) { "async " } else { "" }, name.text());
    // The `;` goes, and a comment before it stays.
    let end = f.end(function);
    let rest = f.text[end..f.end(statement)].trim().trim_end_matches(';').trim();
    if !rest.is_empty() {
        return Err("there is something after the function".into());
    }
    Ok(vec![Edit { at: f.start(list)..f.end(statement), text: words }])
}

/// A variable from outside whose first use in the function already has a narrower type.
fn narrowed(f: &mut File, function: P<Node>) -> Option<&'static str> {
    let mut names = Vec::new();
    scope::walk(function.body()?, &mut |n| {
        if n.kind() == Kind::Identifier && !names.iter().any(|o: &P<Node>| o.text() == n.text()) && !n.parent().is_some_and(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(n)) {
            names.push(n);
        }
        true
    });
    names.into_iter().find(|n| {
        let Some(s) = f.checker.get_symbol_at_location_exported(*n) else { return false };
        let Some(d) = s.value_declaration().filter(|d| matches!(d.kind(), Kind::VariableDeclaration | Kind::Parameter | Kind::BindingElement)) else { return false };
        // Globals such as `Promise` are a type as well, which would look like a difference.
        if function.contains(Some(d)) || !scope::declarations(f, s).any(|o| o == d) {
            return false;
        }
        let (all, here) = (f.checker.get_type_of_symbol(s), f.checker.get_type_at_location(*n));
        // A literal can have two types that read the same.
        all != here && f.checker.type_to_string_exported(all) != f.checker.type_to_string_exported(here)
    }).map(|n| n.text())
}

// Optional chains

fn is_and(n: P<Node>) -> bool {
    n.kind() == Kind::BinaryExpression && n.as_binary_expression().operator_token.kind() == Kind::AmpersandAmpersandToken
}

/// Names and dots, without calls: `a.b.c`, `this.a`, `a[0]`.
fn is_path(n: P<Node>) -> bool {
    match n.kind() {
        Kind::Identifier | Kind::ThisKeyword => true,
        Kind::PropertyAccessExpression | Kind::NonNullExpression => n.expression().is_some_and(is_path),
        Kind::ElementAccessExpression => {
            let i = n.as_element_access_expression().argument_expression;
            n.expression().is_some_and(is_path) && matches!(i.kind(), Kind::Identifier | Kind::StringLiteral | Kind::NumericLiteral)
        }
        _ => false,
    }
}

/// A path without space, `?` and `!`, so that `a?.b` is `a.b`.
fn plain(f: &File, n: P<Node>) -> String {
    f.slice(n).replace("?.[", "[").chars().filter(|c| !c.is_whitespace() && !matches!(c, '?' | '!')).collect()
}

/// Whether only being true or false counts here.
fn is_condition(n: P<Node>) -> bool {
    let Some(p) = n.parent() else { return false };
    match p.kind() {
        Kind::ParenthesizedExpression => is_condition(p),
        Kind::IfStatement | Kind::WhileStatement | Kind::DoStatement => p.expression() == Some(n),
        Kind::ConditionalExpression => p.as_conditional_expression().condition == n,
        Kind::PrefixUnaryExpression => p.as_prefix_unary_expression().operator == Kind::ExclamationToken,
        Kind::ExpressionStatement => true,
        Kind::BinaryExpression => matches!(p.as_binary_expression().operator_token.kind(), Kind::AmpersandAmpersandToken | Kind::BarBarToken) && is_condition(p),
        _ => false,
    }
}

/// Why asking for null instead of asking for truth would be something else.
fn differs(f: &mut File, n: P<Node>, condition: bool) -> Option<Refusal> {
    let t = f.checker.get_type_at_location(n);
    let all: Vec<_> = if t.flags().intersects(TypeFlags::Union) { t.types().to_vec() } else { vec![t] };
    let name = f.slice(n);
    for t in all {
        if t.flags().intersects(TypeFlags::StringLike | TypeFlags::NumberLike | TypeFlags::BigIntLike | TypeFlags::BooleanLike) && !condition {
            return Some(format!("`{name}` can be empty, 0 or false, which `?.` lets through"));
        }
        if t.flags().intersects(TypeFlags::Null) && !condition {
            return Some(format!("`{name}` can be null, and the result would be undefined instead"));
        }
    }
    None
}

/// A place in a chain before a `.`, `[` or `(`.
struct Link {
    /// The chain up to here, as [`plain`] text.
    path: String,
    at: usize,
    /// What makes the link optional.
    mark: &'static str,
    optional: bool,
}

fn links(f: &File, mut n: P<Node>) -> Vec<Link> {
    let mut out = Vec::new();
    loop {
        let mark = match n.kind() {
            Kind::PropertyAccessExpression => "?",
            Kind::ElementAccessExpression | Kind::CallExpression => "?.",
            Kind::NonNullExpression => "",
            _ => return out,
        };
        let Some(e) = n.expression() else { return out };
        if !mark.is_empty() && is_path(e) {
            out.push(Link { path: plain(f, e), at: f.end(e), mark, optional: n.question_dot_token().is_some() });
        }
        n = e;
    }
}

/// `None` when nothing here looks like one.
fn chain(f: &mut File, n: P<Node>) -> Option<Result<Vec<Edit>, Refusal>> {
    let here = ast::find_ancestor(n, |n| is_and(n) || n.kind() == Kind::ConditionalExpression || ast::is_function_like(n) || ast::is_statement(n))?;
    if here.kind() == Kind::ConditionalExpression {
        return conditional(f, here);
    }
    if !is_and(here) {
        return None;
    }
    let mut top = here;
    while let Some(p) = top.parent().filter(|p| is_and(*p)) {
        top = p;
    }
    let mut parts = Vec::new();
    let mut left = top;
    while is_and(left) {
        let b = left.as_binary_expression();
        parts.push(b.right());
        left = b.left;
    }
    parts.push(left);
    // From the right: the chain, and then what is asked before it.
    let last = parts[0];
    let found = links(f, last);
    let mut wanted = Vec::new();
    let mut asked = Vec::new();
    let mut limit = usize::MAX;
    for &p in &parts[1..] {
        let text = plain(f, p);
        let Some(link) = found.iter().find(|l| l.path == text).filter(|l| is_path(p) && l.at < limit) else { break };
        limit = link.at;
        wanted.push(text);
        // `a?.b && a.b.c` has asked for `a` as well.
        wanted.extend(links(f, p).into_iter().filter(|l| l.optional).map(|l| l.path));
        asked.push(p);
    }
    let first = *asked.last()?;
    let mut marks: Vec<Edit> = found.iter().filter(|l| !l.optional && wanted.contains(&l.path)).map(|l| Edit { at: l.at..l.at, text: l.mark.into() }).collect();
    let condition = is_condition(top);
    if let Some(why) = asked.iter().find_map(|p| differs(f, *p, condition)) {
        return Some(Err(why));
    }
    if f.text[f.end(first)..f.start(last)].contains("//") || f.text[f.end(first)..f.start(last)].contains("/*") {
        return Some(Err("there are comments between the parts".into()));
    }
    marks.push(Edit { at: f.start(first)..f.start(last), text: String::new() });
    marks.reverse();
    Some(Ok(marks))
}

/// `a ? a.b : undefined`
fn conditional(f: &mut File, n: P<Node>) -> Option<Result<Vec<Edit>, Refusal>> {
    let c = n.as_conditional_expression();
    let (asked, value, other) = (ast::skip_parentheses(c.condition), c.when_true, c.when_false);
    let nothing = matches!(f.slice(other), "undefined" | "void 0");
    if !nothing || !is_path(asked) {
        return None;
    }
    let text = plain(f, asked);
    let link = links(f, value).into_iter().find(|l| l.path == text && !l.optional)?;
    let t = f.checker.get_type_at_location(asked);
    let all: Vec<_> = if t.flags().intersects(TypeFlags::Union) { t.types().to_vec() } else { vec![t] };
    if all.iter().any(|t| t.flags().intersects(TypeFlags::StringLike | TypeFlags::NumberLike | TypeFlags::BigIntLike | TypeFlags::BooleanLike)) {
        return Some(Err(format!("`{}` can be empty, 0 or false, which `?.` lets through", f.slice(asked))));
    }
    let around = [&f.text[f.end(c.condition)..f.start(value)], &f.text[f.end(value)..f.start(other)]];
    if around.iter().any(|t| t.contains("//") || t.contains("/*")) {
        return Some(Err("there are comments between the parts".into()));
    }
    Some(Ok(vec![
        Edit { at: f.start(n)..f.start(value), text: String::new() },
        Edit { at: link.at..link.at, text: link.mark.into() },
        Edit { at: f.end(value)..f.end(n), text: String::new() },
    ]))
}

// Accessors

pub fn accessors(f: &mut File, p: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let name = p.name().ok_or("it has no name")?;
    let class = p.parent().ok_or("it is in no class")?;
    if name.kind() != Kind::Identifier {
        return Err("only properties with a plain name can have accessors".into());
    }
    let flags = p.modifier_flags();
    for (flag, word) in [(ModifierFlags::Abstract, "abstract"), (ModifierFlags::Ambient, "declare"), (ModifierFlags::Accessor, "accessor"), (ModifierFlags::Override, "override"), (ModifierFlags::Decorator, "decorated")] {
        if flags.intersects(flag) {
            return Err(format!("the property is {word}"));
        }
    }
    let text = name.text();
    let field = format!("_{}", text.trim_start_matches('_'));
    if text.starts_with('_') || class.members().iter().any(|m| m.name().is_some_and(|n| n.text_or_empty() == field)) {
        return Err(format!("the name `{field}` for the value is taken"));
    }
    if class.flags().intersects(NodeFlags::Ambient) || class.modifier_flags().intersects(ModifierFlags::Ambient) {
        return Err("the class is only declared here".into());
    }
    // An accessor can't take the place of a property of the parent.
    let of_class = f.checker.get_type_at_location(class);
    if f.checker.get_base_types_exported(of_class).iter().any(|b| f.checker.get_property_of_type_exported(*b, &field).is_some() || f.checker.get_property_of_type_exported(*b, text).is_some_and(|s| !s.flags().intersects(ast::SymbolFlags::Accessor))) {
        return Err("the parent class has this property too".into());
    }
    if p.type_node().is_some_and(|t| f.slice(t).starts_with("unique ")) {
        return Err("only a read-only property can have the type of one symbol".into());
    }
    let is_static = flags.intersects(ModifierFlags::Static);
    let readonly = flags.intersects(ModifierFlags::Readonly);
    let words = &f.text[f.start(p)..f.start(name)];
    if words.contains("/*") || words.contains("//") {
        return Err("there are comments before its name".into());
    }
    let kept: Vec<&str> = words.split_whitespace().filter(|w| *w != "readonly").collect();
    let before = kept.iter().map(|w| format!("{w} ")).collect::<String>();
    let optional = f.text[f.end(name)..].trim_start().starts_with('?');
    let (get, set) = match p.type_node() {
        Some(t) => {
            let t = format!("{}{}", f.slice(t), if optional { " | undefined" } else { "" });
            (format!(": {t}"), format!(": {t}"))
        }
        None => Default::default(),
    };
    let owner = if is_static { class.name().map(|n| n.text()).ok_or("the class has no name to reach the value by")? } else { "this" };
    let field_words: String = kept.iter().filter(|w| !matches!(**w, "public" | "protected" | "private")).map(|w| format!("{w} ")).collect();
    let private = if f.js { "" } else { "private " };
    let mut edits = vec![Edit { at: f.start(p)..f.end(name), text: format!("{private}{field_words}{}{field}", if readonly { "readonly " } else { "" }) }];
    let (indent, unit, semi) = (f.indent(f.start(p)), f.unit.clone(), f.semi);
    let mut code = format!("\n{indent}{before}get {text}(){get} {{\n{indent}{unit}return {owner}.{field}{semi}\n{indent}}}");
    if !readonly {
        code += &format!("\n{indent}{before}set {text}(value{set}) {{\n{indent}{unit}{owner}.{field} = value{semi}\n{indent}}}");
    }
    let after = f.line_end(f.end(p));
    let rest = f.text[f.end(p)..after].trim();
    let at = if rest.is_empty() || rest.starts_with("//") { after } else { f.end(p) };
    edits.push(Edit { at: at..at, text: code });
    // The constructor sets the value itself: a read-only one has no setter.
    let symbol_uses = uses(f, name);
    for u in symbol_uses {
        let inside = ast::find_ancestor(u, |n| n.kind() == Kind::Constructor && n.parent() == Some(class)).is_some();
        let own = u.parent().is_some_and(|p| p.kind() == Kind::PropertyAccessExpression && p.expression().is_some_and(|e| e.kind() == Kind::ThisKeyword));
        if inside && own {
            edits.push(Edit { at: f.start(u)..f.end(u), text: field.clone() });
        }
    }
    Ok(edits)
}
