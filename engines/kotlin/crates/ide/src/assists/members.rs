//! semadex: members that a class gets from its supertypes, written into it.

use hir::{ClassKind, ItemKind, ItemLocation, Modifiers, Ty, Types, Visibility};
use syntax::SyntaxNode;

use super::{Change, Context, Offer, ancestors, insert};
use crate::diagnostics::TextEdit;

/// The class whose head is selected, not something in its body.
fn class<'a>(context: &'a Context<'_>) -> Option<(SyntaxNode<'a>, ItemLocation)> {
    let start = context.range.start as usize;
    let inside = context
        .parse
        .root()
        .named_descendant_for_byte_range(start, start + 1)?;
    let mut around = ancestors(inside);
    let node = around.find(|n| {
        matches!(
            n.kind(),
            "class_declaration" | "object_declaration" | "companion_object" | "class_body"
        )
    })?;
    if node.kind() == "class_body" {
        return None;
    }
    let map = hir::file_item_source_map(context.db, context.source);
    let item = map.item_at(syntax::TextRange::of(node))?;
    Some((node, ItemLocation::in_file(context.source, item)))
}

pub(super) fn offers(context: &Context<'_>) -> Vec<Offer> {
    let Some((node, class)) = class(context) else {
        return Vec::new();
    };
    let types = Types::new(context.db, context.source);
    let own = hir::file_item_tree(context.db, context.source);
    let modifiers = own.item(class.item).modifiers;
    let is_abstract =
        modifiers.contains(Modifiers::ABSTRACT) || modifiers.contains(Modifiers::SEALED);
    let missing = types.unimplemented_members(class);
    let mut out = Vec::new();
    let is_interface =
        context.text(node).contains("interface ") && syntax::has_token(node, "interface");
    if !missing.is_empty() && !is_interface && !is_abstract {
        let title = match missing.len() {
            1 => "Implement the missing member".to_owned(),
            n => format!("Implement the {n} missing members"),
        };
        let change = write(context, &types, node, class, &missing);
        out.push(Offer::new("implement", &title, "quickfix", change));
    }
    let open = overridable(context, &types, class);
    if !open.is_empty() {
        let names: Vec<String> = open.iter().map(|m| name(context, *m)).collect();
        let change = match &context.name {
            None => Ok(crate::references::SourceChange::default()),
            Some(wanted) => {
                let wanted: Vec<&str> = wanted.split(',').map(str::trim).collect();
                match wanted.iter().find(|w| !names.iter().any(|n| n == *w)) {
                    Some(unknown) => Err(format!(
                        "there is no `{unknown}` to override; there are {}",
                        names.join(", ")
                    )),
                    None => {
                        let chosen = open.into_iter().zip(&names);
                        let chosen = chosen.filter(|(_, n)| wanted.contains(&n.as_str()));
                        let chosen: Vec<ItemLocation> = chosen.map(|(m, _)| m).collect();
                        write(context, &types, node, class, &chosen)
                    }
                }
            }
        };
        let offer = Offer::new("override", "Override members", "refactor.rewrite", change);
        out.push(offer.named(names.first().map_or("", String::as_str)));
    }
    out
}

fn name(context: &Context<'_>, member: ItemLocation) -> String {
    let tree = hir::item_tree(context.db, member.container);
    tree.item(member.item).name.to_string()
}

