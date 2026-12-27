//! Extract an expression into a constant, or code into a function or method. What can be
//! extracted, and where to, follows TypeScript 6 (`services/refactors/extractSymbol.ts`), with
//! more refusals: where TypeScript would silently change what the program does.

use super::scope::{self, Facts, Picked, Selection, Use, same, visible};
use super::{order, Edit, File, Refactoring, Refusal};
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, NodeFlags, OperatorPrecedence, Symbol, SymbolFlags};
use tsrs_checker::{ContextFlags, Flags, InternalFlags, Type, TypeFlags, TypeFormatFlags};
use tsrs_core::P;

pub fn offered(f: &mut File, s: &Selection, name: Option<&str>) -> Vec<Refactoring> {
    let facts = Facts::of(f, s.nodes());
    let mut out = Vec::new();
    let constant = |id: &str, place: &str, default: String, outcome| Refactoring {
        title: format!("Extract to constant in {place} scope"),
        kind: "refactor.extract.constant",
        id: id.into(),
        new_name: Some(name.map_or(default, str::to_owned)),
        outcome,
    };
    if let Some(e) = value(s) {
        let default = unique(f, "newLocal", s.first());
        let n = name.unwrap_or(&default);
        let near = named(f, n, &[s.first()]).and_then(|()| near_constant(f, s, &facts, e, n));
        out.push(constant("constant", "enclosing", default.clone(), near));
        if let Some(edits) = module_constant(f, s, &facts, e, n) {
            let edits = named(f, n, &[s.first(), f.file.as_node()]).map(|()| edits);
            out.push(constant("constant-module", "module", default, edits));
        }
    }
    let common = function_checks(f, s, &facts);
    for (i, place) in places(f, s).into_iter().enumerate() {
        let method = matches!(place, Place::Class { .. });
        let default = unique(f, if method { "newMethod" } else { "newFunction" }, s.first());
        let n = name.unwrap_or(&default);
        let outcome = common.clone().and_then(|()| Function { place, imports: Vec::new(), type_parameters: Vec::new() }.extract(f, s, &facts, n));
        out.push(Refactoring {
            title: format!("Extract to {}", place.describe(f)),
            kind: "refactor.extract.function",
            id: format!("function-{i}"),
            new_name: Some(n.to_owned()),
            outcome,
        });
    }
    out
}

pub fn unique(f: &mut File, base: &str, at: P<Node>) -> String {
    let mut n = base.to_owned();
    for i in 1.. {
        if !f.file.has_identifier(&n) && f.name_is_free(&n, &[at]) {
            break;
        }
        n = format!("{base}{i}");
    }
    n
}

pub fn named(f: &mut File, name: &str, at: &[P<Node>]) -> Result<(), Refusal> {
    if f.name_is_free(name, at) { Ok(()) } else { Err(format!("`{name}` already means something here")) }
}

/// The expression a selection consists of, if it is one.
pub fn value(s: &Selection) -> Option<P<Node>> {
    match &s.picked {
        Picked::Expression(e) => Some(*e),
        Picked::Statements(n) if n.len() == 1 && n[0].kind() == Kind::ExpressionStatement => n[0].expression(),
        Picked::Statements(_) => None,
    }
}

fn is_head(p: P<Node>, n: P<Node>) -> bool {
    p.expression() == Some(n)
}

/// Whether a name or a call can stand where the expression does.
pub fn replaceable(n: P<Node>) -> Result<(), Refusal> {
    let refuse = |r: &str| Err(r.to_owned());
    match n.kind() {
        Kind::Identifier | Kind::ThisKeyword | Kind::SuperKeyword | Kind::ImportKeyword => return refuse("this is only a name"),
        Kind::SpreadElement | Kind::OmittedExpression | Kind::JsxOpeningElement | Kind::JsxAttributes | Kind::JsxExpression | Kind::JsxText | Kind::ExpressionWithTypeArguments => {
            return refuse("this is only a part of an expression");
        }
        _ => {}
    }
    let Some(p) = n.parent() else { return Ok(()) };
    if n.kind() == Kind::TypeOfExpression && matches!(p.kind(), Kind::BinaryExpression | Kind::SwitchStatement) {
        return refuse("TypeScript only learns from `typeof` where it is compared");
    }
    if matches!(p.kind(), Kind::JsxOpeningElement | Kind::JsxSelfClosingElement | Kind::JsxClosingElement) && p.tag_name() == n {
        return refuse("this is the name of a tag; select the whole element");
    }
    let written = matches!(p.kind(), Kind::PrefixUnaryExpression | Kind::PostfixUnaryExpression) && ast::is_write_access(n);
    if ast::is_assignment_target(n) || written || p.kind() == Kind::DeleteExpression {
        return refuse("this is assigned to or deleted, not read");
    }
    let member = matches!(ast::skip_parentheses(n).kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression);
    let called = p.kind() == Kind::CallExpression && is_head(p, n) || p.kind() == Kind::TaggedTemplateExpression && p.as_tagged_template_expression().tag == n;
    if member && called {
        return refuse("this is the method being called; apart from the call it would lose its `this`");
    }
    if ast::is_optional_chain(n) && ast::is_optional_chain(p) && is_head(p, n) {
        return refuse("the rest of the `?.` chain depends on this");
    }
    let fixed = match p.kind() {
        Kind::TaggedTemplateExpression => p.as_tagged_template_expression().template == n,
        Kind::ImportDeclaration | Kind::ExportDeclaration | Kind::ExternalModuleReference | Kind::EnumMember | Kind::LiteralType | Kind::Decorator | Kind::ExpressionWithTypeArguments => true,
        Kind::CallExpression => n.kind() == Kind::StringLiteral && p.expression().is_some_and(|c| c.kind() == Kind::ImportKeyword),
        _ => p.name() == Some(n),
    };
    if fixed {
        return refuse("the language wants the expression itself here");
    }
    let mut above = p;
    while matches!(above.kind(), Kind::ParenthesizedExpression | Kind::ArrayLiteralExpression | Kind::ObjectLiteralExpression | Kind::PropertyAssignment | Kind::SpreadElement | Kind::TemplateSpan | Kind::TemplateExpression) {
        let Some(p) = above.parent() else { break };
        above = p;
    }
    if ast::is_const_assertion(above) {
        return refuse("this is part of an `as const`, which only takes literals");
    }
    Ok(())
}

/// `// @ts-expect-error` is about an error on the next line, which may well leave with this.
pub fn no_directive(f: &File, n: P<Node>) -> Result<(), Refusal> {
    let line = f.line_start(f.start(n));
    let before = &f.text[f.line_start(line.saturating_sub(1))..line];
    if before.contains("@ts-expect-error") || before.contains("@ts-ignore") {
        return Err("a `@ts-expect-error` or `@ts-ignore` is about this line".into());
    }
    Ok(())
}

/// `n` in braces where JSX wants them.
pub fn in_jsx(f: &File, n: P<Node>, code: String) -> String {
    let braces = n.parent().is_some_and(|p| matches!(p.kind(), Kind::JsxElement | Kind::JsxFragment | Kind::JsxAttribute)) && !f.slice(n).starts_with('{');
    if braces { format!("{{{code}}}") } else { code }
}

// Types

/// A type as code, and the type parameters it needs.
type Written = (String, Vec<P<Symbol>>);

/// A type written out at `place`, and the type parameters around `at` that it needs and that
/// don't exist there. `None` when it can't be written there.
pub fn type_text(f: &mut File, t: P<Type>, place: P<Node>, at: P<Node>) -> Option<Written> {
    let symbols = P::new(RefCell::new(FxHashMap::default()));
    let node = f.checker.type_to_type_node_ex(t, Some(place), Flags::NoTruncation, InternalFlags::None, Some(symbols))?;
    let (mut own, mut names) = (Vec::new(), Vec::new());
    scope::walk(node, &mut |n| {
        let mut name = match n.kind() {
            Kind::TypeParameter => {
                own.extend(n.name().map(|n| n.text()));
                None
            }
            Kind::TypeReference => Some(n.as_type_reference_node().type_name),
            Kind::TypeQuery => Some(n.as_type_query_node().expr_name),
            Kind::ComputedPropertyName => n.expression(),
            _ => None,
        };
        while let Some(n) = name {
            name = match n.kind() {
                Kind::QualifiedName => Some(n.as_qualified_name().left),
                Kind::PropertyAccessExpression => n.expression(),
                _ => break,
            };
        }
        names.extend(name.filter(|n| n.kind() == Kind::Identifier));
        true
    });
    let mut needed: Vec<P<Symbol>> = Vec::new();
    for n in names {
        let name = n.text();
        let Some(symbol) = symbols.borrow().get(&n).copied() else {
            if own.contains(&name) || !f.name_is_known(name, place) {
                return None;
            }
            continue;
        };
        if visible(f, symbol, name, place) || own.contains(&name) {
            continue;
        }
        // Local to a function, or not exported by its module.
        if !symbol.flags().intersects(SymbolFlags::TypeParameter) || !visible(f, symbol, name, at) {
            return None;
        }
        if !needed.iter().any(|s| same(*s, symbol)) {
            needed.push(symbol);
        }
    }
    let mut flags = TypeFormatFlags::NoTruncation;
    if f.text.matches('\'').count() > f.text.matches('"').count() {
        flags |= TypeFormatFlags::UseSingleQuotesForStringLiteralType;
    }
    Some((f.checker.type_to_string_ex_exported(t, Some(place), flags, None), needed))
}

