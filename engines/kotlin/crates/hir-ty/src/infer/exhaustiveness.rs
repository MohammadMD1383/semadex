//! Whether a `when` over an enum, a sealed type or a `Boolean` covers every
//! case — missing some without `else`, or all of them with a redundant
//! `else`. Reported only when all of it is known: every condition resolved,
//! the subject's cases all found, and the subject not tested before the
//! `when` (Kotlin's data flow may already have ruled cases out).

use hir_def::item_tree::{ClassKind, ItemKind, Modifiers, Signature};
use hir_def::{ItemContainer, ItemLocation};
use syntax::ast::kotlin::TypeTest;
use syntax::{SyntaxNode, named_children};

use super::Reference;
use super::body_facts::BodyFacts;
use super::fit::Fit;
use super::member_scope::data_flow_scope;
use super::value_path::ValuePath;
use crate::lower::lower_supertype;
use crate::ty::{Nullability, Ty};

/// What a `when`'s branches cover.
#[derive(Default)]
struct Covered {
    /// Enum entries and objects named by a condition.
    declarations: Vec<ItemLocation>,
    /// `is T` conditions.
    types: Vec<Ty>,
    booleans: Vec<bool>,
    null: bool,
}

/// How sure a list of cases must be: complete enough to call one missing,
/// or so complete that nothing can be missing (an `else` redundant).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Completeness {
    /// Every case found is real.
    Found,
    /// No case exists beyond those found.
    Exhaustive,
}

/// What a subject's type requires a `when` to cover.
enum Cases {
    Booleans,
    EnumEntries(Vec<ItemLocation>),
    /// A sealed type's direct subclasses (and subobjects).
    Inheritors(Vec<ItemLocation>),
}

impl BodyFacts<'_, '_> {
    /// Whether `node`'s branches cover every case of `subject_type` without
    /// its `else` — then the `else` is redundant. A Java value may be null
    /// too.
    pub(super) fn covers_all_cases(&self, node: SyntaxNode<'_>, subject_type: &Ty) -> bool {
        self.missing_cases(node, subject_type, Completeness::Exhaustive)
            .is_some_and(|missing| missing.is_empty())
    }

    /// The cases `node`'s branches miss; `None` when that isn't known.
    pub(super) fn missing_cases(
        &self,
        node: SyntaxNode<'_>,
        subject_type: &Ty,
        completeness: Completeness,
    ) -> Option<Vec<String>> {
        let covered = self.covered(node)?;
        if self.subject_tested_before(node) {
            return None;
        }
        let cases = self.cases_of(subject_type, completeness)?;
        let mut missing: Vec<String> = match cases {
            Cases::Booleans => [true, false]
                .into_iter()
                .filter(|value| !covered.booleans.contains(value))
                .map(|value| value.to_string())
                .collect(),
            Cases::EnumEntries(entries) => {
                let whole_enum_covered = covered
                    .types
                    .iter()
                    .any(|ty| self.types.fits(subject_type, ty) == Fit::Yes);
                match subject_type.class() {
                    Some(enum_type) if !whole_enum_covered => {
                        self.uncovered_entries(enum_type.class, entries, &covered)
                    }
                    _ => Vec::new(),
                }
            }
            Cases::Inheritors(inheritors) => {
                let mut missing = Vec::new();
                for inheritor in inheritors {
                    match self.uncovered_inheritor(inheritor, &covered, 0, completeness) {
                        InheritorCoverage::Covered => {}
                        InheritorCoverage::Missing(names) => missing.extend(names),
                        InheritorCoverage::Unknown => return None,
                    }
                }
                missing
            }
        };
        let may_be_null = match completeness {
            Completeness::Found => subject_type.nullability() == Nullability::Nullable,
            Completeness::Exhaustive => subject_type.nullability() != Nullability::NotNull,
        };
        if may_be_null && !covered.null {
            missing.push("null".to_owned());
        }
        Some(missing)
    }

    /// What the branches' conditions cover; `None` when a condition is one
    /// this check doesn't model (a range, a negated type test, a guard, an
    /// arbitrary value) or doesn't resolve.
    fn covered(&self, node: SyntaxNode<'_>) -> Option<Covered> {
        let mut covered = Covered::default();
        for entry in named_children(node).filter(|child| child.kind() == "when_entry") {
            if syntax::ast::kotlin::has_guard(entry) {
                return None;
            }
            for condition in named_children(entry).filter(|child| child.kind() == "when_condition")
            {
                let value = named_children(condition).next()?;
                match value.kind() {
                    "type_test" => {
                        if TypeTest::of(value) == TypeTest::IsNot {
                            return None;
                        }
                        let target = self.type_child(value)?;
                        let ty = self.written_type(target);
                        if ty.is_unknown() {
                            return None;
                        }
                        covered.types.push(ty);
                    }
                    "null_literal" => covered.null = true,
                    "boolean_literal" => covered.booleans.push(self.text(value) == "true"),
                    "simple_identifier" | "navigation_expression" => {
                        let name = last_identifier(value)?;
                        let resolved = self.recorded_at(name)?;
                        let Reference::Declaration(location) = resolved.reference else {
                            return None;
                        };
                        covered.declarations.push(location);
                    }
                    _ => return None,
                }
            }
        }
        Some(covered)
    }

