//! Declarations: what nothing uses, `equals` and `hashCode`, code that only
//! calls itself.

use hir::{ItemLocation, Reference};
use syntax::{TextRange, named_children};

use super::{
    Check, Context, Node, child, is_annotated, is_body, is_comment, modifiers, name_of,
    receiver_of, runs_with, without_parentheses,
};

pub(super) fn check<'a>(context: &mut Context<'a>, node: Node<'a>) {
    match node.kind() {
        "function_declaration" => {
            unused_private(context, node, child(node, "simple_identifier"));
            unused_parameters(context, node);
            calls_itself(context, node);
        }
        "property_declaration" => {
            let variable = child(node, "variable_declaration");
            unused_private(
                context,
                node,
                variable.and_then(|variable| child(variable, "simple_identifier")),
            );
            accessors(context, node);
        }
        "class_declaration" | "object_declaration" => {
            unused_private(context, node, child(node, "type_identifier"));
            equality(context, node);
            arrays_in_data(context, node);
        }
        "class_parameter" => {
            if child(node, "binding_pattern_kind").is_some() {
                unused_private(context, node, child(node, "simple_identifier"));
            }
        }
        "type_alias" => unused_private(context, node, child(node, "type_identifier")),
        _ => {}
    }
}

/// What serialization calls by its name.
const CALLED_BY_JAVA: &[&str] = &[
    "readObject",
    "writeObject",
    "readObjectNoData",
    "readResolve",
    "writeReplace",
    "serialVersionUID",
    "serialPersistentFields",
];

/// A private declaration whose name is nowhere else in the file.
fn unused_private<'a>(context: &mut Context<'a>, declaration: Node<'a>, name: Option<Node<'a>>) {
    let Some(name) = name.filter(|_| !is_annotated(declaration)) else {
        return;
    };
    let is_private = context.has_modifier(declaration, &["private"]);
    // Functions with these are called without their name.
    let is_convention = context.has_modifier(declaration, &["operator", "override", "external"]);
    let text = context.text(name);
    let word = text.trim_matches('`');
    let is_one_word = word.chars().all(|c| c.is_alphanumeric() || c == '_');
    if !is_private || is_convention || !is_one_word || CALLED_BY_JAVA.contains(&word) {
        return;
    }
    if context.words.get(word) == Some(&1) {
        let what = match declaration.kind() {
            "function_declaration" => "function",
            "property_declaration" | "class_parameter" => "property",
            "type_alias" => "type alias",
            _ => "class",
        };
        let message = format!("Private {what} `{word}` is never used");
        context.report(Check::UnusedPrivateMember, name, message);
    }
}

fn unused_parameters<'a>(context: &mut Context<'a>, function: Node<'a>) {
    const DECIDED_ELSEWHERE: &[&str] = &[
        "override", "open", "abstract", "external", "expect", "actual", "operator",
    ];
    let (Some(name), Some(body), Some(parameters)) = (
        child(function, "simple_identifier"),
        child(function, "function_body"),
        child(function, "function_value_parameters"),
    ) else {
        return;
    };
    let is_member_of_interface = function
        .parent()
        .and_then(|body| body.parent())
        .is_some_and(|class| syntax::has_token(class, "interface"));
    let name = context.text(name);
    if is_annotated(function)
        || is_member_of_interface
        || name == "main"
        || context.has_modifier(function, DECIDED_ELSEWHERE)
    {
        return;
    }
    // Its type may be what somebody asks for: `on(::changed)`.
    if context.parse.text().contains(&format!("::{name}")) {
        return;
    }
    if is_unfinished(context, body) {
        return;
    }
    let mut annotated = false;
    for one in named_children(parameters) {
        if one.kind() != "parameter" {
            annotated = one.kind() == "parameter_modifiers" && child(one, "annotation").is_some();
            continue;
        }
        let was_annotated = std::mem::take(&mut annotated);
        let Some(name) = child(one, "simple_identifier").filter(|_| !was_annotated) else {
            continue;
        };
        let word = context.text(name).trim_matches('`');
        let is_meant = word.starts_with('_') || word.starts_with("ignore") || word == "unused";
        if !is_meant && context.mentions(function, word) == 1 {
            let message = format!("Parameter `{word}` is never used");
            context.report(Check::UnusedParameter, name, message);
        }
    }
}

