//! Inline a variable: put its value where it is used, and take the declaration away. After
//! TypeScript 6 (`services/refactors/inlineVariable.ts`), with more refusals.

use super::scope::{self, Facts, Picked, Selection, visible};
use super::{order, Edit, File, Refactoring, Refusal};
use std::ops::Range;
use tsrs_checker::ContextFlags;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, SymbolFlags};
use tsrs_core::P;

pub fn offered(f: &mut File, range: &Range<usize>) -> Vec<Refactoring> {
    let Some(d) = declaration(f, range) else { return Vec::new() };
    let name = d.name().map_or("", |n| f.slice(n));
    vec![Refactoring {
        title: format!("Inline variable '{name}'"),
        kind: "refactor.inline.variable",
        id: "inline".into(),
        new_name: None,
        outcome: inline(f, d),
    }]
}

/// The variable meant by a range: the one named there, or the only one declared there.
fn declaration(f: &mut File, range: &Range<usize>) -> Option<P<Node>> {
    let token = if range.is_empty() {
        tsrs_astnav::get_touching_property_name(f.file, range.start as u32)
    } else {
        match Selection::of(f, range.clone()).ok()??.picked {
            Picked::Expression(e) => e,
            Picked::Statements(s) if s.len() == 1 && s[0].kind() == Kind::VariableStatement => match s[0].as_variable_statement().declaration_list.as_variable_declaration_list().declarations.nodes() {
                [one] => one.name()?,
                _ => return None,
            },
            Picked::Statements(_) => return None,
        }
    };
    if token.kind() != Kind::Identifier {
        return None;
    }
    let symbol = match token.parent()? {
        p if p.kind() == Kind::ShorthandPropertyAssignment => f.checker.get_shorthand_assignment_value_symbol(Some(p)),
        _ => f.checker.get_symbol_at_location_exported(token),
    }?;
    let d = symbol.value_declaration().filter(|d| d.kind() == Kind::VariableDeclaration && d.initializer().is_some())?;
    let in_statement = d.parent()?.parent()?.kind() == Kind::VariableStatement;
    let here = ast::get_source_file_of_node(d) == Some(f.file) && d.name()?.kind() == Kind::Identifier;
    (in_statement && here).then_some(d)
}

fn statement(d: P<Node>) -> P<Node> {
    d.parent().and_then(|l| l.parent()).expect("checked in `declaration`")
}

fn inline(f: &mut File, d: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let (name, value) = (d.name().expect("a name"), d.initializer().expect("a value"));
    let symbol = f.checker.get_symbol_at_location_exported(name).ok_or("the variable is not known")?;
    if symbol.declarations().len() != 1 {
        return Err("the variable is declared more than once".into());
    }
    if statement(d).modifier_flags().intersects(ModifierFlags::Export) {
        return Err("the variable is exported".into());
    }
    let uses: Vec<_> = f.checker.get_references_to_symbol_in_file(f.file, symbol).into_iter().filter(|&n| n != name).collect();
    if uses.is_empty() {
        return Err("the variable is never used".into());
    }
    for &u in &uses {
        let p = u.parent().unwrap_or(u);
        let line = f.line(f.start(u));
        let reason = if ast::is_write_access(u) {
            "changes it"
        } else if matches!(p.kind(), Kind::ExportSpecifier | Kind::ExportAssignment) {
            "exports it"
        } else if ast::is_part_of_type_query(u) || ast::is_part_of_type_node(u) || matches!(p.kind(), Kind::JsxOpeningElement | Kind::JsxSelfClosingElement | Kind::JsxClosingElement) {
            "needs its name"
        } else if d.pos() <= u.pos() && u.end() <= d.end() {
            "is inside its own value"
        } else {
            continue;
        };
        return Err(format!("line {line} {reason}"));
    }
    same_value(f, d, value, &uses)?;
    // Where nothing else says what an object or a function is, the declared type goes with it.
    let made = matches!(ast::skip_parentheses(value).kind(), Kind::ObjectLiteralExpression | Kind::ArrayLiteralExpression | Kind::ArrowFunction | Kind::FunctionExpression);
    let declared = d.type_node().filter(|_| made && !f.js);

    let mut edits = Vec::new();
    for u in uses {
        let (start, end) = (f.start(u), f.end(u));
        let mut code = f.moved(&[value], f.start(value)..f.end(value), f.indent(start));
        let p = u.parent().unwrap_or(u);
        if let Some(t) = declared.filter(|_| f.checker.get_contextual_type_exported(u, ContextFlags::None).is_none()) {
            code = format!("({code} as {})", f.slice(t));
        } else if parentheses(f, u, p, value) {
            code = format!("({code})");
        }
        if p.kind() == Kind::ShorthandPropertyAssignment {
            code = format!("{}: {code}", f.slice(u));
        }
        code.insert_str(0, f.semicolon_before(u, &code));
        edits.push(Edit { at: start..end, text: code });
    }
    edits.push(Edit { at: without(f, d), text: String::new() });
    Ok(edits)
}

