//! semadex: members moved between a class and those above and below it, and an interface made
//! from what a class can do.

use hir::{ClassKind, FileId, ItemContainer, ItemKind, ItemLocation, Modifiers, Types, Visibility};
use syntax::{SyntaxNode, TextRange};

use super::{
    Change, Changes, Context, Offer, ancestors, first_byte, has_word, insert, is_name,
    is_unqualified, long_strings, names, names_of_others, not_in_java, overrides_unknown,
    reindented,
};
use crate::diagnostics::TextEdit;
use crate::references::references;

pub(super) fn offers(context: &Context<'_>) -> Vec<Offer> {
    let mut out = Vec::new();
    out.extend(extract_interface(context));
    if let Some(member) = Selected::of(context) {
        out.extend(pull_up(context, &member));
        out.extend(push_down(context, &member));
    }
    out
}

/// A function or property of a class.
#[derive(Clone, Copy)]
struct Selected<'a> {
    node: SyntaxNode<'a>,
    location: ItemLocation,
    class_node: SyntaxNode<'a>,
    class: ItemLocation,
}

impl<'a> Selected<'a> {
    fn of(context: &'a Context<'_>) -> Option<Selected<'a>> {
        let name = context.target_name()?;
        let mut node = name.parent()?;
        if node.kind() == "variable_declaration" {
            node = node.parent()?;
        }
        Selected::at(context, node)
    }

    fn at(context: &Context<'_>, node: SyntaxNode<'a>) -> Option<Selected<'a>> {
        let is_member = matches!(node.kind(), "function_declaration" | "property_declaration");
        let body = node.parent().filter(|p| p.kind().ends_with("class_body"))?;
        let class_node = body.parent().filter(|_| is_member)?;
        if class_node.kind() != "class_declaration" {
            return None;
        }
        let map = hir::file_item_source_map(context.db, context.source);
        let place = |node| {
            let item = map.item_at(TextRange::of(node))?;
            Some(ItemLocation::in_file(context.source, item))
        };
        Some(Selected {
            node,
            location: place(node)?,
            class_node,
            class: place(class_node)?,
        })
    }
}

/// The Kotlin file of the project that a class is in.
fn kotlin_file(context: &Context<'_>, class: ItemLocation) -> Option<FileId> {
    match class.container {
        ItemContainer::File(file) if file.language(context.db) == hir::Language::Kotlin => {
            Some(file.file_id(context.db))
        }
        _ => None,
    }
}

fn name_of(context: &Context<'_>, item: ItemLocation) -> String {
    let tree = hir::item_tree(context.db, item.container);
    tree.item(item.item).name.to_string()
}

/// The class declaration in its own file.
fn node_of<'a>(there: &'a Context<'_>, class: ItemLocation) -> Result<SyntaxNode<'a>, String> {
    let map = hir::file_item_source_map(there.db, there.source);
    let range = map.ranges(class.item).name_range;
    let name = there.node_at(range);
    let node = name.and_then(|name| ancestors(name).find(|n| n.kind().ends_with("_declaration")));
    node.ok_or_else(|| "a class isn't readable".to_owned())
}

/// More members at the end of a class, which may have none yet.
fn added(there: &Context<'_>, class: SyntaxNode<'_>, code: &str) -> TextEdit {
    let indent = there.indent(class.start_byte());
    let body = syntax::named_children(class).find(|n| n.kind().ends_with("class_body"));
    match body {
        Some(body) => super::at_end(there, body, code, indent),
        None => insert(class.end_byte(), format!(" {{\n{code}\n{indent}}}")),
    }
}

/// What the members of a class are indented with.
fn member_indent(there: &Context<'_>, class: SyntaxNode<'_>) -> String {
    let body = syntax::named_children(class).find(|n| n.kind().ends_with("class_body"));
    let first = body.and_then(|body| syntax::named_children(body).next());
    let text = there.parse.text();
    match first {
        Some(first) if !text[class.start_byte()..first.start_byte()].contains('\n') => {}
        Some(first) => return there.indent(first.start_byte()).to_owned(),
        None => {}
    }
    let step = if text.contains("\n  ") && !text.contains("\n    ") {
        "  "
    } else {
        "    "
    };
    format!("{}{step}", there.indent(class.start_byte()))
}

