//! semadex: what an error in the selection can be fixed by.

use hir::{DeclarationFinding, FileId, MismatchSite, NameSite, Ty};
use syntax::{SyntaxNode, TextRange};

use super::{
    Change, Changes, Context, Offer, ancestors, insert, is_expression, is_name, is_unqualified,
    replace, suggested_name, unique,
};
use crate::diagnostics::TextEdit;
use crate::references::SourceChange;

const KIND: &str = "quickfix";

pub(super) fn offers(context: &Context<'_>) -> Vec<Offer> {
    let mut out = Vec::new();
    let there =
        |range: TextRange| range.start <= context.range.end && context.range.start <= range.end;
    for call in context.inference.unsafe_calls() {
        if there(call.range) {
            out.extend(null_safe(context, call.range));
        }
    }
    for range in context.inference.val_reassignments() {
        if there(*range) {
            out.extend(as_var(context, *range));
        }
    }
    for mismatch in context.inference.type_mismatches() {
        if there(mismatch.range) {
            out.extend(other_type(context, mismatch));
        }
    }
    for finding in hir::declaration_findings(context.db, context.source) {
        match finding {
            DeclarationFinding::NothingToOverride { name, .. } if there(name) => {
                out.extend(without_override(context, name));
            }
            DeclarationFinding::HiddenMember { name, .. } if there(name) => {
                out.extend(with_override(context, name));
            }
            _ => {}
        }
    }
    for used in hir::opt_in_uses(context.db, context.source) {
        if there(used.range) {
            out.extend(opt_in(context, used.range, &used.marker_name.to_string()));
        }
    }
    for used in hir::deprecated_uses(context.db, context.source) {
        if there(used.range)
            && let Some(other) = &used.deprecation.replace_with
        {
            out.extend(replaced(context, &used, other));
        }
    }
    for name in context.inference.unresolved() {
        if there(name.range) && name.certainty == hir::Certainty::Certain {
            out.extend(created(context, name));
        }
    }
    out.extend(created_types(context));
    for missing in context.inference.missing_returns() {
        if there(*missing) {
            let at = missing.start as usize;
            let line = context.parse.text()[..at].trim_end().len();
            let indent = format!("{}    ", context.indent(at));
            let edit = insert(line, format!("\n{indent}return TODO()"));
            let change = Ok(context.change(vec![edit]));
            out.push(Offer::new("fix.return", "Add a `return`", KIND, change));
        }
    }
    for finding in hir::local_findings(context.db, context.source) {
        if let hir::LocalFinding::Unused { name } = finding
            && there(name)
        {
            out.extend(without_variable(context, name));
        }
    }
    // One of each: the first is what the selection starts with.
    let mut seen: Vec<&str> = Vec::new();
    out.retain(|offer| {
        let is_new = !seen.contains(&offer.assist.id);
        seen.push(offer.assist.id);
        is_new
    });
    out
}

fn null_safe(context: &Context<'_>, range: TextRange) -> Vec<Offer> {
    let suffix = context.node_at(range).and_then(|n| n.parent());
    let Some(suffix) = suffix.filter(|p| p.kind() == "navigation_suffix") else {
        return Vec::new();
    };
    let Some(receiver) = suffix.prev_named_sibling() else {
        return Vec::new();
    };
    let safe = context.change(vec![insert(suffix.start_byte(), "?")]);
    let sure = context.change(vec![insert(receiver.end_byte(), "!!")]);
    vec![
        Offer::new(
            "fix.safe-call",
            "Call it only when it isn't null (`?.`)",
            KIND,
            Ok(safe),
        ),
        Offer::new(
            "fix.not-null",
            "Fail when it is null (`!!`)",
            KIND,
            Ok(sure),
        ),
    ]
}