/// What the class inherits and may override, and doesn't yet.
fn overridable(context: &Context<'_>, types: &Types<'_>, class: ItemLocation) -> Vec<ItemLocation> {
    let own = hir::file_item_tree(context.db, context.source);
    let own_class = own.item(class.item);
    let ItemKind::Class(kind) = own_class.kind else {
        return Vec::new();
    };
    // An interface can't give what every object has, and equality is given already in a
    // `data object` and a `value class`.
    let is_fixed = |name: &str| match name {
        "equals" | "hashCode" => {
            kind == ClassKind::Interface
                || own_class.modifiers.contains(Modifiers::VALUE)
                || own_class.modifiers.contains(Modifiers::DATA)
                    && matches!(kind, ClassKind::Object | ClassKind::CompanionObject)
        }
        "toString" => kind == ClassKind::Interface,
        _ => false,
    };
    if kind == ClassKind::Annotation {
        return Vec::new();
    }
    let mut out: Vec<ItemLocation> = Vec::new();
    for member in types.all_members(&Ty::Class(types.self_type(class))) {
        let location = member.location;
        let tree = hir::item_tree(context.db, location.container);
        let item = tree.item(location.item);
        let Some(parent) = item.parent else { continue };
        let owner = tree.item(parent);
        let is_own = location.container == class.container && parent == class.item;
        let is_java = hir::is_java(context.db, location);
        let is_open = match owner.kind {
            ItemKind::Class(hir::ClassKind::Interface) => true,
            _ if is_java => !item.modifiers.contains(Modifiers::FINAL),
            _ => [Modifiers::OPEN, Modifiers::ABSTRACT, Modifiers::OVERRIDE]
                .iter()
                .any(|m| item.modifiers.contains(*m)),
        };
        let is_open = is_open || matches!(owner.name.as_str(), "Any");
        let is_member = matches!(item.kind, ItemKind::Function | ItemKind::Property { .. });
        let is_static = item.modifiers.contains(Modifiers::STATIC);
        let has_it = own.item(class.item).children.iter().any(|child| {
            let child = own.item(*child);
            child.name == item.name && child.modifiers.contains(Modifiers::OVERRIDE)
        });
        if is_own || !is_open || !is_member || is_static || has_it {
            continue;
        }
        let is_any = item.kind == ItemKind::Function && is_fixed(item.name.as_str());
        if item.visibility == Visibility::Private
            || item.modifiers.contains(Modifiers::FINAL)
            || is_any
        {
            continue;
        }
        if !out
            .iter()
            .any(|m| name(context, *m) == item.name.to_string())
        {
            out.push(location);
        }
    }
    out
}

