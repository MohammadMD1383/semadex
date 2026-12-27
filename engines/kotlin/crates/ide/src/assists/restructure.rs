//! semadex: a boolean that says the opposite, parameters that become one object, and a name for a
//! type.

use hir::SourceDatabase;
use hir::{FileId, ItemContainer, ItemId, ItemLocation, Language, Modifiers, Visibility};
use syntax::{SyntaxNode, TextRange};

use super::java::{JavaChange, tell_java};
use super::{
    Change, Changes, Context, Offer, ancestors, first_byte, has_word, insert, is_name,
    is_unqualified, names, names_of_others, overrides_unknown, replace,
};
use crate::diagnostics::TextEdit;
use crate::references::references;

/// The declaration that a name is of, with the name.
fn declared<'a>(context: &'a Context<'_>) -> Option<(SyntaxNode<'a>, SyntaxNode<'a>)> {
    let name = context.target_name()?;
    let mut declaration = name.parent()?;
    if declaration.kind() == "variable_declaration" {
        declaration = declaration.parent()?;
    }
    let own = syntax::named_children(declaration)
        .flat_map(|n| match n.kind() {
            "variable_declaration" => syntax::named_children(n).collect(),
            _ => vec![n],
        })
        .find(|n| is_name(*n))?;
    (own == name).then_some((declaration, name))
}

/// The declaration with this name in the file, when it is one of a class or of the file.
fn item_named(context: &Context<'_>, name: SyntaxNode<'_>) -> Option<ItemId> {
    let map = hir::file_item_source_map(context.db, context.source);
    let tree = hir::file_item_tree(context.db, context.source);
    let range = TextRange::of(name);
    let mut all = tree.indexed_items();
    all.find(|(item, _)| map.ranges(*item).name_range == range)
        .map(|(item, _)| item)
}

/// A declaration with all that it overrides and that overrides it, each with its name.
fn family(
    context: &Context<'_>,
    name: SyntaxNode<'_>,
    changes: &mut Changes<'_>,
    in_java: JavaChange,
) -> Result<Vec<(FileId, TextRange)>, String> {
    let mut out = vec![(context.file(), TextRange::of(name))];
    let Some(item) = item_named(context, name) else {
        return match super::says_override(context, name) {
            true => Err("change the declaration that it overrides, and it follows".to_owned()),
            false => Ok(out),
        };
    };
    let tree = hir::file_item_tree(context.db, context.source);
    let modifiers = tree.item(item).modifiers;
    if modifiers.contains(Modifiers::EXPECT) || modifiers.contains(Modifiers::ACTUAL) {
        return Err("it is `expect` or `actual`, and has to change on each platform".to_owned());
    }
    let changes_java = context.java.is_some() && matches!(in_java, JavaChange::Invert { .. });
    tell_java(context, item, in_java)?;
    overrides_unknown(context, item)?;
    let own = ItemLocation::in_file(context.source, item);
    let members = hir::override_family(context.db, own);
    let old = tree.item(item).name;
    for local in crate::references::local_overrides(context.db, &members, old.as_str()) {
        out.push((local.file, local.range));
    }
    for member in &members {
        super::on_one_platform(context, *member)?;
        let ItemContainer::File(file) = member.container else {
            return Err("it overrides a member of a library".to_owned());
        };
        if file.language(context.db) != Language::Kotlin {
            if changes_java {
                continue;
            }
            return Err("it overrides a member of Java, or Java overrides it".to_owned());
        }
        let file = file.file_id(context.db);
        let there = changes.context(file)?;
        let map = hir::file_item_source_map(there.db, there.source);
        let found = (file, map.ranges(member.item).name_range);
        if !out.contains(&found) {
            out.push(found);
        }
    }
    Ok(out)
}

fn line_of(context: &Context<'_>, node: SyntaxNode<'_>) -> usize {
    let before = &context.parse.text()[..node.start_byte()];
    before.matches('\n').count() + 1
}

