//! Statements: values that go nowhere, loops, `try`.

use hir::Ty;
use syntax::{SyntaxNode, TextRange, named_children};

use super::{
    Check, Context, Node, arguments, body_around, child, is_comment, name_of, operands,
    receiver_of, runs_with, without_parentheses,
};

pub(super) fn check<'a>(context: &mut Context<'a>, node: Node<'a>) {
    match node.kind() {
        "statements" => {
            for statement in named_children(node).filter(|child| !is_comment(*child)) {
                unused_value(context, statement);
            }
        }
        "control_structure_body" => {
            let only = named_children(node).find(|child| !is_comment(*child));
            if let Some(only) = only.filter(|only| only.kind() != "statements") {
                unused_value(context, only);
            }
        }
        "for_statement" => for_loop(context, node),
        "if_expression" => conditions(context, node),
        "finally_block" => finally(context, node),
        "catch_block" => rethrow(context, node),
        _ => {}
    }
}

/// Whether the value of a statement, or of a branch, goes somewhere.
fn is_used(statement: Node<'_>) -> bool {
    let Some(parent) = statement.parent() else {
        return true;
    };
    match parent.kind() {
        "statements" => {
            let mut after = syntax::next_named_sibling(statement);
            while let Some(next) = after.filter(|next| is_comment(*next)) {
                after = syntax::next_named_sibling(next);
            }
            if after.is_some() {
                return false;
            }
            let Some(block) = parent.parent() else {
                return true;
            };
            match block.kind() {
                "control_structure_body" => branch_is_used(block),
                "function_body"
                | "anonymous_initializer"
                | "secondary_constructor"
                | "finally_block" => false,
                "try_expression" => is_used(block),
                "catch_block" => block.parent().is_none_or(is_used),
                _ => true,
            }
        }
        "control_structure_body" => branch_is_used(parent),
        _ => true,
    }
}

fn branch_is_used(body: Node<'_>) -> bool {
    let Some(parent) = body.parent() else {
        return true;
    };
    match parent.kind() {
        "for_statement" | "while_statement" | "do_while_statement" => false,
        // Without `else` it has no value.
        "if_expression" => syntax::has_token(parent, "else") && is_used(parent),
        "when_entry" => parent.parent().is_none_or(is_used),
        _ => true,
    }
}

fn unused_value<'a>(context: &mut Context<'a>, statement: Node<'a>) {
    let does_nothing = match statement.kind() {
        "simple_identifier" => {
            let is_value = context.meaning(statement).is_some_and(|name| {
                matches!(name.reference, hir::Reference::Local(_)) && !name.ty.is_unknown()
            });
            // Not what `break` and the like look like while they are typed.
            is_value
        }
        "integer_literal"
        | "long_literal"
        | "real_literal"
        | "boolean_literal"
        | "character_literal"
        | "null_literal"
        | "equality_expression" => context.is_plain(statement),
        "string_literal" => context.string(statement).is_some(),
        "comparison_expression" | "conjunction_expression" | "disjunction_expression" => {
            context.is_plain(statement)
        }
        "additive_expression" | "multiplicative_expression" => {
            operands(statement).is_some_and(|(left, right)| {
                is_basic(context, left)
                    && is_basic(context, right)
                    && context.is_plain(left)
                    && context.is_plain(right)
            })
        }
        "lambda_literal" => {
            if !is_used(statement) {
                context.report(
                    Check::UnusedExpression,
                    statement,
                    "This lambda is never called; for a block write `run { }`",
                );
            }
            return;
        }
        "prefix_expression" => {
            let text = context.text(statement);
            let sign = text.chars().next().filter(|sign| "+-".contains(*sign));
            let operand = named_children(statement).last();
            let is_sign = sign.is_some_and(|sign| text[1..].chars().next() != Some(sign))
                && operand.is_some_and(|operand| {
                    // `+"text"` is an operator of somebody's.
                    let class = context.class_of(operand);
                    is_basic(context, operand) && class.as_deref() != Some("kotlin.String")
                });
            if is_sign && !is_used(statement) {
                context.report(
                    Check::UnusedExpression,
                    statement,
                    "This line stands alone: an expression only goes on when the line before ends with the operator",
                );
            }
            return;
        }
        "call_expression" => {
            unused_call(context, statement);
            return;
        }
        _ => false,
    };
    if does_nothing && !is_used(statement) {
        let message = match statement.kind() {
            "equality_expression" if syntax::has_token(statement, "==") => {
                "The result of this comparison is not used; an assignment is written with one `=`"
            }
            _ => "This expression does nothing: its value is not used",
        };
        context.report(Check::UnusedExpression, statement, message);
    }
}