fn is_literal(n: P<Node>) -> bool {
    match n.kind() {
        Kind::ParenthesizedExpression => n.expression().is_some_and(is_literal),
        Kind::ConditionalExpression => {
            let c = n.as_conditional_expression();
            is_literal(c.when_true) || is_literal(c.when_false)
        }
        k => matches!(k, Kind::ObjectLiteralExpression | Kind::ArrayLiteralExpression),
    }
}

/// Whether a call can take a type parameter from what is wanted of its result: what it returns names
/// one that no plain argument decides.
fn learns_from_its_place(f: &mut File, e: P<Node>) -> bool {
    if e.kind() != Kind::CallExpression || !e.type_arguments().is_empty() {
        return false;
    }
    let Some(d) = f.checker.get_resolved_signature_exported(e).declaration() else { return false };
    let Some(result) = d.type_node() else { return false };
    let names = |n: P<Node>, name: &str| {
        let mut found = false;
        scope::walk(n, &mut |n| {
            found |= n.kind() == Kind::Identifier && n.text() == name;
            !found
        });
        found
    };
    let is_open = |a: P<Node>| is_literal(a) || matches!(ast::skip_parentheses(a).kind(), Kind::NullKeyword | Kind::ArrowFunction | Kind::FunctionExpression);
    let decided = |name: &str| {
        let mut pairs = d.parameters().iter().zip(e.arguments());
        pairs.any(|(p, a)| !is_open(*a) && p.type_node().is_some_and(|t| names(t, name)))
    };
    d.type_parameters().iter().filter_map(|p| p.name()).any(|p| names(result, p.text()) && !decided(p.text()))
}

/// Whether a function in `n` returns an array literal, which can be meant as a pair.
fn returns_a_list(n: P<Node>) -> bool {
    fn has_list(e: P<Node>) -> bool {
        let e = ast::skip_parentheses(e);
        let member = |p: &P<Node>| p.kind() == Kind::PropertyAssignment && p.initializer().is_some_and(has_list);
        e.kind() == Kind::ArrayLiteralExpression || e.kind() == Kind::ObjectLiteralExpression && e.properties().iter().any(member)
    }
    let is_list = |e: Option<P<Node>>| e.is_some_and(has_list);
    let mut found = false;
    scope::walk(n, &mut |n| {
        found |= match n.kind() {
            Kind::ArrowFunction => is_list(n.body()),
            Kind::ReturnStatement => is_list(n.expression()),
            _ => false,
        };
        !found
    });
    found
}

/// The type an expression must be given when it leaves the place that says what it should be:
/// `{ kind: "a" }` alone has a `string` in it, and `x => x` an `any`.
pub fn annotation(f: &mut File, e: P<Node>, place: P<Node>, returned: bool) -> Result<Option<Written>, Refusal> {
    if f.js {
        return Ok(None);
    }
    let sensitive = f.checker.is_context_sensitive_exported(e);
    let own = f.checker.get_type_at_location(e);
    let widens = returned && {
        let wide = f.checker.get_widened_literal_type_exported(own);
        own.flags().intersects(TypeFlags::Literal | TypeFlags::EnumLiteral) || f.checker.type_to_string_exported(wide) != f.checker.type_to_string_exported(own)
    };
    // `x as T` wants less of `x` than being a `T`.
    let cast = ast::walk_up_parenthesized_expressions(e.parent()).is_some_and(|p| matches!(p.kind(), Kind::AsExpression | Kind::TypeAssertionExpression));
    let wanted = f.checker.get_contextual_type_exported(e, ContextFlags::None).filter(|t| !cast && !t.flags().intersects(TypeFlags::AnyOrUnknown));
    if wanted.is_some_and(|t| t.flags().intersects(TypeFlags::UniqueESSymbol)) {
        return Err("a `unique symbol` has to be made in its own declaration".into());
    }
    let function = matches!(e.kind(), Kind::ArrowFunction | Kind::FunctionExpression);
    let generic = function && wanted.is_some_and(|t| f.checker.type_to_string_exported(t).starts_with('<'));
    // `new Set()` learns from where it stands what it is a set of.
    if e.kind() == Kind::NewExpression && wanted.is_some() && e.type_arguments().is_empty() && f.checker.type_to_string_exported(own).ends_with('>') {
        return Ok(type_text(f, own, place, e));
    }
    if wanted.is_some() && !sensitive && learns_from_its_place(f, e) {
        return Ok(type_text(f, own, place, e));
    }
    // So does the `[a, b]` that a callback inside of it returns.
    if wanted.is_some() && !sensitive && !is_literal(e) && returns_a_list(e) {
        return Ok(type_text(f, own, place, e));
    }
    // `const [a, b] = c ? [1, d] : [2, e]` makes pairs of the lists.
    let taken_apart = ast::walk_up_parenthesized_expressions(e.parent()).is_some_and(|p| p.kind() == Kind::VariableDeclaration && p.name().is_some_and(|n| n.kind() == Kind::ArrayBindingPattern));
    if taken_apart && !sensitive && matches!(ast::skip_parentheses(e).kind(), Kind::ArrayLiteralExpression | Kind::ConditionalExpression) {
        return Ok(type_text(f, own, place, e));
    }
    if !sensitive && !widens && !generic && !is_literal(e) {
        return Ok(None);
    }
    if let Some(t) = wanted
        && let Some(text) = type_text(f, t, place, e)
    {
        return Ok(Some(text));
    }
    // In `freeze({ kind: "a" })` the `T` of `freeze` kept the `"a"`.
    if !sensitive && wanted.is_some() && is_literal(e) && f.checker.type_to_string_exported(own).contains('"') {
        return Ok(type_text(f, own, place, e));
    }
    if !sensitive {
        return Ok(if widens { type_text(f, own, place, e) } else { None });
    }
    type_text(f, own, place, e).map(Some).ok_or_else(|| "this gets its parameter types from where it stands, and they can't be written elsewhere".into())
}

/// `import("react").Ref` is `React.Ref` where the file has `import * as React`. The type of `<b/>`
/// belongs to a module that only compilers import; people write `React.JSX.Element`, or import
/// `JSX` from `react`.
fn with_namespaces(f: &File, mut text: String) -> String {
    let mut replace = |module: &str, by: &str| {
        for q in ['"', '\''] {
            text = text.replace(&format!("import({q}{module}{q})."), &by.replace('"', &q.to_string()));
        }
    };
    for runtime in ["react/jsx-runtime", "react/jsx-dev-runtime"] {
        replace(runtime, "import(\"react\").");
    }
    for &m in f.file.imports() {
        let Some(import) = m.parent().filter(|p| p.kind() == Kind::ImportDeclaration) else { continue };
        let head = f.slice(import).trim_start_matches("import").trim_start();
        let head = head.strip_prefix("type ").unwrap_or(head).trim_start();
        // Only of React is the default import known to be all of it.
        let name = match head.strip_prefix('*') {
            Some(rest) => rest.trim_start().strip_prefix("as").map(str::trim_start),
            None => (m.text() == "react").then_some(head),
        };
        let name = name.and_then(|n| n.split(|c| !crate::text::is_name_char(c)).next()).filter(|n| !n.is_empty());
        if let Some(name) = name {
            replace(m.text(), &format!("{name}."));
        }
    }
    text
}

/// Whether a type imported as `name` would take the place of a global one that `text` or the file
/// means, such as the `KeyboardEvent` of the DOM.
fn hides_a_global(f: &mut File, name: &str, text: &str, at: P<Node>) -> bool {
    f.checker.resolve_name_exported(name, at, SymbolFlags::Value | SymbolFlags::Type, false).is_some()
        && (crate::text::mentions(f.text, name).next().is_some()
            || crate::text::mentions(text, name).any(|i| !text[..i].ends_with(").")))
}

/// Turns `import("./a").A` into `A` and remembers to import it.
pub fn shorten(f: &mut File, text: String, at: P<Node>, imports: &mut Vec<(String, String)>) -> String {
    let mut out = String::new();
    let text = with_namespaces(f, text);
    let mut rest = text.as_str();
    let start = if text.contains("import(\"") { "import(\"" } else { "import('" };
    let stop = if start.ends_with('"') { "\")." } else { "')." };
    while let Some(i) = rest.find(start) {
        let (before, found) = rest.split_at(i);
        out += before;
        let parsed = found[start.len()..].split_once(stop).map(|(module, tail)| {
            let len = tail.find(|c| !crate::text::is_name_char(c)).unwrap_or(tail.len());
            (module, &tail[..len], &tail[len..])
        });
        match parsed {
            Some((module, name, tail)) if name != "default" => {
                let known = imports.iter().find(|(n, _)| n == name).map(|(_, m)| m == module);
                let file = f.file.as_node();
                if known.unwrap_or_else(|| f.name_is_free(name, &[at, file]) && !hides_a_global(f, name, &text, at)) {
                    if known.is_none() {
                        imports.push((name.to_owned(), module.to_owned()));
                    }
                    out += name;
                } else {
                    out += &found[..found.len() - tail.len()];
                }
                rest = tail;
            }
            _ => {
                out += start;
                rest = &found[start.len()..];
            }
        }
    }
    out + rest
}