/// The expression that a name is the last part of: `cart.isOpen()` for `isOpen`.
fn whole(name: SyntaxNode<'_>) -> SyntaxNode<'_> {
    let mut node = name;
    if let Some(suffix) = node.parent().filter(|p| p.kind() == "navigation_suffix")
        && let Some(chain) = suffix.parent()
    {
        node = chain;
    }
    let call = node.parent().filter(|p| p.kind() == "call_expression");
    match call.filter(|call| syntax::named_children(*call).next() == Some(node)) {
        Some(call) => call,
        None => node,
    }
}

// --- a boolean that says the opposite -----------------------------------

/// Gives a boolean the opposite meaning, everywhere it is set and read.
pub(super) fn invert(context: &Context<'_>) -> Option<Offer> {
    let (declaration, name) = declared(context)?;
    if !is_boolean(context, declaration) {
        return None;
    }
    let own = context.text(name).trim_matches('`');
    let suggested = opposite(own);
    let change = context
        .name_or(&suggested)
        .and_then(|new| inverted(context, name, &new));
    let title = "Invert the boolean, with everything that sets and reads it";
    Some(Offer::new("invert", title, "refactor.rewrite", change).named(&suggested))
}

/// `isNotOpen` for `isOpen`, and the other way round.
fn opposite(name: &str) -> String {
    for word in ["is", "has", "can", "should", "was"] {
        let Some(rest) = name.strip_prefix(word) else {
            continue;
        };
        if let Some(rest) = rest.strip_prefix("Not") {
            return format!("{word}{rest}");
        }
        if rest.starts_with(char::is_uppercase) {
            return format!("{word}Not{rest}");
        }
    }
    let mut letters = name.chars();
    let first = letters.next().map(|c| c.to_ascii_uppercase());
    format!(
        "not{}",
        first.into_iter().chain(letters).collect::<String>()
    )
}

fn is_boolean(context: &Context<'_>, declaration: SyntaxNode<'_>) -> bool {
    let is_type = |n: &SyntaxNode<'_>| syntax::ast::kotlin::is_type(*n);
    let written = match declaration.kind() {
        "function_declaration" => super::extract::written_result(declaration),
        "property_declaration" => syntax::named_children(declaration)
            .find(|n| n.kind() == "variable_declaration")
            .and_then(|n| syntax::named_children(n).find(is_type)),
        "parameter" | "class_parameter" => syntax::named_children(declaration).find(is_type),
        _ => return false,
    };
    match written {
        Some(written) => context.text(written) == "Boolean",
        None => {
            let values = values_of(context, declaration).unwrap_or_default();
            let known = |value: &SyntaxNode<'_>| {
                let ty = context.type_of(*value);
                ty.is_some_and(|ty| context.written(&ty).0 == "Boolean")
            };
            !values.is_empty() && values.iter().all(known)
        }
    }
}

/// What a declaration gives: its value, or what it returns.
fn values_of<'a>(
    context: &'a Context<'_>,
    declaration: SyntaxNode<'a>,
) -> Result<Vec<SyntaxNode<'a>>, String> {
    let mut out = Vec::new();
    match declaration.kind() {
        "function_declaration" => {
            let name = syntax::named_children(declaration).find(|n| is_name(*n));
            let name = name.map_or("", |n| context.text(n));
            returned(context, declaration, name, &mut out)?;
        }
        "property_declaration" => {
            for part in syntax::named_children(declaration) {
                match part.kind() {
                    "getter" => returned(context, part, "", &mut out)?,
                    "setter"
                        if syntax::named_children(part).any(|n| n.kind() == "function_body") =>
                    {
                        return Err("it has a setter of its own".to_owned());
                    }
                    "property_delegate" => return Err("another object holds its value".to_owned()),
                    _ => {}
                }
            }
            let equals = syntax::token(declaration, "=");
            let value = equals.and_then(|equals| {
                syntax::named_children(declaration).find(|n| n.start_byte() > equals.start_byte())
            });
            out.extend(value.filter(|v| !matches!(v.kind(), "getter" | "setter")));
            // The accessors can stand beside the property.
            let mut next = syntax::next_named_sibling(declaration);
            while let Some(accessor) = next.filter(|n| matches!(n.kind(), "getter" | "setter")) {
                let has_body =
                    syntax::named_children(accessor).any(|n| n.kind() == "function_body");
                match accessor.kind() {
                    "getter" => returned(context, accessor, "", &mut out)?,
                    _ if has_body => return Err("it has a setter of its own".to_owned()),
                    _ => {}
                }
                next = syntax::next_named_sibling(accessor);
            }
        }
        "class_parameter" => {
            if syntax::has_token(declaration, "=") {
                out.extend(syntax::named_children(declaration).last());
            }
        }
        "parameter" => {
            let next = syntax::next_named_sibling(declaration);
            let is_value = |n: &SyntaxNode<'_>| {
                !matches!(n.kind(), "parameter" | "parameter_modifiers")
                    && !n.kind().ends_with("_comment")
            };
            out.extend(next.filter(is_value));
        }
        _ => {}
    }
    Ok(out)
}

/// The values that `return` and `=` give in a function or a getter.
fn returned<'a>(
    context: &Context<'_>,
    function: SyntaxNode<'a>,
    name: &str,
    out: &mut Vec<SyntaxNode<'a>>,
) -> Result<(), String> {
    let Some(body) = syntax::named_children(function).find(|n| n.kind() == "function_body") else {
        return Ok(());
    };
    if syntax::has_token(body, "=") {
        out.extend(syntax::named_children(body).last());
    }
    let mut left = vec![body];
    while let Some(node) = left.pop() {
        let is_other = matches!(
            node.kind(),
            "function_declaration" | "anonymous_function" | "class_declaration" | "object_literal"
        );
        if is_other {
            continue;
        }
        if node.kind() == "jump_expression" {
            let text = context.text(node);
            let label = text.strip_prefix("return@").map(|rest| {
                let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
                &rest[..end.unwrap_or(rest.len())]
            });
            if text.starts_with("return") && label.is_none_or(|label| label == name) {
                let value = syntax::named_children(node).last();
                out.push(value.ok_or("it returns without a value")?);
            }
        }
        left.extend(syntax::named_children(node));
    }
    Ok(())
}

/// What has to say the opposite, by file: twice is not at all.
#[derive(Default)]
struct Opposites(Vec<(FileId, TextRange)>);

