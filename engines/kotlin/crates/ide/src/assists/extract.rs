//! semadex: a new variable, constant or function from the selected code.

use hir::{ItemKind, ItemLocation, Local, LocalId, LocalKind, Modifiers, Signature, Ty};
use syntax::{SyntaxNode, TextRange};

use super::{
    Change, Context, Offer, ancestors, insert, is_expression, is_reassigned, is_unqualified,
    long_strings, names, reindented, replace, suggested_name, unique,
};
use crate::diagnostics::TextEdit;

const KIND: &str = "refactor.extract";

pub(super) fn variable(context: &Context<'_>) -> Option<Offer> {
    let expression = context.selected().filter(|node| is_expression(*node))?;
    if is_reassigned(context, expression) {
        return None;
    }
    let name = suggested_name(context, expression);
    let change = declare_before(context, expression, &name);
    Some(Offer::new("extract.variable", "Extract to a variable", KIND, change).named(&name))
}

fn declare_before(context: &Context<'_>, expression: SyntaxNode<'_>, name: &str) -> Change {
    let name = context.name_or(name)?;
    let code = context.text(expression);
    let mut child = expression;
    let place = loop {
        let parent = child.parent().ok_or("it isn't in a function")?;
        let position = syntax::named_children(parent).position(|c| c == child);
        match parent.kind() {
            "statements" => break child,
            // A body without braces.
            "control_structure_body" | "function_body" => break child,
            "conjunction_expression" | "disjunction_expression" | "elvis_expression"
                if position != Some(0) =>
            {
                return Err("it is only evaluated when what is before it says so".to_owned());
            }
            "while_statement" | "do_while_statement" => {
                return Err("the condition of a loop is evaluated again each time".to_owned());
            }
            "when_entry" | "when_condition" => {
                return Err("a condition of `when` is only evaluated after those before".to_owned());
            }
            "class_body"
            | "source_file"
            | "enum_class_body"
            | "class_parameter"
            | "function_value_parameters"
            | "delegation_specifier" => {
                return Err("only code in a body can use a variable".to_owned());
            }
            _ => child = parent,
        }
    };
    let indent = context.indent(place.start_byte());
    let parent = place.parent().ok_or("it isn't in a function")?;
    if parent.kind() == "statements" {
        if place == expression {
            // The whole statement: it only gets a name.
            return Ok(context.change(vec![insert(place.start_byte(), format!("val {name} = "))]));
        }
        let declared = format!("val {name} = {code}\n{indent}");
        return Ok(context.change(vec![
            insert(place.start_byte(), declared),
            replace(expression, name),
        ]));
    }
    let inner = format!("{indent}    ");
    let mut edits = Vec::new();
    let (open, close) = if parent.kind() == "function_body" {
        // `fun f() = a + b` becomes a body with a `return`.
        let equals = syntax::token(parent, "=").ok_or("it isn't in a function")?;
        let function = parent.parent().ok_or("it isn't in a function")?;
        if written_result(function).is_none() && function.kind() == "function_declaration" {
            let ty = context
                .type_of(place)
                .ok_or("the type of the result isn't known")?;
            let (ty, imports) = context.written(&ty);
            edits.extend(context.import_edits(imports));
            let before = &context.parse.text()[..equals.start_byte()];
            let start = before.trim_end().len();
            let range = TextRange::new(start, equals.start_byte());
            let new_text = format!(": {ty} ");
            edits.push(TextEdit { range, new_text });
        }
        let range = TextRange::new(equals.start_byte(), place.start_byte());
        let new_text = format!("{{\n{inner}val {name} = {code}\n{inner}return ");
        (TextEdit { range, new_text }, format!("\n{indent}}}"))
    } else {
        let start = insert(
            place.start_byte(),
            format!("{{\n{inner}val {name} = {code}\n{inner}"),
        );
        (start, format!("\n{indent}}}"))
    };
    edits.push(open);
    edits.push(replace(expression, name));
    edits.push(insert(place.end_byte(), close));
    Ok(context.change(joined(edits)))
}

