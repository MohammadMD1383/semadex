//! semadex: the `T` of `class Box<T>` and where it is used. It has no item, and
//! nothing outside of its file can name it: it is a local there.

use hir::{Local, LocalKind, Ty};
use syntax::{SyntaxNode, TextRange, has_token, named_children};

/// The type parameter that `identifier` declares or names.
pub(crate) fn at(parse: &syntax::Parse, identifier: SyntaxNode<'_>) -> Option<Local> {
    let parent = identifier.parent()?;
    let can_name = match parent.kind() {
        // Not a part of `a.T` or `T.Inner`.
        "user_type" => {
            let parts = named_children(parent).filter(|part| part.kind() == "type_identifier");
            parts.count() == 1
        }
        "type_parameter" => return declared(parse, identifier),
        "type_constraint" => named_children(parent)
            .filter(|part| part.kind() != "annotation")
            .take(1)
            .any(|part| part == identifier),
        // `T::class` of a `reified T`.
        _ => {
            let after = parse.text()[identifier.end_byte()..].trim_start();
            after.starts_with("::")
        }
    };
    if !can_name {
        return None;
    }
    seen_from(parse, parent, parse.text_of(identifier))
}

/// The type parameter that `name` means in `place`.
pub(crate) fn seen_from(parse: &syntax::Parse, place: SyntaxNode<'_>, name: &str) -> Option<Local> {
    let mut around = place;
    loop {
        let own = named_children(around)
            .filter(|child| child.kind() == "type_parameters")
            .flat_map(named_children)
            .filter_map(|parameter| {
                named_children(parameter).find(|part| part.kind() == "type_identifier")
            })
            .find(|declared| parse.text_of(*declared) == name);
        if let Some(own) = own {
            return declared(parse, own);
        }
        let above = around.parent()?;
        // Only an `inner` class sees those of the class it is in.
        let is_class = matches!(
            around.kind(),
            "class_declaration" | "object_declaration" | "companion_object"
        );
        if is_class && above.kind() == "class_body" && !is_inner(parse, around) {
            return None;
        }
        around = above;
    }
}

fn declared(parse: &syntax::Parse, name: SyntaxNode<'_>) -> Option<Local> {
    let is_it = named_children(name.parent()?).find(|part| part.kind() == "type_identifier");
    (is_it == Some(name)).then(|| Local {
        name: hir::Name::new(parse.text_of(name)),
        name_range: TextRange::of(name),
        ty: Ty::Unknown,
        kind: LocalKind::TypeParameter,
    })
}

fn is_inner(parse: &syntax::Parse, class: SyntaxNode<'_>) -> bool {
    named_children(class)
        .filter(|child| child.kind() == "modifiers")
        .flat_map(named_children)
        .any(|modifier| parse.text_of(modifier) == "inner" || has_token(modifier, "inner"))
}
