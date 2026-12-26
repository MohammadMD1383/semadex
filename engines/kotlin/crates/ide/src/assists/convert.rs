//! semadex: the same code written in another way.

use hir::ItemKind;
use syntax::{SyntaxNode, TextRange};

use super::extract::written_result;
use super::{
    Change, Context, Offer, ancestors, insert, is_expression, is_name, is_reassigned, long_strings,
    names, reindented, replace, suggested_name,
};
use crate::diagnostics::TextEdit;

const REWRITE: &str = "refactor.rewrite";

pub(super) fn offers(context: &Context<'_>) -> Vec<Offer> {
    let all: [fn(&Context<'_>) -> Option<Offer>; 11] = [
        parameter,
        property,
        expression_body,
        block_body,
        explicit_type,
        inferred_type,
        when,
        ifs,
        inverted,
        template,
        named_arguments,
    ];
    let mut out: Vec<Offer> = all.iter().filter_map(|make| make(context)).collect();
    out.extend(named_it(context));
    out
}

fn offer(id: &'static str, title: &str, change: Change) -> Option<Offer> {
    Some(Offer::new(id, title, REWRITE, change))
}

/// The innermost of these that starts in the line where the selection does.
fn at<'a>(context: &'a Context<'_>, kinds: &[&str]) -> Option<SyntaxNode<'a>> {
    let start = context.range.start as usize;
    let root = context.parse.root();
    let inside = root.named_descendant_for_byte_range(start, start + 1)?;
    let text = context.parse.text();
    let mut around = ancestors(inside).filter(|n| kinds.contains(&n.kind()));
    around.find(|n| !text[n.start_byte().min(start)..start].contains('\n'))
}

/// One level of indentation, as the file has it.
fn step(context: &Context<'_>) -> &'static str {
    let lines = context.parse.text().lines();
    let two = lines
        .filter(|l| l.starts_with("  ") && !l.trim_start().starts_with('*'))
        .any(|l| l.len() > 2 && !l[2..].starts_with(' '));
    if two { "  " } else { "    " }
}

/// The expression as a parameter that the callers give.
fn parameter(context: &Context<'_>) -> Option<Offer> {
    let value = context.selected().filter(|n| is_expression(*n))?;
    if is_reassigned(context, value) || value.kind() == "lambda_literal" {
        return None;
    }
    let mut around = ancestors(value);
    let function = around.find(|n| n.kind() == "function_declaration")?;
    let body = syntax::named_children(function).find(|n| n.kind() == "function_body")?;
    if !TextRange::of(body).contains_range(TextRange::of(value)) {
        return None;
    }
    let suggested = suggested_name(context, value);
    let make = || {
        let name = context.name_or(&suggested)?;
        for part in names(value) {
            if context.local(part).is_some() {
                return Err(
                    "it uses a variable of the function, which callers don't have".to_owned(),
                );
            }
            let member = context.declaration(part).is_some_and(|d| {
                let tree = hir::item_tree(context.db, d.container);
                let item = tree.item(d.item);
                super::is_unqualified(part)
                    && item.parent.is_some()
                    && item.kind != ItemKind::Constructor
            });
            if member {
                return Err("it uses a member of the class, which callers may not have".to_owned());
            }
        }
        if super::syntax_has(value, "this_expression") {
            return Err("it uses `this`".to_owned());
        }
        let ty = context.type_of(value).ok_or("its type isn't known")?;
        let (ty, _) = context.written(&ty);
        let own = syntax::named_children(function)
            .find(|n| is_name(*n))
            .ok_or("the function has no name")?;
        let added = format!("{name}: {ty} = {}", context.text(value));
        let mut change = super::signature::with_parameter(context, own, &added)?;
        let file = context.file();
        let edits = change.edits.iter_mut().find(|(f, _)| *f == file);
        let (_, edits) = edits.ok_or("the function isn't readable")?;
        edits.push(replace(value, name));
        Ok(change)
    };
    let title = "Extract to a parameter";
    let offer = Offer::new("extract.parameter", title, "refactor.extract", make());
    Some(offer.named(&suggested))
}

/// The expression as a property of the class or file.
fn property(context: &Context<'_>) -> Option<Offer> {
    let value = context.selected().filter(|n| is_expression(*n))?;
    let member = ancestors(value).find(|n| {
        n.parent()
            .is_some_and(|p| matches!(p.kind(), "class_body" | "source_file"))
    })?;
    if !matches!(member.kind(), "function_declaration") || is_reassigned(context, value) {
        return None;
    }
    let suggested = suggested_name(context, value);
    let make = || {
        let name = context.name_or(&suggested)?;
        if names(value).any(|n| context.local(n).is_some()) {
            return Err("it uses a variable of the function".to_owned());
        }
        super::extract::needs_only_its_class(context, value)?;
        let indent = context.indent(member.start_byte());
        let code = format!("private val {name} = {}\n\n{indent}", context.text(value));
        let start = super::first_byte(context, member);
        Ok(context.change(vec![insert(start, code), replace(value, name)]))
    };
    let title = "Extract to a property";
    let offer = Offer::new("extract.property", title, "refactor.extract", make());
    Some(offer.named(&suggested))
}

/// `{ return x }` as `= x`.
fn expression_body(context: &Context<'_>) -> Option<Offer> {
    let function = at(context, &["function_declaration", "getter"])?;
    let body = syntax::named_children(function).find(|n| n.kind() == "function_body")?;
    let statements = syntax::named_children(body).find(|n| n.kind() == "statements")?;
    let mut all = syntax::named_children(statements);
    let (only, None) = (all.next()?, all.next()) else {
        return None;
    };
    let value = syntax::named_children(only).next()?;
    let is_return = only.kind() == "jump_expression"
        && context.text(only).starts_with("return")
        && !context.text(only).starts_with("return@");
    if !is_return || syntax::descendants(body).any(|n| n.is_extra()) {
        return None;
    }
    // Only a value may be there, no other `return`.
    if syntax::descendants(value)
        .any(|n| n.kind() == "jump_expression" && context.text(n).starts_with("return"))
    {
        return None;
    }
    let from = context.indent(only.start_byte());
    let to = context.indent(function.start_byte());
    let code = context.text(value);
    let code = reindented(
        code,
        value.start_byte(),
        from,
        to,
        &long_strings(context, value),
    );
    let change = Ok(context.change(vec![replace(body, format!("= {code}"))]));
    offer("body.expression", "Write the body as an expression", change)
}

/// `= x` as `{ return x }`.
fn block_body(context: &Context<'_>) -> Option<Offer> {
    let function = at(context, &["function_declaration", "getter"])?;
    let body = syntax::named_children(function).find(|n| n.kind() == "function_body")?;
    syntax::token(body, "=")?;
    let value = syntax::named_children(body).next()?;
    let make = || {
        let indent = context.indent(function.start_byte());
        let step = step(context);
        let mut edits = Vec::new();
        let mut keyword = "return ";
        let mut head = String::new();
        if function.kind() == "function_declaration" {
            let written = match written_result(function) {
                Some(ty) => context.text(ty).to_owned(),
                None => {
                    let ty = context
                        .type_of(value)
                        .ok_or("the type of its value isn't known")?;
                    let (ty, imports) = context.written(&ty);
                    if ty != "Unit" {
                        head = format!(": {ty} ");
                        edits.extend(context.import_edits(imports));
                    }
                    ty
                }
            };
            if written == "Unit" {
                keyword = "";
            }
        }
        if context.text(value).starts_with("throw") {
            keyword = "";
        }
        let code = context.text(value);
        let from = context.indent(value.start_byte());
        let inner = format!("{indent}{step}");
        let literal = long_strings(context, value);
        let code = reindented(code, value.start_byte(), from, &inner, &literal);
        let text = context.parse.text();
        let start = match head.is_empty() {
            true => body.start_byte(),
            false => text[..body.start_byte()].trim_end().len(),
        };
        edits.push(TextEdit {
            range: TextRange::new(start, body.end_byte()),
            new_text: format!("{head}{{\n{inner}{keyword}{code}\n{indent}}}"),
        });
        Ok(context.change(edits))
    };
    offer("body.block", "Write the body as a block", make())
}

/// A property or function whose type could be written, or is: where the type goes, the type
/// that is there, and the value.
fn typed<'a>(context: &'a Context<'_>) -> Option<(usize, Option<SyntaxNode<'a>>, SyntaxNode<'a>)> {
    let node = at(context, &["function_declaration", "property_declaration"])?;
    if node.kind() == "function_declaration" {
        let body = syntax::named_children(node).find(|n| n.kind() == "function_body")?;
        syntax::token(body, "=")?;
        let list =
            syntax::named_children(node).find(|n| n.kind() == "function_value_parameters")?;
        let value = syntax::named_children(body).next()?;
        return Some((list.end_byte(), written_result(node), value));
    }
    let variable = syntax::named_children(node).find(|n| n.kind() == "variable_declaration")?;
    syntax::token(node, "=")?;
    let value = syntax::next_named_sibling(variable)?;
    let name = syntax::named_children(variable).find(|n| is_name(*n))?;
    let ty = syntax::named_children(variable).find(|n| syntax::ast::kotlin::is_type(*n));
    Some((name.end_byte(), ty, value))
}

fn explicit_type(context: &Context<'_>) -> Option<Offer> {
    let (place, None, value) = typed(context)? else {
        return None;
    };
    let (ty, imports) = context.written(&context.type_of(value)?);
    let mut edits = context.import_edits(imports);
    edits.push(insert(place, format!(": {ty}")));
    let title = format!("Write the type: `{ty}`");
    offer("type.add", &title, Ok(context.change(edits)))
}

fn inferred_type(context: &Context<'_>) -> Option<Offer> {
    let (place, Some(written), value) = typed(context)? else {
        return None;
    };
    let is_strict = hir::compiler_options(context.db, context.source).explicit_api
        != hir::WarningLevel::Disabled;
    let declaration = at(context, &["function_declaration", "property_declaration"])?;
    let is_local = declaration
        .parent()
        .is_some_and(|p| p.kind() == "statements");
    if is_strict
        && !is_local
        && crate::diagnostics::explicit_api::is_public(declaration, context.parse.text())
    {
        return None;
    }
    // Without it the type has to be the same.
    let (ty, _) = context.written(&context.type_of(value)?);
    let plain = |text: &str| text.split_whitespace().collect::<String>();
    if plain(&ty) != plain(context.text(written)) {
        return None;
    }
    let edit = TextEdit {
        range: TextRange::new(place, written.end_byte()),
        new_text: String::new(),
    };
    offer(
        "type.remove",
        "Leave the type to the compiler",
        Ok(context.change(vec![edit])),
    )
}

/// An `if` as its condition and what follows.
struct If<'tree> {
    condition: SyntaxNode<'tree>,
    then: SyntaxNode<'tree>,
    other: Option<SyntaxNode<'tree>>,
}