pub fn import_edit(f: &File, imports: &[(String, String)]) -> Option<Edit> {
    if imports.is_empty() {
        return None;
    }
    let last = f.statements().iter().copied().take_while(|s| matches!(s.kind(), Kind::ImportDeclaration | Kind::ImportEqualsDeclaration)).last();
    let quote = if f.text.matches('\'').count() > f.text.matches('"').count() { '\'' } else { '"' };
    let mut modules: Vec<(&str, Vec<&str>)> = Vec::new();
    for (name, module) in imports {
        match modules.iter_mut().find(|(m, _)| m == module) {
            Some((_, names)) => names.push(name),
            None => modules.push((module, vec![name])),
        }
    }
    let lines: Vec<String> = modules.iter().map(|(m, n)| format!("import type {{ {} }} from {quote}{m}{quote}{}", n.join(", "), f.semi)).collect();
    let lines = lines.join("\n");
    Some(match last {
        Some(l) => Edit { at: f.end(l)..f.end(l), text: format!("\n{lines}") },
        None => {
            let first = f.statements().first().map_or(0, |s| f.line_start(f.start(*s)));
            Edit { at: first..first, text: format!("{lines}\n") }
        }
    })
}

// Constants

/// Where a new declaration goes so that it runs just before the expression did.
enum Before {
    Statement(P<Node>),
    /// The only statement of an `if` or a loop, which needs braces first.
    Bare(P<Node>),
    /// An arrow function that is one expression.
    Arrow(P<Node>),
}

fn before(e: P<Node>, facts: &Facts) -> Result<Before, Refusal> {
    let pure = scope::is_pure(e);
    // The same whenever it is evaluated.
    let fixed = pure && facts.this.is_none() && !facts.uses.iter().any(|u| u.symbol.flags().intersects(SymbolFlags::Variable) && !u.nested);
    let mut n = e;
    while let Some(p) = n.parent() {
        let sometimes = match p.kind() {
            Kind::ConditionalExpression => p.as_conditional_expression().condition != n,
            Kind::BinaryExpression => {
                let b = p.as_binary_expression();
                b.right.get() == n
                    && matches!(
                        b.operator_token.kind(),
                        Kind::BarBarToken | Kind::AmpersandAmpersandToken | Kind::QuestionQuestionToken | Kind::BarBarEqualsToken | Kind::AmpersandAmpersandEqualsToken | Kind::QuestionQuestionEqualsToken
                    )
            }
            Kind::CallExpression | Kind::ElementAccessExpression => ast::is_optional_chain(p) && !is_head(p, n),
            Kind::BindingElement => p.initializer() == Some(n),
            _ => false,
        };
        if sometimes && !pure {
            return Err("this is evaluated only sometimes; as a constant it always would be".into());
        }
        let repeated = match p.kind() {
            Kind::WhileStatement | Kind::DoStatement => is_head(p, n),
            Kind::ForStatement => {
                let l = p.as_for_statement();
                l.condition == Some(n) || l.incrementor == Some(n)
            }
            Kind::CaseClause => is_head(p, n),
            Kind::Parameter | Kind::PropertyDeclaration => true,
            _ => false,
        };
        if repeated && !fixed {
            return Err("this is evaluated again each time; as a constant it would be only once".into());
        }
        match p.kind() {
            Kind::EnumMember => return Err("the language wants the expression itself here".into()),
            Kind::ArrowFunction if p.body() == Some(n) => return Ok(Before::Arrow(p)),
            Kind::SourceFile | Kind::Block | Kind::ModuleBlock => return Ok(Before::Statement(n)),
            Kind::CaseClause | Kind::DefaultClause if p.statements().contains(&n) => return Ok(Before::Statement(n)),
            Kind::IfStatement | Kind::ForStatement | Kind::ForInStatement | Kind::ForOfStatement | Kind::WhileStatement | Kind::DoStatement | Kind::WithStatement
                if ast::is_statement(n) =>
            {
                return Ok(Before::Bare(n));
            }
            _ => n = p,
        }
    }
    Err("there is no place for a constant here".into())
}

/// Overloads stand together: the first one of a function, or the statement itself.
pub fn first_overload(n: P<Node>) -> P<Node> {
    let Some(p) = n.parent().filter(|p| p.can_have_statements()) else { return n };
    let all = p.statements();
    let Some(mut i) = all.iter().position(|&s| s == n) else { return n };
    while i > 0 && all[i].kind() == Kind::FunctionDeclaration && all[i - 1].kind() == Kind::FunctionDeclaration && all[i - 1].body().is_none() {
        i -= 1;
    }
    all[i]
}

/// Where a line can go in front of a statement: above the comments that belong to it.
pub fn above(f: &File, s: P<Node>) -> usize {
    let mut at = f.line_start(f.start(s));
    let pos = super::offset(s.pos());
    // The first comments of a file are often about the file, except its documentation of `s`.
    let first = f.text[..at].strip_suffix('\n').filter(|t| pos == 0 && t.trim_end_matches('\r').ends_with("*/"));
    if let Some(i) = first.and_then(|t| t.rfind("/**")).filter(|&i| begins_line(f, i)) {
        let about_file = ["@license", "@file", "@module", "@packageDocumentation", "@jsx", "@overview", "Copyright"];
        if !about_file.iter().any(|t| f.text[i..at].contains(t)) {
            return f.line_start(i);
        }
    }
    let comments = blocks(&f.text[pos..f.start(s)]);
    while pos > 0 && at > pos {
        // A comment of several lines goes as a whole, with the empty lines in it.
        let inside = comments.iter().find(|c| (c.start + 1..c.end).contains(&(at - 1 - pos)) || Some(c.end + pos) == f.text[..at].strip_suffix('\n').map(|t| t.trim_end_matches('\r').len()));
        let previous = f.line_start(inside.map_or(at - 1, |c| c.start + pos));
        if previous < pos || f.text[previous..at].trim().is_empty() {
            break;
        }
        at = previous;
    }
    at
}

/// The `/* .. */` in the space before a statement.
fn blocks(space: &str) -> Vec<Range<usize>> {
    let (mut found, mut at) = (Vec::new(), 0);
    while let Some(i) = space[at..].find('/') {
        let start = at + i;
        let (end, next) = match space.as_bytes().get(start + 1) {
            Some(b'/') => ("\n", 2),
            Some(b'*') => ("*/", 2),
            _ => break,
        };
        at = space[start + next..].find(end).map_or(space.len(), |i| start + next + i + end.len());
        if end == "*/" {
            found.push(start..at);
        }
    }
    found
}

pub fn begins_line(f: &File, at: usize) -> bool {
    f.text[f.line_start(at)..at].trim().is_empty()
}

fn declare(f: &mut File, e: P<Node>, name: &str, indent: &str, place: P<Node>, imports: &mut Vec<(String, String)>) -> Result<String, Refusal> {
    let t = f.checker.get_type_at_location(e);
    if t.flags().intersects(TypeFlags::Void | TypeFlags::Never) {
        return Err("this has no value".into());
    }
    let ty = match annotation(f, e, place, false)? {
        Some((t, needed)) if needed.is_empty() => format!(": {}", shorten(f, t, e, imports)),
        Some(_) if f.checker.is_context_sensitive_exported(e) => return Err("the types of its parameters can't be written there".into()),
        // What `yield` answers is `any`, which TypeScript only allows where nothing asks for it.
        _ if !f.js && e.kind() == Kind::YieldExpression && t.flags().intersects(TypeFlags::Any) && e.parent().is_some_and(|p| p.kind() == Kind::ExpressionStatement) => ": unknown".to_owned(),
        _ => String::new(),
    };
    let code = f.moved(&[e], f.start(e)..f.end(e), indent);
    Ok(format!("const {name}{ty} = {code}{}", f.semi))
}

fn near_constant(f: &mut File, s: &Selection, facts: &Facts, e: P<Node>, name: &str) -> Result<Vec<Edit>, Refusal> {
    if ast::is_assignment_expression(e, false) {
        return Err("this is an assignment".into());
    }
    let mut imports = Vec::new();
    if let Picked::Statements(_) = s.picked {
        let whole = f.start(s.first())..f.end(s.first());
        let bare = s.first().parent().is_some_and(|p| !p.can_have_statements() && !matches!(p.kind(), Kind::CaseClause | Kind::DefaultClause));
        if bare {
            return Err("a constant declared here could not be used".into());
        }
        let text = declare(f, e, name, f.indent(whole.start), s.first(), &mut imports)?;
        return Ok([Edit { at: whole, text }].into_iter().chain(import_edit(f, &imports)).collect());
    }
    replaceable(e)?;
    no_directive(f, e)?;
    checks_for_later(f, s, true)?;
    stays_with_its_properties(f, s)?;
    members_checked(f, s)?;
    let target = before(e, facts)?;
    let around = match target {
        Before::Statement(n) | Before::Bare(n) => n,
        Before::Arrow(a) => a.body().unwrap_or(a),
    };
    order::earlier(f, around, e)?;
    // Function-level constants move past nothing they need.
    for u in facts.outer(f, s) {
        if scope::declarations(f, u.symbol).any(|d| around.pos() <= d.pos() && d.end() <= around.end() && d != around) {
            return Err(format!("`{}` is declared in the same statement", u.node.text()));
        }
    }
    let used = in_jsx(f, e, name.to_owned());
    let place = around;
    let mut edits = match target {
        Before::Statement(n) => {
            let start = f.start(n);
            let indent = f.indent(start);
            let text = declare(f, e, name, indent, place, &mut imports)?;
            let use_ = Edit { at: f.start(e)..f.end(e), text: used };
            if begins_line(f, start) {
                let at = above(f, n);
                vec![Edit { at: at..at, text: format!("{indent}{text}\n") }, use_]
            } else {
                let end = if f.semi.is_empty() { ";" } else { "" };
                vec![Edit { at: start..start, text: format!("{text}{end} ") }, use_]
            }
        }
        Before::Bare(n) | Before::Arrow(n) => {
            let arrow = matches!(target, Before::Arrow(_));
            let whole = f.start(around)..f.end(around);
            let outer = f.indent(f.start(if arrow { n } else { n.parent().unwrap_or(n) }));
            let inner = format!("{outer}{}", f.unit);
            let text = declare(f, e, name, &inner, place, &mut imports)?;
            let from = f.indent(whole.start);
            let part = |f: &File, r: Range<usize>| f.reindent(&f.text[r.clone()], &f.literal_lines(&[around], &r), from, &inner);
            let rest = format!("{}{used}{}", part(f, whole.start..f.start(e)), part(f, f.end(e)..whole.end));
            let (return_, semi) = if arrow { ("return ", f.semi) } else { ("", "") };
            vec![Edit { at: whole, text: format!("{{\n{inner}{text}\n{inner}{return_}{rest}{semi}\n{outer}}}") }]
        }
    };
    edits.extend(import_edit(f, &imports));
    Ok(edits)
}

