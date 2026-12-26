//! semadex: classes without items of their own, `object : Base { … }` and
//! those written in a function, against their supertypes: the rules of
//! `declaration_checks`, for members that only the body's syntax tells.

use hir_def::item_tree::{ItemKind, Modifiers, Visibility};
use hir_def::{ItemLocation, item_tree};
use intern::Name;

use super::overrides::{ErasedType, JAVA_GETTER, MemberShape, renamed_built_in};
use super::{Member, Types, class_substitution, is_java};
use crate::ty::{ClassType, Ty};

/// A member such a class declares.
pub struct LocalMember {
    pub name: Name,
    pub kind: LocalMemberKind,
    /// What an extension extends.
    pub receiver: Option<Ty>,
    pub says_override: bool,
}

pub enum LocalMemberKind {
    Property,
    Function {
        parameters: Vec<Ty>,
        /// Not with type parameters of its own, or a `vararg`.
        comparable: bool,
    },
}

/// What is wrong with such a class.
pub enum LocalClassFinding {
    NothingToOverride { member: usize },
    HiddenMember { member: usize, hidden: ItemLocation },
    NotImplemented { missing: ItemLocation },
}

/// Whether such a class has to implement all it inherits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Completeness {
    Complete,
    /// Abstract, an interface, or one that delegates.
    Open,
}

impl LocalMember {
    fn shape(&self) -> MemberShape {
        let extension = self.receiver.is_some();
        match &self.kind {
            LocalMemberKind::Property => MemberShape::Property { extension },
            LocalMemberKind::Function { parameters, .. } => MemberShape::Function {
                parameters: parameters.len(),
                extension,
            },
        }
    }
}

/// How a member of the class compares with an inherited one of its name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Likeness {
    Same,
    Unknown,
    Different,
}