/// A number or a text.
fn is_basic(context: &Context<'_>, expression: Node<'_>) -> bool {
    context.type_of(expression).is_some_and(|ty| {
        let class = context.class_name(&ty);
        class.is_some_and(|class| {
            matches!(
                &*class,
                "kotlin.Int" | "kotlin.Long" | "kotlin.Double" | "kotlin.Float" | "kotlin.String"
            )
        })
    })
}

/// Functions of collections that give another one and leave theirs alone.
const OF_COLLECTIONS: &[&str] = &[
    "sorted",
    "sortedBy",
    "sortedDescending",
    "sortedByDescending",
    "sortedWith",
    "reversed",
    "asReversed",
    "distinct",
    "distinctBy",
    "toList",
    "toSet",
    "toMutableList",
    "toMutableSet",
    "toMap",
    "toMutableMap",
    "take",
    "takeLast",
    "drop",
    "dropLast",
    "plus",
    "minus",
    "filter",
    "filterNot",
    "filterNotNull",
    "intersect",
    "union",
    "subtract",
    "zip",
    "chunked",
    "windowed",
    "shuffled",
    "joinToString",
    "flatten",
    "indexOf",
    "lastIndexOf",
    "isEmpty",
    "isNotEmpty",
    "isNullOrEmpty",
    "contains",
    "containsAll",
];
const OF_TEXTS: &[&str] = &[
    "trim",
    "trimEnd",
    "trimStart",
    "trimIndent",
    "trimMargin",
    "prependIndent",
    "replaceIndent",
    "substring",
    "substringBefore",
    "substringAfter",
    "substringBeforeLast",
    "substringAfterLast",
    "uppercase",
    "lowercase",
    "toUpperCase",
    "toLowerCase",
    "capitalize",
    "decapitalize",
    "padStart",
    "padEnd",
    "removePrefix",
    "removeSuffix",
    "removeSurrounding",
    "removeRange",
    "replaceFirst",
    "replaceRange",
    "reversed",
    "repeat",
    "lines",
    "split",
    "startsWith",
    "endsWith",
    "contains",
    "isBlank",
    "isNotBlank",
    "isEmpty",
    "isNotEmpty",
    "isNullOrBlank",
    "isNullOrEmpty",
    "take",
    "takeLast",
    "drop",
    "dropLast",
    "indexOf",
    "commonPrefixWith",
    "commonSuffixWith",
];

