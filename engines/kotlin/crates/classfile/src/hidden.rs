//! semadex: what a public class has from supertypes that aren't public.
//!
//! `StringBuilder` gets `setLength` from `AbstractStringBuilder`, which
//! only its package sees. Users see the member and never the class, so the
//! member is given to the public class.

use intern::Name;
use rustc_hash::FxHashMap;

use crate::{ClassName, LibraryClass, LibraryType, Member, TypeArgument};

/// Gives each of `classes` the members of its supertypes in `hidden`, and
/// their supertypes in their place.
pub fn give_hidden_members(classes: &mut [LibraryClass], hidden: Vec<LibraryClass>) {
    if hidden.is_empty() {
        return;
    }
    let hidden: FxHashMap<ClassName, LibraryClass> = hidden
        .into_iter()
        .map(|class| (class.name.clone(), class))
        .collect();
    for class in classes {
        // A hierarchy of a corrupt archive may go in circles.
        let mut left = hidden.len();
        while left > 0 && replace_one(class, &hidden) {
            left -= 1;
        }
    }
}

/// Puts what the first hidden supertype of `class` has in its place;
/// whether there was one.
fn replace_one(class: &mut LibraryClass, hidden: &FxHashMap<ClassName, LibraryClass>) -> bool {
    let found = class
        .supertypes
        .iter()
        .enumerate()
        .find_map(|(index, supertype)| {
            let LibraryType::Class {
                name, arguments, ..
            } = supertype
            else {
                return None;
            };
            let above = hidden.get(name)?;
            Some((index, above, arguments.clone()))
        });
    let Some((index, above, arguments)) = found else {
        return false;
    };
    let given: FxHashMap<Name, LibraryType> = above
        .type_parameters
        .iter()
        .zip(arguments)
        .filter_map(|(parameter, argument)| match argument {
            TypeArgument::Type { type_ref, .. } => Some((parameter.name, type_ref)),
            TypeArgument::Star => None,
        })
        .collect();
    let supertypes = above.supertypes.iter().map(|one| substitute(one, &given));
    class.supertypes.splice(index..=index, supertypes);
    for member in &above.members {
        let is_constructor = member.return_type.is_none();
        if is_constructor || has_like(class, member) {
            continue;
        }
        let mut member = member.clone();
        for parameter in &mut member.parameters {
            parameter.type_ref = substitute(&parameter.type_ref, &given);
        }
        member.return_type = member.return_type.map(|one| substitute(&one, &given));
        class.members.push(member);
    }
    true
}

/// Whether `class` declares `member` itself: the same name and as many
/// parameters of types spelled alike.
fn has_like(class: &LibraryClass, member: &Member) -> bool {
    class.members.iter().any(|own| {
        own.name == member.name
            && own.kind == member.kind
            && own.parameters.len() == member.parameters.len()
            && own
                .parameters
                .iter()
                .zip(&member.parameters)
                .all(|(own, other)| may_be_alike(&own.type_ref, &other.type_ref))
    })
}

fn may_be_alike(first: &LibraryType, second: &LibraryType) -> bool {
    match (first, second) {
        (LibraryType::Class { name: first, .. }, LibraryType::Class { name: second, .. }) => {
            first == second
        }
        (LibraryType::Array(first), LibraryType::Array(second)) => may_be_alike(first, second),
        // What a type parameter stands for may be spelled either way.
        (LibraryType::TypeParameter { .. }, other) | (other, LibraryType::TypeParameter { .. }) => {
            !matches!(other, LibraryType::Primitive(_))
        }
        (first, second) => first == second,
    }
}

fn substitute(ty: &LibraryType, given: &FxHashMap<Name, LibraryType>) -> LibraryType {
    match ty {
        LibraryType::TypeParameter { name, .. } => {
            given.get(name).cloned().unwrap_or_else(|| ty.clone())
        }
        LibraryType::Class {
            name,
            arguments,
            nullable,
        } => LibraryType::Class {
            name: name.clone(),
            arguments: arguments
                .iter()
                .map(|argument| match argument {
                    TypeArgument::Star => TypeArgument::Star,
                    TypeArgument::Type { variance, type_ref } => TypeArgument::Type {
                        variance: *variance,
                        type_ref: substitute(type_ref, given),
                    },
                })
                .collect(),
            nullable: *nullable,
        },
        LibraryType::Array(element) => LibraryType::Array(Box::new(substitute(element, given))),
        other => other.clone(),
    }
}