fn as_var(context: &Context<'_>, range: TextRange) -> Option<Offer> {
    let name = context.node_at(range)?;
    let mut changes = Changes::new(context);
    let (file, declared) = match context.local(name) {
        Some((_, local)) => (context.file(), local.name_range),
        None => {
            let location = context.declaration(name)?;
            let source = location.file()?;
            let map = hir::file_item_source_map(context.db, source);
            (
                source.file_id(context.db),
                map.ranges(location.item).name_range,
            )
        }
    };
    let there = changes.context(file).ok()?;
    let node = there.node_at(declared)?;
    let mut around = ancestors(node).take(3);
    let keyword = around
        .find_map(|n| syntax::named_children(n).find(|c| c.kind() == "binding_pattern_kind"))?;
    if there.text(keyword) != "val" {
        return None;
    }
    changes.edit(file, replace(keyword, "var"));
    let title = format!("Make `{}` a `var`", there.text(node));
    Some(Offer::new("fix.var", &title, KIND, Ok(changes.finish())))
}

/// The expression that a mismatch is about, which is reported at its last name.
fn whole<'a>(context: &'a Context<'_>, range: TextRange) -> Option<SyntaxNode<'a>> {
    let mut node = context.node_at(range)?;
    while let Some(parent) = node.parent() {
        let is_part = match parent.kind() {
            "navigation_suffix" | "call_suffix" => true,
            "navigation_expression" => node.kind() == "navigation_suffix",
            "call_expression" => true,
            _ => TextRange::of(parent) == TextRange::of(node) && is_expression(parent),
        };
        if !is_part {
            break;
        }
        node = parent;
    }
    is_expression(node).then_some(node)
}

/// Whether `value` has to be a constant: a call can't be written there.
fn in_annotation(value: SyntaxNode<'_>) -> bool {
    std::iter::successors(value.parent(), |node| node.parent())
        .any(|node| node.kind() == "annotation")
}

fn other_type(context: &Context<'_>, mismatch: &hir::TypeMismatch) -> Vec<Offer> {
    let mut out = Vec::new();
    let Some(value) = whole(context, mismatch.range) else {
        return out;
    };
    let (expected, _) = context.written(&mismatch.expected);
    let (actual, needed) = context.written(&mismatch.actual);
    let code = context.text(value);
    let kind = value.kind();
    let atom = kind.ends_with("_literal")
        || matches!(
            kind,
            "simple_identifier"
                | "navigation_expression"
                | "call_expression"
                | "indexing_expression"
                | "parenthesized_expression"
                | "this_expression"
        );
    let after = |suffix: &str| match atom {
        true => format!("{code}{suffix}"),
        false => format!("({code}){suffix}"),
    };
    let wanted = expected.trim_end_matches('?');
    const NUMBERS: [&str; 6] = ["Byte", "Short", "Int", "Long", "Float", "Double"];
    let converted = match (kind, wanted) {
        ("integer_literal", "Long") => Some(format!("{code}L")),
        ("integer_literal", "Double") => Some(format!("{code}.0")),
        ("integer_literal", "Float") => Some(format!("{code}f")),
        _ if NUMBERS.contains(&wanted) && NUMBERS.contains(&actual.as_str()) => {
            Some(after(&format!(".to{wanted}()")))
        }
        _ if wanted == "String" && !actual.ends_with('?') => Some(after(".toString()")),
        _ if NUMBERS.contains(&wanted) && actual == "String" => {
            Some(after(&format!(".to{wanted}()")))
        }
        _ => None,
    };
    if actual == format!("{wanted}?") {
        let change = Ok(context.change(vec![replace(value, after("!!"))]));
        out.push(Offer::new(
            "fix.not-null",
            "Fail when it is null (`!!`)",
            KIND,
            change,
        ));
    } else if let Some(code) = converted
        && !in_annotation(value)
    {
        let title = format!("Convert it: `{code}`");
        let change = Ok(context.change(vec![replace(value, code)]));
        out.push(Offer::new("fix.convert", &title, KIND, change));
    }
    if mismatch.actual.has_unknown_part() || actual.starts_with("Nothing") {
        return out;
    }
    let declared = match mismatch.site {
        MismatchSite::Initializer => ancestors(value)
            .find(|n| n.kind() == "property_declaration")
            .and_then(|n| syntax::named_children(n).find(|c| c.kind() == "variable_declaration"))
            .and_then(|n| {
                syntax::named_children(n)
                    .find(|c| syntax::ast::kotlin::is_type(*c))
                    .map(|ty| (ty, "Declare it as"))
            }),
        MismatchSite::Return => ancestors(value)
            .find(|n| {
                matches!(
                    n.kind(),
                    "function_declaration" | "lambda_literal" | "getter"
                )
            })
            .and_then(super::extract::written_result)
            .map(|ty| (ty, "Return")),
        _ => None,
    };
    if let Some((written, verb)) = declared {
        let mut edits = context.import_edits(needed);
        edits.push(replace(written, actual.clone()));
        let title = format!("{verb} `{actual}`");
        out.push(Offer::new(
            "fix.type",
            &title,
            KIND,
            Ok(context.change(edits)),
        ));
    }
    out
}