/// Offered only where the value is the same at any time.
fn module_constant(f: &mut File, s: &Selection, facts: &Facts, e: P<Node>, name: &str) -> Option<Vec<Edit>> {
    let Picked::Expression(_) = s.picked else { return None };
    replaceable(e).ok()?;
    let file = f.file.as_node();
    let top = ast::find_ancestor(e, |n| n.parent() == Some(file))?;
    // Overloads stay next to their function.
    let top = first_overload(top);
    let nearest = before(e, facts);
    if matches!(nearest, Ok(Before::Statement(n)) if n == top) || !scope::is_pure(e) || facts.this.is_some() || facts.super_ || facts.arguments {
        return None;
    }
    for u in facts.outer(f, s) {
        let ready = u.symbol.flags().intersects(SymbolFlags::Alias | SymbolFlags::Function)
            || scope::declarations(f, u.symbol).all(|d| d.end() <= top.pos())
                && (!u.symbol.flags().intersects(SymbolFlags::Variable) || u.symbol.value_declaration().is_some_and(ast::is_var_const));
        if !ready || !visible(f, u.symbol, u.node.text(), file) {
            return None;
        }
    }
    let mut imports = Vec::new();
    let text = declare(f, e, name, "", file, &mut imports).ok()?;
    let at = if begins_line(f, f.start(top)) { above(f, top) } else { f.start(top) };
    let mut edits = vec![
        Edit { at: at..at, text: format!("{text}\n\n") },
        Edit { at: f.start(e)..f.end(e), text: in_jsx(f, e, name.to_owned()) },
    ];
    edits.extend(import_edit(f, &imports));
    Some(edits)
}

// Functions

/// Where a new function goes: after the `member` or statement that holds the code.
#[derive(Clone, Copy)]
pub enum Place {
    Class { class: P<Node>, member: P<Node>, static_: bool },
    Module { block: P<Node>, statement: P<Node> },
    Function { function: P<Node>, statement: P<Node> },
}

impl Place {
    fn node(self) -> P<Node> {
        match self {
            Place::Class { class: n, .. } | Place::Module { block: n, .. } | Place::Function { function: n, .. } => n,
        }
    }

    fn anchor(self) -> P<Node> {
        match self {
            Place::Class { member: n, .. } | Place::Module { statement: n, .. } | Place::Function { statement: n, .. } => n,
        }
    }

    fn describe(self, f: &File) -> String {
        match self {
            Place::Class { class, .. } => match class.name() {
                Some(n) => format!("method in class '{}'", n.text()),
                None => "method in the class".into(),
            },
            Place::Module { block, .. } if block.kind() == Kind::SourceFile => "function in module scope".into(),
            Place::Module { block, .. } => format!("function in namespace '{}'", block.parent().and_then(|p| p.name()).map_or("", |n| f.slice(n))),
            Place::Function { function, .. } => match function.name() {
                Some(n) => format!("inner function in '{}'", f.slice(n)),
                None => "inner function".into(),
            },
        }
    }
}

/// The nearest class, namespace, module and function, the most useful first.
pub fn places(f: &File, s: &Selection) -> Vec<Place> {
    let (mut out, mut inner) = (Vec::new(), None);
    // The last, because the new function goes after it.
    let mut n = s.last();
    let mut in_function = false;
    while let Some(p) = n.parent() {
        if ast::is_function_block(p) && inner.is_none() {
            inner = p.parent().map(|function| Place::Function { function, statement: n });
        }
        in_function |= ast::is_function_like(p) || p.kind() == Kind::ClassStaticBlockDeclaration || p.kind() == Kind::PropertyDeclaration;
        let in_member = n.body().is_some_and(|b| b.pos() <= s.first().pos()) || n.kind() == Kind::PropertyDeclaration && n.initializer().is_some_and(|i| i.pos() <= s.first().pos());
        if ast::is_class_like(p) && p.members().contains(&n) && in_member && !out.iter().any(|p| matches!(p, Place::Class { .. })) {
            let static_ = ast::is_static(n) || n.kind() == Kind::ClassStaticBlockDeclaration;
            if ast::get_this_container(s.first(), false, false) == n {
                out.push(Place::Class { class: p, member: n, static_ });
            }
        }
        if matches!(p.kind(), Kind::SourceFile | Kind::ModuleBlock) && !out.iter().any(|p| matches!(p, Place::Module { .. })) {
            out.push(Place::Module { block: p, statement: n });
        }
        n = p;
    }
    if in_function {
        out.extend(inner);
    }
    let _ = f;
    out
}

/// What rules out every function.
fn function_checks(f: &mut File, s: &Selection, facts: &Facts) -> Result<(), Refusal> {
    if let Picked::Expression(e) = s.picked {
        replaceable(e)?;
        no_directive(f, e)?;
    }
    if s.first().flags().intersects(NodeFlags::Ambient) {
        return Err("this only declares types".into());
    }
    for &n in s.nodes() {
        let module = matches!(n.kind(), Kind::ImportDeclaration | Kind::ImportEqualsDeclaration | Kind::ExportDeclaration | Kind::ExportAssignment);
        if module || ast::is_statement(n) && n.modifier_flags().intersects(ModifierFlags::Export | ModifierFlags::Ambient) {
            return Err("imports, exports and `declare` can't move into a function".into());
        }
        if n.kind() == Kind::VariableStatement {
            let kind = n.as_variable_statement().declaration_list.flags() & NodeFlags::BlockScoped;
            if kind == NodeFlags::Using || kind == NodeFlags::AwaitUsing {
                return Err("a `using` declaration would be disposed of too early".into());
            }
        }
    }
    let reason = if facts.super_call {
        "`super()` must stay in the constructor"
    } else if facts.arguments {
        "`arguments` would mean something else"
    } else if facts.new_target {
        "`new.target` would mean something else"
    } else if let Some(j) = facts.jump {
        return Err(format!("the target of `{}` on line {} is outside the range", f.slice(j).trim_end_matches(';'), f.line(f.start(j))));
    } else {
        return Ok(());
    };
    Err(reason.into())
}

struct Function {
    place: Place,
    imports: Vec<(String, String)>,
    /// Outer type parameters the new function needs too.
    type_parameters: Vec<P<Symbol>>,
}

struct Variable {
    name: &'static str,
    symbol: P<Symbol>,
    keyword: &'static str,
}

impl Function {
    fn type_parameter(&mut self, symbol: P<Symbol>) {
        if !self.type_parameters.iter().any(|s| same(*s, symbol)) {
            self.type_parameters.push(symbol);
        }
    }

    fn written_type(&mut self, f: &mut File, t: P<Type>, at: P<Node>) -> Option<String> {
        let (text, needed) = type_text(f, t, self.place.node(), at)?;
        needed.into_iter().for_each(|s| self.type_parameter(s));
        Some(shorten(f, text, at, &mut self.imports))
    }

    fn type_of(&mut self, f: &mut File, u: &Use, declared: bool) -> Result<String, Refusal> {
        if f.js {
            return Ok(String::new());
        }
        let mut t = f.checker.get_type_of_symbol(u.symbol);
        if !declared {
            t = f.checker.get_type_of_symbol_at_location(u.symbol, Some(u.node)).unwrap_or(t);
        }
        // `const n = 3` makes a parameter `n: number`. Strings are often one of a few allowed.
        if !t.flags().intersects(TypeFlags::Union | TypeFlags::StringLiteral) {
            t = f.checker.get_widened_literal_type_exported(t);
        }
        let text = self.written_type(f, t, u.node);
        text.map(|t| format!(": {t}")).ok_or_else(|| format!("the type of `{}` can't be written outside the function", u.node.text()))
    }