    /// semadex: whether a `when`'s subject is a value that something tested
    /// earlier.
    pub(super) fn is_tested_before(&self, when: SyntaxNode<'_>) -> bool {
        self.subject_tested_before(when)
    }

    /// Whether the subject was compared or type-checked earlier in the
    /// declaration: then Kotlin's data flow may have excluded cases.
    fn subject_tested_before(&self, node: SyntaxNode<'_>) -> bool {
        let Some(subject) = named_children(node)
            .find(|child| child.kind() == "when_subject")
            .and_then(|subject| named_children(subject).last())
        else {
            return true;
        };
        // A value no path names (a call's result) is never narrowed.
        let Some(path) = self.value_path(subject) else {
            return false;
        };
        let scope = data_flow_scope(node);
        syntax::descendants(scope)
            .filter(|candidate| candidate.end_byte() <= node.start_byte())
            .any(|candidate| self.compares(candidate, &path) || self.guards(candidate, &path))
    }

    /// Whether `node` compares the expression spelled `path` with anything,
    /// or tests its type.
    fn compares(&self, node: SyntaxNode<'_>, path: &ValuePath) -> bool {
        let is_test = matches!(
            node.kind(),
            "equality_expression" | "check_expression" | "when_subject"
        );
        is_test
            && named_children(node).any(|operand| self.value_path(operand).as_ref() == Some(path))
    }

    fn cases_of(&self, subject_type: &Ty, completeness: Completeness) -> Option<Cases> {
        let class = subject_type.class()?.class;
        if matches!(self.types.builtin("Boolean"), Ty::Class(boolean) if boolean.class == class) {
            return Some(Cases::Booleans);
        }
        let tree = hir_def::item_tree(self.db, class.container);
        let item = tree.item(class.item);
        // An `expect` class's `actual` may have more.
        let expected = item.modifiers.contains(Modifiers::EXPECT);
        if expected && completeness == Completeness::Exhaustive {
            return None;
        }
        match item.kind {
            ItemKind::Class(ClassKind::Enum) => {
                Some(Cases::EnumEntries(self.entries_of_enum(class)?))
            }
            ItemKind::Class(_) if item.modifiers.contains(Modifiers::SEALED) => Some(
                Cases::Inheritors(self.sealed_inheritors(class, completeness)?),
            ),
            _ => None,
        }
    }

    /// The direct subclasses of a workspace sealed class: in its package
    /// and source set. `None` for a compiled one, whose list isn't read.
    /// To be exhaustive, every supertype in the package is resolved (one
    /// written through a type alias counts), and no other source set of
    /// the module and kind may build on it (a multiplatform `jvmMain` may
    /// add subclasses to `commonMain`'s sealed class).
    fn sealed_inheritors(
        &self,
        sealed: ItemLocation,
        completeness: Completeness,
    ) -> Option<Vec<ItemLocation>> {
        let ItemContainer::File(file) = sealed.container else {
            return None;
        };
        let source_set_id = file.source_set(self.db)?;
        if completeness == Completeness::Exhaustive && self.is_refined(source_set_id) {
            return None;
        }
        let source_set = *self
            .db
            .workspace()
            .source_sets(self.db)
            .get(source_set_id.0 as usize)?;
        let sealed_tree = hir_def::file_item_tree(self.db, file);
        let package = sealed_tree.package.clone();
        let sealed_name = sealed_tree.item(sealed.item).name;
        let mut inheritors = Vec::new();
        for candidate_file in source_set.files(self.db).iter() {
            let tree = hir_def::file_item_tree(self.db, *candidate_file);
            if tree.package != package {
                continue;
            }
            for (index, item) in tree.indexed_items() {
                let Signature::Class { supertypes, .. } = &item.signature else {
                    continue;
                };
                let location = ItemLocation::in_file(*candidate_file, index);
                // Only a supertype spelled with the sealed class's name is
                // resolved (a type alias to it isn't followed: an inheritor
                // missed that way leaves the check silent, never wrong).
                let extends_sealed = supertypes
                    .iter()
                    .filter(|supertype| {
                        completeness == Completeness::Exhaustive
                            || supertype.path().and_then(|path| path.last()) == Some(sealed_name)
                    })
                    .any(|supertype| {
                        lower_supertype(self.db, self.file, location, supertype)
                            .is_some_and(|resolved| resolved.class == sealed)
                    });
                if extends_sealed {
                    inheritors.push(location);
                }
            }
        }
        Some(inheritors)
    }