/// Edits that start at the same place as one.
fn joined(edits: Vec<TextEdit>) -> Vec<TextEdit> {
    let mut out: Vec<TextEdit> = Vec::new();
    for edit in edits {
        match out.last_mut() {
            Some(last) if last.range.end == edit.range.start && !last.new_text.is_empty() => {
                last.range.end = edit.range.end;
                last.new_text.push_str(&edit.new_text);
            }
            _ => out.push(edit),
        }
    }
    out
}

/// The type that a function says it returns.
pub(crate) fn written_result(function: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let parameters = syntax::named_children(function)
        .find(|child| child.kind() == "function_value_parameters")?;
    let next = syntax::next_named_sibling(parameters)?;
    syntax::ast::kotlin::is_type(next).then_some(next)
}

pub(super) fn constant(context: &Context<'_>) -> Option<Offer> {
    let value = context.selected().filter(|node| is_constant(*node))?;
    let code = context.text(value);
    let word: String = code
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("_")
        .to_uppercase();
    let suggested = match word.starts_with(|c: char| c.is_ascii_alphabetic()) && word.len() <= 32 {
        true => word,
        false => "VALUE".to_owned(),
    };
    let root = context.parse.root();
    let taken: Vec<&str> = names(root).map(|n| context.text(n)).collect();
    let suggested = unique(&suggested, |name| taken.contains(&name));
    let same: Vec<SyntaxNode<'_>> = syntax::descendants(root)
        .filter(|n| n.kind() == value.kind() && context.text(*n) == code)
        .collect();
    let title = match same.len() {
        1 => "Extract to a constant".to_owned(),
        n => format!("Extract to a constant, at all {n} places"),
    };
    let change = context.name_or(&suggested).and_then(|name| {
        let mut place = syntax::named_children(root).filter(|n| {
            let kind = n.kind();
            kind.ends_with("_declaration") || kind == "type_alias" || kind == "statements"
        });
        let place = place.next().ok_or("there is no declaration in the file")?;
        // Comments and annotations belong to the declaration below them.
        let mut start = place;
        while let Some(before) = start
            .prev_sibling()
            .filter(|n| n.kind().ends_with("_comment"))
        {
            start = before;
        }
        let first = start.start_byte();
        let mut edits = vec![insert(
            first,
            format!("private const val {name} = {code}\n\n"),
        )];
        edits.extend(same.iter().map(|node| replace(*node, name.clone())));
        Ok(context.change(edits))
    });
    Some(Offer::new("extract.constant", &title, KIND, change).named(&suggested))
}

/// Whether the compiler can compute it, so `const val` may hold it.
fn is_constant(node: SyntaxNode<'_>) -> bool {
    let part = |node: SyntaxNode<'_>| match node.kind() {
        "string_literal" => !syntax::named_children(node).any(|n| n.kind().starts_with("interpol")),
        kind => {
            (kind.ends_with("_literal")
                && !matches!(kind, "null_literal" | "object_literal" | "lambda_literal")
                && kind != "collection_literal")
                || matches!(kind, "string_content" | "character_escape_seq")
                || matches!(kind, "additive_expression" | "multiplicative_expression")
                || matches!(kind, "parenthesized_expression" | "prefix_expression")
        }
    };
    // The part of a string is no value.
    is_expression(node) && syntax::descendants(node).all(part)
}

/// The selected code as something that can be a function.
struct Piece<'tree> {
    nodes: Vec<SyntaxNode<'tree>>,
    /// What is evaluated last, when it gives the value of all of it.
    value: Option<SyntaxNode<'tree>>,
}

pub(super) fn function(context: &Context<'_>) -> Option<Offer> {
    let piece = piece(context)?;
    let root = context.parse.root();
    let taken: Vec<&str> = names(root).map(|n| context.text(n)).collect();
    let suggested = unique("extracted", |name| taken.contains(&name));
    let change = extract_function(context, &piece, &suggested);
    Some(Offer::new("extract.function", "Extract to a function", KIND, change).named(&suggested))
}