impl Opposites {
    fn add(&mut self, file: FileId, node: SyntaxNode<'_>) {
        // `!open` is the opposite when `open` is.
        let mut node = node;
        while node.kind() == "prefix_expression" && syntax::has_token(node, "!") {
            match syntax::named_children(node).last() {
                Some(inner) => node = inner,
                None => break,
            }
        }
        let place = (file, TextRange::of(node));
        match self.0.iter().position(|known| *known == place) {
            Some(known) => {
                self.0.remove(known);
            }
            None => self.0.push(place),
        }
    }
}

fn inverted(context: &Context<'_>, name: SyntaxNode<'_>, new: &str) -> Change {
    let mut changes = Changes::new(context);
    let in_java = JavaChange::Invert {
        from: context.text(name).trim_matches('`').to_owned(),
        to: new.to_owned(),
    };
    let family = family(context, name, &mut changes, in_java)?;
    let (declaration, _) = declared(context).ok_or("it isn't readable")?;
    is_free(context, declaration, name, new)?;
    if declaration.kind() == "class_parameter" {
        not_taken_apart(context, declaration)?;
    }
    let old = context.text(name).trim_matches('`').to_owned();
    let mut opposites = Opposites::default();
    let mut uses = Vec::new();
    for (file, range) in &family {
        let there = changes.context(*file)?;
        let name = there
            .node_at(*range)
            .ok_or("a declaration of it isn't readable")?;
        let mut declaration = name.parent().ok_or("a declaration of it isn't readable")?;
        if declaration.kind() == "variable_declaration" {
            declaration = declaration.parent().ok_or("it isn't readable")?;
        }
        for value in values_of(&there, declaration)? {
            opposites.add(*file, value);
        }
        changes.edit(*file, replace(name, new));
        uses.extend(references(context.db, *file, range.start as usize, false));
    }
    // Its engine changes the Java code; what Kotlin calls by a type of Java is changed here.
    if let Some(item) = item_named(context, name) {
        let own = ItemLocation::in_file(context.source, item);
        for member in hir::override_family(context.db, own) {
            if let ItemContainer::File(file) = member.container
                && file.language(context.db) != Language::Kotlin
            {
                let used = crate::references::declaration_uses(context.db, member);
                uses.extend(used.into_iter().filter(|used| {
                    let source = context.db.source_file(used.file);
                    source.is_some_and(|it| it.language(context.db) == Language::Kotlin)
                }));
            }
        }
    }
    uses.sort();
    uses.dedup();
    uses.retain(|used| !family.contains(&(used.file, used.range)));
    for used in uses {
        let there = changes.context(used.file)?;
        let node = there
            .node_at(used.range)
            .ok_or("a use of it wasn't found")?;
        // An import under another name keeps that name.
        if there.text(node).trim_matches('`') != old {
            return Err(format!(
                "`{}` in line {} is another name for it",
                there.text(node),
                line_of(&there, node)
            ));
        }
        if ancestors(node).any(|n| n.kind() == "import_header") {
            changes.edit(used.file, replace(node, new));
            continue;
        }
        super::is_settled(&there, node)?;
        if node.kind() == "interpolated_identifier" {
            let start = node
                .prev_sibling()
                .map_or(node.start_byte(), |n| n.start_byte());
            let range = TextRange::new(start, node.end_byte());
            let new_text = format!("${{!{new}}}");
            changes.edit(used.file, TextEdit { range, new_text });
            continue;
        }
        let failed = |why: &str| Err(format!("line {} {why}", line_of(&there, node)));
        let expression = whole(node);
        let parent = expression.parent();
        let kind = parent.map_or("", |p| p.kind());
        let label = node.parent().filter(|p| {
            p.kind() == "value_argument"
                && syntax::has_token(*p, "=")
                && syntax::named_children(*p).next() == Some(node)
        });
        if let Some(argument) = label {
            let value = syntax::named_children(argument).last();
            opposites.add(used.file, value.ok_or("an argument isn't readable")?);
        } else if kind == "callable_reference"
            || node.parent().map(|p| p.kind()) == Some("callable_reference")
        {
            return failed("passes it on as a function");
        } else if ancestors(node)
            .take_while(|n| {
                n.start_byte() >= expression.start_byte() && n.end_byte() <= expression.end_byte()
            })
            .any(|n| n.kind() == "navigation_expression" && there.text(n).contains("?."))
        {
            return failed("uses it after `?.`, where it may be null");
        } else if crate::references::is_written(&there.parse, TextRange::of(node)) {
            let assignment = ancestors(node).find(|n| n.kind() == "assignment");
            let assignment = assignment.filter(|n| syntax::has_token(*n, "="));
            let Some(value) = assignment.and_then(|n| syntax::named_children(n).last()) else {
                return failed("changes it in a way that isn't understood");
            };
            opposites.add(used.file, value);
        } else {
            opposites.add(used.file, expression);
        }
        changes.edit(used.file, replace(node, new));
    }
    // What is around comes first where two start at the same place.
    opposites
        .0
        .sort_by_key(|(_, range)| (range.start, std::cmp::Reverse(range.end)));
    for (file, range) in opposites.0 {
        let there = changes.context(file)?;
        let node = outermost_at(&there, range).ok_or("a value isn't readable")?;
        for edit in negated(node) {
            changes.edit(file, edit);
        }
    }
    Ok(changes.finish())
}