/// The declaration with this name.
fn declared<'a>(context: &'a Context<'_>, name: TextRange) -> Option<SyntaxNode<'a>> {
    let mut around = ancestors(context.node_at(name)?);
    around.find(|n| {
        n.kind().ends_with("_declaration") && n.kind() != "variable_declaration"
            || n.kind() == "class_parameter"
    })
}

fn without_override(context: &Context<'_>, name: TextRange) -> Option<Offer> {
    let node = declared(context, name)?;
    let modifiers = syntax::named_children(node).find(|n| n.kind() == "modifiers")?;
    let mut words = syntax::named_children(modifiers);
    let word = words.find(|n| context.text(*n) == "override")?;
    let text = context.parse.text();
    let rest = &text[word.end_byte()..];
    let end = word.end_byte() + (rest.len() - rest.trim_start().len());
    let edit = TextEdit {
        range: TextRange::new(word.start_byte(), end),
        new_text: String::new(),
    };
    let change = Ok(context.change(vec![edit]));
    Some(Offer::new(
        "fix.override",
        "Remove `override`",
        KIND,
        change,
    ))
}

fn with_override(context: &Context<'_>, name: TextRange) -> Option<Offer> {
    let node = declared(context, name)?;
    let at = syntax::children(node)
        .find(|n| matches!(n.kind(), "fun" | "binding_pattern_kind" | "val" | "var"))?;
    let change = Ok(context.change(vec![insert(at.start_byte(), "override ")]));
    Some(Offer::new("fix.override", "Add `override`", KIND, change))
}

fn opt_in(context: &Context<'_>, range: TextRange, marker: &str) -> Option<Offer> {
    let node = context.node_at(range)?;
    let mut around = ancestors(node).filter(|n| {
        let is_declaration = n.kind().ends_with("_declaration");
        let is_local = n.parent().is_some_and(|p| p.kind() == "statements");
        is_declaration && n.kind() != "variable_declaration" && !is_local
    });
    let owner = around.next()?;
    let short = marker.rsplit('.').next().unwrap_or(marker);
    let indent = context.indent(owner.start_byte());
    let mut edits = context.import_edits(match marker.contains('.') {
        true => vec![marker.to_owned()],
        false => Vec::new(),
    });
    let known = super::imports_in(context);
    if known.iter().any(|(_, import)| import == marker) {
        edits.clear();
    }
    let code = format!("@OptIn({short}::class)\n{indent}");
    edits.push(insert(owner.start_byte(), code));
    let title = format!("Opt in to `{short}`");
    Some(Offer::new(
        "fix.opt-in",
        &title,
        KIND,
        Ok(context.change(edits)),
    ))
}

fn without_variable(context: &Context<'_>, name: TextRange) -> Option<Offer> {
    let node = declared(context, name)?;
    if node.kind() != "property_declaration" {
        return None;
    }
    let variable = syntax::named_children(node).find(|n| n.kind() == "variable_declaration")?;
    let value = syntax::next_named_sibling(variable);
    let edit = match value.filter(|v| super::inline::has_effects(context, *v)) {
        Some(value) => TextEdit {
            range: TextRange::new(node.start_byte(), value.start_byte()),
            new_text: String::new(),
        },
        None => super::inline::removed(context, node),
    };
    let change = Ok(context.change(vec![edit]));
    Some(Offer::new(
        "fix.unused",
        "Remove the variable",
        KIND,
        change,
    ))
}