impl Types<'_> {
    /// What is wrong with a class of `supertypes` that declares `members`.
    pub fn judge_local_class(
        &self,
        supertypes: &[ClassType],
        members: &[LocalMember],
        completeness: Completeness,
    ) -> Vec<LocalClassFinding> {
        let hierarchy = self.hierarchy_of(supertypes);
        let is_known = supertypes
            .iter()
            .all(|supertype| self.hierarchy_complete(supertype.class))
            && !hierarchy
                .iter()
                .any(|supertype| self.is_multiplatform_class(supertype.class));
        if !is_known {
            return Vec::new();
        }
        let mut found: Vec<LocalClassFinding> = members
            .iter()
            .enumerate()
            .filter_map(|(index, member)| self.judge_local_member(index, member, &hierarchy))
            .collect();
        if completeness == Completeness::Complete {
            let missing = self
                .unimplemented_in(hierarchy, None)
                .into_iter()
                .find(|missing| !members.iter().any(|own| self.may_implement(own, missing)));
            found.extend(missing.map(|missing| LocalClassFinding::NotImplemented {
                missing: missing.location,
            }));
        }
        found
    }

    /// What each of `members` of a class of `supertypes` overrides, as far as
    /// that can be told: all it may be, where a type isn't known.
    pub fn overridden_by_local(
        &self,
        supertypes: &[ClassType],
        members: &[LocalMember],
    ) -> Vec<Vec<ItemLocation>> {
        let hierarchy = self.hierarchy_of(supertypes);
        let overridden = |member: &LocalMember| {
            let mut found = Vec::new();
            for supertype in hierarchy.iter().filter(|_| member.says_override) {
                let tree = item_tree(self.db, supertype.class.container);
                for candidate in tree.named(Some(supertype.class.item), member.name) {
                    let inherited = Member {
                        location: ItemLocation {
                            container: supertype.class.container,
                            item: *candidate,
                        },
                        substitution: class_substitution(supertype),
                    };
                    if self.likeness(member, &inherited) != Likeness::Different {
                        found.push(inherited.location);
                    }
                }
            }
            found
        };
        members.iter().map(overridden).collect()
    }

    fn hierarchy_of(&self, supertypes: &[ClassType]) -> Vec<ClassType> {
        let mut hierarchy: Vec<ClassType> = Vec::new();
        let any = self.builtin("Any");
        for supertype in supertypes.iter().chain(any.class()) {
            for class_type in self.all_supertypes(supertype) {
                if !hierarchy
                    .iter()
                    .any(|known| known.class == class_type.class)
                {
                    hierarchy.push(class_type);
                }
            }
        }
        hierarchy
    }

    fn judge_local_member(
        &self,
        index: usize,
        member: &LocalMember,
        hierarchy: &[ClassType],
    ) -> Option<LocalClassFinding> {
        let mut may_override = false;
        for supertype in hierarchy {
            let tree = item_tree(self.db, supertype.class.container);
            for candidate in tree.named(Some(supertype.class.item), member.name) {
                let item = tree.item(*candidate);
                let inherited = Member {
                    location: ItemLocation {
                        container: supertype.class.container,
                        item: *candidate,
                    },
                    substitution: class_substitution(supertype),
                };
                let overridable = item.visibility != Visibility::Private
                    && !item.modifiers.contains(Modifiers::STATIC);
                match self.likeness(member, &inherited) {
                    Likeness::Same if overridable && !member.says_override => {
                        return Some(LocalClassFinding::HiddenMember {
                            member: index,
                            hidden: inherited.location,
                        });
                    }
                    Likeness::Same if overridable => return None,
                    Likeness::Unknown => may_override = true,
                    Likeness::Same | Likeness::Different => {}
                }
            }
        }
        let overrides_nothing = member.says_override
            && !may_override
            && !self.has_members_not_shown(hierarchy)
            && !self.is_accessor_of_java(member, hierarchy);
        overrides_nothing.then_some(LocalClassFinding::NothingToOverride { member: index })
    }

    fn likeness(&self, own: &LocalMember, inherited: &Member) -> Likeness {
        let tree = item_tree(self.db, inherited.location.container);
        let item = tree.item(inherited.location.item);
        if MemberShape::of(&item.kind, &item.signature) != Some(own.shape()) {
            return Likeness::Different;
        }
        let own = self.erased_local_signature(own);
        match (own, self.erased_signature(inherited)) {
            (Some(own), Some(inherited)) if own == inherited => Likeness::Same,
            (Some(_), Some(_)) => Likeness::Different,
            _ => Likeness::Unknown,
        }
    }

    fn erased_local_signature(&self, member: &LocalMember) -> Option<Vec<ErasedType>> {
        let parameters: &[Ty] = match &member.kind {
            LocalMemberKind::Property => &[],
            LocalMemberKind::Function {
                comparable: false, ..
            } => return None,
            LocalMemberKind::Function { parameters, .. } => parameters,
        };
        member
            .receiver
            .iter()
            .chain(parameters)
            .map(|ty| self.erased(ty, None))
            .collect()
    }

    /// Whether `own` is, or may be, what implements `missing`.
    fn may_implement(&self, own: &LocalMember, missing: &Member) -> bool {
        let tree = item_tree(self.db, missing.location.container);
        let item = tree.item(missing.location.item);
        if own.name == item.name && self.likeness(own, missing) != Likeness::Different {
            return true;
        }
        let is_getter = MemberShape::of(&item.kind, &item.signature) == Some(JAVA_GETTER)
            && is_java(self.db, missing.location);
        let property = self.java_property_name(missing.location);
        is_getter
            && matches!(own.kind, LocalMemberKind::Property)
            && (own.name == item.name
                || renamed_built_in(item.name) == Some(own.name.as_str())
                || property.as_deref() == Some(own.name.as_str()))
    }

    /// Kotlin's classes that stand for one of the JDK may override members of
    /// it that Kotlin doesn't show.
    fn has_members_not_shown(&self, hierarchy: &[ClassType]) -> bool {
        hierarchy.iter().any(|supertype| {
            let tree = item_tree(self.db, supertype.class.container);
            let name = tree.item(supertype.class.item).name;
            match tree.package.to_string().as_str() {
                "kotlin.collections" => true,
                "kotlin" => name.as_str() != "Any",
                _ => false,
            }
        })
    }

    /// `override val size` of a Java collection's `size()`, or its getter.
    fn is_accessor_of_java(&self, member: &LocalMember, hierarchy: &[ClassType]) -> bool {
        matches!(member.kind, LocalMemberKind::Property)
            && hierarchy
                .iter()
                .filter(|supertype| is_java(self.db, supertype.class))
                .any(|supertype| {
                    let tree = item_tree(self.db, supertype.class.container);
                    tree.item(supertype.class.item)
                        .children
                        .iter()
                        .any(|child| {
                            let location = ItemLocation {
                                container: supertype.class.container,
                                item: *child,
                            };
                            let accessor = tree.item(*child);
                            let property = self.java_property_name(location);
                            accessor.kind == ItemKind::Function
                                && (accessor.name == member.name
                                    || property.as_deref() == Some(member.name.as_str()))
                        })
                })
    }
}
