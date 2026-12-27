//! Mistakes in JavaScript without types that are mistakes whatever the values turn out to be. What
//! TypeScript works out for such code is often a guess, so each needs a value that is plain to see.

use super::File;
use super::order::is_of_library;
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, Node, NodeFlags, SymbolFlags};
use tsrs_checker::TypeFlags;
use tsrs_core::P;

/// The value itself where a `const` stands for one, or it is written here.
fn value(f: &mut File, n: P<Node>, deep: u8) -> Option<P<Node>> {
    let n = ast::skip_parentheses(n);
    match n.kind() {
        Kind::StringLiteral
        | Kind::NumericLiteral
        | Kind::BigIntLiteral
        | Kind::NoSubstitutionTemplateLiteral
        | Kind::TemplateExpression
        | Kind::RegularExpressionLiteral
        | Kind::TrueKeyword
        | Kind::FalseKeyword
        | Kind::NullKeyword
        | Kind::ArrayLiteralExpression
        | Kind::ObjectLiteralExpression
        | Kind::ArrowFunction
        | Kind::FunctionExpression
        | Kind::ClassExpression => Some(n),
        Kind::Identifier if n.text() == "undefined" => Some(n),
        Kind::Identifier if deep < 5 => {
            let symbol = f.checker.get_symbol_at_location_exported(n)?;
            let symbol = if symbol.flags().intersects(SymbolFlags::Alias) { f.checker.skip_alias(symbol) } else { symbol };
            let [d] = symbol.declarations()[..] else { return None };
            match d.kind() {
                Kind::ClassDeclaration => Some(d),
                Kind::VariableDeclaration if ast::get_combined_node_flags(d).intersects(NodeFlags::Const) => value(f, d.initializer()?, deep + 1),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_class(f: &File, n: P<Node>) -> bool {
    // A class of a declaration file is what somebody says of the code, and may be wrong.
    ast::is_class_like(n) && ast::get_source_file_of_node(n).is_some_and(|s| s.is_js() || s == f.file)
}

/// The node at a place that spans all of it.
fn spanning(f: &File, at: &Range<usize>) -> Option<P<Node>> {
    let mut n = super::node_at(f, at)?;
    while f.start(n) > at.start || f.end(n) < at.end {
        n = n.parent()?;
    }
    Some(n)
}

/// How sure a mistake is that TypeScript finds in code nobody asked it to check: 1 for an error, 2
/// for a warning.
pub fn severity(f: &mut File, code: i32, at: &Range<usize>) -> Option<u8> {
    let n = spanning(f, at)?;
    match code {
        // A `let`, `const` or class before its line.
        2448 | 2449 => Some(1),
        // A constructor without `super()`, or `this` before it. One that returns something else, or
        // only throws, needs none.
        2377 | 17009 => {
            let c = ast::find_ancestor(n, |n| n.kind() == Kind::Constructor)?;
            let mut leaves = false;
            super::scope::walk(c.body()?, &mut |n| {
                leaves |= n.kind() == Kind::ReturnStatement && n.expression().is_some() || code == 2377 && n.kind() == Kind::ThrowStatement;
                !leaves && !ast::is_function_like(n)
            });
            (!leaves).then_some(1)
        }
        // `A()` for a class, `s()` for what is no function.
        2348 | 2349 | 6234 => {
            let call = ast::find_ancestor(n, |n| n.kind() == Kind::CallExpression)?;
            let callee = call.expression()?;
            // `Map()`
            if code == 2348 && f.checker.get_symbol_at_location_exported(callee).is_some_and(|s| is_of_library(f, s)) {
                return Some(1);
            }
            let v = value(f, callee, 0)?;
            let function = matches!(v.kind(), Kind::ArrowFunction | Kind::FunctionExpression);
            (if ast::is_class_like(v) { is_class(f, v) } else { !function }).then_some(1)
        }
        // `for (const a of {})`, `const [a] = 5`, `[...5]`.
        2488 | 2461 | 2495 | 2548 | 2549 | 2802 => {
            if f.text.contains("Symbol.iterator") {
                return None;
            }
            let v = value(f, iterated(n), 0)?;
            let empty = matches!(v.kind(), Kind::NullKeyword | Kind::Identifier);
            (empty || matches!(v.kind(), Kind::ObjectLiteralExpression | Kind::NumericLiteral | Kind::TrueKeyword | Kind::FalseKeyword | Kind::BigIntLiteral | Kind::RegularExpressionLiteral)).then_some(1)
        }
        // What is `null` or `undefined` for good.
        18047..=18050 | 2531..=2533 => {
            let p = n.parent().filter(|p| matches!(p.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression) && p.expression() == Some(n) && !ast::is_optional_chain(*p));
            let v = p.and_then(|_| value(f, n, 0))?;
            matches!(v.kind(), Kind::NullKeyword | Kind::Identifier).then_some(1)
        }
        // A property with a getter only. Outside of modules and classes that does nothing.
        2540 => {
            let s = f.checker.get_symbol_at_location_exported(n)?;
            let only_read = s.flags().intersects(SymbolFlags::GetAccessor) && !s.flags().intersects(SymbolFlags::SetAccessor);
            let here = s.declarations().first().and_then(|d| ast::get_source_file_of_node(*d)).is_some_and(|s| s.is_js());
            (only_read && here).then_some(2)
        }
        // `1n + 1`
        2365 => {
            let b = ast::find_ancestor(n, |n| n.kind() == Kind::BinaryExpression)?.as_binary_expression();
            let (l, r) = (b.left, b.right.get());
            let sums = matches!(b.operator_token.kind(), Kind::PlusToken | Kind::MinusToken | Kind::AsteriskToken | Kind::SlashToken | Kind::PercentToken | Kind::AsteriskAsteriskToken);
            let big = |f: &mut File, n: P<Node>| f.checker.get_type_at_location(n).flags().intersects(TypeFlags::BigIntLike);
            let number = |f: &mut File, n: P<Node>| f.checker.get_type_at_location(n).flags().intersects(TypeFlags::NumberLike);
            let mixed = big(f, l) && number(f, r) || number(f, l) && big(f, r);
            (sums && mixed).then(|| if value(f, l, 0).is_some() && value(f, r, 0).is_some() { 1 } else { 2 })
        }
        // `Symbol() + ""`
        2469 => Some(2),
        _ => None,
    }
}

/// What a loop, a pattern or a spread goes through, where TypeScript marks the pattern.
fn iterated(n: P<Node>) -> P<Node> {
    let of = match n.kind() {
        Kind::ArrayBindingPattern => n.parent().filter(|p| p.kind() == Kind::VariableDeclaration).and_then(|p| p.initializer()),
        Kind::ArrayLiteralExpression => n.parent().filter(|p| p.kind() == Kind::BinaryExpression && p.as_binary_expression().left == n).map(|p| p.as_binary_expression().right.get()),
        _ => None,
    };
    of.unwrap_or(n)
}

/// `new RegExp("(")`: patterns in strings, which nothing else reads.
pub fn bad_patterns(f: &mut File) -> Vec<(Range<usize>, String)> {
    let mut found = Vec::new();
    if !f.text.contains("RegExp(") {
        return found;
    }
    let text = |n: &P<Node>| matches!(n.kind(), Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral);
    super::scope::walk(f.file.as_node(), &mut |n| {
        if matches!(n.kind(), Kind::NewExpression | Kind::CallExpression)
            && n.expression().is_some_and(|c| c.kind() == Kind::Identifier && c.text() == "RegExp" && f.checker.get_symbol_at_location_exported(c).is_some_and(|s| is_of_library(f, s)))
            && let [pattern, rest @ ..] = n.arguments()
            && text(pattern)
            && rest.first().is_none_or(text)
        {
            let allocator = oxc_allocator::Allocator::default();
            let flags = rest.first().map(|a| f.slice(*a));
            let parsed = oxc_regular_expression::ConstructorParser::new(&allocator, f.slice(*pattern), flags, oxc_regular_expression::Options::default()).parse();
            if let Err(e) = parsed {
                let why = e.message.trim_start_matches("Invalid regular expression: ").to_owned();
                found.push((f.start(*pattern)..f.end(*pattern), why));
            }
        }
        true
    });
    found
}

/// `new` of an arrow function, which only `noImplicitAny` would tell.
pub fn not_made_with_new(f: &mut File) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    super::scope::walk(f.file.as_node(), &mut |n| {
        if n.kind() == Kind::NewExpression
            && let Some(c) = n.expression()
            && value(f, c, 0).is_some_and(|v| v.kind() == Kind::ArrowFunction || v.kind() == Kind::FunctionExpression && v.modifier_flags().intersects(ast::ModifierFlags::Async))
        {
            found.push(f.start(c)..f.end(c));
        }
        true
    });
    found
}
