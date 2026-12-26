//! What a class extends, and the type arguments of the types written.

use base_db::{SourceDatabase, SourceFile};
use hir_def::item_tree::{ClassKind, ItemKind, Modifiers, Signature};
use hir_def::resolver::{Resolution, resolve_type_path};
use hir_def::{ItemContainer, ItemLocation, file_item_tree, item_source_map, item_tree};
use intern::{Name, Path};
use syntax::ast::AstNode;
use syntax::ast::kotlin::{ClassDeclaration, Declaration, DelegationSpecifier, UserType};
use syntax::{SyntaxNode, TextRange, named_children};

use super::{Findings, Rule, is_annotated, is_multiplatform, is_workspace, node_at};
use crate::infer::fit::Fit;
use crate::members::{Types, is_java};
use crate::ty::{Nullability, Ty, TypeParameterId};

pub(super) fn check(db: &dyn SourceDatabase, file: SourceFile, found: &mut Findings) {
    let parse = base_db::parse(db, file);
    let types = Types::new(db, file);
    let tree = file_item_tree(db, file);
    let source_map = item_source_map(db, ItemContainer::File(file));
    for (id, item) in tree.indexed_items() {
        let ItemKind::Class(kind) = item.kind else {
            continue;
        };
        let class = ItemLocation::in_file(file, id);
        if is_multiplatform(db, class) {
            continue;
        }
        let Some(node) = node_at(parse.root(), source_map.ranges(id).range) else {
            continue;
        };
        supertypes_of(db, file, parse.text(), &types, class, kind, node, found);
    }
    for node in syntax::descendants(parse.root()) {
        match node.kind() {
            "user_type" => type_arguments(db, file, parse.text(), &types, node, found),
            "object_literal" => {
                for specifier in named_children(node).filter_map(DelegationSpecifier::cast) {
                    supertype(db, file, parse.text(), &types, specifier, found);
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn supertypes_of(
    db: &dyn SourceDatabase,
    file: SourceFile,
    text: &str,
    types: &Types<'_>,
    class: ItemLocation,
    kind: ClassKind,
    node: SyntaxNode<'_>,
    found: &mut Findings,
) {
    let (specifiers, has_secondary) = match Declaration::cast(node) {
        Some(Declaration::Class(class)) => (
            class.supertypes().collect::<Vec<_>>(),
            class.primary_constructor().is_none()
                && class
                    .members()
                    .any(|member| matches!(member, Declaration::SecondaryConstructor(_))),
        ),
        Some(Declaration::Object(object)) => (object.supertypes().collect(), false),
        Some(Declaration::Companion(companion)) => (companion.supertypes().collect(), false),
        _ => return,
    };
    let mut classes = 0;
    for specifier in specifiers {
        let Some(base) = supertype(db, file, text, types, specifier, found) else {
            continue;
        };
        let base_tree = item_tree(db, base.container);
        let base_item = base_tree.item(base.item);
        let range = TextRange::of(specifier.type_node().unwrap_or(specifier.syntax()));
        // A supertype that has `class` above it.
        let cyclic = is_workspace(base)
            && (base == class
                || types
                    .all_supertypes(&types.self_type(base))
                    .iter()
                    .any(|above| above.class == class));
        if cyclic {
            found.add(
                Rule::InvalidSupertype,
                range,
                format!("`{}` extends this class itself", base_item.name),
            );
        }
        if super::is_interface(base_item)
            || base_item.kind == ItemKind::Class(ClassKind::Annotation)
        {
            continue;
        }
        if kind == ClassKind::Interface {
            found.add(
                Rule::InvalidSupertype,
                range,
                format!(
                    "An interface can't extend `{}`, which is a class",
                    base_item.name
                ),
            );
            continue;
        }
        classes += 1;
        if classes == 2 {
            found.add(
                Rule::InvalidSupertype,
                range,
                "A class can extend only one class".to_owned(),
            );
        }
        let is_called = named_children(specifier.syntax())
            .any(|child| child.kind() == "constructor_invocation");
        let is_expect = base_item.modifiers.contains(Modifiers::EXPECT);
        if !is_called && !specifier.is_delegated() && !has_secondary && !is_expect {
            found.add(
                Rule::InvalidSupertype,
                range,
                format!(
                    "`{}` is a class: call its constructor, `{}(…)`",
                    base_item.name, base_item.name
                ),
            );
        }
    }
}

/// The class a supertype names, once it's one that can be extended.
fn supertype(
    db: &dyn SourceDatabase,
    file: SourceFile,
    text: &str,
    types: &Types<'_>,
    specifier: DelegationSpecifier<'_>,
    found: &mut Findings,
) -> Option<ItemLocation> {
    let written = specifier.type_node()?;
    let user_type = UserType::cast(written)?;
    let named = resolved(db, file, text, user_type)?;
    let base = types.unaliased(named);
    let tree = item_tree(db, base.container);
    let item = tree.item(base.item);
    let ItemKind::Class(kind) = item.kind else {
        return None;
    };
    if is_multiplatform(db, base) {
        return None;
    }
    let range = TextRange::of(written);
    let is_called =
        named_children(specifier.syntax()).any(|child| child.kind() == "constructor_invocation");
    if kind == ClassKind::Interface {
        if is_called {
            found.add(
                Rule::InvalidSupertype,
                range,
                format!("`{}` is an interface: it has no constructor", item.name),
            );
        }
        return Some(base);
    }
    let is_final = match kind {
        ClassKind::Class if is_java(db, base) => item.modifiers.contains(Modifiers::FINAL),
        ClassKind::Class => {
            let open = [Modifiers::OPEN, Modifiers::ABSTRACT, Modifiers::SEALED]
                .into_iter()
                .any(|modifier| item.modifiers.contains(modifier));
            !open && !may_be_opened(db, base)
        }
        ClassKind::Object | ClassKind::CompanionObject | ClassKind::Enum => true,
        ClassKind::Annotation | ClassKind::Interface => false,
    };
    if is_final {
        found.add(
            Rule::InvalidSupertype,
            range,
            format!("`{}` is final and can't be extended", item.name),
        );
    }
    Some(base)
}

/// Whether a compiler plugin may open the class: one of the workspace that
/// has an annotation.
fn may_be_opened(db: &dyn SourceDatabase, class: ItemLocation) -> bool {
    let ItemContainer::File(file) = class.container else {
        return false;
    };
    let parse = base_db::parse(db, file);
    let range = item_source_map(db, class.container)
        .ranges(class.item)
        .range;
    node_at(parse.root(), range)
        .and_then(ClassDeclaration::cast)
        .is_none_or(|class| is_annotated(class.syntax()))
}

/// The one declaration a written type names.
fn resolved(
    db: &dyn SourceDatabase,
    file: SourceFile,
    text: &str,
    user_type: UserType<'_>,
) -> Option<ItemLocation> {
    let segments = user_type.segments();
    let path = Path::new(
        segments
            .iter()
            .map(|(name, _)| Name::new(text[name.byte_range()].trim_matches('`'))),
    );
    match resolve_type_path(db, file, &path, user_type.syntax().start_byte()) {
        Resolution::Declaration(declaration) => Some(declaration),
        _ => None,
    }
}

/// `Box<Int, Int>`, `Box` where `Box<T>` is meant, `Box<String>` where `T`
/// is a `Number`.
fn type_arguments(
    db: &dyn SourceDatabase,
    file: SourceFile,
    text: &str,
    types: &Types<'_>,
    node: SyntaxNode<'_>,
    found: &mut Findings,
) {
    let user_type = UserType::new_unchecked(node);
    let segments = user_type.segments();
    let (Some((name, arguments)), true) = (
        segments.last(),
        segments[..segments.len().saturating_sub(1)]
            .iter()
            .all(|(_, arguments)| arguments.is_none()),
    ) else {
        return;
    };
    let given: Vec<_> = arguments
        .iter()
        .flat_map(|arguments| arguments.projections())
        .collect();
    if given.is_empty() && may_leave_arguments_out(node) {
        return;
    }
    let Some(named) = resolved(db, file, text, user_type) else {
        return;
    };
    let tree = item_tree(db, named.container);
    let item = tree.item(named.item);
    let is_type = matches!(item.kind, ItemKind::Class(_) | ItemKind::TypeAlias);
    // An inner class has the parameters of the one around it as well.
    if !is_type || item.modifiers.contains(Modifiers::INNER) || is_multiplatform(db, named) {
        return;
    }
    let wanted = item.type_parameters.len();
    let range = TextRange::of(*name);
    if given.len() != wanted {
        found.add(
            Rule::TypeArguments,
            range,
            match wanted {
                0 => format!("`{}` takes no type arguments", item.name),
                1 => format!("`{}` takes one type argument", item.name),
                _ => format!("`{}` takes {wanted} type arguments", item.name),
            },
        );
        return;
    }
    if !matches!(item.signature, Signature::Class { .. }) {
        return;
    }
    for (index, projection) in given.iter().enumerate() {
        let Some(written) = projection.type_node() else {
            continue;
        };
        let Some(argument) = UserType::cast(written)
            .filter(|argument| argument.segments().iter().all(|(_, inner)| inner.is_none()))
            .and_then(|argument| resolved(db, file, text, argument))
        else {
            continue;
        };
        let argument_tree = item_tree(db, argument.container);
        let argument_item = argument_tree.item(argument.item);
        if !matches!(argument_item.kind, ItemKind::Class(_))
            || !argument_item.type_parameters.is_empty()
            || is_multiplatform(db, argument)
        {
            continue;
        }
        let ty = Ty::Class(types.self_type(argument));
        let parameter = TypeParameterId {
            owner: named,
            index: index as u32,
        };
        let bounds = types.type_parameter_bounds(parameter);
        let broken = bounds.iter().find(|bound| {
            matches!(bound, Ty::Class(_))
                && !bound.has_type_parameter()
                && bound.nullability() != Nullability::Platform
                && types.fits(&ty, bound) == Fit::No
        });
        if let Some(bound) = broken {
            found.add(
                Rule::TypeArguments,
                TextRange::of(written),
                format!(
                    "`{}` has to be a `{}`, which `{}` isn't",
                    item.type_parameters[index].name,
                    crate::display(db, bound),
                    argument_item.name
                ),
            );
        }
    }
}

/// Where a generic class is named without its arguments: they are inferred
/// (`x is List`, `: Base(1)`), or it is no type (`Box::class`, `@Box`).
fn may_leave_arguments_out(user_type: SyntaxNode<'_>) -> bool {
    let mut node = user_type;
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "nullable_type" | "parenthesized_type" | "type_modifiers" => node = parent,
            "variable_declaration"
            | "parameter"
            | "function_declaration"
            | "class_parameter"
            | "type_projection"
            | "parameter_with_optional_type"
            | "type_constraint"
            | "getter"
            | "function_type" => return false,
            _ => return true,
        }
    }
    true
}