/// Fails when the code says a type parameter of the class.
fn without_parameters(
    context: &Context<'_>,
    member: &Selected<'_>,
    code: SyntaxNode<'_>,
) -> Result<(), String> {
    let tree = hir::file_item_tree(context.db, context.source);
    let parameters = &tree.item(member.class.item).type_parameters;
    let used = parameters.iter().find(|p| {
        syntax::descendants(code)
            .any(|n| n.kind() == "type_identifier" && context.text(n) == p.name.to_string())
    });
    match used {
        Some(used) => Err(format!(
            "it uses the type parameter `{}` of the class",
            used.name
        )),
        None => Ok(()),
    }
}

/// A member without its body, and what the one with the body has to change to override it.
struct Head {
    text: String,
    edits: Vec<TextEdit>,
    imports: Vec<String>,
}

/// `Outer.` for the name of a class inside of `Outer`.
fn class_around(context: &Context<'_>, name: SyntaxNode<'_>) -> Option<String> {
    let path = hir::Path::new([hir::Name::new(context.text(name))]);
    let found = hir::resolve_type_path(context.db, context.source, &path, name.start_byte());
    let hir::Resolution::Declaration(found) = found else {
        return None;
    };
    // One that is imported by its name needs no more than the import.
    if found.file() != Some(context.source) {
        return None;
    }
    let tree = hir::item_tree(context.db, found.container);
    let mut out = String::new();
    let mut above = tree.item(found.item).parent;
    while let Some(class) = above {
        out.insert_str(0, &format!("{}.", tree.item(class).name));
        above = tree.item(class).parent;
    }
    (!out.is_empty()).then_some(out)
}

/// The head as it is written in `there`.
fn head(
    context: &Context<'_>,
    there: &Context<'_>,
    node: SyntaxNode<'_>,
    location: ItemLocation,
) -> Result<Head, String> {
    let types = Types::new(context.db, context.source);
    let tree = hir::file_item_tree(context.db, context.source);
    let item = tree.item(location.item);
    let mut imports = Vec::new();
    let mut edits = Vec::new();
    let mut shown = |ty: &hir::Ty| {
        if ty.has_unknown_part() || ty.is_error() {
            return Err(format!("the type of `{}` isn't known", item.name));
        }
        let parts = hir::display_type_parts(context.db, ty);
        let mut classes = parts.into_iter().filter_map(|part| part.class);
        if let Some(class) = classes.find(|c| !hir::sees(context.db, there.source, *c)) {
            return Err(format!(
                "its type has `{}`, which is in a module that can't be used there",
                name_of(context, class)
            ));
        }
        let (text, needed) = there.written(ty);
        imports.extend(needed);
        Ok(text)
    };
    let is_function = node.kind() == "function_declaration";
    let keyword = match is_function {
        true => syntax::token(node, "fun"),
        false => syntax::named_children(node).find(|n| n.kind() == "binding_pattern_kind"),
    };
    let keyword = keyword.ok_or("it isn't readable")?;
    edits.push(insert(keyword.start_byte(), "override "));
    let kinds = [
        (Modifiers::SUSPEND, "suspend "),
        (Modifiers::OPERATOR, "operator "),
        (Modifiers::INFIX, "infix "),
    ];
    let kinds = kinds.iter().filter(|(m, _)| item.modifiers.contains(*m));
    let kinds: String = kinds.map(|(_, word)| *word).collect();
    let mut text;
    if is_function {
        let body = syntax::named_children(node).find(|n| n.kind() == "function_body");
        let end = body.map_or(node.end_byte(), |body| body.start_byte());
        text = context.parse.text()[keyword.start_byte()..end]
            .trim_end()
            .to_owned();
        // Classes inside of the class are named with it from outside.
        let head = syntax::named_children(node).filter(|n| n.kind() != "function_body");
        let mut nested: Vec<(usize, String)> = head
            .flat_map(syntax::descendants)
            .filter(|n| n.kind() == "type_identifier" && n.prev_named_sibling().is_none())
            .filter(|n| n.start_byte() >= keyword.start_byte())
            .filter_map(|n| Some((n.start_byte(), class_around(context, n)?)))
            .collect();
        nested.sort();
        for (at, around) in nested.into_iter().rev() {
            text.insert_str(at - keyword.start_byte(), &around);
        }
        let is_value = body.is_some_and(|body| syntax::has_token(body, "="));
        if is_value && super::extract::written_result(node).is_none() {
            let signature = types.signature(hir::Callable::Function(location));
            let signature = signature.ok_or("its type isn't known")?;
            text.push_str(&format!(": {}", shown(&signature.result)?));
        }
        let list = syntax::named_children(node).find(|n| n.kind() == "function_value_parameters");
        let mut last = None;
        for child in list.into_iter().flat_map(syntax::named_children) {
            match child.kind() {
                "parameter" => last = Some(child),
                "parameter_modifiers" | "line_comment" | "multiline_comment" => {}
                // Only the declaration that is overridden has the values.
                _ => {
                    names_of_others(context, child)?;
                    if let Some(parameter) = last.take() {
                        let range = TextRange::new(parameter.end_byte(), child.end_byte());
                        edits.push(TextEdit {
                            range,
                            new_text: String::new(),
                        });
                    }
                }
            }
        }
    } else {
        let ItemKind::Property { mutable } = item.kind else {
            return Err("it isn't a property".to_owned());
        };
        let hides_setter = syntax::named_children(node)
            .find(|n| n.kind() == "setter")
            .is_some_and(|setter| {
                syntax::descendants(setter).any(|n| n.kind() == "visibility_modifier")
            });
        let word = if mutable && !hides_setter {
            "var"
        } else {
            "val"
        };
        let receiver = syntax::named_children(node).find(|n| n.kind() == "receiver_type");
        let receiver = receiver.map_or(String::new(), |r| format!("{}.", context.text(r)));
        let name = syntax::names::escaped_path(item.name.as_str());
        let ty = shown(&types.property_type(location))?;
        text = format!("{word} {receiver}{name}: {ty}");
    }
    text.insert_str(0, &kinds);
    Ok(Head {
        text,
        edits,
        imports,
    })
}