/// A body that is empty or only `TODO()`, `throw` or `error()`.
fn is_unfinished(context: &Context<'_>, body: Node<'_>) -> bool {
    let block = child(body, "statements").unwrap_or(body);
    let mut statements = named_children(block).filter(|child| !is_comment(*child));
    let Some(first) = statements.next() else {
        return true;
    };
    let text = context.text(first);
    let gives_up = ["throw ", "TODO(", "error("]
        .iter()
        .any(|start| text.starts_with(start));
    statements.next().is_none() && gives_up
}

fn equality<'a>(context: &mut Context<'a>, class: Node<'a>) {
    let Some(body) = child(class, "class_body").filter(|_| !syntax::has_token(class, "interface"))
    else {
        return;
    };
    let parameters = |function: Node<'a>| -> Vec<Node<'a>> {
        child(function, "function_value_parameters")
            .into_iter()
            .flat_map(|all| syntax::children_of_kind(all, "parameter").collect::<Vec<_>>())
            .collect()
    };
    let named = |wanted: &str| -> Vec<Node<'a>> {
        named_children(body)
            .filter(|one| one.kind() == "function_declaration")
            .filter(|one| {
                child(*one, "receiver_type").is_none()
                    && child(*one, "simple_identifier")
                        .is_some_and(|name| context.text(name) == wanted)
            })
            .collect()
    };
    let is_override = |one: &Node<'a>| context.has_modifier(*one, &["override"]);
    let of_any = named("equals")
        .into_iter()
        .find(|one| is_override(one) && parameters(*one).len() == 1);
    let hash = named("hashCode")
        .into_iter()
        .find(|one| is_override(one) && parameters(*one).is_empty());
    let covariant = named("equals")
        .into_iter()
        .find(|one| !is_override(one) && parameters(*one).len() == 1);
    let name = |one: Node<'a>| child(one, "simple_identifier").unwrap_or(one);
    let inherits = |wanted: &str| inherits(context, class, wanted);
    match (of_any, hash) {
        (Some(equals), None) if !inherits("hashCode") => context.report(
            Check::EqualsHashCode,
            name(equals),
            "`equals` without `hashCode`: equal objects are lost in a `HashMap` or a `HashSet`",
        ),
        (None, Some(hash)) if covariant.is_none() && !inherits("equals") => context.report(
            Check::EqualsHashCode,
            name(hash),
            "`hashCode` without `equals`: equal hashes are of no use to objects that are never equal",
        ),
        _ => {}
    }
    if let Some(equals) = covariant.filter(|_| of_any.is_none() && !is_data(context, class)) {
        context.report(
            Check::CovariantEquals,
            name(equals),
            "This is not the `equals` that `==` and collections call: that one takes `Any?` and says `override`",
        );
    }
}

/// Whether a superclass has its own `equals` or `hashCode`, or may have one.
fn inherits(context: &Context<'_>, class: Node<'_>, wanted: &str) -> bool {
    let Some(name) = child(class, "type_identifier") else {
        return true;
    };
    let Some(own) = location(context, name) else {
        return child(class, "delegation_specifier").is_some();
    };
    let types = hir::Types::new(context.db, context.file);
    if !types.hierarchy_complete(own) {
        return true;
    }
    types
        .all_supertypes(&types.self_type(own))
        .iter()
        .any(|one| {
            let name = super::full_name(context.db, one.class);
            let tree = hir::item_tree(context.db, one.class.container);
            let item = tree.item(one.class.item);
            let is_class = item.kind != hir::ItemKind::Class(hir::ClassKind::Interface);
            let mut members = item.children.iter().map(|member| tree.item(*member));
            is_class
                && !matches!(&*name, "kotlin.Any" | "java.lang.Object")
                && (item.modifiers.contains(hir::Modifiers::DATA)
                    || members.any(|member| member.name.as_str() == wanted))
        })
}