/// Checks that the value is the same at each use as it was at the declaration.
fn same_value(f: &mut File, d: P<Node>, value: P<Node>, uses: &[P<Node>]) -> Result<(), Refusal> {
    let facts = Facts::of(f, &[value]);
    let home = ast::get_containing_function(d);
    for u in &facts.uses {
        if scope::declarations(f, u.symbol).any(|x| value.pos() <= x.pos() && x.end() <= value.end()) {
            continue;
        }
        let name = u.node.text();
        if u.symbol.flags().intersects(SymbolFlags::Variable) {
            let all = f.checker.get_references_to_symbol_in_file(f.file, u.symbol);
            if let Some(w) = all.into_iter().find(|&n| ast::is_write_access(n) && !scope::names(n, u.symbol)) {
                return Err(format!("its value depends on `{name}`, which line {} changes", f.line(f.start(w))));
            }
        }
        if let Some(&at) = uses.iter().find(|&&at| !visible(f, u.symbol, name, at)) {
            return Err(format!("`{name}` means something else on line {}", f.line(f.start(at))));
        }
    }
    let plain = scope::is_plain(value) || reads(value) && !order::has_getter(f, value);
    if !plain && uses.len() > 1 {
        return Err(format!("it is used {} times, and its value would be made anew each time", uses.len()));
    }
    for &u in uses {
        let line = f.line(f.start(u));
        let elsewhere = ast::get_containing_function(u) != home;
        if elsewhere && (facts.awaits || facts.yields) {
            return Err(format!("line {line} is in another function, which can't wait for the value"));
        }
        if (facts.this.is_some() || facts.super_ || facts.arguments) && ast::get_this_container(u, false, false) != ast::get_this_container(d, false, false) {
            return Err(format!("`this` means something else on line {line}"));
        }
        let looped = ast::find_ancestor(u, |n| ast::is_iteration_statement(n, false)).is_some_and(|l| !l.contains(Some(d)));
        if !scope::is_plain(value) && (elsewhere || looped) {
            return Err(format!("line {line} runs at another time, or more than once"));
        }
        order::later(f, d, value, u)?;
    }
    Ok(())
}

/// `a.b.c`: looks something up and makes nothing.
pub fn reads(n: P<Node>) -> bool {
    match n.kind() {
        Kind::PropertyAccessExpression | Kind::NonNullExpression | Kind::ParenthesizedExpression => n.expression().is_some_and(reads),
        Kind::ThisKeyword => true,
        _ => scope::is_plain(n),
    }
}

pub fn parentheses(f: &File, u: P<Node>, p: P<Node>, value: P<Node>) -> bool {
    if p.kind() == Kind::ShorthandPropertyAssignment {
        return ast::get_expression_precedence(value) <= ast::OperatorPrecedence::Comma;
    }
    let member = p.kind() == Kind::PropertyAccessExpression;
    if scope::needs_parentheses(u, ast::get_expression_precedence(value)) || member && value.kind() == Kind::NumericLiteral {
        return true;
    }
    // At the start of a statement or an arrow function's body these would be blocks and
    // declarations.
    let code = f.slice(value);
    let block = code.starts_with('{') || code.starts_with("function") || code.starts_with("class") || code.starts_with("async");
    let start = f.start(u);
    let mut n = u;
    while block && let Some(p) = n.parent() {
        if f.start(n) != start {
            break;
        }
        if p.kind() == Kind::ExpressionStatement || p.kind() == Kind::ArrowFunction && p.body() == Some(n) {
            return true;
        }
        n = p;
    }
    false
}

/// What to delete to take a declaration away.
fn without(f: &File, d: P<Node>) -> Range<usize> {
    let all = d.parent().map_or(&[][..], |l| l.as_variable_declaration_list().declarations.nodes());
    if all.len() > 1 {
        let i = all.iter().position(|&n| n == d).unwrap_or(0);
        return if i > 0 { f.end(all[i - 1])..f.end(d) } else { f.start(d)..f.start(all[1]) };
    }
    let s = statement(d);
    let (start, end) = (f.start(s), f.end(s));
    let (line, line_end) = (f.line_start(start), f.line_end(end));
    if !f.text[line..start].trim().is_empty() || !f.text[end..line_end].trim().is_empty() {
        let space = f.text[end..].len() - f.text[end..].trim_start_matches(' ').len();
        return start..end + space;
    }
    let next = |at: usize| f.text[at..].find('\n').map_or(f.text.len(), |i| at + i + 1);
    let mut stop = next(line_end);
    // Not two blank lines, nor one at the start of a block.
    let before = f.text[..line].trim_end_matches([' ', '\t']);
    let blank_after = stop < f.text.len() && f.text[stop..f.line_end(stop)].trim().is_empty();
    let opens = before.trim_end().ends_with('{') || before.trim().is_empty() || before.ends_with("\n\n") || before.ends_with("\n\r\n");
    if blank_after && opens {
        stop = next(stop);
    }
    line..stop
}