    fn extract(mut self, f: &mut File, s: &Selection, facts: &Facts, name: &str) -> Result<Vec<Edit>, Refusal> {
        let place = self.place;
        let first = s.first();
        match place {
            Place::Class { class, .. } => {
                if class.members().iter().any(|m| m.name().is_some_and(|n| f.slice(n) == name)) {
                    return Err(format!("the class already has a `{name}`"));
                }
            }
            _ => named(f, name, &[first, place.node()])?,
        }
        if facts.super_ && !matches!(place, Place::Class { .. }) {
            return Err("`super` only works in a method".into());
        }
        if facts.private_names && matches!(place, Place::Module { .. }) {
            return Err("private and protected members only work inside their class".into());
        }
        let this = self.this(f, s, facts)?;
        checked_before(f, s)?;
        members_checked(f, s)?;
        checks_for_later(f, s, false)?;
        ends_in_a_call(f, s)?;
        stays_with_its_properties(f, s)?;

        // What the code uses from around it.
        let (mut parameters, mut outs, mut locals) = (Vec::new(), Vec::new(), Vec::new());
        let outer: Vec<(P<Symbol>, P<Node>)> = facts.outer(f, s).iter().map(|u| (u.symbol, u.node)).collect();
        for (symbol, node) in outer {
            let name = node.text();
            let uses: Vec<&Use> = facts.of_symbol(symbol).collect();
            let is_variable = symbol.flags().intersects(SymbolFlags::Variable);
            let written = uses.iter().any(|u| u.write);
            let declaration = scope::declarations(f, symbol).next();
            let unset = is_variable && written && declaration.is_some_and(|d| is_unset(f, d, symbol, s));
            let evolves = declaration.is_some_and(|d| evolves(f, d));
            if evolves && (written || declaration.is_some_and(|d| d.initializer().is_some()) || visible(f, symbol, name, place.node())) {
                return Err(format!("`{name}` gets its type from every later use; declare its type first"));
            }
            // TypeScript does not see what a call assigns.
            let choice = !f.js && written && f.checker.get_type_of_symbol(symbol).flags().intersects(TypeFlags::Union);
            if visible(f, symbol, name, place.node()) && !unset && !choice {
                // A function does not know what was checked before it is called.
                if f.js || !is_variable || written || !narrowed(f, uses[0]) {
                    continue;
                }
            } else if symbol.flags().intersects(SymbolFlags::TypeParameter) {
                self.type_parameter(symbol);
                continue;
            } else if !symbol.flags().intersects(SymbolFlags::Variable | SymbolFlags::Function) {
                return Err(format!("`{name}` is declared inside the function and can't be used outside"));
            }
            if scope::declarations(f, symbol).any(|d| d.pos() <= first.pos() && first.end() <= d.end()) {
                return Err(format!("`{name}` is still being declared here"));
            }
            let (used, assigned) = outside(f, symbol, s);
            if uses.iter().any(|u| u.nested) && (written || assigned) {
                return Err(format!("a function in the range shares `{name}`, which changes"));
            }
            // The new function has its own copy, which others neither see nor change.
            let home = ast::get_containing_function(first);
            let other = used.iter().find(|&&u| ast::get_containing_function(u) != home && (written || ast::is_write_access(u)));
            if let Some(&u) = other.filter(|_| s.nodes().iter().any(|n| order::calls(f, *n))) {
                return Err(format!("the function on line {} shares `{name}`, which changes, and may run in between", f.line(f.start(u))));
            }
            let again = declaration.is_some_and(|d| scope::runs_again(first, d));
            // What only the lines above use, no one needs back.
            let needed = used.iter().any(|&u| f.start(u) >= s.range.start || ast::get_containing_function(u) != home);
            if written && (again || needed) {
                if let Some(line) = after_an_error(f, first, &used) {
                    return Err(format!("line {line} needs the `{name}` from before an error in the range"));
                }
                if let Picked::Expression(_) = s.picked {
                    return Err(format!("this assigns `{name}`, which is used elsewhere"));
                }
                outs.push(Variable { name, symbol, keyword: "" });
            }
            if unset || !again && set_first(&uses, s) {
                let ty = self.type_of(f, uses[0], true)?;
                locals.push(format!("let {name}{ty}{}", f.semi));
            } else {
                if written && !f.js && narrowed(f, uses[0]) {
                    return Err(format!("`{name}` was checked before the range and is changed in it; include the check"));
                }
                if !f.js && narrowed(f, uses[0]) && let Some(check) = checked_through(f, s, facts, uses[0]) {
                    return Err(format!("`{name}` is checked here through `{check}`, which a function would not know; include the line that declares `{check}`"));
                }
                // TypeScript wants a value where it is passed, but believes `a!`.
                let empty = !f.js && declaration.is_some_and(|d| d.kind() == Kind::VariableDeclaration && d.initializer().is_none() && d.type_node().is_some() && d.parent().and_then(|l| l.parent()).is_some_and(|p| p.kind() == Kind::VariableStatement));
                let believed = uses.iter().any(|u| u.node.parent().is_some_and(|p| p.kind() == Kind::NonNullExpression));
                if empty && (believed || set_first(&uses, s)) && !may_be_undefined(f, symbol) {
                    return Err(format!("`{name}` may have no value yet when this begins; give it one where it is declared"));
                }
                let ty = self.type_of(f, uses[0], written)?;
                parameters.push((name, format!("{name}{ty}")));
            }
        }
        // What the code declares for what comes after it.
        let mut declared: Vec<&Use> = Vec::new();
        for u in &facts.uses {
            if u.nested || declared.iter().any(|d| same(d.symbol, u.symbol)) || !scope::declared_in(f, u.symbol, s) {
                continue;
            }
            declared.push(u);
            let (used, assigned) = outside(f, u.symbol, s);
            let Some(&next) = used.iter().find(|n| !s.has(**n)) else { continue };
            let name = u.node.text();
            let list = u.symbol.value_declaration().and_then(|d| ast::find_ancestor(d, |n| n.kind() == Kind::VariableDeclarationList));
            let (Some(list), true) = (list, u.symbol.flags().intersects(SymbolFlags::Variable)) else {
                return Err(format!("`{name}` is declared here and used on line {}", f.line(f.start(next))));
            };
            let bare = u.symbol.value_declaration().is_some_and(|d| d.kind() == Kind::VariableDeclaration && d.initializer().is_none() && list.parent().is_some_and(|p| p.kind() == Kind::VariableStatement));
            if !f.js && bare && !may_be_undefined(f, u.symbol) && !facts.of_symbol(u.symbol).any(|u| u.write && !u.nested) {
                return Err(format!("`{name}` is only declared here and gets its value later"));
            }
            if u.symbol.value_declaration().is_some_and(|d| evolves(f, d)) {
                return Err(format!("`{name}` gets its type from every later use; declare its type first"));
            }
            let at_top = list.parent().is_some_and(|p| s.nodes().contains(&p));
            if !at_top || used.iter().any(|n| f.start(*n) < s.range.start) {
                return Err(format!("`{name}` is declared here and also used before or around the range"));
            }
            if facts.of_symbol(u.symbol).any(|u| u.nested) && (assigned || facts.of_symbol(u.symbol).filter(|u| u.write).count() > 1) {
                return Err(format!("a function in the range shares `{name}`, which changes"));
            }
            let flags = list.flags();
            // A `var` can be used outside of the block it is in, and declared twice.
            let keyword = if flags.intersects(NodeFlags::Const) { "const" } else if flags.intersects(NodeFlags::Let) { "let" } else { "var" };
            outs.push(Variable { name, symbol: u.symbol, keyword });
        }

        if facts.awaits {
            let promise = match (&s.picked, &outs[..]) {
                (Picked::Expression(e), _) if e.parent().is_none_or(|p| p.kind() != Kind::AwaitExpression) => Some(f.checker.get_type_at_location(*e)),
                (Picked::Statements(_), [one]) => Some(f.checker.get_type_of_symbol(one.symbol)),
                _ => None,
            };
            if promise.is_some_and(|t| !t.flags().intersects(TypeFlags::Any) && f.checker.get_promised_type_of_promise(t).is_some()) {
                return Err("this makes a promise and also waits for one, and a function that waits can't give back a promise of its own".into());
            }
        }

        let returns = self.returns(f, s, facts, &outs)?;
        let mut result = match &s.picked {
            Picked::Expression(e) => {
                let ty = annotation(f, *e, place.node(), true)?;
                ty.map(|(t, needed)| {
                    needed.into_iter().for_each(|s| self.type_parameter(s));
                    shorten(f, t, *e, &mut self.imports)
                })
            }
            Picked::Statements(_) => self.result_type(f, s, facts, &outs),
        };
        if facts.awaits && !facts.returns.iter().any(|r| r.expression().is_some()) {
            result = result.map(|t| format!("Promise<{t}>"));
        }
        if facts.yields {
            result = None;
        }
        let type_parameters = self.type_parameter_list(f)?;
        if this.is_some() && !type_parameters.is_empty() {
            return Err("this uses `this` and type parameters, which `call` can't pass on together".into());
        }

        // The function.
        let anchor = place.anchor();
        let indent = f.indent(f.start(anchor));
        let inner = format!("{indent}{}", f.unit);
        let code = f.moved(s.nodes(), s.range.clone(), &inner);
        let mut body: Vec<String> = locals;
        match &s.picked {
            Picked::Expression(e) if e.kind() == Kind::JsxElement && code.contains('\n') => {
                let deep = format!("{inner}{}", f.unit);
                let code = f.moved(s.nodes(), s.range.clone(), &deep);
                body.push(format!("return (\n{deep}{code}\n{inner}){}", f.semi));
            }
            Picked::Expression(_) => body.push(format!("return {code}{}", f.semi)),
            Picked::Statements(_) => body.push(code),
        }
        let names: Vec<&str> = outs.iter().map(|o| o.name).collect();
        match &names[..] {
            [] => {}
            [one] => body.push(format!("return {one}{}", f.semi)),
            many => body.push(format!("return {{ {} }}{}", many.join(", "), f.semi)),
        }
        let mut list: Vec<String> = parameters.iter().map(|p| p.1.clone()).collect();
        if let Some(t) = this.as_ref().filter(|_| !f.js) {
            list.insert(0, format!("this: {t}"));
        }
        let async_ = facts.awaits || facts.yields && ast::get_containing_function(first).is_some_and(|c| c.modifier_flags().intersects(ModifierFlags::Async));
        let (async_, star) = (if async_ { "async " } else { "" }, if facts.yields { "*" } else { "" });
        let head = match place {
            Place::Class { static_, .. } => format!("{}{}{async_}{star}", if f.js { "" } else { "private " }, if static_ { "static " } else { "" }),
            _ => format!("{async_}function{star} "),
        };
        let result = result.map_or(String::new(), |t| format!(": {t}"));
        let body: String = body.iter().map(|b| format!("{inner}{b}\n")).collect();
        let function = format!("{indent}{head}{name}{type_parameters}({}){result} {{\n{body}{indent}}}", list.join(", "));

        // The call.
        let callee = match place {
            Place::Class { class, static_: true, .. } if class.name().is_some() => format!("{}.{name}", class.name().map_or("", |n| n.text())),
            Place::Class { .. } => format!("this.{name}"),
            _ => name.to_owned(),
        };
        let mut arguments: Vec<&str> = parameters.iter().map(|p| p.0).collect();
        let mut call = if this.is_some() {
            arguments.insert(0, "this");
            format!("{callee}.call({})", arguments.join(", "))
        } else {
            let own: Vec<&str> = self.type_parameters.iter().map(|s| s.name()).collect();
            let types = if own.is_empty() { String::new() } else { format!("<{}>", own.join(", ")) };
            format!("{callee}{types}({})", arguments.join(", "))
        };
        let strength = if facts.yields {
            call = format!("yield* {call}");
            OperatorPrecedence::Yield
        } else if facts.awaits {
            call = format!("await {call}");
            OperatorPrecedence::Unary
        } else {
            OperatorPrecedence::Member
        };
        let text = match &s.picked {
            Picked::Expression(e) => {
                if scope::needs_parentheses(*e, strength) {
                    call = format!("({call})");
                    call.insert_str(0, f.semicolon_before(*e, &call));
                }
                in_jsx(f, *e, call)
            }
            Picked::Statements(_) => self.statement(f, s, &outs, returns, &call),
        };

        let end = f.end(anchor);
        let rest = f.text[end..f.line_end(end)].trim();
        let free = rest.is_empty() || rest.starts_with("//") || rest.starts_with("/*") && rest.ends_with("*/") && rest.matches("*/").count() == 1;
        let after = if free { Edit { at: f.line_end(end)..f.line_end(end), text: format!("\n\n{function}") } } else { Edit { at: end..end, text: format!("\n\n{function}\n") } };
        let mut edits = vec![Edit { at: s.range.clone(), text }, after];
        edits.extend(import_edit(f, &self.imports));
        Ok(edits)
    }