fn if_of(node: SyntaxNode<'_>) -> Option<If<'_>> {
    let mut parts = syntax::named_children(node);
    let condition = parts.next()?;
    let then = parts
        .next()
        .filter(|n| n.kind() == "control_structure_body")?;
    let other = parts.next();
    // `if (a) ; else b`
    let is_whole = other.is_some() == syntax::has_token(node, "else");
    is_whole.then_some(If {
        condition,
        then,
        other,
    })
}

/// The `if` that an `else` consists of.
fn else_if(body: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let mut parts = syntax::named_children(body);
    match (parts.next(), parts.next()) {
        (Some(only), None) if only.kind() == "if_expression" => {
            (TextRange::of(only) == TextRange::of(body)).then_some(only)
        }
        _ => None,
    }
}

/// `a` and `b` of `a == b`.
fn compared<'tree>(
    context: &Context<'_>,
    condition: SyntaxNode<'tree>,
) -> Option<(SyntaxNode<'tree>, SyntaxNode<'tree>)> {
    if condition.kind() != "equality_expression" || !syntax::has_token(condition, "==") {
        return None;
    }
    let mut parts = syntax::named_children(condition);
    let (a, b) = (parts.next()?, parts.next()?);
    let is_plain = |n: SyntaxNode<'_>| {
        matches!(n.kind(), "simple_identifier" | "navigation_expression")
            && !context.text(n).contains('(')
    };
    is_plain(a).then_some((a, b))
}

