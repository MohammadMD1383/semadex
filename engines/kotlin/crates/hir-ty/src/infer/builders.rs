//! semadex: what `buildList { add(x) }`, `buildMap { … }` and `sequence { … }` make: a
//! type parameter that only the lambda's receiver has is known from what
//! the lambda calls on that receiver. Exact or silent: when anything else
//! is done with the receiver, or what a call gives it isn't known, the
//! parameter stays unknown.

use intern::Name;
use syntax::SyntaxNode;

use super::call::{ArgumentTypes, Chosen};
use super::declarations::Inferrer;
use crate::TypeParameterId;
use crate::ty::{Substitution, Ty};

/// A lambda being walked whose receiver has type parameters nothing says
/// yet.
pub(super) struct Builder {
    /// The receiver as declared, `MutableList<E>`, and as its lambda sees
    /// it, without `E`.
    declared: Ty,
    seen: Ty,
    open: Vec<TypeParameterId>,
    given: Vec<(TypeParameterId, Ty)>,
    is_unclear: bool,
    /// Which of the implicit receivers it is.
    index: usize,
}

impl Inferrer<'_> {
    /// Before the lambda for a parameter of type `declared` is walked, which
    /// gets `seen`: whether to call [`Self::end_builder`] after it.
    pub(super) fn begin_builder(
        &mut self,
        declared: &Ty,
        seen: &Ty,
        parameters: &[TypeParameterId],
    ) -> bool {
        let (Ty::Function(declared), Ty::Function(seen)) = (declared, seen) else {
            return false;
        };
        let (Some(declared @ Ty::Class(_)), Some(seen)) = (&declared.receiver, &seen.receiver)
        else {
            return false;
        };
        let open: Vec<TypeParameterId> = parameters
            .iter()
            .copied()
            .filter(|parameter| declared.mentions(*parameter))
            .collect();
        if open.is_empty() {
            return false;
        }
        self.builders.push(Builder {
            declared: declared.clone(),
            seen: seen.clone(),
            open,
            given: Vec::new(),
            is_unclear: false,
            index: self.receivers.len(),
        });
        true
    }

    /// Adds what the lambda said to `substitution`.
    pub(super) fn end_builder(&mut self, substitution: &mut Substitution) {
        let Some(builder) = self.builders.pop().filter(|builder| !builder.is_unclear) else {
            return;
        };
        for parameter in &builder.open {
            let given: Vec<Ty> = builder
                .given
                .iter()
                .filter(|(of, _)| of == parameter)
                .map(|(_, ty)| ty.clone())
                .collect();
            if !given.is_empty() {
                let common = self.types.common_type(&given);
                if !common.has_unknown_part() && !matches!(common, Ty::Nothing { .. }) {
                    substitution.bind(*parameter, common);
                }
            }
        }
    }

    /// `this` of a builder used for something else than a call on it, which
    /// may give it anything.
    pub(super) fn builder_is_used(&mut self, this: SyntaxNode<'_>, index: usize) {
        let is_followed = this.parent().is_some_and(|parent| match parent.kind() {
            "navigation_expression" | "indexing_expression" => parent.named_child(0) == Some(this),
            // `this[key] = value`, see `note_builder_element`.
            "directly_assignable_expression" => parent.named_child_count() == 2,
            _ => false,
        });
        if is_followed {
            return;
        }
        for builder in &mut self.builders {
            builder.is_unclear |= builder.index == index;
        }
    }

    /// `this[key] = value` in the lambda.
    pub(super) fn note_builder_element(
        &mut self,
        target: SyntaxNode<'_>,
        is_plain: bool,
        indices: &[Ty],
        value: &Ty,
    ) {
        let on = target
            .named_child(0)
            .filter(|on| on.kind() == "this_expression");
        let Some(index) = on.and_then(|on| self.this_receiver(on)) else {
            return;
        };
        let of_map = crate::lower::builtin(
            self.db,
            self.file,
            crate::lower::KnownPackage::KotlinCollections,
            "MutableMap",
            Vec::new(),
        );
        let found = self
            .builders
            .iter()
            .rposition(|builder| builder.index == index);
        let Some(found) = found else { return };
        let as_map = of_map.class().and_then(|map| {
            self.types
                .as_supertype(&self.builders[found].declared, map.class)
        });
        let builder = &mut self.builders[found];
        match (as_map.as_ref().map(|map| &map.arguments[..]), indices) {
            (
                Some(
                    [
                        Ty::TypeParameter { parameter: key, .. },
                        Ty::TypeParameter { parameter, .. },
                    ],
                ),
                [index],
            ) if is_plain && !index.has_unknown_part() && !value.has_unknown_part() => {
                builder.given.push((*key, index.clone()));
                builder.given.push((*parameter, value.clone()));
            }
            _ => builder.is_unclear = true,
        }
    }

    /// The builder whose member, or extension, the call named at `name_node`
    /// is of, when its receiver is `receiver`.
    fn builder_called(&self, name_node: SyntaxNode<'_>, receiver: &Ty) -> Option<usize> {
        let found = self
            .builders
            .iter()
            .rposition(|builder| builder.seen == *receiver)?;
        let parent = name_node.parent()?;
        let is_on_it = match parent.kind() {
            "call_expression" => true,
            "navigation_suffix" => {
                let on = parent.parent()?.named_child(0)?;
                on.kind() == "this_expression"
                    && self.this_receiver(on) == Some(self.builders[found].index)
            }
            _ => false,
        };
        is_on_it.then_some(found)
    }

    /// Which of several is called isn't known.
    pub(super) fn unclear_builder_call(&mut self, name_node: Option<SyntaxNode<'_>>, on: &Ty) {
        if let Some(name_node) = name_node
            && let Some(found) = self.builder_called(name_node, on)
        {
            self.builders[found].is_unclear = true;
        }
    }

    /// `add(x)` in the lambda: `E` is what `x` is, at least.
    pub(super) fn note_builder_call(
        &mut self,
        name_node: Option<SyntaxNode<'_>>,
        name: Name,
        chosen: &Chosen<'_>,
        arguments: &ArgumentTypes,
    ) {
        let Some(name_node) = name_node else { return };
        let Some(on) = chosen.on.filter(|_| !self.builders.is_empty()) else {
            return;
        };
        let Some(found) = self.builder_called(name_node, on) else {
            return;
        };
        let builder = &self.builders[found];
        let (open, declared) = (builder.open.clone(), builder.declared.clone());
        let mut given = Vec::new();
        let mut is_unclear = false;
        match &chosen.signature.receiver {
            None => {
                let members = self.types.members_named(&declared, name);
                let member = members
                    .into_iter()
                    .find(|member| member.location == chosen.location);
                let Some(member) = member else { return };
                for (index, ty) in arguments {
                    let wanted = chosen.signature.parameters[*index]
                        .ty
                        .substitute(&member.substitution);
                    let gives = |parameter: &TypeParameterId| match &wanted {
                        Ty::Function(function) => function.result.mentions(*parameter),
                        wanted => wanted.mentions(*parameter),
                    };
                    let asked: Vec<TypeParameterId> = open.iter().copied().filter(gives).collect();
                    let mut said = Substitution::default();
                    self.types.unify(&wanted, ty, &asked, &mut said);
                    let is_function = matches!((ty, &wanted), (Ty::Function(_), Ty::Class(_)));
                    for parameter in asked {
                        match said.get(parameter) {
                            // `add(null)`
                            _ if matches!(ty, Ty::Nothing { nullable: true }) => {
                                given.push((parameter, ty.clone()));
                            }
                            Some(ty) if !ty.has_unknown_part() => {
                                given.push((parameter, ty.clone()))
                            }
                            _ => is_unclear |= !is_function,
                        }
                    }
                }
            }
            Some(extended) => {
                let own = &chosen.signature.type_parameters;
                let mut said = Substitution::default();
                for (index, ty) in arguments {
                    let wanted = &chosen.signature.parameters[*index].ty;
                    let mut one = Substitution::default();
                    self.types.unify(wanted, ty, own, &mut one);
                    for parameter in own {
                        let common = match (said.get(*parameter), one.get(*parameter)) {
                            (None, Some(ty)) => ty.clone(),
                            (Some(known), Some(ty)) => {
                                self.types.common_type(&[known.clone(), ty.clone()])
                            }
                            (_, None) => continue,
                        };
                        said.insert(*parameter, common);
                    }
                }
                let Ty::Class(class) = extended else { return };
                let Some(as_extended) = self.types.as_supertype(&declared, class.class) else {
                    return;
                };
                for (argument, wanted) in as_extended.arguments.iter().zip(&class.arguments) {
                    let Ty::TypeParameter { parameter, .. } = argument else {
                        continue;
                    };
                    let wanted = wanted.substitute(&said);
                    let is_said = !wanted.has_type_parameter() && !wanted.has_unknown_part();
                    if open.contains(parameter) && is_said {
                        given.push((*parameter, wanted));
                    }
                }
            }
        }
        let builder = &mut self.builders[found];
        builder.given.extend(given);
        builder.is_unclear |= is_unclear;
    }
}