/// A deprecated use as its `ReplaceWith` says.
fn replaced(context: &Context<'_>, used: &hir::DeprecatedUse, other: &str) -> Option<Offer> {
    let name = context.node_at(used.range)?;
    let chain = match name.parent().filter(|p| p.kind() == "navigation_suffix") {
        Some(suffix) => suffix.parent()?,
        None => name,
    };
    let call = chain.parent().filter(|p| {
        p.kind() == "call_expression" && syntax::named_children(*p).next() == Some(chain)
    });
    let tree = hir::item_tree(context.db, used.declaration.container);
    let parameters: Vec<String> = match &tree.item(used.declaration.item).signature {
        hir::Signature::Function { parameters, .. } => {
            parameters.iter().map(|p| p.name.to_string()).collect()
        }
        _ => Vec::new(),
    };
    // What is given for each parameter.
    let mut given: Vec<(String, String)> = Vec::new();
    if let Some(call) = call {
        let arguments = syntax::descendants(call).find(|n| n.kind() == "value_arguments");
        let arguments = arguments.filter(|n| n.start_byte() >= chain.end_byte());
        for (i, argument) in arguments
            .into_iter()
            .flat_map(|n| syntax::children_of_kind(n, "value_argument"))
            .enumerate()
        {
            let mut parts = syntax::named_children(argument);
            let first = parts.next()?;
            let (name, value) = match syntax::has_token(argument, "=") {
                true => (context.text(first).to_owned(), parts.last()?),
                false => (parameters.get(i)?.clone(), first),
            };
            given.push((name, context.text(value).to_owned()));
        }
        let suffix = syntax::named_children(call).last()?;
        let lambda = syntax::named_children(suffix).find(|n| n.kind() == "annotated_lambda");
        if let Some(lambda) = lambda {
            given.push((parameters.last()?.clone(), context.text(lambda).to_owned()));
        }
    }
    let probe = syntax::parse(
        format!("val x = {other}\n").as_str().into(),
        syntax::Language::Kotlin,
    );
    if !probe.errors().is_empty() {
        return None;
    }
    let mut code = other.to_owned();
    let start = "val x = ".len();
    let words: Vec<SyntaxNode<'_>> = super::names(probe.root())
        .filter(|n| n.start_byte() >= start && is_unqualified(*n))
        .collect();
    let mut own_receiver = true;
    for word in words.iter().rev() {
        let text = probe.text_of(*word);
        let is_label = word.parent().is_some_and(|p| {
            p.kind() == "value_argument"
                && syntax::has_token(p, "=")
                && word.prev_named_sibling().is_none()
        });
        if let (false, Some((_, value))) = (is_label, given.iter().find(|(n, _)| n == text)) {
            code.replace_range(word.start_byte() - start..word.end_byte() - start, value);
        }
    }
    for this in syntax::descendants(probe.root()).filter(|n| n.kind() == "this_expression") {
        own_receiver = false;
        if this.start_byte() == start {
            let object = syntax::named_children(chain)
                .next()
                .filter(|_| chain != name)?;
            let rest = code.strip_prefix("this")?.to_owned();
            code = format!("{}{rest}", context.text(object));
        } else {
            return None;
        }
    }
    let target = call.unwrap_or(chain);
    // Of a member, the same object's other member is meant.
    let is_static = other.starts_with(|c: char| c.is_ascii_uppercase());
    let edit = match own_receiver && chain != name && !is_static {
        true => TextEdit {
            range: TextRange::new(used.range.start as usize, target.end_byte()),
            new_text: code.clone(),
        },
        false => replace(target, code.clone()),
    };
    let title = format!("Replace with `{code}`");
    let change = Ok(context.change(vec![edit]));
    Some(Offer::new("fix.replace", &title, KIND, change))
}