fn unused_call<'a>(context: &mut Context<'a>, call: Node<'a>) {
    let Some(name) = name_of(call) else {
        return;
    };
    let Some(called) = context.called(call) else {
        return;
    };
    if is_used(call) {
        return;
    }
    let written = context.text(name);
    let of = |package: &str, names: &[&str]| {
        called
            .strip_prefix(package)
            .is_some_and(|name| names.contains(&name))
    };
    // Reading a collection of somebody else's may ask a database.
    let is_plain = receiver_of(call)
        .and_then(|receiver| context.class_of(receiver))
        .is_some_and(|class| {
            let packages = ["kotlin.", "java.util."];
            packages.iter().any(|package| class.starts_with(package))
                && class != "kotlin.collections.Iterable"
        });
    if !is_plain && called.starts_with("kotlin.collections.") {
        return;
    }
    if of("kotlin.collections.", OF_COLLECTIONS) || of("kotlin.text.", OF_TEXTS) {
        let instead = match written {
            "sorted" | "sortedBy" | "sortedDescending" | "sortedByDescending" | "sortedWith" => {
                format!(
                    "; `{}` sorts the list itself",
                    written.replacen("ed", "", 1)
                )
            }
            "shuffled" => "; `shuffle` changes the list itself".to_owned(),
            "reversed" if called.starts_with("kotlin.collections") => {
                "; `reverse` changes the list itself".to_owned()
            }
            _ => String::new(),
        };
        let message =
            format!("The result of `{written}` is not used, and nothing is changed{instead}");
        return context.report(Check::IgnoredResult, name, message);
    }
    let ty = context.type_of(call);
    let class = ty.as_ref().and_then(|ty| context.class_name(ty));
    match class.as_deref() {
        Some("kotlin.sequences.Sequence") if called.starts_with("kotlin.") => {
            let message = format!("`{written}` does nothing until something reads the sequence");
            return context.report(Check::IgnoredResult, name, message);
        }
        Some("kotlinx.coroutines.flow.Flow") if called.starts_with("kotlinx.coroutines.flow.") => {
            let message = format!("`{written}` does nothing until something collects the flow");
            return context.report(Check::IgnoredResult, name, message);
        }
        Some("kotlinx.coroutines.Deferred") if called == "kotlinx.coroutines.async" => {
            return context.report(
                Check::DeferredResultUnused,
                name,
                "Nobody awaits this `async`: its result and its exception are lost; `launch` is for work without a result",
            );
        }
        _ => {}
    }
    if let Some(ty) = &ty {
        let creates = written.starts_with(|c: char| c.is_uppercase())
            && receiver_of(call).is_none()
            && context.is_a(ty, &["kotlin.Throwable", "java.lang.Throwable"]);
        if creates {
            let message = format!("This `{written}` is created but never thrown");
            return context.report(Check::ThrowableNotThrown, name, message);
        }
    }
    if written == "copy" && is_copy_of_data_class(context, call) {
        return context.report(
            Check::IgnoredResult,
            name,
            "The result of `copy` is not used, and the object stays as it is",
        );
    }
    // `fun close() = { … }` gives the block instead of running it.
    let gives_lambda = context
        .meaning(call)
        .is_some_and(|meaning| matches!(meaning.ty, Ty::Function(_)));
    if gives_lambda && is_function_of_lambda(context, call) {
        let message = format!(
            "`{written}()` gives a lambda, which is not called here: its declaration has a `=` before the `{{`"
        );
        context.report(Check::UnusedExpression, name, message);
    }
}

fn is_copy_of_data_class(context: &Context<'_>, call: Node<'_>) -> bool {
    let Some(ty) = receiver_of(call).and_then(|receiver| context.type_of(receiver)) else {
        return false;
    };
    let Some(class) = ty.class() else {
        return false;
    };
    let is_data = hir::item_tree(context.db, class.class.container)
        .item(class.class.item)
        .modifiers
        .contains(hir::Modifiers::DATA);
    // The compiler writes this one, so that it has no place but the class.
    is_data && context.declaration(call) == Some(class.class)
}

/// Whether the function that is called is one of this file written
/// `fun f() = { … }`.
fn is_function_of_lambda(context: &Context<'_>, call: Node<'_>) -> bool {
    let Some(declaration) = context.declaration(call) else {
        return false;
    };
    let hir::ItemContainer::File(file) = declaration.container else {
        return false;
    };
    if file != context.file {
        return false;
    }
    let ranges = hir::file_item_source_map(context.db, file).ranges(declaration.item);
    let function = context
        .parse
        .root()
        .named_descendant_for_byte_range(
            ranges.name_range.start as usize,
            ranges.name_range.end as usize,
        )
        .and_then(|name| name.parent())
        .filter(|function| function.kind() == "function_declaration");
    function
        .and_then(|function| child(function, "function_body"))
        .is_some_and(|body| {
            let lambda = child(body, "lambda_literal");
            lambda.is_some_and(|lambda| child(lambda, "lambda_parameters").is_none())
        })
}