fn piece<'a>(context: &'a Context<'_>) -> Option<Piece<'a>> {
    if let Some(node) = context.selected() {
        let is_statement = node.parent().is_some_and(|p| p.kind() == "statements");
        let has_blocks = matches!(
            node.kind(),
            "if_expression" | "when_expression" | "try_expression"
        );
        if is_expression(node) && (!is_statement || !has_blocks || is_used(node)) {
            let simple = matches!(node.kind(), "simple_identifier" | "lambda_literal");
            let literal = node.kind().ends_with("_literal");
            let nodes = vec![node];
            let value = Some(node);
            return (!simple && !literal).then_some(Piece { nodes, value });
        }
    }
    let (start, end) = (context.range.start as usize, context.range.end as usize);
    let inside = context
        .parse
        .root()
        .named_descendant_for_byte_range(start, end)?;
    let block = ancestors(inside).find(|n| n.kind() == "statements")?;
    let nodes: Vec<SyntaxNode<'_>> = syntax::named_children(block)
        .filter(|n| start <= n.start_byte() && n.end_byte() <= end)
        .collect();
    let (first, last) = (nodes.first()?, *nodes.last()?);
    if first.start_byte() != start || last.end_byte() != end {
        return None;
    }
    let value = Some(last).filter(|last| is_expression(*last) && is_used(*last));
    Some(Piece { nodes, value })
}

/// Whether something takes the value of a statement: it ends a lambda, or a branch that is a value.
fn is_used(statement: SyntaxNode<'_>) -> bool {
    let Some(parent) = statement.parent() else {
        return false;
    };
    if parent.kind() == "statements" {
        if syntax::named_children(parent).last() != Some(statement) {
            return false;
        }
        return parent.parent().is_some_and(|block| match block.kind() {
            "lambda_literal" => true,
            "control_structure_body" => is_branch_used(block),
            "try_expression" | "catch_block" => {
                let whole = ancestors(block).find(|n| n.kind() == "try_expression");
                whole.is_some_and(is_used)
            }
            _ => false,
        });
    }
    match parent.kind() {
        "control_structure_body" => is_branch_used(parent),
        "source_file" | "for_statement" | "while_statement" | "do_while_statement" => false,
        _ => true,
    }
}

fn is_branch_used(body: SyntaxNode<'_>) -> bool {
    let whole = ancestors(body).skip(1).find(|n| n.kind() != "when_entry");
    whole.is_some_and(|whole| {
        matches!(whole.kind(), "if_expression" | "when_expression") && is_used(whole)
    })
}

/// How control leaves the selected code.
#[derive(PartialEq)]
enum Leaves {
    AtTheEnd,
    /// By a `return` as its last statement, and maybe others before.
    ByReturn,
    /// By a `throw` as its last statement.
    ByThrow,
}

fn how_it_leaves(context: &Context<'_>, piece: &Piece<'_>) -> Result<Leaves, String> {
    let mut returns = false;
    let inside = |node: SyntaxNode<'_>| context.range.contains_range(TextRange::of(node));
    let all = piece
        .nodes
        .iter()
        .flat_map(|node| syntax::descendants(*node));
    for jump in all.filter(|node| node.kind() == "jump_expression") {
        let text = context.text(jump);
        let word = text
            .split(|c: char| !c.is_alphanumeric())
            .next()
            .unwrap_or("");
        let has_label = text[word.len()..].starts_with('@');
        match word {
            "break" | "continue" => {
                let is_loop = |n: &SyntaxNode<'_>| {
                    matches!(
                        n.kind(),
                        "for_statement" | "while_statement" | "do_while_statement"
                    )
                };
                let target = ancestors(jump).find(is_loop);
                if has_label || !target.is_some_and(inside) {
                    return Err(format!("it has a `{word}` of a loop around it"));
                }
            }
            "return" if has_label => {
                let lambda = ancestors(jump).find(|n| n.kind() == "lambda_literal");
                if !lambda.is_some_and(inside) {
                    return Err("it has a `return` to a lambda around it".to_owned());
                }
            }
            "return" => {
                let is_function = |n: &SyntaxNode<'_>| {
                    matches!(
                        n.kind(),
                        "function_declaration" | "anonymous_function" | "getter"
                    )
                };
                let target = ancestors(jump).find(is_function);
                returns |= !target.is_some_and(inside);
            }
            _ => {}
        }
    }
    let last = piece.nodes.last().map_or("", |last| context.text(*last));
    let is_jump = piece
        .nodes
        .last()
        .is_some_and(|last| last.kind() == "jump_expression");
    match (
        returns,
        is_jump && last.starts_with("return"),
        is_jump && last.starts_with("throw"),
    ) {
        (_, true, _) => Ok(Leaves::ByReturn),
        (false, _, true) => Ok(Leaves::ByThrow),
        (false, _, _) => Ok(Leaves::AtTheEnd),
        (true, ..) => Err("it can return from the function in the middle, and go on".to_owned()),
    }
}