/// The outermost expression of this range.
fn outermost_at<'a>(context: &'a Context<'_>, range: TextRange) -> Option<SyntaxNode<'a>> {
    let node = context.node_at(range)?;
    let holds = [
        "interpolated_expression",
        "value_argument",
        "statements",
        "control_structure_body",
        "function_body",
    ];
    ancestors(node)
        .take_while(|n| TextRange::of(*n) == range && !holds.contains(&n.kind()))
        .last()
}

/// Makes a value the opposite, without writing its parts again: they can change too.
fn negated(node: SyntaxNode<'_>) -> Vec<TextEdit> {
    let (start, end) = (node.start_byte(), node.end_byte());
    if let Some(not) = node
        .parent()
        .filter(|p| p.kind() == "prefix_expression" && syntax::has_token(*p, "!"))
    {
        return vec![TextEdit {
            range: TextRange::new(not.start_byte(), start),
            new_text: String::new(),
        }];
    }
    let operators = [
        ("==", "!="),
        ("!=", "=="),
        ("===", "!=="),
        ("!==", "==="),
        ("is", "!is"),
        ("!is", "is"),
        ("in", "!in"),
        ("!in", "in"),
    ];
    let is_comparison = matches!(node.kind(), "equality_expression" | "check_expression");
    let operator = operators
        .iter()
        .filter(|_| is_comparison)
        .find_map(|(operator, other)| Some((syntax::token(node, operator)?, other)));
    match (node.kind(), operator) {
        (_, Some((token, other))) => vec![replace(token, *other)],
        ("boolean_literal", _) => {
            let is_true = end - start == "true".len();
            vec![replace(node, if is_true { "false" } else { "true" })]
        }
        (
            "simple_identifier"
            | "navigation_expression"
            | "call_expression"
            | "parenthesized_expression"
            | "indexing_expression",
            _,
        ) => {
            // `open.toString()`.
            let is_receiver = node.parent().is_some_and(|p| {
                matches!(p.kind(), "navigation_expression" | "indexing_expression")
                    && syntax::named_children(p).next() == Some(node)
            });
            match is_receiver {
                true => vec![insert(start, "(!"), insert(end, ")")],
                false => vec![insert(start, "!")],
            }
        }
        _ => vec![insert(start, "!("), insert(end, ")")],
    }
}

/// Fails when something else has the name already.
fn is_free(
    context: &Context<'_>,
    declaration: SyntaxNode<'_>,
    name: SyntaxNode<'_>,
    new: &str,
) -> Result<(), String> {
    let taken = match item_named(context, name) {
        Some(item) => {
            let tree = hir::file_item_tree(context.db, context.source);
            let parent = tree.item(item).parent;
            !tree.named(parent, hir::Name::new(new)).is_empty()
        }
        None => {
            let around = ancestors(declaration)
                .filter(|n| n.kind() == "function_declaration" || n.kind() == "class_declaration")
                .last();
            let around = around.unwrap_or(context.parse.root());
            names(around).any(|n| context.text(n) == new)
        }
    };
    match taken {
        true => Err(format!("there is a `{new}` already")),
        false => Ok(()),
    }
}

/// Fails when code may take the parts of a data class by their place, where no name shows which.
fn not_taken_apart(context: &Context<'_>, parameter: SyntaxNode<'_>) -> Result<(), String> {
    let class = ancestors(parameter).find(|n| n.kind() == "class_declaration");
    let map = hir::file_item_source_map(context.db, context.source);
    let item = class.and_then(|class| map.item_at(TextRange::of(class)));
    let tree = hir::file_item_tree(context.db, context.source);
    let Some(class) = item.map(|item| tree.item(item)) else {
        return Ok(());
    };
    if !class.modifiers.contains(Modifiers::DATA) {
        return Ok(());
    }
    let name = class.name.to_string();
    for file in context.db.all_files() {
        let text = file.text(context.db);
        if file.language(context.db) != Language::Kotlin || !has_word(text, &name) {
            continue;
        }
        let parse = hir::parse(context.db, file);
        let takes =
            syntax::descendants(parse.root()).any(|n| n.kind() == "multi_variable_declaration");
        if takes {
            return Err(format!(
                "code that takes `{name}` apart, as in `val (a, b) = …`, may read it by its place"
            ));
        }
    }
    Ok(())
}

// --- parameters that become one object ----------------------------------

struct Parameter<'a> {
    node: SyntaxNode<'a>,
    name: String,
    /// Its type, and its default value.
    ty: SyntaxNode<'a>,
    value: Option<SyntaxNode<'a>>,
    range: TextRange,
}