/// What is needed for a name that nothing declares.
fn created(context: &Context<'_>, name: &hir::UnresolvedName) -> Vec<Offer> {
    let mut out = Vec::new();
    let Some(node) = context.node_at(name.range).filter(|n| is_name(*n)) else {
        return out;
    };
    let word = context.text(node).to_owned();
    let is_class = word.starts_with(|c: char| c.is_ascii_uppercase());
    let (chain, receiver) = match node.parent().filter(|p| p.kind() == "navigation_suffix") {
        Some(suffix) => match suffix.parent() {
            Some(chain) => (chain, syntax::named_children(chain).next()),
            None => return out,
        },
        None => (node, None),
    };
    let call = chain.parent().filter(|p| {
        p.kind() == "call_expression" && syntax::named_children(*p).next() == Some(chain)
    });
    let owner = match (&name.site, receiver) {
        (NameSite::Member(ty), Some(_)) => Some(ty.clone()),
        (NameSite::Scope, None) => None,
        _ => return out,
    };
    if let Some(call) = call {
        if is_class && owner.is_none() {
            out.push(offer(
                "create.class",
                format!("Create the class `{word}`"),
                class(context, &word, Some(call), node),
            ));
            return out;
        }
        let change = function(context, &word, call, owner.as_ref(), node);
        out.push(offer(
            "create.function",
            format!("Create the function `{word}`"),
            change,
        ));
        return out;
    }
    if is_class && owner.is_none() {
        return out;
    }
    let change = property(context, &word, chain, owner.as_ref(), node);
    out.push(offer(
        "create.property",
        format!("Create the property `{word}`"),
        change,
    ));
    if owner.is_none() {
        let change = variable(context, &word, node);
        out.push(offer(
            "create.variable",
            format!("Create the variable `{word}`"),
            change,
        ));
        let change = parameter(context, &word, node);
        out.push(offer(
            "create.parameter",
            format!("Create the parameter `{word}`"),
            change,
        ));
    }
    out
}

fn offer(id: &'static str, title: String, change: Change) -> Offer {
    Offer::new(id, &title, KIND, change)
}

/// The type a value has to have where it is, when that is written nearby.
fn expected(context: &Context<'_>, node: SyntaxNode<'_>) -> Option<(String, Vec<String>)> {
    let parent = node.parent()?;
    let written = |ty: SyntaxNode<'_>| (context.text(ty).to_owned(), Vec::new());
    let function = |n| ancestors(n).find(|n| n.kind() == "function_declaration");
    match parent.kind() {
        "statements" => Some(("Unit".to_owned(), Vec::new())),
        "property_declaration" => {
            let variable =
                syntax::named_children(parent).find(|n| n.kind() == "variable_declaration")?;
            let mut parts = syntax::named_children(variable);
            parts
                .find(|n| syntax::ast::kotlin::is_type(*n))
                .map(written)
        }
        "jump_expression" | "function_body" => {
            super::extract::written_result(function(parent)?).map(written)
        }
        "assignment" => {
            let target = syntax::named_children(parent).next()?;
            let target = syntax::named_children(target).last()?;
            let ty = match context.local(target) {
                Some((_, local)) => local.ty.clone(),
                None => context
                    .inference
                    .name_at(target.start_byte() as u32)?
                    .ty
                    .clone(),
            };
            (!ty.has_unknown_part()).then(|| context.written(&ty))
        }
        "if_expression"
        | "while_statement"
        | "conjunction_expression"
        | "disjunction_expression"
        | "prefix_expression" => Some(("Boolean".to_owned(), Vec::new())),
        "value_argument" => {
            let list = parent.parent()?;
            let index =
                syntax::children_of_kind(list, "value_argument").position(|n| n == parent)?;
            let call = ancestors(list).find(|n| n.kind() == "call_expression")?;
            let callee = syntax::named_children(call).next()?;
            let callee = match callee.kind() {
                "navigation_expression" => {
                    syntax::named_children(syntax::named_children(callee).last()?).last()?
                }
                _ => callee,
            };
            let location = context.declaration(callee)?;
            let types = hir::Types::new(context.db, context.source);
            let signature = types.signature(hir::Callable::Function(location))?;
            let ty = &signature.parameters.get(index)?.ty;
            let is_open = ty.has_unknown_part() || !signature.type_parameters.is_empty();
            (!is_open).then(|| context.written(ty))
        }
        "additive_expression"
        | "comparison_expression"
        | "equality_expression"
        | "multiplicative_expression" => {
            let other = syntax::named_children(parent).find(|n| *n != node)?;
            context.type_of(other).map(|ty| context.written(&ty))
        }
        _ => None,
    }
}