/// The locals the code shares with what is around it.
#[derive(Default)]
struct Shared<'a> {
    /// Declared outside, in the order of their use, with their type there.
    inputs: Vec<(LocalId, &'a Local, Ty)>,
    written: Vec<LocalId>,
    /// What the code after it needs, and whether the selected code declares it.
    outputs: Vec<(LocalId, &'a Local, bool)>,
}

fn shared<'a>(
    context: &'a Context<'_>,
    piece: &Piece<'a>,
    member: SyntaxNode<'a>,
) -> Result<Shared<'a>, String> {
    let mut shared = Shared::default();
    let selected = context.range;
    for name in piece.nodes.iter().flat_map(|node| names(*node)) {
        let Some((id, local)) = context.local(name) else {
            continue;
        };
        if selected.contains_range(local.name_range) || local.kind == LocalKind::PropertyParameter {
            continue;
        }
        match local.kind {
            LocalKind::Function => {
                return Err(format!("it uses the local function `{}`", local.name));
            }
            LocalKind::Class => return Err(format!("it uses the local class `{}`", local.name)),
            LocalKind::BackingField => return Err("it uses `field` of a property".to_owned()),
            _ => {}
        }
        if is_reassigned(context, name) && !shared.written.contains(&id) {
            shared.written.push(id);
        }
        if shared.inputs.iter().any(|(known, ..)| *known == id) {
            continue;
        }
        let scope = context.scope_at(name);
        let there = scope.and_then(|scope| {
            let mut locals = scope.locals.into_iter();
            locals.find(|l| l.name == local.name).map(|l| l.ty)
        });
        let ty = there
            .filter(|ty| !ty.has_unknown_part())
            .unwrap_or(local.ty.clone());
        if ty.has_unknown_part() || ty.is_error() {
            return Err(format!("the type of `{}` isn't known", local.name));
        }
        shared.inputs.push((id, local, ty));
    }
    // In a loop, what is before it runs after it too.
    let first = piece
        .nodes
        .first()
        .map(|n| n.start_byte())
        .unwrap_or_default();
    for (id, local) in context.inference.locals() {
        let declared_here = selected.contains_range(local.name_range);
        if !declared_here && !shared.written.contains(&id) {
            continue;
        }
        let in_loop = piece.nodes[0].parent().is_some_and(|parent| {
            ancestors(parent).any(|n| {
                let is_loop = matches!(
                    n.kind(),
                    "for_statement" | "while_statement" | "do_while_statement" | "lambda_literal"
                );
                is_loop && !TextRange::of(n).contains(local.name_range.start as usize)
            })
        });
        let needed = names(member).any(|name| {
            let after = name.start_byte() >= selected.end as usize;
            let again = in_loop && name.start_byte() < first;
            (after || again) && context.local(name).is_some_and(|(used, _)| used == id)
        });
        if needed {
            shared.outputs.push((id, local, declared_here));
        }
    }
    Ok(shared)
}

/// The type of a variable as its declaration has it, where that says more than a type that is
/// known: `Array<out String>`.
fn declared_type(context: &Context<'_>, local: &Local, ty: &Ty) -> Option<String> {
    let name = context.node_at(local.name_range)?;
    let declaration = name.parent()?;
    if *ty != local.ty || !matches!(declaration.kind(), "parameter" | "variable_declaration") {
        return None;
    }
    let written = syntax::named_children(declaration).find(|n| syntax::ast::kotlin::is_type(*n))?;
    let text = context.text(written);
    let is_vararg = declaration.prev_sibling().is_some_and(|before| {
        before.kind() == "parameter_modifiers" && context.text(before).contains("vararg")
    });
    if is_vararg {
        let (array, _) = context.written(ty);
        return array
            .starts_with("Array<")
            .then(|| format!("Array<out {text}>"));
    }
    let has_variance = syntax::descendants(written).any(|n| n.kind() == "variance_modifier");
    has_variance.then(|| text.to_owned())
}