fn when(context: &Context<'_>) -> Option<Offer> {
    let mut first = at(context, &["if_expression"])?;
    while let Some(parent) = first
        .parent()
        .filter(|p| p.kind() == "control_structure_body" && else_if(*p).is_some())
        .and_then(|p| p.parent())
        .filter(|p| p.kind() == "if_expression")
    {
        first = parent;
    }
    let mut branches = Vec::new();
    let mut last = None;
    let mut next = Some(first);
    while let Some(node) = next {
        let parts = if_of(node)?;
        branches.push((parts.condition, parts.then));
        next = parts.other.and_then(else_if);
        if next.is_none() {
            last = parts.other;
        }
    }
    let subject = branches
        .iter()
        .map(|(c, _)| compared(context, *c).map(|(a, _)| context.text(a)))
        .collect::<Option<Vec<_>>>()
        .filter(|all| all.len() > 1 && all.iter().all(|s| *s == all[0]))
        .map(|all| all[0].to_owned());
    let indent = context.indent(first.start_byte());
    let inner = format!("{indent}{}", step(context));
    let shown = |body: SyntaxNode<'_>| {
        let from = context.indent(body.start_byte());
        let literal = long_strings(context, body);
        reindented(
            context.text(body),
            body.start_byte(),
            from,
            &inner,
            &literal,
        )
    };
    let mut out = match &subject {
        Some(subject) => format!("when ({subject}) {{\n"),
        None => "when {\n".to_owned(),
    };
    for (condition, body) in &branches {
        let condition = match subject {
            Some(_) => compared(context, *condition).map_or("", |(_, b)| context.text(b)),
            None => context.text(*condition),
        };
        out.push_str(&format!("{inner}{condition} -> {}\n", shown(*body)));
    }
    if let Some(body) = last {
        out.push_str(&format!("{inner}else -> {}\n", shown(body)));
    }
    out.push_str(&format!("{indent}}}"));
    offer(
        "if.when",
        "Write it as a `when`",
        Ok(context.change(vec![replace(first, out)])),
    )
}