/// Whether the loop is left once `node` has run.
fn leaves_after(node: Node<'_>, the_loop: Node<'_>) -> bool {
    let mut at = node;
    while at.id() != the_loop.id() {
        if matches!(at.kind(), "jump_expression" | "elvis_expression") {
            return true;
        }
        let mut next = syntax::next_named_sibling(at);
        while let Some(sibling) = next {
            let is_branch = matches!(sibling.kind(), "control_structure_body" | "when_entry");
            if !is_branch
                && runs_with(sibling)
                    .iter()
                    .any(|one| one.kind() == "jump_expression")
            {
                return true;
            }
            next = syntax::next_named_sibling(sibling);
        }
        let Some(parent) = at.parent() else {
            return true;
        };
        at = parent;
    }
    false
}

/// What can't be changed while a loop goes through it.
const CHANGEABLE: &[&str] = &[
    "kotlin.collections.MutableList",
    "kotlin.collections.MutableSet",
    "kotlin.collections.MutableCollection",
    "kotlin.collections.MutableMap",
    "java.util.ArrayList",
    "java.util.LinkedList",
    "java.util.HashSet",
    "java.util.LinkedHashSet",
    "java.util.TreeSet",
    "java.util.HashMap",
    "java.util.LinkedHashMap",
    "java.util.TreeMap",
];
const CHANGES: &[&str] = &[
    "add",
    "addAll",
    "remove",
    "removeAt",
    "removeAll",
    "removeIf",
    "retainAll",
    "removeFirst",
    "removeLast",
    "clear",
];

struct Loop<'a> {
    variable: &'a str,
    over: SyntaxNode<'a>,
    body: SyntaxNode<'a>,
}

fn for_loop<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let mut parts =
        named_children(node).filter(|child| !is_comment(*child) && child.kind() != "annotation");
    let (Some(variable), Some(over), Some(body)) = (parts.next(), parts.next(), parts.next())
    else {
        return;
    };
    if body.kind() != "control_structure_body" {
        return;
    }
    let one = Loop {
        variable: child(variable, "simple_identifier").map_or("", |name| context.text(name)),
        over: without_parentheses(over),
        body,
    };
    range(context, &one);
    changed_while_iterated(context, node, &one);
    removed_by_index(context, node, &one);
}

/// `xs` of `xs.size`, `xs.lastIndex`, `xs.length` and `xs.size - 1`; and what
/// is taken off.
fn size<'a>(context: &Context<'a>, node: Node<'a>) -> Option<(String, bool)> {
    let node = without_parentheses(node);
    match node.kind() {
        "navigation_expression" => {
            let of = receiver_of(node)?;
            let is_last = match context.text(name_of(node)?) {
                "size" | "length" => false,
                "lastIndex" => true,
                _ => return None,
            };
            context
                .is_plain(of)
                .then(|| (context.squeezed(of), is_last))
        }
        "additive_expression" if syntax::has_token(node, "-") => {
            let (left, right) = operands(node)?;
            let (of, is_last) = size(context, left)?;
            (!is_last && context.integer(right) == Some(1)).then_some((of, true))
        }
        _ => None,
    }
}

/// `xs` of a loop over all its places, first to last.
fn all_places<'a>(context: &Context<'a>, over: Node<'a>) -> Option<String> {
    match over.kind() {
        "navigation_expression" if context.text(name_of(over)?) == "indices" => {
            let of = receiver_of(over)?;
            context.is_plain(of).then(|| context.squeezed(of))
        }
        "range_expression" => {
            let (first, last) = operands(over)?;
            let (of, is_last) = size(context, last)?;
            let ends_before = syntax::has_token(over, "..<");
            (context.integer(first) == Some(0) && is_last != ends_before).then_some(of)
        }
        "infix_expression" => {
            let parts: Vec<_> = named_children(over).collect();
            let [first, word, last] = parts[..] else {
                return None;
            };
            let (of, is_last) = size(context, last)?;
            let is_all = context.text(word) == "until" && !is_last;
            (context.integer(first) == Some(0) && is_all).then_some(of)
        }
        _ => None,
    }
}