/// Fails when an expression needs the object that a function extends or that a lambda works on,
/// which a member of the class or the file doesn't have.
pub(super) fn needs_only_its_class(
    context: &Context<'_>,
    value: SyntaxNode<'_>,
) -> Result<(), String> {
    let piece = Piece {
        nodes: vec![value],
        value: None,
    };
    Receivers::of(context, None).check(context, &piece)
}

/// Whether a name needs a receiver that only a lambda around the selected code gives.
struct Receivers {
    /// The classes around, and the class that the function extends.
    known: Vec<ItemLocation>,
}

impl Receivers {
    fn of(context: &Context<'_>, extended: Option<&Ty>) -> Receivers {
        let tree = hir::file_item_tree(context.db, context.source);
        let map = hir::file_item_source_map(context.db, context.source);
        let around = map.items_enclosing(&tree, context.range.start as usize);
        let classes = around
            .into_iter()
            .filter(|i| tree.item(*i).kind.is_classifier());
        let mut known: Vec<ItemLocation> = classes
            .map(|i| ItemLocation::in_file(context.source, i))
            .collect();
        known.extend(extended.and_then(|ty| ty.class()).map(|class| class.class));
        Receivers { known }
    }

    fn check(&self, context: &Context<'_>, piece: &Piece<'_>) -> Result<(), String> {
        let types = hir::Types::new(context.db, context.source);
        let innermost_is_known = |name: SyntaxNode<'_>| {
            let scope = context.scope_at(name).unwrap_or_default();
            let class = scope.receivers.first().and_then(|ty| ty.class());
            class.is_none_or(|class| self.known.contains(&class.class))
        };
        for node in piece
            .nodes
            .iter()
            .flat_map(|node| syntax::descendants(*node))
        {
            let refused = |what: &str| {
                Err(format!(
                    "it uses {what} of the object that the function or lambda around it works on"
                ))
            };
            if node.kind() == "this_expression" {
                let class = context.type_of(node);
                let class = class.as_ref().and_then(|ty| ty.class());
                if class.is_some_and(|class| !self.known.contains(&class.class)) {
                    return refused("`this`");
                }
                continue;
            }
            if !super::is_name(node) || !is_unqualified(node) {
                continue;
            }
            let Some(declaration) = context.declaration(node) else {
                continue;
            };
            let tree = hir::item_tree(context.db, declaration.container);
            let item = tree.item(declaration.item);
            // A lambda inside of the selected code brings its own.
            let is_inside = ancestors(node)
                .take_while(|n| context.range.contains_range(TextRange::of(*n)))
                .any(|n| n.kind() == "lambda_literal");
            let count = |n: SyntaxNode<'_>| {
                let scope = context.scope_at(n).unwrap_or_default();
                scope.receivers.len()
            };
            let inner = is_inside && count(node) > count(piece.nodes[0]);
            if inner || !matches!(item.kind, ItemKind::Function | ItemKind::Property { .. }) {
                continue;
            }
            let extends = matches!(
                &item.signature,
                Signature::Function {
                    receiver: Some(_),
                    ..
                } | Signature::Property {
                    receiver: Some(_),
                    ..
                }
            );
            let known = match item.parent {
                _ if extends => innermost_is_known(node),
                None => true,
                Some(parent) => {
                    use hir::ClassKind::{CompanionObject, Object};
                    let owner = ItemLocation {
                        item: parent,
                        ..declaration
                    };
                    let kind = tree.item(parent).kind;
                    matches!(kind, ItemKind::Class(Object | CompanionObject))
                        || item.modifiers.contains(Modifiers::STATIC)
                        || self.known.iter().any(|class| {
                            let own = types.self_type(*class);
                            types.all_supertypes(&own).iter().any(|s| s.class == owner)
                        })
                }
            };
            if !known {
                return refused(&format!("`{}`", item.name));
            }
        }
        Ok(())
    }
}