/// `(a: Int, b: String)` for the arguments of a call.
fn parameters(context: &Context<'_>, call: SyntaxNode<'_>) -> (Vec<String>, Vec<String>) {
    let mut out: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut imports = Vec::new();
    let suffix = syntax::named_children(call).last();
    let parts = suffix.into_iter().flat_map(syntax::named_children);
    for part in parts {
        if part.kind() == "annotated_lambda" {
            out.push("block: () -> Unit".to_owned());
        }
        for argument in syntax::children_of_kind(part, "value_argument") {
            let mut children = syntax::named_children(argument);
            let Some(first) = children.next() else {
                continue;
            };
            let (name, value) = match syntax::has_token(argument, "=") {
                true => (
                    context.text(first).to_owned(),
                    children.last().unwrap_or(first),
                ),
                false if is_name(first) => (context.text(first).to_owned(), first),
                false => {
                    let name = suggested_name(context, first);
                    (
                        name.trim_end_matches(|c: char| c.is_ascii_digit())
                            .to_owned(),
                        first,
                    )
                }
            };
            let name = unique(&name, |n| names.iter().any(|known| known == n));
            let ty = match context.type_of(value) {
                Some(ty) => {
                    let (ty, needed) = context.written(&ty);
                    imports.extend(needed);
                    ty
                }
                None => "Any?".to_owned(),
            };
            out.push(format!("{name}: {ty}"));
            names.push(name);
        }
    }
    (out, imports)
}

/// Where a new member goes: the class of `owner`, or after the declaration around the use.
enum Place {
    Body(FileId, TextRange),
    After(TextRange),
}

/// The class of a value when its code is in the project.
fn place(
    context: &Context<'_>,
    changes: &mut Changes<'_, '_>,
    owner: Option<&Ty>,
    node: SyntaxNode<'_>,
) -> Result<Place, String> {
    if let Some(ty) = owner {
        let class = ty.class().ok_or("its receiver is no class")?.class;
        let source = class.file().ok_or("its receiver is a class of a library")?;
        if source.language(context.db) != hir::Language::Kotlin {
            return Err("its receiver is a class in Java".to_owned());
        }
        let file = source.file_id(context.db);
        changes.context(file)?;
        let map = hir::file_item_source_map(context.db, source);
        return Ok(Place::Body(file, map.ranges(class.item).range));
    }
    let around = ancestors(node).find(|n| {
        let is_member = n
            .parent()
            .is_some_and(|p| matches!(p.kind(), "class_body" | "source_file" | "enum_class_body"));
        is_member && n.kind() != "import_list"
    });
    let around = around.ok_or("it isn't in a declaration")?;
    Ok(Place::After(TextRange::of(around)))
}

fn put(
    context: &Context<'_>,
    changes: &mut Changes<'_, '_>,
    place: Place,
    code: impl Fn(&str) -> String,
    first: bool,
) -> Result<(), String> {
    match place {
        Place::After(range) => {
            let indent = context.indent(range.start as usize).to_owned();
            let edit = match first {
                true => {
                    let node = context.node_at(range).ok_or("the place isn't readable")?;
                    let start = super::first_byte(context, node);
                    insert(start, format!("{}\n\n{indent}", code(&indent)))
                }
                false => insert(range.end as usize, format!("\n\n{indent}{}", code(&indent))),
            };
            changes.edit(context.file(), edit);
        }
        Place::Body(file, range) => {
            let there = changes.context(file)?;
            let node = there.node_at(range).ok_or("the class isn't readable")?;
            let indent = there.indent(node.start_byte()).to_owned();
            let inner = format!("{indent}    ");
            let body = syntax::named_children(node).find(|n| n.kind().ends_with("class_body"));
            let edit = match body {
                None => insert(
                    node.end_byte(),
                    format!(" {{\n{inner}{}\n{indent}}}", code(&inner)),
                ),
                Some(body) => {
                    super::at_end(&there, body, &format!("{inner}{}", code(&inner)), &indent)
                }
            };
            changes.edit(file, edit);
        }
    }
    Ok(())
}