    /// The type of `this` to declare when the new function has to be given one.
    fn this(&mut self, f: &mut File, s: &Selection, facts: &Facts) -> Result<Option<String>, Refusal> {
        if let Place::Class { class, member, .. } = self.place {
            if ast::is_function_like(member) && member.parameters().first().and_then(|p| p.name()).is_some_and(|n| f.slice(n) == "this") {
                return Err("the method declares its own `this`".into());
            }
            let derived = member.kind() == Kind::Constructor && ast::get_class_extends_heritage_element(class).is_some();
            let mut assigned = None;
            for &n in s.nodes().iter().filter(|_| member.kind() == Kind::Constructor && !f.js) {
                scope::walk(n, &mut |n| {
                    let own = n.kind() == Kind::PropertyAccessExpression && n.expression().is_some_and(|o| o.kind() == Kind::ThisKeyword);
                    if own && ast::is_write_access(n) {
                        assigned = Some(n);
                    }
                    assigned.is_none()
                });
            }
            if let Some(n) = assigned {
                return Err(format!("`{}` has to be assigned in the constructor itself", f.slice(n)));
            }
            let calls_super = |n: &P<Node>| {
                let call = Some(*n).filter(|n| n.kind() == Kind::ExpressionStatement).and_then(|n| n.expression());
                let call = call.filter(|c| c.kind() == Kind::CallExpression);
                f.end(*n) <= s.range.start && call.and_then(|c| c.expression()).is_some_and(|c| c.kind() == Kind::SuperKeyword)
            };
            let ready = !derived || member.body().is_some_and(|b| b.statements().iter().any(calls_super));
            return if ready { Ok(None) } else { Err("a method can't be called before `super()`".into()) };
        }
        let Some(this) = facts.this else { return Ok(None) };
        let owner = ast::get_this_container(s.first(), false, false);
        let in_class = owner.parent().is_some_and(ast::is_class_like);
        if in_class || !ast::is_function_like(owner) {
            return Err("this uses `this`; extract it to a method".into());
        }
        let t = f.checker.get_type_at_location(this);
        self.written_type(f, t, this).map(Some).ok_or_else(|| "the type of `this` can't be written outside the function".into())
    }

    /// How the caller goes on when the code has a `return` in it.
    fn returns(&self, f: &File, s: &Selection, facts: &Facts, outs: &[Variable]) -> Result<Return, Refusal> {
        let exits = s.nodes().iter().any(|&n| scope::exits(n));
        let ends = scope::is_last_in_function(s.last());
        let Some(&first) = facts.returns.first() else {
            // TypeScript would think that the code goes on.
            return if exits { Err("this always throws, which a call can't show".into()) } else { Ok(Return::No) };
        };
        let line = f.line(f.start(first));
        if let Some(o) = outs.first() {
            return Err(format!("the range has a `return` (line {line}) and also changes or declares `{}` for later", o.name));
        }
        if !exits && !ends {
            return Err(format!("the `return` on line {line} happens only sometimes, and code follows"));
        }
        Ok(match facts.returns.iter().any(|r| r.expression().is_some()) {
            true => Return::Value,
            false if exits => Return::After,
            false => Return::No,
        })
    }

    fn result_type(&mut self, f: &mut File, s: &Selection, facts: &Facts, outs: &[Variable]) -> Option<String> {
        if f.js {
            return None;
        }
        if facts.returns.iter().any(|r| r.expression().is_some()) {
            // As the function around it says, unless that is a promise and this is none.
            let around = ast::get_containing_function(s.first())?;
            let promised = around.modifier_flags().intersects(ModifierFlags::Async) && !facts.awaits;
            // `return new Promise((resolve) => ..)` in an async function gives what that one does.
            let is_promise = |e: P<Node>| e.kind() == Kind::NewExpression && e.expression().is_some_and(|c| c.kind() == Kind::Identifier && c.text() == "Promise");
            let promises = facts.returns.iter().filter(|r| r.expression().is_some_and(is_promise)).count();
            let mixed = promised && promises > 0 && promises < facts.returns.len();
            let promised = promised && promises == 0;
            let Some(declared) = around.type_node().filter(|t| t.kind() != Kind::TypePredicate && !promised) else {
                // A call already has the type that its place gives it.
                let is_call = |e: P<Node>| matches!(e.kind(), Kind::CallExpression | Kind::NewExpression);
                let given: Vec<P<Node>> = facts.returns.iter().filter_map(|r| r.expression()).collect();
                let learns = |f: &mut File, e: P<Node>| learns_from_its_place(f, e) || e.kind() == Kind::NewExpression && e.type_arguments().is_empty();
                let choice = |f: &mut File, e: P<Node>| f.checker.get_contextual_type_exported(e, ContextFlags::None).is_some_and(|t| t.flags().intersects(TypeFlags::Union));
                if !promised && !facts.awaits && given.len() == facts.returns.len() && given.iter().all(|e| is_call(*e)) && given.iter().any(|e| learns(f, *e) && choice(f, *e)) {
                    let mut texts: Vec<String> = Vec::new();
                    for e in given {
                        let t = f.checker.get_type_at_location(e);
                        let text = self.written_type(f, t, e)?;
                        if !texts.contains(&text) {
                            texts.push(text);
                        }
                    }
                    return Some(texts.join(" | "));
                }
                // A callback returns what its caller wants: `[a, b]` can be a pair.
                let literal = facts.returns.iter().filter_map(|r| r.expression()).find(|e| learns_from_its_place(f, *e) || is_literal(*e) || matches!(e.kind(), Kind::ArrowFunction | Kind::FunctionExpression) || e.kind() == Kind::NewExpression && e.type_arguments().is_empty())?;
                let wanted = f.checker.get_contextual_type_exported(literal, ContextFlags::None);
                let wanted = wanted.filter(|t| !t.flags().intersects(TypeFlags::AnyOrUnknown))?;
                if !promised && !facts.awaits {
                    return self.written_type(f, wanted, literal);
                }
                // An async function may return a promise of what it is to give, too.
                let all = if wanted.flags().intersects(TypeFlags::Union) { wanted.types().to_vec() } else { vec![wanted] };
                let mut texts = Vec::new();
                for t in all {
                    if !f.checker.type_to_string_exported(t).starts_with("PromiseLike<") {
                        texts.push(self.written_type(f, t, literal)?);
                    }
                }
                let text = texts.join(" | ");
                return (!text.is_empty()).then(|| if facts.awaits { format!("Promise<{text}>") } else { text });
            };
            let names = Facts::of(f, &[declared]);
            for u in &names.uses {
                let own = scope::declarations(f, u.symbol).any(|d| declared.contains(Some(d)));
                if !own && !visible(f, u.symbol, u.node.text(), self.place.node()) {
                    if !u.symbol.flags().intersects(SymbolFlags::TypeParameter) {
                        return None;
                    }
                    self.type_parameter(u.symbol);
                }
            }
            let whole = f.slice(declared).to_owned();
            // `return 1` in one place and `return new Promise(..)` in another.
            let given = whole.strip_prefix("Promise<").and_then(|w| w.strip_suffix('>')).filter(|_| mixed);
            return Some(match given {
                Some(t) if t.contains("=>") || t.contains('?') => format!("({t}) | {whole}"),
                Some(t) => format!("{t} | {whole}"),
                None => whole,
            });
        }
        // A returned `const a = "a"` would become a `string`.
        let mut types = Vec::new();
        let mut widens = false;
        for o in outs {
            let t = f.checker.get_type_of_symbol(o.symbol);
            let wide = f.checker.get_widened_literal_type_exported(t);
            widens |= t.flags().intersects(TypeFlags::Literal | TypeFlags::EnumLiteral) || f.checker.type_to_string_exported(wide) != f.checker.type_to_string_exported(t);
            types.push(t);
        }
        if !widens {
            return None;
        }
        let mut texts = Vec::new();
        for t in types {
            texts.push(self.written_type(f, t, s.first())?);
        }
        Some(match &texts[..] {
            [one] => one.clone(),
            _ => format!("{{ {} }}", outs.iter().zip(&texts).map(|(o, t)| format!("{}: {t}", o.name)).collect::<Vec<_>>().join("; ")),
        })
    }