/// The class with these members, each with a body to fill in.
fn write(
    context: &Context<'_>,
    types: &Types<'_>,
    node: SyntaxNode<'_>,
    class: ItemLocation,
    members: &[ItemLocation],
) -> Change {
    let indent = context.indent(node.start_byte()).to_owned();
    let step = if context.parse.text().contains("\n    ") || !context.parse.text().contains("\n  ")
    {
        "    "
    } else {
        "  "
    };
    let inner = format!("{indent}{step}");
    let all = types.all_members(&Ty::Class(types.self_type(class)));
    let mut imports = Vec::new();
    let mut out = Vec::new();
    for member in members {
        let tree = hir::item_tree(context.db, member.container);
        let item = tree.item(member.item);
        let substitution = all
            .iter()
            .find(|m| m.location == *member)
            .map(|m| m.substitution.clone())
            .unwrap_or_default();
        let mut shown = |ty: &Ty| -> Result<String, String> {
            let ty = ty.substitute(&substitution);
            if ty.has_unknown_part() || ty.is_error() {
                return Err(format!("a type of `{}` isn't known", item.name));
            }
            let (text, needed) = context.written(&ty);
            imports.extend(needed);
            Ok(text)
        };
        let visibility = match item.visibility {
            Visibility::Protected => "protected ",
            Visibility::Internal => "internal ",
            _ => "",
        };
        let is_abstract = item.modifiers.contains(Modifiers::ABSTRACT)
            || types.unimplemented_members(class).contains(member);
        let name = syntax::names::escaped_path(item.name.as_str());
        match item.kind {
            ItemKind::Property { mutable } => {
                let ty = shown(&types.property_type(*member))?;
                let keyword = if mutable { "var" } else { "val" };
                let head = format!("{inner}{visibility}override {keyword} {name}: {ty}\n");
                let value = match is_abstract {
                    true => "TODO()".to_owned(),
                    false => format!("super.{name}"),
                };
                let mut text = format!("{head}{inner}{step}get() = {value}");
                if mutable {
                    let set = match is_abstract {
                        true => "TODO()".to_owned(),
                        false => format!("super.{name} = value"),
                    };
                    text.push_str(&format!(
                        "\n{inner}{step}set(value) {{\n{inner}{step}{step}{set}\n{inner}{step}}}"
                    ));
                }
                out.push(text);
            }
            _ => {
                let signature = types
                    .signature(hir::Callable::Function(*member))
                    .ok_or_else(|| format!("`{name}` isn't known well enough"))?;
                let mut parameters = Vec::new();
                let mut passed = Vec::new();
                for (i, p) in signature.parameters.iter().enumerate() {
                    let written = p.name.as_str();
                    let is_name = !written.is_empty() && !written.starts_with('<');
                    let name = match is_name {
                        true => syntax::names::escaped_path(written),
                        false => format!("p{i}"),
                    };
                    let vararg = if p.vararg { "vararg " } else { "" };
                    parameters.push(format!("{vararg}{name}: {}", shown(&p.ty)?));
                    passed.push(if p.vararg { format!("*{name}") } else { name });
                }
                let receiver = match &signature.receiver {
                    Some(ty) => format!("{}.", shown(ty)?),
                    None => String::new(),
                };
                let result = shown(&signature.result)?;
                let result = match result.as_str() {
                    "Unit" => String::new(),
                    other => format!(": {other}"),
                };
                let mut generics = Vec::new();
                let mut constraints = Vec::new();
                for p in item.type_parameters.iter() {
                    let mut bounds = Vec::new();
                    for bound in &p.bounds {
                        // As a type of Kotlin: `kotlin.Annotation` for the one of Java.
                        let ty = hir::written_type(context.db, context.source, *member, bound);
                        bounds.push(shown(&ty)?);
                    }
                    bounds.retain(|bound| bound != "Any?");
                    match bounds.as_slice() {
                        [] => generics.push(p.name.to_string()),
                        [bound] => generics.push(format!("{} : {bound}", p.name)),
                        several => {
                            generics.push(p.name.to_string());
                            let named = |bound: &String| format!("{} : {bound}", p.name);
                            constraints.extend(several.iter().map(named));
                        }
                    }
                }
                let constraints = match constraints.is_empty() {
                    true => String::new(),
                    false => format!(" where {}", constraints.join(", ")),
                };
                let generics = match generics.is_empty() {
                    true => String::new(),
                    false => format!("<{}> ", generics.join(", ")),
                };
                let kinds = [
                    (Modifiers::SUSPEND, "suspend "),
                    (Modifiers::OPERATOR, "operator "),
                    (Modifiers::INFIX, "infix "),
                ];
                let kinds = kinds.iter().filter(|(m, _)| item.modifiers.contains(*m));
                let kinds: String = kinds.map(|(_, word)| *word).collect();
                let body = match is_abstract || signature.receiver.is_some() {
                    true => "TODO()".to_owned(),
                    false => {
                        let call = format!("super.{name}({})", passed.join(", "));
                        if result.is_empty() {
                            call
                        } else {
                            format!("return {call}")
                        }
                    }
                };
                out.push(format!(
                    "{inner}{visibility}override {kinds}fun {generics}{receiver}{name}({}){result}{constraints} {{\n{inner}{step}{body}\n{inner}}}",
                    parameters.join(", ")
                ));
            }
        }
    }
    let code = out.join("\n\n");
    let mut edits: Vec<TextEdit> = context.import_edits(imports);
    let body = syntax::named_children(node).find(|n| n.kind().ends_with("class_body"));
    match body {
        Some(body) => {
            edits.push(super::at_end(context, body, &code, &indent));
        }
        None => edits.push(insert(node.end_byte(), format!(" {{\n{code}\n{indent}}}"))),
    }
    Ok(context.change(edits))
}