fn is_data(context: &Context<'_>, class: Node<'_>) -> bool {
    context.has_modifier(class, &["data"])
}

/// `data class Page(val bytes: ByteArray)`: two pages are never equal.
fn arrays_in_data<'a>(context: &mut Context<'a>, class: Node<'a>) {
    if !is_data(context, class) {
        return;
    }
    let has_equals = child(class, "class_body").is_some_and(|body| {
        named_children(body).any(|one| {
            let name = child(one, "simple_identifier");
            one.kind() == "function_declaration"
                && name.is_some_and(|name| context.text(name) == "equals")
        })
    });
    let Some(constructor) = child(class, "primary_constructor").filter(|_| !has_equals) else {
        return;
    };
    for parameter in syntax::children_of_kind(constructor, "class_parameter") {
        let Some(written) = named_children(parameter)
            .find(|child| matches!(child.kind(), "user_type" | "nullable_type"))
        else {
            continue;
        };
        let text = context.text(written).trim_end_matches('?');
        let name = text.split('<').next().unwrap_or_default().trim();
        if super::values::is_array(&format!("kotlin.{name}")) {
            context.report(
                Check::ArrayInDataClass,
                child(parameter, "simple_identifier").unwrap_or(parameter),
                "The `equals` of a data class compares arrays by identity, not by their elements: write `equals` and `hashCode`, or use a `List`",
            );
        }
    }
}

/// Where the declaration with this name is in the project.
fn location(context: &Context<'_>, name: Node<'_>) -> Option<ItemLocation> {
    let tree = hir::file_item_tree(context.db, context.file);
    let ranges = hir::file_item_source_map(context.db, context.file);
    let mut open: Vec<_> = tree.top_level.to_vec();
    while let Some(id) = open.pop() {
        if ranges.ranges(id).name_range == TextRange::of(name) {
            return Some(ItemLocation::in_file(context.file, id));
        }
        open.extend(tree.item(id).children.iter().copied());
    }
    None
}

/// Whether the call or name goes to the same object.
fn is_on_this(context: &Context<'_>, expression: Node<'_>) -> bool {
    receiver_of(expression).is_none_or(|receiver| context.text(receiver) == "this")
}

/// A function whose first step is to call itself, whatever it is given.
fn calls_itself<'a>(context: &mut Context<'a>, function: Node<'a>) {
    let (Some(name), Some(body)) = (
        child(function, "simple_identifier"),
        child(function, "function_body"),
    ) else {
        return;
    };
    let word = context.text(name);
    if context.mentions(body, word.trim_matches('`')) == 0 {
        return;
    }
    let steps: Vec<Node<'a>> = match child(body, "statements") {
        Some(block) => named_children(block).collect(),
        None => named_children(body).collect(),
    };
    for step in steps {
        let mut always = without_parentheses(step);
        if always.kind() == "property_declaration" || always.kind() == "jump_expression" {
            always = named_children(always)
                .last()
                .map_or(always, without_parentheses);
        }
        if always.kind() == "call_expression"
            && name_of(always).is_some_and(|called| context.text(called) == word)
            && is_on_this(context, always)
        {
            let own = location(context, name);
            // Another overload may be meant where something isn't known.
            let is_known = hir::classpath_complete(context.db, context.file)
                && !context.inference.is_uncertain(name_start(always))
                && !context
                    .inference
                    .unresolved()
                    .iter()
                    .any(|one| TextRange::of(always).contains_range(one.range));
            if is_known && own.is_some() && context.declaration(always) == own {
                let message = format!("`{word}` always calls itself and never ends");
                context.report(Check::InfiniteRecursion, always, message);
            }
            return;
        }
        // From here on it may have ended.
        let may_end = runs_with(step).into_iter().any(|one| {
            matches!(one.kind(), "jump_expression" | "call_expression")
                || is_body(one)
                || one.kind().ends_with("_statement")
        });
        if may_end {
            return;
        }
    }
}