    fn type_parameter_list(&mut self, f: &mut File) -> Result<String, Refusal> {
        let mut texts = Vec::new();
        let mut i = 0;
        // Constraints can name further type parameters.
        while let Some(&symbol) = self.type_parameters.get(i) {
            i += 1;
            let Some(d) = scope::declarations(f, symbol).find(|d| d.kind() == Kind::TypeParameter) else {
                return Err(format!("type parameter `{}` can't be written outside the function", symbol.name()));
            };
            for u in &Facts::of(f, &[d]).uses {
                // `K` of `{ [K in A]: B }` stays inside.
                let own = scope::declarations(f, u.symbol).any(|o| d.contains(Some(o)));
                if !own && !visible(f, u.symbol, u.node.text(), self.place.node()) {
                    if !u.symbol.flags().intersects(SymbolFlags::TypeParameter) {
                        return Err(format!("`{}` is declared inside the function and can't be used outside", u.node.text()));
                    }
                    self.type_parameter(u.symbol);
                }
            }
            // Every call says what they are, so a default would only want the ones after it to have one.
            let p = d.as_type_parameter_declaration();
            let end = f.end(p.constraint.or(d.name()).unwrap_or(d));
            texts.push(&f.text[f.start(d)..end]);
        }
        Ok(if texts.is_empty() { String::new() } else { format!("<{}>", texts.join(", ")) })
    }

    /// The statements that take the place of the extracted ones.
    fn statement(&self, f: &File, s: &Selection, outs: &[Variable], returns: Return, call: &str) -> String {
        let semi = f.semi;
        let names: Vec<&str> = outs.iter().map(|o| o.name).collect();
        let list = names.join(", ");
        let keyword = ["var", "let"].into_iter().find(|k| outs.iter().any(|o| o.keyword == *k)).unwrap_or("const");
        let lines = match (outs, returns) {
            ([], Return::Value) => vec![format!("return {call}{semi}")],
            ([], Return::After) => vec![format!("{call}{semi}"), format!("return{semi}")],
            ([], Return::No) => vec![format!("{call}{semi}")],
            ([o], _) if o.keyword.is_empty() => vec![format!("{} = {call}{semi}", o.name)],
            ([_], _) => vec![format!("{keyword} {list} = {call}{semi}")],
            _ if outs.iter().all(|o| !o.keyword.is_empty()) => vec![format!("{keyword} {{ {list} }} = {call}{semi}")],
            _ if outs.iter().all(|o| o.keyword.is_empty()) => vec![format!("{}({{ {list} }} = {call}){semi}", if semi.is_empty() { ";" } else { "" })],
            _ => {
                let fresh = |n: &str| format!("new{}{}", n[..1].to_uppercase(), &n[1..]);
                let taken: Vec<String> = outs.iter().map(|o| if o.keyword.is_empty() { format!("{}: {}", o.name, fresh(o.name)) } else { o.name.to_owned() }).collect();
                let mut lines = vec![format!("{keyword} {{ {} }} = {call}{semi}", taken.join(", "))];
                lines.extend(outs.iter().filter(|o| o.keyword.is_empty()).map(|o| format!("{} = {}{semi}", o.name, fresh(o.name))));
                lines
            }
        };
        let indent = f.indent(s.range.start);
        let bare = s.first().parent().is_some_and(|p| !p.can_have_statements() && !matches!(p.kind(), Kind::CaseClause | Kind::DefaultClause));
        if bare && lines.len() > 1 { format!("{{ {} }}", lines.join(" ")) } else { lines.join(&format!("\n{indent}")) }
    }
}

#[derive(Clone, Copy)]
enum Return {
    No,
    /// The caller returns what the function did.
    Value,
    /// The function returns nothing, and then so does the caller.
    After,
}

/// Whether checks before this place have narrowed a variable's type.
fn narrowed(f: &mut File, u: &Use) -> bool {
    if ast::is_part_of_type_query(u.node) || u.write {
        return false;
    }
    let declared = f.checker.get_type_of_symbol(u.symbol);
    let Some(here) = f.checker.get_type_of_symbol_at_location(u.symbol, Some(u.node)) else { return false };
    f.checker.type_to_string_exported(declared) != f.checker.type_to_string_exported(here)
}

/// The constant that holds a check of a variable, `const ok = !!a`, and is asked in the selection
/// before the variable is used.
fn checked_through(f: &File, s: &Selection, facts: &Facts, used: &Use) -> Option<&'static str> {
    let name = used.node.text();
    let holds = |u: &&Use| {
        f.start(u.node) < f.start(used.node)
            && !scope::declared_in(f, u.symbol, s)
            && scope::declarations(f, u.symbol).any(|d| {
                d.kind() == Kind::VariableDeclaration && d.initializer().is_some_and(|i| crate::text::mentions(f.slice(i), name).next().is_some())
            })
    };
    facts.uses.iter().find(holds).map(|u| u.node.text())
}

/// Uses of a symbol outside the selection, without its declaration, and whether one of them
/// assigns it.
fn outside(f: &mut File, symbol: P<Symbol>, s: &Selection) -> (Vec<P<Node>>, bool) {
    let all = f.checker.get_references_to_symbol_in_file(f.file, symbol);
    let used: Vec<_> = all.into_iter().filter(|&n| !s.has(n) && !scope::names(n, symbol) && !n.flags().intersects(ast::NodeFlags::JSDoc)).collect();
    let assigned = used.iter().any(|&n| ast::is_write_access(n));
    (used, assigned)
}

/// Whether a variable has no value yet when the code begins.
fn is_unset(f: &mut File, d: P<Node>, symbol: P<Symbol>, s: &Selection) -> bool {
    let plain = d.kind() == Kind::VariableDeclaration && d.initializer().is_none() && d.parent().and_then(|l| l.parent()).is_some_and(|p| p.kind() == Kind::VariableStatement);
    let typed = f.js || d.type_node().is_some();
    if !plain || !typed || scope::runs_again(s.first(), d) {
        return false;
    }
    let all = f.checker.get_references_to_symbol_in_file(f.file, symbol);
    let of = f.checker.get_type_of_symbol(symbol);
    // Set before in another branch: TypeScript says if a value is missing, unless the type allows it.
    let set_here = all.iter().find(|&&n| s.has(n)).is_some_and(|&n| ast::is_write_only_access(n) && !asks_itself(n, &all));
    if set_here && !f.js && !of.flags().intersects(TypeFlags::Union | TypeFlags::AnyOrUnknown) {
        return true;
    }
    !all.iter().any(|&n| f.start(n) < s.range.start && ast::is_write_access(n) && !scope::names(n, symbol))
}

/// Whether the assignment to `n` first reads the same variable, as in `[a, b] = [b, a]`.
fn asks_itself(n: P<Node>, all: &[P<Node>]) -> bool {
    let mut p = n.parent();
    while let Some(a) = p {
        if ast::is_assignment_expression(a, false) && a.as_binary_expression().left.contains(Some(n)) {
            return all.iter().any(|&u| a.as_binary_expression().right.get().contains(Some(u)));
        }
        if ast::is_function_like(a) {
            break;
        }
        p = a.parent();
    }
    false
}

/// The line that uses a variable after an error in the `try` around the code. A new value only
/// comes back when the function returns.
fn after_an_error(f: &File, n: P<Node>, used: &[P<Node>]) -> Option<usize> {
    let home = ast::get_containing_function(n);
    let mut inner = n;
    while let Some(p) = inner.parent().filter(|p| Some(*p) != home) {
        if p.kind() == Kind::TryStatement && p.as_try_statement().try_block == inner {
            let after = used.iter().find(|u| !inner.contains(Some(**u)) && u.pos() >= inner.end());
            if let Some(u) = after {
                return Some(f.line(f.start(*u)));
            }
        }
        inner = p;
    }
    None
}

/// Whether the code gives the variable a new value before it looks at the old one.
fn set_first(uses: &[&Use], s: &Selection) -> bool {
    let u = uses[0];
    let set = u.node.parent().filter(|p| p.kind() == Kind::BinaryExpression && p.as_binary_expression().left == u.node && p.as_binary_expression().operator_token.kind() == Kind::EqualsToken);
    let Some(statement) = set.and_then(|p| p.parent()) else { return false };
    let once = uses.iter().filter(|u| statement.contains(Some(u.node))).count() == 1;
    once && statement.kind() == Kind::ExpressionStatement && s.nodes().contains(&statement)
}