fn parameters<'a>(
    context: &Context<'_>,
    function: SyntaxNode<'a>,
) -> Result<Vec<Parameter<'a>>, String> {
    let list = syntax::named_children(function).find(|n| n.kind() == "function_value_parameters");
    let list = list.ok_or("its parameters aren't readable")?;
    let mut out: Vec<Parameter<'_>> = Vec::new();
    let mut modifiers: Option<SyntaxNode<'_>> = None;
    for node in syntax::named_children(list) {
        match node.kind() {
            "parameter_modifiers" => modifiers = Some(node),
            "parameter" => {
                let name = syntax::named_children(node).find(|n| is_name(*n));
                let ty = syntax::named_children(node).find(|n| syntax::ast::kotlin::is_type(*n));
                let name = name.ok_or("its parameters aren't readable")?;
                let start = modifiers
                    .take()
                    .map_or(node.start_byte(), |n| n.start_byte());
                out.push(Parameter {
                    node,
                    name: context.text(name).to_owned(),
                    ty: ty.ok_or("its parameters aren't readable")?,
                    value: None,
                    range: TextRange::new(start, node.end_byte()),
                });
            }
            kind if kind.ends_with("_comment") => {}
            _ => {
                if let Some(last) = out.last_mut() {
                    last.value = Some(node);
                    last.range.end = node.end_byte() as u32;
                }
            }
        }
    }
    Ok(out)
}

/// Puts parameters of a function into a class of their own: `Range(from, to)`.
pub(super) fn parameter_object(context: &Context<'_>) -> Option<Offer> {
    let (function, name) = declared(context)?;
    if function.kind() != "function_declaration" {
        return None;
    }
    let all = parameters(context, function).ok()?;
    if all.len() < 2 {
        return None;
    }
    let mut letters = context.text(name).trim_matches('`').chars();
    let first = letters.next()?.to_ascii_uppercase();
    let shown: Vec<&str> = all
        .iter()
        .filter(|p| can_be_property(p))
        .map(|p| p.name.as_str())
        .collect();
    if shown.is_empty() {
        return None;
    }
    let suggested = format!(
        "{first}{}Options({})",
        letters.collect::<String>(),
        shown.join(", ")
    );
    let wanted = context.name.as_deref().unwrap_or(&suggested);
    let change = with_object(context, function, name, &all, wanted);
    let title = "Put parameters into a class, as in `Name(parameter, parameter)`";
    let offer = Offer::new("parameter.object", title, "refactor.rewrite", change);
    Some(offer.named(&suggested))
}

/// Not `vararg`, `crossinline` or `noinline`.
fn can_be_property(parameter: &Parameter<'_>) -> bool {
    parameter.range.start as usize == parameter.node.start_byte()
}

/// Which parameters go into the object, and what it is called.
struct Object {
    class: String,
    name: String,
    chosen: Vec<usize>,
}