fn name_start(expression: Node<'_>) -> u32 {
    name_of(expression).map_or(0, |name| name.start_byte() as u32)
}

/// `val size get() = size`, `set(value) { size = value }`.
fn accessors<'a>(context: &mut Context<'a>, property: Node<'a>) {
    let Some(name) = child(property, "variable_declaration")
        .and_then(|variable| child(variable, "simple_identifier"))
    else {
        return;
    };
    // On lines of their own they come after the property.
    let mut accessors: Vec<Node<'a>> = named_children(property)
        .filter(|one| matches!(one.kind(), "getter" | "setter"))
        .collect();
    let mut next = syntax::next_named_sibling(property);
    while let Some(one) =
        next.filter(|one| matches!(one.kind(), "getter" | "setter") || is_comment(*one))
    {
        accessors.push(one);
        next = syntax::next_named_sibling(one);
    }
    let word = context.text(name);
    for accessor in accessors {
        let Some(body) = child(accessor, "function_body") else {
            continue;
        };
        if context.mentions(body, word.trim_matches('`')) == 0 {
            continue;
        }
        for one in runs_with(body) {
            let is_write = one.kind() == "directly_assignable_expression";
            let named = match one.kind() {
                "directly_assignable_expression" => written_name(one),
                "simple_identifier" => one
                    .parent()
                    .is_none_or(|parent| {
                        !matches!(
                            parent.kind(),
                            "navigation_suffix" | "directly_assignable_expression"
                        )
                    })
                    .then_some(one),
                "navigation_expression" if is_on_this(context, one) => name_of(one),
                _ => None,
            };
            let Some(named) = named.filter(|named| context.text(*named) == word) else {
                continue;
            };
            if is_write != (accessor.kind() == "setter") {
                continue;
            }
            let meaning = context.inference.name_at(named.start_byte() as u32);
            let own = location(context, name);
            let is_own = meaning.is_some_and(|meaning| match meaning.reference {
                Reference::Declaration(declaration) => Some(declaration) == own,
                _ => false,
            });
            if is_own {
                let message = match is_write {
                    true => format!(
                        "Setting `{word}` calls this setter again, without end; the value is stored with `field = …`"
                    ),
                    false => format!(
                        "Reading `{word}` calls this getter again, without end; the stored value is `field`"
                    ),
                };
                context.report(Check::InfiniteRecursion, named, message);
                break;
            }
        }
    }
}

/// `x` of `x = …` and `this.x = …`.
pub(super) fn written_name(target: Node<'_>) -> Option<Node<'_>> {
    let parts: Vec<_> = named_children(target).collect();
    match parts[..] {
        [name] if name.kind() == "simple_identifier" => Some(name),
        [this, suffix] if this.kind() == "this_expression" => child(suffix, "simple_identifier"),
        _ => None,
    }
}

/// Whether a value that is written goes through code of the project.
pub(super) fn has_setter(context: &Context<'_>, declaration: ItemLocation) -> bool {
    let hir::ItemContainer::File(file) = declaration.container else {
        return true;
    };
    if file != context.file {
        return true;
    }
    let name = hir::file_item_source_map(context.db, file)
        .ranges(declaration.item)
        .name_range;
    let Some(name) = context
        .parse
        .root()
        .named_descendant_for_byte_range(name.start as usize, name.end as usize)
    else {
        return true;
    };
    let Some(property) = name.parent().and_then(|variable| match variable.kind() {
        "variable_declaration" => variable.parent(),
        "class_parameter" => Some(variable),
        _ => None,
    }) else {
        return true;
    };
    let own = named_children(property)
        .any(|one| matches!(one.kind(), "getter" | "setter" | "property_delegate"));
    let after = syntax::next_named_sibling(property)
        .is_some_and(|one| matches!(one.kind(), "getter" | "setter"));
    let may_differ = modifiers(property).any(|one| context.text(one) == "open");
    own || after || may_differ
}