fn ifs(context: &Context<'_>) -> Option<Offer> {
    let node = at(context, &["when_expression"])?;
    let subject = syntax::named_children(node).find(|n| n.kind() == "when_subject");
    let subject = match subject {
        None => None,
        Some(s) => {
            let mut parts = syntax::named_children(s);
            let (value, None) = (parts.next()?, parts.next()) else {
                return None;
            };
            // It would be computed for every branch.
            if !matches!(value.kind(), "simple_identifier" | "navigation_expression")
                || super::inline::has_effects(context, value)
            {
                return None;
            }
            Some(context.text(value))
        }
    };
    let entries: Vec<SyntaxNode<'_>> = syntax::children_of_kind(node, "when_entry").collect();
    let indent = context.indent(node.start_byte());
    let mut out = String::new();
    for (i, entry) in entries.iter().enumerate() {
        let conditions: Vec<SyntaxNode<'_>> =
            syntax::children_of_kind(*entry, "when_condition").collect();
        let body = syntax::named_children(*entry).find(|n| n.kind() == "control_structure_body")?;
        let from = context.indent(entry.start_byte());
        let literal = long_strings(context, body);
        let code = reindented(
            context.text(body),
            body.start_byte(),
            from,
            indent,
            &literal,
        );
        let code = match code.starts_with('{') {
            true => code,
            false => {
                let step = step(context);
                format!(
                    "{{\n{indent}{step}{}\n{indent}}}",
                    code.replace('\n', &format!("\n{step}"))
                )
            }
        };
        if conditions.is_empty() {
            if i == 0 || i + 1 != entries.len() {
                return None;
            }
            out.push_str(&format!(" else {code}"));
            continue;
        }
        let several = conditions.len() > 1;
        let written: Vec<String> = conditions
            .iter()
            .map(|c| {
                let text = context.text(*c);
                let is_test = ["is ", "!is ", "in ", "!in "]
                    .iter()
                    .any(|w| text.starts_with(w));
                match subject {
                    Some(subject) if is_test => format!("{subject} {text}"),
                    Some(subject) => format!("{subject} == {text}"),
                    None if several => format!("({text})"),
                    None => text.to_owned(),
                }
            })
            .collect();
        let start = if i == 0 { "if" } else { " else if" };
        out.push_str(&format!("{start} ({}) {code}", written.join(" || ")));
    }
    // One that gives a value has to give one always.
    let is_value = node.parent().is_none_or(|p| p.kind() != "statements");
    let has_else = entries.last().is_some_and(|e| {
        syntax::children_of_kind(*e, "when_condition")
            .next()
            .is_none()
    });
    if entries.is_empty() || (is_value && !has_else) {
        return None;
    }
    offer(
        "when.if",
        "Write it with `if`",
        Ok(context.change(vec![replace(node, out)])),
    )
}