    /// Whether `inheritor` is covered: named (an object), type-tested
    /// (itself or a supertype), or — when it's sealed too — through all
    /// its own inheritors.
    fn uncovered_inheritor(
        &self,
        inheritor: ItemLocation,
        covered: &Covered,
        depth: usize,
        completeness: Completeness,
    ) -> InheritorCoverage {
        if covered.declarations.contains(&inheritor) {
            return InheritorCoverage::Covered;
        }
        let inheritor_type = Ty::Class(self.types.self_type(inheritor));
        let type_tested = covered
            .types
            .iter()
            .any(|ty| self.types.fits(&inheritor_type, ty) == Fit::Yes);
        if type_tested {
            return InheritorCoverage::Covered;
        }
        let tree = hir_def::item_tree(self.db, inheritor.container);
        let item = tree.item(inheritor.item);
        if item.kind == ItemKind::Class(ClassKind::Enum) {
            let Some(entries) = self.entries_of_enum(inheritor) else {
                return InheritorCoverage::Unknown;
            };
            let missing = self.uncovered_entries(inheritor, entries, covered);
            return if missing.is_empty() {
                InheritorCoverage::Covered
            } else {
                InheritorCoverage::Missing(missing)
            };
        }
        if item.modifiers.contains(Modifiers::SEALED) && depth < 8 {
            let Some(own) = self.sealed_inheritors(inheritor, completeness) else {
                return InheritorCoverage::Unknown;
            };
            let mut missing = Vec::new();
            for nested in own {
                match self.uncovered_inheritor(nested, covered, depth + 1, completeness) {
                    InheritorCoverage::Covered => {}
                    InheritorCoverage::Missing(names) => missing.extend(names),
                    InheritorCoverage::Unknown => return InheritorCoverage::Unknown,
                }
            }
            return if missing.is_empty() {
                InheritorCoverage::Covered
            } else {
                InheritorCoverage::Missing(missing)
            };
        }
        let name = self.item_name(inheritor);
        let is_object = matches!(item.kind, ItemKind::Class(ClassKind::Object));
        InheritorCoverage::Missing(vec![if is_object {
            name
        } else {
            format!("is {name}")
        }])
    }

    /// Whether another source set of the module, of the same kind, builds
    /// on `source_set` (`jvmMain` on `commonMain`).
    fn is_refined(&self, source_set: base_db::SourceSetId) -> bool {
        let model = self.db.workspace().model(self.db);
        let own = model.source_set(source_set);
        model.source_sets.iter().any(|other| {
            other.id != source_set
                && other.module == own.module
                && other.kind == own.kind
                && other.dependencies.contains(&source_set)
        })
    }

    /// An enum's entries; `None` for a compiled Java enum, which lists them
    /// as statics, not as entries.
    fn entries_of_enum(&self, enum_class: ItemLocation) -> Option<Vec<ItemLocation>> {
        let tree = hir_def::item_tree(self.db, enum_class.container);
        let entries: Vec<ItemLocation> = tree
            .item(enum_class.item)
            .children
            .iter()
            .filter(|child| tree.item(**child).kind == ItemKind::EnumEntry)
            .map(|child| ItemLocation {
                container: enum_class.container,
                item: *child,
            })
            .collect();
        (!entries.is_empty()).then_some(entries)
    }

    /// The entries no branch names, qualified: `Side.SELL`.
    fn uncovered_entries(
        &self,
        enum_class: ItemLocation,
        entries: Vec<ItemLocation>,
        covered: &Covered,
    ) -> Vec<String> {
        let enum_name =
            syntax::names::escaped_path(&crate::display::class_name(self.db, enum_class));
        entries
            .into_iter()
            .filter(|entry| !covered.declarations.contains(entry))
            .map(|entry| format!("{enum_name}.{}", self.item_name(entry)))
            .collect()
    }

    /// The name a branch writes for it, backticked where Kotlin needs it.
    fn item_name(&self, location: ItemLocation) -> String {
        let tree = hir_def::item_tree(self.db, location.container);
        let item = tree.item(location.item);
        if item.kind == ItemKind::EnumEntry {
            return syntax::names::escaped(item.name.as_str()).into_owned();
        }
        syntax::names::escaped_path(&crate::display::class_name(self.db, location))
    }
}

enum InheritorCoverage {
    Covered,
    Missing(Vec<String>),
    Unknown,
}

/// The last name of `a.b.C` (or `C`).
fn last_identifier(node: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    match node.kind() {
        "simple_identifier" => Some(node),
        "navigation_expression" => named_children(node).last().and_then(|suffix| {
            named_children(suffix).find(|child| child.kind() == "simple_identifier")
        }),
        _ => None,
    }
}