fn extract_function(context: &Context<'_>, piece: &Piece<'_>, suggested: &str) -> Change {
    let name = context.name_or(suggested)?;
    let leaves = how_it_leaves(context, piece)?;
    let member = ancestors(piece.nodes[0])
        .find(|n| {
            let parent = n.parent().map_or("", |p| p.kind());
            matches!(parent, "class_body" | "enum_class_body" | "source_file")
        })
        .ok_or("it isn't in a declaration")?;
    if member.kind() == "statements" {
        return Err("a script has no function around it to put another next to".to_owned());
    }
    let shared = shared(context, piece, member)?;
    if shared.outputs.len() > 1 {
        let all: Vec<String> = shared
            .outputs
            .iter()
            .map(|(_, l, _)| format!("`{}`", l.name))
            .collect();
        return Err(format!(
            "the code after it needs {}, and a function returns one value",
            all.join(" and ")
        ));
    }

    // A function gives one value: that of the code, or what a variable is after it.
    let writes = shared.inputs.iter().find(|i| shared.written.contains(&i.0));
    let changed = writes.map(|(_, local, _)| *local);
    let changed = changed.or(shared.outputs.first().map(|(_, local, _)| *local));
    let value = match (piece.value, changed) {
        (Some(value), Some(local)) => {
            let is_statement = value.parent().is_some_and(|p| p.kind() == "statements");
            if !is_statement || is_used(value) {
                return Err(format!("it changes `{}` and gives a value too", local.name));
            }
            None
        }
        (value, _) => value,
    };

    // What the function around it says that the new one has to say too.
    let is_function = member.kind() == "function_declaration";
    let part = |kind: &str| {
        let mut all = syntax::named_children(member);
        all.find(|n| is_function && n.kind() == kind)
    };
    let receiver = part("receiver_type");
    let map = hir::file_item_source_map(context.db, context.source);
    let tree = hir::file_item_tree(context.db, context.source);
    let around = map.items_enclosing(&tree, context.range.start as usize);
    let functions = around
        .iter()
        .rev()
        .find(|i| tree.item(**i).kind == ItemKind::Function);
    let extended = functions.and_then(|i| match &tree.item(*i).signature {
        Signature::Function {
            receiver: Some(written),
            ..
        } => {
            let function = ItemLocation::in_file(context.source, *i);
            Some(hir::written_type(
                context.db,
                context.source,
                function,
                written,
            ))
        }
        _ => None,
    });
    Receivers::of(context, extended.as_ref()).check(context, piece)?;

    let mut imports = Vec::new();
    let mut parameters = Vec::new();
    let mut arguments = Vec::new();
    for (_, local, ty) in &shared.inputs {
        let (written, needed) = context.written(ty);
        let ty = declared_type(context, local, ty).unwrap_or(written);
        imports.extend(needed);
        parameters.push(format!("{}: {ty}", local.name));
        arguments.push(local.name.to_string());
    }
    let output = shared.outputs.first();
    let mut result = None;
    if let Some((_, local, _)) = output {
        let (ty, needed) = context.written(&local.ty);
        imports.extend(needed);
        result = Some(ty);
    } else if leaves == Leaves::ByReturn {
        let function = ancestors(piece.nodes[0]).find(|n| n.kind() == "function_declaration");
        let ty = function.and_then(written_result);
        result = ty.map(|ty| context.text(ty).to_owned());
    } else if leaves == Leaves::ByThrow {
        result = Some("Nothing".to_owned());
    } else if let Some(ty) = value.and_then(|value| context.type_of(value)) {
        let (ty, needed) = context.written(&ty);
        imports.extend(needed);
        result = Some(ty);
    } else if value.is_some() && piece.nodes.len() > 1 {
        return Err("the type of its value isn't known".to_owned());
    }

    let code = &context.parse.text()[context.range.as_range()];
    let indent = context.indent(member.start_byte());
    let from = context.indent(context.range.start as usize);
    let inner = format!("{indent}    ");
    let literal: Vec<TextRange> = piece
        .nodes
        .iter()
        .flat_map(|n| long_strings(context, *n))
        .collect();
    let start = context.range.start as usize;

    let word = |text: &str, name: &str| {
        let mut words = text.split(|c: char| !(c.is_alphanumeric() || c == '_'));
        words.any(|w| w == name)
    };
    let everything = format!(
        "{} {} {code}",
        parameters.join(" "),
        result.as_deref().unwrap_or("")
    );
    let generics = part("type_parameters").filter(|list| {
        let names = syntax::named_children(*list).filter(|n| n.kind() == "type_parameter");
        let mut names =
            names.filter_map(|p| syntax::named_children(p).find(|n| n.kind() == "type_identifier"));
        receiver.is_some() || names.any(|n| word(&everything, context.text(n)))
    });
    let generics_text = generics.map_or("", |list| context.text(list));
    if generics_text.contains("reified ") {
        return Err("it uses a `reified` type parameter".to_owned());
    }
    let bounds = part("type_constraints").filter(|_| generics.is_some());
    let bounds = bounds.map_or(String::new(), |b| format!(" {}", context.text(b)));

    let mut words = String::from("private ");
    let calls = piece
        .nodes
        .iter()
        .flat_map(|n| names(*n))
        .filter_map(|n| context.declaration(n));
    let suspends = calls.into_iter().any(|d| {
        let tree = hir::item_tree(context.db, d.container);
        tree.item(d.item).modifiers.contains(Modifiers::SUSPEND)
    });
    if suspends {
        words.push_str("suspend ");
    }
    if part("modifiers").is_some_and(|m| word(context.text(m), "Composable")) {
        words.insert_str(0, &format!("@Composable\n{indent}"));
    }
    let receiver = receiver.map_or(String::new(), |r| format!("{}.", context.text(r)));
    let space = if generics_text.is_empty() { "" } else { " " };
    let list = parameters.join(", ");
    let head = format!("{words}fun {generics_text}{space}{receiver}{name}({list})");
    let unit = result.is_none() || result.as_deref() == Some("Unit");
    let call = format!("{name}({})", arguments.join(", "));

    let (text, replaced) = if value.is_some() && piece.nodes.len() == 1 {
        let ty = result.map_or(String::new(), |ty| format!(": {ty}"));
        let code = reindented(code, start, from, indent, &literal);
        (format!("{head}{ty}{bounds} = {code}"), call)
    } else {
        let mut body = String::new();
        for (_, local, _) in shared
            .inputs
            .iter()
            .filter(|(id, ..)| shared.written.contains(id))
        {
            body.push_str(&format!("{inner}var {0} = {0}\n", local.name));
        }
        body.push_str(&inner);
        match value.filter(|_| !unit) {
            Some(value) => {
                let before = &context.parse.text()[start..value.start_byte()];
                body.push_str(&reindented(before, start, from, &inner, &literal));
                body.push_str("return ");
                let last = context.text(value);
                body.push_str(&reindented(
                    last,
                    value.start_byte(),
                    from,
                    &inner,
                    &literal,
                ));
            }
            None => body.push_str(&reindented(code, start, from, &inner, &literal)),
        }
        let mut replaced = call;
        if let Some((_, local, declared_here)) = output {
            body.push_str(&format!("\n{inner}return {}", local.name));
            let word = match (declared_here, local.kind) {
                (false, _) => "",
                (true, LocalKind::Variable) => "var ",
                (true, _) => "val ",
            };
            replaced = format!("{word}{} = {replaced}", local.name);
        } else if leaves == Leaves::ByReturn {
            replaced = format!("return {replaced}");
        }
        let ty = result
            .filter(|_| !unit)
            .map_or(String::new(), |ty| format!(": {ty}"));
        (
            format!("{head}{ty}{bounds} {{\n{body}\n{indent}}}"),
            replaced,
        )
    };
    let mut edits = context.import_edits(imports);
    edits.push(TextEdit {
        range: context.range,
        new_text: replaced,
    });
    edits.push(insert(member.end_byte(), format!("\n\n{indent}{text}")));
    Ok(context.change(edits))
}