/// Whether TypeScript works the variable's type out from all that is put into it: `let a;`,
/// `const a = []`.
fn evolves(f: &File, d: P<Node>) -> bool {
    let empty = |i: P<Node>| match i.kind() {
        Kind::ArrayLiteralExpression => i.elements().is_empty(),
        k => k == Kind::NullKeyword || k == Kind::Identifier && i.text() == "undefined",
    };
    let statement = d.kind() == Kind::VariableDeclaration && d.parent().and_then(|l| l.parent()).is_some_and(|p| p.kind() == Kind::VariableStatement);
    !f.js && statement && d.type_node().is_none() && d.initializer().is_none_or(empty)
}
/// Something whose type checks can narrow: a variable, or a member as in `a.b`.
struct Checked {
    path: &'static str,
    /// Where it stands first in the code.
    node: P<Node>,
    /// The type it was declared with.
    declared: P<Type>,
    variable: bool,
}

/// The first use of each variable and member access.
fn checkable(f: &mut File, nodes: &[P<Node>]) -> Vec<Checked> {
    let mut found: Vec<P<Node>> = Vec::new();
    for &n in nodes {
        scope::walk(n, &mut |n| {
            let mut root = n;
            while root.kind() == Kind::PropertyAccessExpression {
                root = root.expression().expect("a member access has an object");
            }
            let named = matches!(root.kind(), Kind::Identifier | Kind::ThisKeyword) && ast::is_expression_node(n);
            if named && n.kind() != Kind::ThisKeyword && !found.iter().any(|&o| f.slice(o) == f.slice(n)) {
                found.push(n);
            }
            true
        });
    }
    let mut out = Vec::new();
    for node in found {
        let variable = node.kind() == Kind::Identifier;
        let declared = if variable {
            let symbol = f.checker.get_symbol_at_location_exported(node).filter(|s| s.flags().intersects(SymbolFlags::Variable));
            symbol.map(|s| f.checker.get_type_of_symbol(s))
        } else {
            let member = node.name().and_then(|n| f.checker.get_symbol_at_location_exported(n));
            member.map(|m| f.checker.get_type_of_symbol(m))
        };
        out.extend(declared.map(|declared| Checked { path: f.slice(node), node, declared, variable }));
    }
    out
}

impl Checked {
    fn is_narrowed(&self, f: &mut File, at: P<Node>) -> bool {
        let here = f.checker.get_type_at_location(at);
        // A type guard can make a `Dog` of an `Animal`.
        let guarded = !self.variable && self.declared.flags().intersects(TypeFlags::Object) && here.flags().intersects(TypeFlags::Object | TypeFlags::Intersection);
        let choice = guarded || self.declared.flags().intersects(TypeFlags::Union | TypeFlags::Unknown) && !self.declared.flags().intersects(TypeFlags::Boolean);
        choice && !ast::is_write_access(at) && !here.flags().intersects(TypeFlags::Unit) && f.checker.type_to_string_exported(self.declared) != f.checker.type_to_string_exported(here)
    }
}

/// Taking `a` out of `a.b` loses what was found out about `a.b` before.
fn members_checked(f: &mut File, s: &Selection) -> Result<(), Refusal> {
    let Picked::Expression(e) = s.picked else { return Ok(()) };
    let mut whole = e;
    while let Some(p) = whole.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && is_head(*p, whole)) {
        whole = p;
    }
    if f.js || whole == e {
        return Ok(());
    }
    for c in checkable(f, &[whole]) {
        if c.node.pos() <= e.pos() && c.node.end() > e.end() && c.is_narrowed(f, c.node) {
            return Err(format!("`{}` was checked before; extract all of it", c.path));
        }
    }
    Ok(())
}

/// A function does not know that `a.b` was found to be there before it was called.
fn checked_before(f: &mut File, s: &Selection) -> Result<(), Refusal> {
    if f.js {
        return Ok(());
    }
    for c in checkable(f, s.nodes()) {
        let root = c.path.split(['.', '?']).next().unwrap_or("");
        let local = f.checker.resolve_name_exported(root, c.node, SymbolFlags::Value, false).is_some_and(|r| scope::declared_in(f, r, s));
        // Variables are passed as they are.
        if !c.variable && !local && c.is_narrowed(f, c.node) {
            return Err(format!("`{0}` was checked before the range, which a function would not know; include the check, or put `{0}` in a constant first", c.path));
        }
    }
    Ok(())
}

/// `Menu.Item = Item` after `const Menu = () => ..` gives `Menu` a property, which TypeScript only
/// sees where both stand side by side. The name, its declaration and the function.
pub fn gives_property(f: &mut File, statement: P<Node>) -> Option<(P<Node>, P<Node>, P<Node>)> {
    let e = Some(statement).filter(|n| n.kind() == Kind::ExpressionStatement)?.expression()?;
    if !ast::is_assignment_expression(e, true) {
        return None;
    }
    let left = Some(e.as_binary_expression().left.get()).filter(|l| l.kind() == Kind::PropertyAccessExpression)?;
    let object = left.expression().filter(|o| o.kind() == Kind::Identifier)?;
    let declaration = f.checker.get_symbol_at_location_exported(object)?.value_declaration()?;
    let function = match declaration.kind() {
        Kind::FunctionDeclaration => declaration,
        Kind::VariableDeclaration if declaration.type_node().is_none() => {
            declaration.initializer().filter(|i| matches!(i.kind(), Kind::ArrowFunction | Kind::FunctionExpression))?
        }
        _ => return None,
    };
    Some((object, declaration, function))
}

/// Whether the type of a variable allows `undefined`.
fn may_be_undefined(f: &mut File, symbol: P<Symbol>) -> bool {
    let t = f.checker.get_type_of_symbol(symbol);
    t.flags().intersects(TypeFlags::AnyOrUnknown | TypeFlags::Undefined) || t.is_union() && t.types().iter().any(|t| t.flags().intersects(TypeFlags::Undefined))
}

/// `fail()` ends the code for TypeScript when its type says `never`, which a new function has not.
fn ends_in_a_call(f: &mut File, s: &Selection) -> Result<(), Refusal> {
    let Picked::Statements(all) = &s.picked else { return Ok(()) };
    let Some(&last) = all.last().filter(|l| !f.js && l.kind() == Kind::ExpressionStatement && !scope::is_last_in_function(**l)) else { return Ok(()) };
    let Some(call) = last.expression().filter(|e| e.kind() == Kind::CallExpression) else { return Ok(()) };
    if f.checker.get_type_at_location(call).flags().intersects(TypeFlags::Never) {
        return Err(format!("`{}` never returns, and TypeScript would not know that of the new function", f.slice(call.expression().expect("a call has a callee"))));
    }
    Ok(())
}

fn stays_with_its_properties(f: &mut File, s: &Selection) -> Result<(), Refusal> {
    if f.js {
        return Ok(());
    }
    let around = ast::find_ancestor(s.first(), |n| matches!(n.kind(), Kind::Block | Kind::ModuleBlock | Kind::SourceFile));
    for n in around.map(|b| b.iter_children()).unwrap_or_default() {
        let Some((object, declaration, function)) = gives_property(f, n) else { continue };
        if s.has(n) != s.has(declaration) || s.nodes() == [function] {
            return Err(format!("`{}` gets properties on line {}, and TypeScript only sees that next to its function", object.text(), f.line(f.start(n))));
        }
    }
    Ok(())
}

/// Whether a variable keeps the value it is declared with.
fn is_never_assigned(f: &mut File, variable: P<Node>) -> bool {
    let Some(symbol) = f.checker.get_symbol_at_location_exported(variable) else { return false };
    let mut writes = Vec::new();
    scope::walk(f.file.as_node(), &mut |n| {
        if n.kind() == Kind::Identifier && n.text() == variable.text() && ast::is_write_access(n) && !n.parent().is_some_and(|p| p.name() == Some(n)) {
            writes.push(n);
        }
        true
    });
    !writes.into_iter().any(|n| f.checker.get_symbol_at_location_exported(n).is_some_and(|s| scope::same(s, symbol)))
}

/// Nor does the code that follows know what a function or a constant has checked.
pub fn checks_for_later(f: &mut File, s: &Selection, constant: bool) -> Result<(), Refusal> {
    if f.js || matches!(s.picked, Picked::Expression(e) if !f.checker.get_type_at_location(e).flags().intersects(TypeFlags::BooleanLike | TypeFlags::Union)) {
        return Ok(());
    }
    let around = ast::get_containing_function(s.first()).unwrap_or_else(|| f.file.as_node());
    let mut later: FxHashMap<&str, P<Node>> = FxHashMap::default();
    scope::walk(around, &mut |n| {
        if matches!(n.kind(), Kind::Identifier | Kind::PropertyAccessExpression) && f.start(n) >= s.range.end && !ast::is_write_access(n) {
            later.entry(f.slice(n)).or_insert(n);
        }
        true
    });
    for c in checkable(f, s.nodes()) {
        // TypeScript sees through a constant that holds a check of a variable.
        let Some(&next) = later.get(c.path).filter(|_| !(constant && c.variable && is_never_assigned(f, c.node))) else { continue };
        if c.is_narrowed(f, next) && !c.is_narrowed(f, c.node) {
            return Err(format!("line {} relies on the check of `{}` made here", f.line(f.start(next)), c.path));
        }
    }
    Ok(())
}