fn function(
    context: &Context<'_>,
    word: &str,
    call: SyntaxNode<'_>,
    owner: Option<&Ty>,
    node: SyntaxNode<'_>,
) -> Change {
    let mut changes = Changes::new(context);
    let (parameters, mut imports) = parameters(context, call);
    let (result, needed) =
        expected(context, call).unwrap_or_else(|| ("Any?".to_owned(), Vec::new()));
    imports.extend(needed);
    let result = match result.as_str() {
        "Unit" => String::new(),
        ty => format!(": {ty}"),
    };
    // A library's class gets an extension.
    let (place, head) = match place(context, &mut changes, owner, node) {
        Ok(place) => {
            let private = if owner.is_none() { "private " } else { "" };
            (place, format!("{private}fun {word}"))
        }
        Err(why) => {
            let Some(owner) = owner else { return Err(why) };
            let (ty, needed) = context.written(owner);
            imports.extend(needed);
            let top =
                ancestors(node).find(|n| n.parent().is_some_and(|p| p.kind() == "source_file"));
            let top = top.ok_or("it isn't in a declaration")?;
            (
                Place::After(TextRange::of(top)),
                format!("private fun {ty}.{word}"),
            )
        }
    };
    let file = match &place {
        Place::Body(file, _) => *file,
        Place::After(_) => context.file(),
    };
    let code = |indent: &str| {
        format!(
            "{head}({}){result} {{\n{indent}    TODO()\n{indent}}}",
            parameters.join(", ")
        )
    };
    put(context, &mut changes, place, code, false)?;
    for import in imports {
        changes.import(file, import);
    }
    Ok(changes.finish())
}

fn property(
    context: &Context<'_>,
    word: &str,
    chain: SyntaxNode<'_>,
    owner: Option<&Ty>,
    node: SyntaxNode<'_>,
) -> Change {
    let mut changes = Changes::new(context);
    let (ty, imports) = type_here(context, chain);
    let place = place(context, &mut changes, owner, node)?;
    let file = match &place {
        Place::Body(file, _) => *file,
        Place::After(_) => context.file(),
    };
    let private = if owner.is_none() { "private " } else { "" };
    let keyword = keyword(chain);
    let code = |_: &str| format!("{private}{keyword} {word}: {ty} = TODO()");
    put(context, &mut changes, place, code, owner.is_none())?;
    for import in imports {
        changes.import(file, import);
    }
    Ok(changes.finish())
}