/// The opposite of a condition.
fn negated(context: &Context<'_>, condition: SyntaxNode<'_>) -> String {
    let text = context.text(condition);
    let mut parts = syntax::named_children(condition);
    let (first, second) = (parts.next(), parts.next());
    if let (Some(a), Some(b)) = (first, second) {
        let operator = text
            [a.end_byte() - condition.start_byte()..b.start_byte() - condition.start_byte()]
            .trim();
        let other = match (condition.kind(), operator) {
            ("equality_expression", "==") => "!=",
            ("equality_expression", "!=") => "==",
            ("equality_expression", "===") => "!==",
            ("equality_expression", "!==") => "===",
            ("comparison_expression", "<") if whole_number(context, a, b) => ">=",
            ("comparison_expression", ">") if whole_number(context, a, b) => "<=",
            ("comparison_expression", "<=") if whole_number(context, a, b) => ">",
            ("comparison_expression", ">=") if whole_number(context, a, b) => "<",
            ("check_expression", "is") => "!is",
            ("check_expression", "!is") => "is",
            ("check_expression", "in") => "!in",
            ("check_expression", "!in") => "in",
            _ => "",
        };
        if !other.is_empty() {
            return format!("{} {other} {}", context.text(a), context.text(b));
        }
    }
    match condition.kind() {
        "prefix_expression" if text.starts_with('!') && !text.starts_with("!!") => {
            let rest = text[1..].trim();
            let inner = first.filter(|n| n.kind() == "parenthesized_expression");
            match inner {
                Some(_) => rest[1..rest.len() - 1].to_owned(),
                None => rest.to_owned(),
            }
        }
        "boolean_literal" => if text == "true" { "false" } else { "true" }.to_owned(),
        "simple_identifier"
        | "navigation_expression"
        | "call_expression"
        | "parenthesized_expression" => format!("!{text}"),
        _ => format!("!({text})"),
    }
}

/// `!(a < b)` isn't `a >= b` when one can be `NaN`.
fn whole_number(context: &Context<'_>, a: SyntaxNode<'_>, b: SyntaxNode<'_>) -> bool {
    [a, b].iter().all(|n| {
        let ty = context.type_of(*n).map(|ty| context.written(&ty).0);
        ty.is_some_and(|ty| !matches!(ty.as_str(), "Double" | "Float"))
    })
}

fn inverted(context: &Context<'_>) -> Option<Offer> {
    let node = at(context, &["if_expression"])?;
    let parts = if_of(node)?;
    let other = parts.other?;
    let block = |body: SyntaxNode<'_>| {
        let text = context.text(body);
        // An `if` without `else` would take the `else` that follows.
        match text.starts_with("if") || text.starts_with("when") {
            true => format!("{{ {text} }}"),
            false => text.to_owned(),
        }
    };
    let change = context.change(vec![
        replace(parts.condition, negated(context, parts.condition)),
        replace(parts.then, block(other)),
        replace(other, context.text(parts.then)),
    ]);
    offer("if.invert", "Turn the `if` around", Ok(change))
}

/// `"a" + b` as `"a$b"`.
fn template(context: &Context<'_>) -> Option<Offer> {
    let mut whole = at(context, &["additive_expression"]).or_else(|| {
        context
            .selected()
            .filter(|n| n.kind() == "additive_expression")
    })?;
    while let Some(parent) = whole.parent().filter(|p| p.kind() == "additive_expression") {
        whole = parent;
    }
    let mut parts = Vec::new();
    let mut left = whole;
    while left.kind() == "additive_expression" {
        syntax::token(left, "+")?;
        let mut sides = syntax::named_children(left);
        let (a, b) = (sides.next()?, sides.next()?);
        parts.push(b);
        left = a;
    }
    parts.push(left);
    parts.reverse();
    let is_text = |n: &SyntaxNode<'_>| n.kind() == "string_literal";
    let starts_as_text = is_text(&parts[0])
        || context
            .type_of(parts[0])
            .is_some_and(|ty| context.written(&ty).0 == "String");
    if !starts_as_text || !parts.iter().any(&is_text) {
        return None;
    }
    let mut pieces: Vec<(String, bool)> = Vec::new();
    for part in parts {
        let text = context.text(part);
        if is_text(&part) {
            if text.starts_with("\"\"\"") || !text.starts_with('"') {
                return None;
            }
            pieces.push((text[1..text.len() - 1].to_owned(), false));
        } else {
            let inner = match part.kind() {
                "parenthesized_expression" => text[1..text.len() - 1].trim(),
                _ => text,
            };
            if inner.contains('\n') {
                return None;
            }
            pieces.push((
                inner.to_owned(),
                part.kind() == "simple_identifier" && !text.starts_with('`'),
            ));
            let last = pieces.len() - 1;
            if !pieces[last].1 {
                pieces[last].0 = format!("${{{inner}}}");
            }
        }
    }
    let mut out = String::from("\"");
    for (i, (text, is_name)) in pieces.iter().enumerate() {
        if !is_name {
            out.push_str(text);
            continue;
        }
        let joins = pieces.get(i + 1).is_some_and(|(next, next_is_name)| {
            !next_is_name && next.starts_with(|c: char| c.is_alphanumeric() || c == '_')
        });
        match joins {
            true => out.push_str(&format!("${{{text}}}")),
            false => out.push_str(&format!("${text}")),
        }
    }
    out.push('"');
    offer(
        "string.template",
        "Write it as one text with `$`",
        Ok(context.change(vec![replace(whole, out)])),
    )
}