/// Lets a file use what the head of a member says.
fn import_head(
    changes: &mut Changes<'_, '_>,
    context: &Context<'_>,
    node: SyntaxNode<'_>,
    file: FileId,
) -> Result<(), String> {
    let parts = syntax::named_children(node);
    for part in parts.filter(|n| !matches!(n.kind(), "function_body" | "modifiers")) {
        let is_value = node.kind() == "property_declaration"
            && !matches!(part.kind(), "variable_declaration" | "receiver_type");
        if !is_value {
            changes.import_for(context, part, file)?;
        }
    }
    Ok(())
}

/// An interface with what a class shows, which the class then implements. The name that is chosen
/// can have the members after it: `Store(load, save)`.
fn extract_interface(context: &Context<'_>) -> Option<Offer> {
    let name = context.target_name()?;
    let node = name.parent()?;
    let is_class = matches!(node.kind(), "class_declaration" | "object_declaration");
    if !is_class || syntax::has_token(node, "interface") {
        return None;
    }
    let map = hir::file_item_source_map(context.db, context.source);
    let tree = hir::file_item_tree(context.db, context.source);
    let class = map.item_at(TextRange::of(node))?;
    if matches!(
        tree.item(class).kind,
        ItemKind::Class(ClassKind::Annotation | ClassKind::Interface)
    ) {
        return None;
    }
    let body = syntax::named_children(node).find(|n| n.kind().ends_with("class_body"));
    let constructor = syntax::named_children(node).find(|n| n.kind() == "primary_constructor");
    let inside = constructor.into_iter().chain(body);
    let hidden = [Modifiers::OVERRIDE, Modifiers::INLINE, Modifiers::CONST];
    let members: Vec<(SyntaxNode<'_>, ItemLocation, String)> = inside
        .flat_map(syntax::named_children)
        .filter(|n| {
            matches!(
                n.kind(),
                "function_declaration" | "property_declaration" | "class_parameter"
            )
        })
        .filter_map(|n| {
            let name = match n.kind() {
                "property_declaration" => {
                    let variable =
                        syntax::named_children(n).find(|n| n.kind() == "variable_declaration")?;
                    syntax::named_children(variable).find(|n| is_name(*n))?
                }
                _ => syntax::named_children(n).find(|n| is_name(*n))?,
            };
            let name = TextRange::of(name);
            let children = tree.item(class).children.iter();
            let item = children.copied().find(|c| {
                matches!(
                    tree.item(*c).kind,
                    ItemKind::Function | ItemKind::Property { .. }
                ) && map.ranges(*c).name_range == name
            })?;
            let found = tree.item(item);
            let is_shown = found.visibility == Visibility::Public
                && !hidden.iter().any(|m| found.modifiers.contains(*m));
            let location = ItemLocation::in_file(context.source, item);
            is_shown.then(|| (n, location, found.name.to_string()))
        })
        .collect();
    if members.is_empty() {
        return None;
    }
    let own = context.text(name);
    let suggested = format!("{own}Api");
    let wanted = context.name.as_deref().unwrap_or(&suggested);
    let change = interface(context, node, &members, wanted);
    let offer = Offer::new(
        "extract.interface",
        "Extract an interface, as in `Name` or `Name(member, member)`",
        "refactor.extract",
        change,
    );
    Some(offer.named(&suggested))
}

fn interface(
    context: &Context<'_>,
    node: SyntaxNode<'_>,
    members: &[(SyntaxNode<'_>, ItemLocation, String)],
    wanted: &str,
) -> Change {
    let (name, chosen) = match wanted.split_once('(') {
        Some((name, list)) => {
            let list = list.trim_end().trim_end_matches(')').split(',');
            let list: Vec<&str> = list.map(str::trim).filter(|n| !n.is_empty()).collect();
            (name.trim(), Some(list))
        }
        None => (wanted.trim(), None),
    };
    if !syntax::names::is_plain_identifier(name) {
        return Err(format!("`{name}` is no name for an interface"));
    }
    let tree = hir::file_item_tree(context.db, context.source);
    let is_taken = context.db.all_files().into_iter().any(|file| {
        let other = hir::file_item_tree(context.db, file);
        other.package == tree.package
            && other
                .indexed_items()
                .any(|(_, i)| i.parent.is_none() && i.name.as_str() == name)
    });
    if is_taken {
        return Err(format!("the package has a `{name}` already"));
    }
    let known: Vec<&str> = members.iter().map(|(.., name)| name.as_str()).collect();
    let unknown = chosen.iter().flatten().find(|n| !known.contains(n));
    if let Some(unknown) = unknown {
        return Err(format!(
            "there is no public `{unknown}`; there are {}",
            known.join(", ")
        ));
    }
    let indent = context.indent(node.start_byte());
    let inner = member_indent(context, node);
    let mut edits = Vec::new();
    let mut imports = Vec::new();
    let mut lines = Vec::new();
    for (member, location, name) in members {
        if chosen.as_ref().is_some_and(|c| !c.contains(&name.as_str())) {
            continue;
        }
        let head = head(context, context, *member, *location)?;
        let from = context.indent(member.start_byte());
        lines.push(format!(
            "{inner}{}",
            head.text
                .replace(&format!("\n{from}"), &format!("\n{inner}"))
        ));
        edits.extend(head.edits);
        imports.extend(head.imports);
    }
    if lines.is_empty() {
        return Err("choose at least one member".to_owned());
    }
    let part = |kind: &'static str| syntax::named_children(node).filter(move |n| n.kind() == kind);
    let written = part("type_parameters").next();
    let everything = lines.join("\n");
    let parameters: Vec<&str> = written
        .into_iter()
        .flat_map(syntax::named_children)
        .filter(|n| n.kind() == "type_parameter")
        .filter_map(|p| syntax::named_children(p).find(|n| n.kind() == "type_identifier"))
        .map(|n| context.text(n))
        .collect();
    let is_generic = parameters.iter().any(|p| has_word(&everything, p));
    let (generics, arguments, bounds) = match written.filter(|_| is_generic) {
        Some(written) => (
            context.text(written).to_owned(),
            format!("<{}>", parameters.join(", ")),
            part("type_constraints")
                .next()
                .map_or(String::new(), |b| format!(" {}", context.text(b))),
        ),
        None => Default::default(),
    };
    let item_visibility = {
        let map = hir::file_item_source_map(context.db, context.source);
        let class = map
            .item_at(TextRange::of(node))
            .ok_or("it isn't readable")?;
        tree.item(class).visibility
    };
    let visibility = match item_visibility {
        Visibility::Internal => "internal ",
        Visibility::Private => "private ",
        _ => "",
    };
    let code = format!(
        "{visibility}interface {name}{generics}{bounds} {{\n{everything}\n{indent}}}\n\n{indent}"
    );
    // The new interface stands next to the outermost class, where all can see it.
    let is_top = node.parent().is_some_and(|p| p.kind() == "source_file");
    if !is_top && item_visibility == Visibility::Private {
        return Err("it is private in another class".to_owned());
    }
    edits.push(insert(first_byte(context, node), code));
    let last = part("delegation_specifier").last();
    let edit = match last {
        Some(last) => insert(last.end_byte(), format!(", {name}{arguments}")),
        None => {
            let before = ["primary_constructor", "type_parameters"];
            let before = before.iter().find_map(|kind| part(kind).next());
            let before = before.or_else(|| {
                syntax::named_children(node)
                    .find(|n| matches!(n.kind(), "type_identifier" | "simple_identifier"))
            });
            let before = before.ok_or("the class isn't readable")?;
            insert(before.end_byte(), format!(" : {name}{arguments}"))
        }
    };
    edits.push(edit);
    edits.extend(context.import_edits(imports));
    Ok(context.change(edits))
}

/// Moves a member, and what it needs, to a class above. An interface gets the declaration only,
/// and so does a class with `abstract` before its name.
fn pull_up(context: &Context<'_>, member: &Selected<'_>) -> Option<Offer> {
    let types = Types::new(context.db, context.source);
    let above = types.all_supertypes(&types.self_type(member.class));
    let above: Vec<ItemLocation> = above
        .iter()
        .skip(1)
        .map(|ty| ty.class)
        .filter(|class| kotlin_file(context, *class).is_some())
        .collect();
    // What overrides is above already.
    let tree = hir::file_item_tree(context.db, context.source);
    let modifiers = tree.item(member.location.item).modifiers;
    if modifiers.contains(Modifiers::OVERRIDE) {
        return None;
    }
    let first = name_of(context, *above.first()?);
    let wanted = context.name.as_deref().unwrap_or(&first).trim();
    let (wanted, only_head) = match wanted.strip_prefix("abstract ") {
        Some(wanted) => (wanted.trim(), true),
        None => (wanted, false),
    };
    let target = above
        .iter()
        .copied()
        .find(|class| name_of(context, *class) == wanted);
    let change = match target {
        Some(target) => pulled_up(context, &types, member, target, only_head),
        None => {
            let all: Vec<String> = above.iter().map(|c| name_of(context, *c)).collect();
            Err(format!(
                "`{wanted}` is no class above it; there are {}",
                all.join(", ")
            ))
        }
    };
    let title = "Move up to a class above, as in `Base` or `abstract Base`";
    let offer = Offer::new("pull.up", title, "refactor.move", change);
    Some(offer.named(&first))
}

fn pulled_up(
    context: &Context<'_>,
    types: &Types<'_>,
    member: &Selected<'_>,
    target: ItemLocation,
    only_head: bool,
) -> Change {
    let tree = hir::file_item_tree(context.db, context.source);
    let item = tree.item(member.location.item);
    let name = item.name.to_string();
    let file = kotlin_file(context, target).ok_or("the class above isn't Kotlin")?;
    let target_tree = hir::item_tree(context.db, target.container);
    let target_item = target_tree.item(target.item);
    let is_interface = matches!(target_item.kind, ItemKind::Class(ClassKind::Interface));
    let can_be_abstract = is_interface
        || [Modifiers::ABSTRACT, Modifiers::SEALED]
            .iter()
            .any(|m| target_item.modifiers.contains(*m));
    if only_head && !can_be_abstract {
        return Err(format!("`{}` isn't abstract", target_item.name));
    }
    let above = types.all_members(&hir::Ty::Class(types.self_type(target)));
    if above.iter().any(|m| name_of(context, m.location) == name) {
        return Err(format!("`{}` has a `{name}` already", target_item.name));
    }
    // Another class below would now override it by accident.
    for other in hir::implementations(context.db, target) {
        let below = hir::item_tree(context.db, other.container);
        let has_it = !below.named(Some(other.item), item.name).is_empty();
        if other != member.class && has_it {
            return Err(format!(
                "`{}`, which is below too, has a `{name}`",
                below.item(other.item).name
            ));
        }
    }
    let mut changes = Changes::new(context);
    let there = changes.context(file)?;
    let class = node_of(&there, target)?;
    let inner = member_indent(&there, class);

    if only_head || is_interface {
        if item.visibility != Visibility::Public
            && (is_interface || item.visibility == Visibility::Private)
        {
            return Err("it isn't public".to_owned());
        }
        without_head_parameters(context, member)?;
        // The others would have to implement it.
        let mut below = hir::implementations(context.db, target).into_iter();
        let own = |class: &ItemLocation| {
            *class == member.class
                || types
                    .all_supertypes(&types.self_type(*class))
                    .iter()
                    .any(|above| above.class == member.class)
        };
        let open = |class: &ItemLocation| {
            let tree = hir::item_tree(context.db, class.container);
            let item = tree.item(class.item);
            matches!(item.kind, ItemKind::Class(ClassKind::Interface))
                || [Modifiers::ABSTRACT, Modifiers::SEALED]
                    .iter()
                    .any(|m| item.modifiers.contains(*m))
        };
        if let Some(other) = below.find(|class| !own(class) && !open(class)) {
            return Err(format!(
                "`{}` would have to implement it too",
                name_of(context, other)
            ));
        }
        let head = head(context, &there, member.node, member.location)?;
        let word = match (is_interface, item.visibility) {
            (true, _) => "",
            (false, Visibility::Protected) => "protected abstract ",
            (false, Visibility::Internal) => "internal abstract ",
            (false, _) => "abstract ",
        };
        let own_indent = context.indent(member.node.start_byte());
        let text = head
            .text
            .replace(&format!("\n{own_indent}"), &format!("\n{inner}"));
        let code = format!("{inner}{word}{text}");
        changes.edit(file, added(&there, class, &code));
        for edit in head.edits {
            changes.edit(context.file(), edit);
        }
        if file != context.file() {
            import_head(&mut changes, context, member.node, file)?;
            for import in head.imports {
                changes.import(file, import);
            }
        }
        return Ok(changes.finish());
    }

    // With the members of the class that it needs, and those that these need.
    let mut moving = vec![*member];
    let mut next = 0;
    while let Some(part) = moving.get(next).copied() {
        next += 1;
        without_parameters(context, member, part.node)?;
        for needed in needed_of(context, member, part.node)? {
            if moving.iter().all(|m| m.location != needed.location) {
                let needed_item = tree.item(needed.location.item);
                if needed_item.modifiers.contains(Modifiers::OVERRIDE) {
                    return Err(format!(
                        "it needs `{}`, which overrides a member",
                        needed_item.name
                    ));
                }
                if above
                    .iter()
                    .any(|m| name_of(context, m.location) == needed_item.name.to_string())
                {
                    return Err(format!(
                        "it needs `{}`, and `{}` has another",
                        needed_item.name, target_item.name
                    ));
                }
                moving.push(needed);
            }
        }
    }
    moving.sort_by_key(|m| m.node.start_byte());
    changes.moving = moving.iter().map(|m| m.location).collect();
    let mut parts = Vec::new();
    let mut removed: Vec<TextEdit> = Vec::new();
    for part in &moving {
        let range = TextRange::of(part.node);
        let stays = names(member.class_node).any(|n| {
            let is_moved = moving
                .iter()
                .any(|m| TextRange::of(m.node).contains_range(TextRange::of(n)));
            !is_moved && context.declaration(n) == Some(part.location)
        });
        let start = first_byte(context, part.node);
        let from = context.indent(part.node.start_byte());
        let literal = long_strings(context, part.node);
        let mut code = context.parse.text()[start..part.node.end_byte()].to_owned();
        let is_private = tree.item(part.location.item).visibility == Visibility::Private;
        if is_private && (stays || part.location == member.location) {
            let word = syntax::descendants(part.node).find(|n| {
                n.kind() == "visibility_modifier"
                    && ancestors(*n).nth(2).map(|n| TextRange::of(n)) == Some(range)
            });
            let word = word.ok_or("it isn't readable")?;
            let at = word.start_byte() - start..word.end_byte() - start;
            code.replace_range(at, "protected");
        }
        let shifted = literal.to_vec();
        parts.push(format!(
            "{inner}{}",
            reindented(&code, start, from, &inner, &shifted)
        ));
        let edit = super::inline::removed(context, part.node);
        // Both can take the empty line between them.
        match removed.last_mut() {
            Some(last) if edit.range.start <= last.range.end => last.range.end = edit.range.end,
            _ => removed.push(edit),
        }
        if file != context.file() {
            changes.import_for(context, part.node, file)?;
        }
    }
    for edit in removed {
        changes.edit(context.file(), edit);
    }
    changes.edit(file, added(&there, class, &parts.join("\n\n")));
    Ok(changes.finish())
}

fn without_head_parameters(context: &Context<'_>, member: &Selected<'_>) -> Result<(), String> {
    let parts = syntax::named_children(member.node);
    for part in parts.filter(|n| n.kind() != "function_body") {
        without_parameters(context, member, part)?;
    }
    Ok(())
}

/// The other members of the class that the code uses; fails for what can't leave the class.
fn needed_of<'a>(
    context: &'a Context<'_>,
    member: &Selected<'a>,
    code: SyntaxNode<'a>,
) -> Result<Vec<Selected<'a>>, String> {
    let tree = hir::file_item_tree(context.db, context.source);
    let map = hir::file_item_source_map(context.db, context.source);
    let mut out = Vec::new();
    for node in syntax::descendants(code) {
        let parent = node.parent().map_or("", |p| p.kind());
        match node.kind() {
            "super_expression" => return Err("it uses `super`".to_owned()),
            "this_expression" if parent != "navigation_expression" => {
                return Err("it passes `this` on, which has another type above".to_owned());
            }
            _ => {}
        }
        let found = match node.kind() {
            "type_identifier" => {
                let path = hir::Path::new([hir::Name::new(context.text(node))]);
                match hir::resolve_type_path(context.db, context.source, &path, node.start_byte()) {
                    hir::Resolution::Declaration(found) => Some(found),
                    _ => None,
                }
            }
            _ if is_name(node) => context.declaration(node),
            _ => None,
        };
        let Some(found) = found.filter(|d| d.file() == Some(context.source)) else {
            continue;
        };
        if TextRange::of(code).contains_range(map.ranges(found.item).range) {
            continue;
        }
        // Whether it is of this class, or of one inside.
        let mut above = tree.item(found.item).parent;
        while above.is_some_and(|id| id != member.class.item) {
            above = above.and_then(|id| tree.item(id).parent);
        }
        if above.is_none() {
            continue;
        }
        let range = map.ranges(found.item).name_range;
        let place = context.node_at(range).and_then(|name| {
            let mut node = name.parent()?;
            if node.kind() == "variable_declaration" {
                node = node.parent()?;
            }
            Selected::at(context, node)
        });
        match place.filter(|p| p.class == member.class) {
            Some(place) => out.push(place),
            None => {
                return Err(format!(
                    "it uses `{}` of the class, which can't be moved with it",
                    tree.item(found.item).name
                ));
            }
        }
    }
    Ok(out)
}

/// Moves a member to all the classes directly below.
fn push_down(context: &Context<'_>, member: &Selected<'_>) -> Option<Offer> {
    let below = hir::direct_subclasses(context.db, member.class);
    if below.is_empty() {
        return None;
    }
    let title = match below.len() {
        1 => format!("Move down to `{}`", name_of(context, below[0])),
        n => format!("Move down to the {n} classes below"),
    };
    let change = pushed_down(context, member, &below);
    Some(Offer::new("push.down", &title, "refactor.move", change))
}

fn pushed_down(context: &Context<'_>, member: &Selected<'_>, below: &[ItemLocation]) -> Change {
    let tree = hir::file_item_tree(context.db, context.source);
    let item = tree.item(member.location.item);
    let node = member.node;
    if item.modifiers.contains(Modifiers::ABSTRACT)
        || item.modifiers.contains(Modifiers::OVERRIDE)
        || hir::override_family(context.db, member.location).len() > 1
    {
        return Err("it is more than one member: it is overridden or overrides another".to_owned());
    }
    overrides_unknown(context, member.location.item)?;
    not_in_java(context, member.location.item)?;
    without_parameters(context, member, node)?;
    // What is private to the class can't be used from below.
    for name in names(node) {
        let private = context.declaration(name).filter(|d| {
            let tree = hir::item_tree(context.db, d.container);
            let item = tree.item(d.item);
            item.visibility == Visibility::Private && item.parent.is_some()
        });
        if private.is_some_and(|d| d != member.location) {
            return Err(format!(
                "it uses `{}`, which is private to the class",
                context.text(name)
            ));
        }
    }
    let mut changes = Changes::new(context);
    let all_below = hir::implementations(context.db, member.class);
    let name = names(node)
        .find(|n| {
            TextRange::of(*n) == {
                let map = hir::file_item_source_map(context.db, context.source);
                map.ranges(member.location.item).name_range
            }
        })
        .ok_or("it isn't readable")?;
    let own_range = TextRange::of(node);
    for used in references(context.db, context.file(), name.start_byte(), false) {
        if used.file == context.file() && own_range.contains_range(used.range) {
            continue;
        }
        let there = changes.context(used.file)?;
        let at = there
            .node_at(used.range)
            .ok_or("a use of it wasn't found")?;
        let is_below = match is_unqualified(at) {
            true => {
                let map = hir::file_item_source_map(there.db, there.source);
                all_below.iter().any(|class| {
                    kotlin_file(context, *class) == Some(used.file)
                        && map.ranges(class.item).range.contains_range(used.range)
                })
            }
            false => {
                let object = at
                    .parent()
                    .and_then(|suffix| suffix.parent())
                    .and_then(|chain| syntax::named_children(chain).next());
                let class = object.and_then(|object| there.type_of(object));
                let class = class.as_ref().and_then(|ty| ty.class()).map(|c| c.class);
                class.is_some_and(|class| all_below.contains(&class))
            }
        };
        if !is_below {
            let line = there.parse.text()[..used.range.start as usize]
                .matches('\n')
                .count()
                + 1;
            let package = hir::file_item_tree(there.db, there.source)
                .package
                .to_string();
            let place = match used.file == context.file() {
                true => String::new(),
                false => format!(" of a file of `{package}`"),
            };
            return Err(format!(
                "line {line}{place} uses it on the class above, not on one below"
            ));
        }
    }
    let start = first_byte(context, node);
    let code = context.parse.text()[start..node.end_byte()].to_owned();
    let from = context.indent(node.start_byte());
    let literal = long_strings(context, node);
    for class in below {
        let file = kotlin_file(context, *class)
            .ok_or_else(|| format!("`{}` isn't Kotlin", name_of(context, *class)))?;
        let there = changes.context(file)?;
        let place = node_of(&there, *class)?;
        let inner = member_indent(&there, place);
        let text = reindented(&code, start, from, &inner, &literal);
        changes.edit(file, added(&there, place, &format!("{inner}{text}")));
        if file != context.file() {
            changes.import_for(context, node, file)?;
        }
    }
    changes.edit(context.file(), super::inline::removed(context, node));
    Ok(changes.finish())
}