/// `var` for what is assigned.
fn keyword(chain: SyntaxNode<'_>) -> &'static str {
    let is_target = |n: SyntaxNode<'_>| n.kind() == "directly_assignable_expression";
    match is_target(chain) || chain.parent().is_some_and(is_target) {
        true => "var",
        false => "val",
    }
}

fn type_here(context: &Context<'_>, node: SyntaxNode<'_>) -> (String, Vec<String>) {
    let target = [Some(node), node.parent()]
        .into_iter()
        .flatten()
        .find(|n| n.kind() == "directly_assignable_expression");
    let ty = match target {
        Some(target) => syntax::next_named_sibling(target)
            .and_then(|value| context.type_of(value))
            .map(|ty| context.written(&ty)),
        None => expected(context, node),
    };
    match ty {
        Some((ty, imports)) if ty != "Unit" => (ty, imports),
        _ => ("Any?".to_owned(), Vec::new()),
    }
}

fn variable(context: &Context<'_>, word: &str, node: SyntaxNode<'_>) -> Change {
    let assigned = node
        .parent()
        .filter(|p| p.kind() == "directly_assignable_expression");
    if let Some(statement) = assigned.and_then(|a| a.parent()) {
        return match statement.parent().is_some_and(|p| p.kind() == "statements") {
            true => Ok(context.change(vec![insert(statement.start_byte(), "val ")])),
            false => Err("it isn't assigned in a statement".to_owned()),
        };
    }
    let mut around = ancestors(node);
    let statement = around
        .find(|n| n.parent().is_some_and(|p| p.kind() == "statements"))
        .ok_or("it isn't in a body with statements")?;
    let (ty, imports) = type_here(context, node);
    let indent = context.indent(statement.start_byte());
    let mut edits = context.import_edits(imports);
    edits.push(insert(
        statement.start_byte(),
        format!("val {word}: {ty} = TODO()\n{indent}"),
    ));
    Ok(context.change(edits))
}

fn parameter(context: &Context<'_>, word: &str, node: SyntaxNode<'_>) -> Change {
    let function = ancestors(node).find(|n| n.kind() == "function_declaration");
    let function = function.ok_or("it isn't in a function")?;
    let mut parts = syntax::named_children(function);
    let name = parts
        .find(|n| is_name(*n))
        .ok_or("the function has no name")?;
    let (ty, imports) = type_here(context, node);
    let mut change =
        super::signature::with_parameter(context, name, &format!("{word}: {ty} = TODO()"))?;
    let own = context.file();
    let edits = context.import_edits(imports);
    match change.edits.iter_mut().find(|(file, _)| *file == own) {
        Some((_, known)) => known.extend(edits),
        None => change.edits.push((own, edits)),
    }
    Ok(change)
}

fn class(
    context: &Context<'_>,
    word: &str,
    call: Option<SyntaxNode<'_>>,
    node: SyntaxNode<'_>,
) -> Change {
    let mut changes = Changes::new(context);
    let (parameters, imports) = match call {
        Some(call) => parameters(context, call),
        None => Default::default(),
    };
    let top = ancestors(node).find(|n| n.parent().is_some_and(|p| p.kind() == "source_file"));
    let top = top.ok_or("it isn't in a declaration")?;
    let head = match parameters.is_empty() {
        true => format!("class {word}"),
        false => {
            let fields: Vec<String> = parameters.iter().map(|p| format!("val {p}")).collect();
            format!("class {word}({})", fields.join(", "))
        }
    };
    let place = Place::After(TextRange::of(top));
    put(context, &mut changes, place, |_| head.clone(), false)?;
    for import in imports {
        changes.import(context.file(), import);
    }
    Ok(changes.finish())
}

/// Classes for the types in the selection that nothing declares.
fn created_types(context: &Context<'_>) -> Option<Offer> {
    let node = context.node_at(context.range)?;
    let node = syntax::descendants(node).find(|n| {
        let range = TextRange::of(*n);
        let is_there = range.start <= context.range.end && context.range.start <= range.end;
        is_there
            && n.kind() == "type_identifier"
            && n.prev_named_sibling().is_none()
            && n.parent().is_some_and(|p| p.kind() == "user_type")
    })?;
    if node
        .next_named_sibling()
        .is_some_and(|n| n.kind() == "type_identifier")
    {
        return None;
    }
    let word = context.text(node);
    let path = hir::Path::new([hir::Name::new(word)]);
    let there = hir::resolve_type_path(context.db, context.source, &path, node.start_byte());
    if there != hir::Resolution::Unresolved {
        return None;
    }
    let mut change: Result<SourceChange, String> = class(context, word, None, node);
    let is_supertype = ancestors(node)
        .take(4)
        .any(|n| n.kind() == "delegation_specifier");
    let is_called = ancestors(node)
        .take(3)
        .any(|n| n.kind() == "constructor_invocation");
    if is_supertype && let Ok(change) = &mut change {
        let kind = if is_called { "open class" } else { "interface" };
        for edit in change.edits.iter_mut().flat_map(|(_, edits)| edits) {
            edit.new_text =
                edit.new_text
                    .replacen(&format!("class {word}"), &format!("{kind} {word}"), 1);
        }
    }
    Some(offer("create.class", format!("Create `{word}`"), change))
}