fn range<'a>(context: &mut Context<'a>, one: &Loop<'a>) {
    // `10..0 step 2` too.
    let over = match one.over.kind() {
        "infix_expression" => named_children(one.over).next().unwrap_or(one.over),
        _ => one.over,
    };
    if over.kind() != "range_expression" || syntax::has_token(over, "..<") {
        return;
    }
    let Some((first, last)) = operands(over) else {
        return;
    };
    let (low, high) = (context.integer(first), context.integer(last));
    let counts_down = match (low, high) {
        (Some(low), Some(high)) => low > high,
        (None, Some(0 | 1)) => size(context, first).is_some(),
        _ => false,
    };
    if counts_down {
        let message = format!(
            "This range is empty: `..` only counts up; write `{} downTo {}`",
            context.text(first),
            context.text(last)
        );
        return context.report(Check::EmptyRange, over, message);
    }
    if low != Some(0) || one.variable.is_empty() || over.id() != one.over.id() {
        return;
    }
    let Some((of, false)) = size(context, last) else {
        return;
    };
    let mut parts = runs_with(one.body).into_iter();
    let reads = parts.any(|part| {
        part.kind() == "indexing_expression"
            && named_children(part)
                .next()
                .is_some_and(|value| context.squeezed(value) == of)
            && child(part, "indexing_suffix")
                .is_some_and(|index| context.squeezed(index) == format!("[{}]", one.variable))
    });
    let body = context.squeezed(one.body);
    let asks_again = [
        "size",
        "length",
        "lastIndex",
        "break",
        "return",
        "try",
        "if(",
    ]
    .iter()
    .any(|word| body.contains(word));
    if reads && !asks_again && !is_map(context, last) {
        let message = format!(
            "The last round reads `{of}[{}]` behind the end: write `0 until {}`, or `{of}.indices`",
            context.squeezed(last),
            context.text(last)
        );
        context.report(Check::IndexOutOfBounds, last, message);
    }
}

/// Whether `xs` of `xs.size` is anything but a list, an array or a text.
fn is_map(context: &Context<'_>, size: Node<'_>) -> bool {
    let of = receiver_of(size).and_then(|of| context.type_of(of));
    of.is_none_or(|of| {
        let is_array = context
            .class_name(&of)
            .is_some_and(|name| super::values::is_array(&name));
        let kinds = [
            "kotlin.collections.List",
            "java.util.List",
            "kotlin.CharSequence",
        ];
        !is_array && !context.is_a(&of, &kinds)
    })
}

fn changed_while_iterated<'a>(context: &mut Context<'a>, node: Node<'a>, one: &Loop<'a>) {
    // `map.keys` and `map.entries` are the map itself.
    let of_map = matches!(
        name_of(one.over).map(|name| context.text(name)),
        Some("keys" | "values" | "entries")
    );
    let of = match of_map {
        true => receiver_of(one.over),
        false => Some(one.over),
    };
    let Some(of) = of.filter(|of| {
        matches!(of.kind(), "simple_identifier" | "navigation_expression") && context.is_plain(*of)
    }) else {
        return;
    };
    if !context
        .class_of(of)
        .is_some_and(|name| CHANGEABLE.contains(&&*name))
    {
        return;
    }
    if context
        .words
        .keys()
        .any(|word| word.contains("CopyOnWrite") || word.contains("Concurrent"))
    {
        return;
    }
    let name = context.squeezed(of);
    for call in runs_with(one.body) {
        if call.kind() != "call_expression" {
            continue;
        }
        let is_own = receiver_of(call).is_some_and(|receiver| context.squeezed(receiver) == name);
        let Some(changed) = name_of(call).filter(|_| is_own) else {
            continue;
        };
        if !CHANGES.contains(&context.text(changed)) || leaves_after(call, node) {
            continue;
        }
        let message = format!(
            "`{name}` is changed while the loop goes through it: the next round throws a `ConcurrentModificationException`; use `removeAll {{ }}`, an iterator or a copy"
        );
        context.report(Check::ModifiedWhileIterated, changed, message);
    }
}