fn with_object(
    context: &Context<'_>,
    function: SyntaxNode<'_>,
    name: SyntaxNode<'_>,
    all: &[Parameter<'_>],
    wanted: &str,
) -> Change {
    let (class, list) = wanted.split_once('(').unwrap_or((wanted, ""));
    let class = class.trim();
    if !syntax::names::is_plain_identifier(class) {
        return Err(format!("`{class}` is no name for a class"));
    }
    let list = list.trim_end().trim_end_matches(')').split(',');
    let list = list.map(str::trim).filter(|n| !n.is_empty());
    let mut chosen = Vec::new();
    for wanted in list {
        let index = all.iter().position(|p| p.name == wanted);
        chosen.push(index.ok_or_else(|| format!("it has no parameter `{wanted}`"))?);
    }
    if chosen.is_empty() {
        chosen.extend((0..all.len()).filter(|index| can_be_property(&all[*index])));
    }
    chosen.sort_unstable();
    chosen.dedup();
    is_new_class(context, class)?;
    let item = item_named(context, name).ok_or("it is inside of another function")?;
    let mut letters = class.chars();
    let first = letters.next().map(|c| c.to_ascii_lowercase());
    let object: String = first.into_iter().chain(letters).collect();
    let taken = |name: &str| {
        syntax::names::is_plain_identifier(name)
            && names(function).any(|n| is_unqualified(n) && context.text(n) == name)
            || !syntax::names::is_plain_identifier(name)
    };
    let object = Object {
        class: class.to_owned(),
        name: super::unique(&object, taken),
        chosen,
    };

    let mut changes = Changes::new(context);
    let place = class_code(context, function, item, all, &object)?;
    changes.edit(context.file(), place);
    let in_java = JavaChange::Refused("it can't be changed along".to_owned());
    let family = family(context, name, &mut changes, in_java)?;
    let own = ItemLocation::in_file(context.source, item);
    for (file, _) in &family {
        let there = changes.context(*file)?;
        if !hir::sees(context.db, there.source, own) {
            return Err(
                "a module that can't use this file has the function too; choose the one that this overrides"
                    .to_owned(),
            );
        }
    }
    // What changes inside of the arguments of calls is written with them.
    let mut inner: Vec<(FileId, TextEdit)> = Vec::new();
    let mut uses = Vec::new();
    for (file, range) in &family {
        let there = changes.context(*file)?;
        let name = there
            .node_at(*range)
            .ok_or("a declaration of it isn't readable")?;
        let function = name.parent().ok_or("a declaration of it isn't readable")?;
        redeclared(&there, function, all, &object, &mut inner, &mut changes)?;
        uses.extend(references(context.db, *file, range.start as usize, false));
        if *file != context.file() {
            import_object(context, &there, class, &mut changes);
        }
    }
    uses.sort();
    uses.dedup();
    uses.retain(|used| !family.contains(&(used.file, used.range)));
    let mut calls = Vec::new();
    for used in uses {
        let there = changes.context(used.file)?;
        let node = there
            .node_at(used.range)
            .ok_or("a use of it wasn't found")?;
        if ancestors(node).any(|n| n.kind() == "import_header") {
            continue;
        }
        super::is_settled(&there, node)?;
        let call = whole(node);
        let Some(suffix) = syntax::named_children(call)
            .last()
            .filter(|_| call.kind() == "call_expression")
        else {
            return Err(format!(
                "the use in line {} is no call",
                line_of(&there, node)
            ));
        };
        calls.push((used.file, TextRange::of(suffix), line_of(&there, node)));
        import_object(context, &there, class, &mut changes);
    }
    // The ones inside of others first.
    calls.sort_by_key(|(_, range, _)| range.end - range.start);
    for (file, range, line) in calls {
        let there = changes.context(file)?;
        let suffix = there.node_at(range).ok_or("a call of it isn't readable")?;
        let suffix = ancestors(suffix)
            .find(|n| n.kind() == "call_suffix")
            .ok_or("a call of it isn't readable")?;
        let edit = passed(&there, file, suffix, all, &object, &mut inner)
            .map_err(|why| format!("the call in line {line} {why}"))?;
        inner.push((file, edit));
    }
    for (file, edit) in inner {
        changes.edit(file, edit);
    }
    Ok(changes.finish())
}

/// Fails when the package has a class or an alias of this name.
pub(super) fn is_new_class(context: &Context<'_>, name: &str) -> Result<(), String> {
    let tree = hir::file_item_tree(context.db, context.source);
    let is_taken = context.db.all_files().into_iter().any(|file| {
        let other = hir::file_item_tree(context.db, file);
        other.package == tree.package && !other.named(None, hir::Name::new(name)).is_empty()
    });
    match is_taken {
        true => Err(format!("the package has a `{name}` already")),
        false => Ok(()),
    }
}

fn import_object(
    context: &Context<'_>,
    there: &Context<'_>,
    class: &str,
    changes: &mut Changes<'_>,
) {
    let from = &hir::file_item_tree(context.db, context.source).package;
    let to = &hir::file_item_tree(there.db, there.source).package;
    if from != to && !from.is_root() {
        changes.import(there.file(), format!("{from}.{class}"));
    }
}

/// The word that shows a declaration beside the outermost one as far as `item` is shown.
fn visibility_of(context: &Context<'_>, item: ItemId) -> &'static str {
    let tree = hir::file_item_tree(context.db, context.source);
    let mut above = Some(item);
    let mut word = "";
    while let Some(id) = above {
        match tree.item(id).visibility {
            Visibility::Private => return "private ",
            Visibility::Internal => word = "internal ",
            _ => {}
        }
        above = tree.item(id).parent;
    }
    word
}

/// Before the outermost declaration around `node`.
fn before_outermost(context: &Context<'_>, node: SyntaxNode<'_>, code: &str) -> Option<TextEdit> {
    let outermost = ancestors(node)
        .take_while(|n| n.kind() != "source_file")
        .last()?;
    Some(insert(
        first_byte(context, outermost),
        format!("{code}\n\n"),
    ))
}

/// A type as it is written outside of the class it is in; fails for the type parameters there.
fn outside(context: &Context<'_>, ty: SyntaxNode<'_>) -> Result<String, String> {
    let mut text = context.text(ty).to_owned();
    let mut names: Vec<SyntaxNode<'_>> = syntax::descendants(ty)
        .filter(|n| n.kind() == "type_identifier" && n.prev_named_sibling().is_none())
        .collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.start_byte()));
    for name in names {
        let is_parameter = ancestors(name).any(|around| {
            syntax::named_children(around)
                .filter(|n| n.kind() == "type_parameters")
                .flat_map(syntax::named_children)
                .filter_map(|p| syntax::named_children(p).find(|n| n.kind() == "type_identifier"))
                .any(|p| context.text(p) == context.text(name))
        });
        if is_parameter {
            return Err(format!(
                "`{}` is a type parameter, which has no meaning outside",
                context.text(name)
            ));
        }
        let path = hir::Path::new([hir::Name::new(context.text(name))]);
        let found = hir::resolve_type_path(context.db, context.source, &path, name.start_byte());
        if let hir::Resolution::Declaration(found) = found
            && let Some(around) = super::hierarchy::class_around(context, name)
        {
            let tree = hir::item_tree(context.db, found.container);
            if tree.item(found.item).visibility == Visibility::Private {
                return Err(format!("`{}` is private to its class", context.text(name)));
            }
            text.insert_str(name.start_byte() - ty.start_byte(), &around);
        }
    }
    Ok(text)
}