fn named_arguments(context: &Context<'_>) -> Option<Offer> {
    let call = at(context, &["call_expression"])?;
    let mut parts = syntax::named_children(call);
    let (callee, suffix) = (parts.next()?, parts.last()?);
    let name = match callee.kind() {
        "navigation_expression" => {
            let last = syntax::named_children(callee).last()?;
            syntax::named_children(last).last()?
        }
        _ => callee,
    };
    let list = syntax::named_children(suffix).find(|n| n.kind() == "value_arguments")?;
    let declaration = context.declaration(name)?;
    if hir::is_java(context.db, declaration) {
        return None;
    }
    let tree = hir::item_tree(context.db, declaration.container);
    let parameters = match &tree.item(declaration.item).signature {
        hir::Signature::Function { parameters, .. } => parameters,
        hir::Signature::Class {
            primary_constructor: Some(parameters),
            ..
        } => parameters,
        _ => return None,
    };
    let mut edits = Vec::new();
    for (i, argument) in syntax::children_of_kind(list, "value_argument").enumerate() {
        if syntax::has_token(argument, "=") {
            continue;
        }
        let parameter = parameters.get(i).filter(|p| !p.vararg)?;
        let name = syntax::names::escaped_path(parameter.name.as_str());
        edits.push(insert(argument.start_byte(), format!("{name} = ")));
    }
    if edits.is_empty() {
        return None;
    }
    offer(
        "arguments.named",
        "Name the arguments",
        Ok(context.change(edits)),
    )
}

/// `it` with a name of its own.
fn named_it(context: &Context<'_>) -> Option<Offer> {
    let has_own = |n: SyntaxNode<'_>| {
        syntax::named_children(n).any(|c| c.kind() == "lambda_parameters")
            || syntax::has_token(n, "->")
    };
    let start = context.range.start as usize;
    let root = context.parse.root();
    let inside = root.named_descendant_for_byte_range(start, start + 1)?;
    let lambda = ancestors(inside).find(|n| n.kind() == "lambda_literal")?;
    if has_own(lambda) {
        return None;
    }
    let uses: Vec<SyntaxNode<'_>> = names(lambda)
        .filter(|n| context.text(*n) == "it")
        .filter(|n| {
            let mut around = ancestors(*n).filter(|a| a.kind() == "lambda_literal");
            // An inner lambda without parameters could have an `it` or not.
            context.local(*n).is_some_and(|(_, local)| {
                let range = local.name_range;
                let inner = around.next();
                inner == Some(lambda)
                    || (range.start as usize) < lambda.start_byte() + 1
                        && range.start as usize >= lambda.start_byte()
            })
        })
        .collect();
    if uses.is_empty() {
        return None;
    }
    let make = || {
        let name = context.name_or("item")?;
        let mut edits = vec![insert(lambda.start_byte() + 1, format!(" {name} ->"))];
        for n in &uses {
            let code = match n.kind() {
                "interpolated_identifier" => {
                    let rest = &context.parse.text()[n.end_byte()..];
                    match rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                        true => return Err("`it` in a text isn't readable".to_owned()),
                        false => name.clone(),
                    }
                }
                _ => name.clone(),
            };
            edits.push(replace(*n, code));
        }
        Ok(context.change(edits))
    };
    let offer = Offer::new("lambda.name", "Give `it` a name", REWRITE, make());
    Some(offer.named("item"))
}