fn removed_by_index<'a>(context: &mut Context<'a>, node: Node<'a>, one: &Loop<'a>) {
    let Some(of) = all_places(context, one.over).filter(|_| !one.variable.is_empty()) else {
        return;
    };
    for call in runs_with(one.body) {
        if call.kind() != "call_expression" {
            continue;
        }
        let is_own = receiver_of(call).is_some_and(|receiver| context.squeezed(receiver) == of);
        let Some(name) = name_of(call).filter(|name| is_own && context.text(*name) == "removeAt")
        else {
            continue;
        };
        let by_index = arguments(call)
            .is_some_and(|given| given.len() == 1 && context.text(given[0]) == one.variable);
        if by_index && !leaves_after(call, node) {
            let message = format!(
                "After `removeAt({0})` the next element moves to `{0}` and is skipped, and the last round is behind the end; count down or use `removeAll {{ }}`",
                one.variable
            );
            context.report(Check::RemoveInLoop, name, message);
        }
    }
}

/// `if (a) … else if (a) …`.
fn conditions<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let is_first = node
        .parent()
        .and_then(|body| body.parent())
        .is_none_or(|outer| outer.kind() != "if_expression");
    if !is_first {
        return;
    }
    let mut seen: Vec<String> = Vec::new();
    let mut next = Some(node);
    while let Some(one) = next {
        let mut parts = named_children(one).filter(|child| !is_comment(*child));
        let Some(condition) = parts.next() else {
            return;
        };
        if context.is_plain(condition) {
            let shown = context.squeezed(condition);
            if seen.contains(&shown) {
                context.report(
                    Check::DuplicateCondition,
                    condition,
                    "An `if` before this one asks for the same: this branch never runs",
                );
            }
            seen.push(shown);
        } else if runs_with(condition).iter().any(|part| {
            matches!(
                part.kind(),
                "call_expression" | "postfix_expression" | "prefix_expression"
            )
        }) {
            // A call may change what the ones before asked for.
            seen.clear();
        }
        next = match syntax::has_token(one, "else") {
            true => parts
                .last()
                .filter(|body| body.kind() == "control_structure_body")
                .and_then(|body| child(body, "if_expression")),
            false => None,
        };
    }
}

fn finally<'a>(context: &mut Context<'a>, node: Node<'a>) {
    for jump in runs_with(node) {
        if jump.kind() != "jump_expression" {
            continue;
        }
        let text = context.text(jump);
        // One that a `try` inside catches is no matter.
        let is_inside = std::iter::successors(jump.parent(), |one| one.parent())
            .take_while(|one| one.id() != node.id())
            .any(|one| one.kind() == "try_expression");
        let word = match text {
            _ if is_inside => continue,
            _ if text.starts_with("return") => "return",
            _ if text.starts_with("throw") => "throw",
            _ => continue,
        };
        let message =
            format!("`{word}` in `finally` drops the exception or the result of the `try`");
        context.report(Check::AbruptFinally, jump, message);
    }
}

/// `catch (e: X) { throw e }`.
fn rethrow<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let Some(name) = child(node, "simple_identifier") else {
        return;
    };
    let mut statements = child(node, "statements")
        .into_iter()
        .flat_map(|block| named_children(block));
    let only = statements.next().filter(|_| statements.next().is_none());
    let throws_it = only.is_some_and(|only| {
        only.kind() == "jump_expression"
            && context.squeezed(only) == format!("throw{}", context.text(name))
    });
    // It keeps the exception from the ones below.
    let is_last = syntax::next_named_sibling(node).is_none_or(|next| next.kind() != "catch_block");
    if throws_it && is_last {
        context.report_at(
            Check::CatchRethrows,
            TextRange::new(node.start_byte(), node.start_byte() + "catch".len()),
            "This `catch` only throws the exception again: it can go",
            Vec::new(),
        );
    }
}

/// The `suspend` function whose code this is, without a lambda in between.
pub(super) fn suspend_function_around<'a>(
    context: &Context<'a>,
    node: Node<'a>,
) -> Option<Node<'a>> {
    let body = body_around(node)?;
    let is_suspend =
        body.kind() == "function_declaration" && context.has_modifier(body, &["suspend"]);
    is_suspend.then_some(body)
}