fn class_code(
    context: &Context<'_>,
    function: SyntaxNode<'_>,
    item: ItemId,
    all: &[Parameter<'_>],
    object: &Object,
) -> Result<TextEdit, String> {
    let mut parts = Vec::new();
    for index in &object.chosen {
        let parameter = &all[*index];
        if !can_be_property(parameter) {
            return Err(format!(
                "`{}` is `vararg`, or has another modifier that a property can't have",
                parameter.name
            ));
        }
        let mut code = format!(
            "val {}: {}",
            parameter.name,
            outside(context, parameter.ty)?
        );
        if let Some(value) = parameter.value {
            names_of_others(context, value)?;
            let other = names(value).find(|n| {
                is_unqualified(*n)
                    && match context.declaration(*n) {
                        Some(found) => {
                            let tree = hir::item_tree(context.db, found.container);
                            tree.item(found.item).parent.is_some()
                        }
                        None => all.iter().any(|p| p.name == context.text(*n)),
                    }
            });
            if let Some(other) = other {
                return Err(format!(
                    "the default value of `{}` uses `{}`",
                    parameter.name,
                    context.text(other)
                ));
            }
            code.push_str(&format!(" = {}", context.text(value)));
        }
        parts.push(code);
    }
    let types = object.chosen.iter().map(|index| all[*index].ty);
    let mut words = types
        .map(|ty| visibility_in(context, ty))
        .collect::<Vec<_>>();
    words.push(visibility_of(context, item));
    let word = ["private ", "internal "]
        .into_iter()
        .find(|word| words.contains(word));
    let code = format!(
        "{}data class {}({})",
        word.unwrap_or(""),
        object.class,
        parts.join(", ")
    );
    before_outermost(context, function, &code).ok_or_else(|| "it isn't readable".to_owned())
}

/// Declares the object instead of the parameters, and reads them from it.
fn redeclared(
    there: &Context<'_>,
    function: SyntaxNode<'_>,
    all: &[Parameter<'_>],
    object: &Object,
    inner: &mut Vec<(FileId, TextEdit)>,
    changes: &mut Changes<'_>,
) -> Result<(), String> {
    let own = parameters(there, function)?;
    if own.len() != all.len() {
        return Err("a function that overrides it has other parameters".to_owned());
    }
    let file = there.file();
    let first = object.chosen[0];
    for index in &object.chosen {
        let parameter = &own[*index];
        if *index == first {
            let new_text = format!("{}: {}", object.name, object.class);
            let range = parameter.range;
            changes.edit(file, TextEdit { range, new_text });
        } else {
            // With the comma before it.
            let start = own[*index - 1].range.end as usize;
            if there.parse.text()[start..parameter.range.start as usize].contains("/") {
                return Err("there are comments between its parameters".to_owned());
            }
            let range = TextRange::new(start, parameter.range.end as usize);
            let new_text = String::new();
            changes.edit(file, TextEdit { range, new_text });
        }
        let name = syntax::named_children(parameter.node).find(|n| is_name(*n));
        let name = name.ok_or("its parameters aren't readable")?;
        let declared = &all[*index].name;
        for used in references(there.db, file, name.start_byte(), false) {
            let is_inside = used.file == file
                && TextRange::of(function).contains_range(used.range)
                && !parameter.range.contains_range(used.range);
            if !is_inside {
                continue;
            }
            let node = there
                .node_at(used.range)
                .ok_or("a use of it wasn't found")?;
            let is_label = node.parent().is_some_and(|p| {
                p.kind() == "value_argument"
                    && syntax::has_token(p, "=")
                    && syntax::named_children(p).next() == Some(node)
            });
            if is_label {
                continue;
            }
            let code = format!("{}.{declared}", object.name);
            let edit = match node.kind() {
                "interpolated_identifier" => {
                    let start = node
                        .prev_sibling()
                        .map_or(node.start_byte(), |n| n.start_byte());
                    TextEdit {
                        range: TextRange::new(start, node.end_byte()),
                        new_text: format!("${{{code}}}"),
                    }
                }
                _ => replace(node, code),
            };
            inner.push((file, edit));
        }
    }
    Ok(())
}

/// The arguments of one call, with the object among them.
fn passed(
    there: &Context<'_>,
    file: FileId,
    suffix: SyntaxNode<'_>,
    all: &[Parameter<'_>],
    object: &Object,
    inner: &mut Vec<(FileId, TextEdit)>,
) -> Result<TextEdit, String> {
    let list = syntax::named_children(suffix).find(|n| n.kind() == "value_arguments");
    let lambda = syntax::named_children(suffix).find(|n| n.kind() == "annotated_lambda");
    // The code of an argument as it will be.
    let mut code = |node: SyntaxNode<'_>| {
        let range = TextRange::of(node);
        let mut text = there.text(node).to_owned();
        let mut edits: Vec<TextEdit> = inner
            .extract_if(.., |(f, edit)| {
                *f == file && range.contains_range(edit.range)
            })
            .map(|(_, edit)| edit)
            .collect();
        edits.sort_by_key(|edit| std::cmp::Reverse(edit.range.start));
        for edit in edits {
            let start = edit.range.start as usize - node.start_byte();
            let end = edit.range.end as usize - node.start_byte();
            text.replace_range(start..end, &edit.new_text);
        }
        text
    };
    let mut given: Vec<Option<(bool, String)>> = (0..all.len()).map(|_| None).collect();
    let arguments = list
        .into_iter()
        .flat_map(|list| syntax::children_of_kind(list, "value_argument"));
    for (position, argument) in arguments.enumerate() {
        let mut parts = syntax::named_children(argument);
        let first = parts.next().ok_or("has an empty argument")?;
        let is_named = syntax::has_token(argument, "=");
        let (index, value) = match (is_named, parts.next()) {
            (true, Some(value)) => {
                let name = there.text(first);
                (all.iter().position(|p| p.name == name), value)
            }
            _ => (Some(position), first),
        };
        let slot = index
            .and_then(|index| given.get_mut(index))
            .ok_or("has other arguments")?;
        *slot = Some((is_named, code(value)));
    }
    let last = all.len() - 1;
    let takes_lambda = lambda.is_some() && object.chosen.contains(&last);
    if let (Some(lambda), true) = (lambda, takes_lambda) {
        given[last] = Some((false, code(lambda)));
    }
    let mut inside = Vec::new();
    let mut by_name = false;
    for index in &object.chosen {
        match given[*index].take() {
            Some((_, value)) if by_name => inside.push(format!("{} = {value}", all[*index].name)),
            Some((_, value)) => inside.push(value),
            None => by_name = true,
        }
    }
    let made = format!("{}({})", object.class, inside.join(", "));
    let mut out = Vec::new();
    let mut by_name = false;
    for (index, parameter) in all.iter().enumerate() {
        let (name, value) = match index {
            _ if index == object.chosen[0] => (&object.name, Some((false, made.clone()))),
            _ if object.chosen.contains(&index) => continue,
            _ => (&parameter.name, given[index].take()),
        };
        match value {
            Some((is_named, value)) if is_named || by_name => {
                by_name = true;
                out.push(format!("{name} = {value}"));
            }
            Some((_, value)) => out.push(value),
            None if index == last && lambda.is_some() => {}
            None => by_name = true,
        }
    }
    let start = list
        .or(lambda)
        .map_or(suffix.start_byte(), |n| n.start_byte());
    let end = match (list, lambda) {
        (_, Some(lambda)) if takes_lambda => lambda.end_byte(),
        (Some(list), _) => list.end_byte(),
        _ => start,
    };
    let gap = if list.is_none() && !takes_lambda {
        " "
    } else {
        ""
    };
    Ok(TextEdit {
        range: TextRange::new(start, end),
        new_text: format!("({}){gap}", out.join(", ")),
    })
}

// --- a name for a type --------------------------------------------------

/// Gives a type that is written out a name of its own, wherever the file has it.
pub(super) fn type_alias(context: &Context<'_>) -> Option<Offer> {
    let selected = context.selected()?;
    let selected = ancestors(selected)
        .take_while(|n| TextRange::of(*n) == context.range)
        .find(|n| syntax::ast::kotlin::is_type(*n))?;
    let is_plain = selected.kind() == "user_type"
        && syntax::named_children(selected).all(|n| n.kind() == "type_identifier");
    if is_plain || ancestors(selected).any(|n| n.kind() == "type_alias") {
        return None;
    }
    let mut words: Vec<&str> = syntax::descendants(selected)
        .filter(|n| n.kind() == "type_identifier")
        .map(|n| context.text(n))
        .collect();
    if let Some(first) = words.first().copied().filter(|_| words.len() > 1) {
        words.remove(0);
        words.push(first);
    }
    let suggested = match selected.kind() {
        "function_type" => "Handler".to_owned(),
        _ => words.concat(),
    };
    let change = context
        .name_or(&suggested)
        .and_then(|name| aliased(context, selected, &name));
    let title = "Give the type a name (`typealias`)";
    Some(Offer::new("extract.typealias", title, "refactor.extract", change).named(&suggested))
}

/// What is made of a type can't be seen from further away than the classes in it.
fn visibility_in(context: &Context<'_>, ty: SyntaxNode<'_>) -> &'static str {
    let mut word = "";
    for part in syntax::descendants(ty).filter(|n| n.kind() == "type_identifier") {
        let path = hir::Path::new([hir::Name::new(context.text(part))]);
        let found = hir::resolve_type_path(context.db, context.source, &path, part.start_byte());
        let hir::Resolution::Declaration(found) = found else {
            continue;
        };
        let tree = hir::item_tree(context.db, found.container);
        match tree.item(found.item).visibility {
            Visibility::Private => return "private ",
            Visibility::Internal => word = "internal ",
            _ => {}
        }
    }
    word
}

fn aliased(context: &Context<'_>, selected: SyntaxNode<'_>, name: &str) -> Change {
    is_new_class(context, name)?;
    let text = outside(context, selected)?;
    let word = visibility_in(context, selected);
    let written = context.text(selected);
    let mut edits = vec![
        before_outermost(
            context,
            selected,
            &format!("{word}typealias {name} = {text}"),
        )
        .ok_or("it isn't readable")?,
    ];
    let mut done: Option<TextRange> = None;
    for node in syntax::descendants(context.parse.root()) {
        let range = TextRange::of(node);
        let is_same = syntax::ast::kotlin::is_type(node)
            && context.text(node) == written
            && done.is_none_or(|done| !done.contains_range(range))
            && outside(context, node).is_ok_and(|other| other == text)
            && ancestors(node).all(|n| n.kind() != "type_alias" && n.kind() != "import_header");
        if is_same {
            edits.push(replace(node, name));
            done = Some(range);
        }
    }
    Ok(context.change(edits))
}
