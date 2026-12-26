//! What a cast (`as`, `as?`) or a type check (`is`, `!is`) is known to do
//! before it runs, by the Kotlin compiler's rules: a cast to the type the
//! value already has, one no value can pass, one the run time can't check
//! (type arguments are erased), a check whose result is known. Every
//! verdict needs both types known whole; anything less stays silent.

use hir_def::ItemLocation;
use hir_def::item_tree::{ClassKind, ItemKind, Modifiers, TypeArgument, TypeRef, kotlin_type_ref};
use syntax::{SyntaxNode, TextRange, named_children};

use super::declarations::Inferrer;
use super::{Reference, TypeOperationFinding, TypeOperationKind};
use crate::members::is_java;
use crate::ty::{ClassType, Nullability, Ty, TypeParameterId};

/// A cast's target or a check's type as written, with what its type
/// arguments say.
struct Written {
    ty: Ty,
    /// Per type argument of the class: `*`.
    stars: Vec<bool>,
}

impl Written {
    fn all_stars(&self) -> bool {
        self.stars.iter().all(|star| *star)
    }
}

/// semadex: what a call gives a function, as written.
struct Given<'tree> {
    /// The arguments by position, up to the first with a name.
    values: Vec<SyntaxNode<'tree>>,
    /// The only lambda.
    lambda: Option<SyntaxNode<'tree>>,
}

impl<'tree> Given<'tree> {
    fn of_call(call: SyntaxNode<'tree>) -> Self {
        let suffixes = || named_children(call).filter(|child| child.kind() == "call_suffix");
        let written: Vec<SyntaxNode<'tree>> = suffixes()
            .flat_map(|suffix| named_children(suffix))
            .filter(|child| child.kind() == "value_arguments")
            .flat_map(|arguments| named_children(arguments))
            .filter(|child| child.kind() == "value_argument")
            .collect();
        let trailing = suffixes()
            .flat_map(|suffix| named_children(suffix))
            .filter(|child| child.kind() == "annotated_lambda")
            .filter_map(|annotated| named_children(annotated).last());
        let lambdas: Vec<SyntaxNode<'tree>> = written
            .iter()
            .filter_map(|argument| named_children(*argument).last())
            .chain(trailing)
            .filter(|value| value.kind() == "lambda_literal")
            .collect();
        let values = written
            .iter()
            .take_while(|argument| {
                !syntax::has_token(**argument, "=") && !syntax::has_token(**argument, "*")
            })
            .filter_map(|argument| named_children(*argument).next())
            .collect();
        Self {
            values,
            lambda: match lambdas[..] {
                [only] => Some(only),
                _ => None,
            },
        }
    }
}

/// semadex: whether `value` has a number written in it that takes the type
/// expected of it: `1`, `-1`, `1 + 1`, `size ?: 0`.
pub(super) fn converts(value: SyntaxNode<'_>) -> bool {
    match value.kind() {
        "integer_literal" | "hex_literal" | "bin_literal" | "unsigned_literal" => true,
        "prefix_expression" | "parenthesized_expression" => named_children(value).any(converts),
        "additive_expression" | "multiplicative_expression" => named_children(value).all(converts),
        "elvis_expression" => named_children(value).any(converts),
        _ => false,
    }
}

/// Whether a class can have subclasses, as the cast rules ask.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassShape {
    Interface,
    /// No subclass can exist.
    Final,
    /// A class that may have subclasses.
    Open,
    /// Not known: an enum, an annotation, an `expect` class, a Kotlin class
    /// a compiler plugin may open (`kotlin-spring` opens annotated ones).
    Unknown,
}

/// Whether a cast's type arguments survive to run time.
enum Erasure {
    Checked,
    Unchecked,
    Unknown,
}

const PRIMITIVE_NUMBERS: [&str; 10] = [
    "Byte", "Short", "Int", "Long", "Float", "Double", "UByte", "UShort", "UInt", "ULong",
];

impl Inferrer<'_> {
    /// `operand as target` / `operand as? target`, `operand` of type
    /// `operand_type`.
    pub(super) fn examine_cast(
        &mut self,
        node: SyntaxNode<'_>,
        operand: SyntaxNode<'_>,
        operand_type: &Ty,
        target: SyntaxNode<'_>,
    ) {
        let Some(operator) = syntax::token(node, "as?").or_else(|| syntax::token(node, "as"))
        else {
            return;
        };
        let safe = self.text_of_token(operator) == "as?";
        let as_type = TextRange::new(operator.start_byte(), node.end_byte());
        let misparsed = super::reassociation::continues_chain(node);
        let examined = !misparsed && self.examinable(operand);
        let kind = examined
            .then(|| self.written_target(target))
            .flatten()
            .and_then(|written| self.cast_verdict(operand_type, &written, safe, operand, node));
        let range = match &kind {
            Some(TypeOperationKind::CastNeverSucceeds) => TextRange::of(operator),
            _ => as_type,
        };
        self.record_type_operation(
            as_type.start,
            kind.map(|kind| TypeOperationFinding { kind, range }),
        );
    }

    /// `operand is target` / `operand !is target`, or a `when` branch's
    /// `is target` on the subject (`test`, the whole check).
    pub(super) fn examine_type_test(
        &mut self,
        test: SyntaxNode<'_>,
        operand: Option<SyntaxNode<'_>>,
        operand_type: &Ty,
        target: SyntaxNode<'_>,
        negated: bool,
    ) {
        let range = TextRange::of(test);
        let misparsed = super::reassociation::continues_chain(test);
        let examinable = !misparsed && operand.is_none_or(|operand| self.examinable(operand));
        // A type parameter target isn't judged: a value smart-cast to it
        // is `X & T` to the compiler, which this model doesn't keep.
        let useless = examinable
            && self.written_target(target).is_some_and(|written| {
                !matches!(written.ty, Ty::TypeParameter { .. })
                    && self.is_upcast(operand_type, &written.ty)
            });
        let finding = useless.then_some(TypeOperationFinding {
            kind: TypeOperationKind::UselessIsCheck { result: !negated },
            range,
        });
        self.record_type_operation(range.start, finding);
    }

    fn cast_verdict(
        &self,
        operand_type: &Ty,
        written: &Written,
        safe: bool,
        operand: SyntaxNode<'_>,
        node: SyntaxNode<'_>,
    ) -> Option<TypeOperationKind> {
        let value = known_value(operand_type)?;
        let target = &written.ty;
        // `require(this is T); this as T`: to the compiler `this` is
        // `Any & T` there, which this model doesn't keep.
        let to_type_parameter = matches!(target, Ty::TypeParameter { .. });
        // semadex: `x as java.lang.annotation.Annotation` gives Java's
        // members, though both are the same class here.
        let to_java = self.parse.text()[operand.end_byte()..node.end_byte()].contains(" java.");
        if !to_type_parameter && !to_java && self.is_useless_cast(&value, target, safe) {
            let removable = TextRange::new(operand.end_byte(), node.end_byte());
            return Some(TypeOperationKind::UselessCast { removable });
        }
        if self.never_succeeds(&value, target) {
            return Some(TypeOperationKind::CastNeverSucceeds);
        }
        match self.erasure(&value, written) {
            Erasure::Unchecked => Some(TypeOperationKind::UncheckedCast {
                from: value,
                to: target.clone(),
            }),
            Erasure::Checked | Erasure::Unknown => None,
        }
    }

    /// The value already has exactly the target type (`as?` of a nullable
    /// value compares with the target made nullable).
    fn is_useless_cast(&self, value: &Ty, target: &Ty, safe: bool) -> bool {
        if target.has_unknown_part() {
            return false;
        }
        let value = upper_bound(value.clone());
        let target = if safe && value.nullability() == Nullability::Nullable {
            target.clone().nullable()
        } else {
            target.clone()
        };
        value == target
    }

    /// Kotlin's rule: no value of `value`'s type is a `target` when the two
    /// are unrelated and one is a final class, or both are classes (not
    /// interfaces: no class extends two). Checked here only for classes
    /// without type arguments; two nullable types (where `null` passes)
    /// and two numbers get other warnings.
    fn never_succeeds(&self, value: &Ty, target: &Ty) -> bool {
        let (Ty::Class(value_class), Ty::Class(target_class)) = (value, target) else {
            return false;
        };
        let generic = !value_class.arguments.is_empty() || !target_class.arguments.is_empty();
        let both_nullable = value_class.nullability != Nullability::NotNull
            && target_class.nullability != Nullability::NotNull;
        if generic || both_nullable {
            return false;
        }
        let both_numbers = self.is_primitive_number(value_class.class)
            && self.is_primitive_number(target_class.class);
        if both_numbers {
            return false;
        }
        let value_shape = self.class_shape(value_class.class);
        let target_shape = self.class_shape(target_class.class);
        let one_final = value_shape == ClassShape::Final || target_shape == ClassShape::Final;
        let both_classes = matches!(value_shape, ClassShape::Final | ClassShape::Open)
            && matches!(target_shape, ClassShape::Final | ClassShape::Open);
        if !one_final && !both_classes {
            return false;
        }
        self.unrelated(value_class.class, target_class.class)
    }

    /// Neither class is the other's subclass, every supertype known.
    fn unrelated(&self, first: ItemLocation, second: ItemLocation) -> bool {
        let complete =
            self.types.hierarchy_complete(first) && self.types.hierarchy_complete(second);
        complete && !self.is_subclass(first, second) && !self.is_subclass(second, first)
    }

    fn is_subclass(&self, class: ItemLocation, of: ItemLocation) -> bool {
        self.types
            .all_supertypes(&self.types.self_type(class))
            .iter()
            .any(|supertype| supertype.class == of)
    }

    /// Whether a value of type `value` is always a `target` — a type check
    /// that can't fail. Only class types are compared: a type parameter
    /// may stand for a nullable type.
    fn is_upcast(&self, value: &Ty, target: &Ty) -> bool {
        let Some(Ty::Class(value_class)) = known_value(value).map(upper_bound) else {
            return false;
        };
        let Ty::Class(target_class) = target else {
            return false;
        };
        let null_excluded = value_class.nullability == Nullability::Nullable
            && target_class.nullability == Nullability::NotNull;
        if null_excluded || target.has_unknown_part() {
            return false;
        }
        let Some(view) = self
            .types
            .all_supertypes(&value_class)
            .into_iter()
            .find(|supertype| supertype.class == target_class.class)
        else {
            return false;
        };
        view.arguments == target_class.arguments
    }

    /// Whether the run time can check a cast of `value` to the target: not
    /// to a type parameter it erases, nor to type arguments a value of
    /// `value`'s type doesn't determine (`Any as List<String>`).
    fn erasure(&self, value: &Ty, written: &Written) -> Erasure {
        match &written.ty {
            Ty::TypeParameter {
                parameter,
                nullability,
            } => self.erasure_to_parameter(value, *parameter, *nullability),
            Ty::Class(target) if target.arguments.is_empty() || written.all_stars() => {
                Erasure::Checked
            }
            Ty::Class(target) => {
                self.erasure_to_class(&value.clone().non_null(), target, &written.stars)
            }
            _ => Erasure::Unknown,
        }
    }

    /// `x as T`: unchecked unless `T` is reified, or `x` is a `T` already
    /// (`T` to `T` or `T?`; `T?` to `T` only when `T` can't be null).
    fn erasure_to_parameter(
        &self,
        value: &Ty,
        parameter: TypeParameterId,
        target_nullability: Nullability,
    ) -> Erasure {
        let declared = hir_def::item_tree(self.db, parameter.owner.container)
            .item(parameter.owner.item)
            .type_parameters
            .get(parameter.index as usize)
            .map(|declared| declared.reified);
        match declared {
            None => return Erasure::Unknown,
            Some(true) => return Erasure::Checked,
            Some(false) => {}
        }
        match value {
            Ty::TypeParameter {
                parameter: own,
                nullability,
            } if *own == parameter => {
                let upcast = *nullability == Nullability::NotNull
                    || target_nullability == Nullability::Nullable;
                if upcast || !self.may_be_null(parameter) {
                    Erasure::Checked
                } else {
                    Erasure::Unchecked
                }
            }
            // Another type parameter may be bounded by this one.
            Ty::TypeParameter { .. } => Erasure::Unknown,
            Ty::Class(_) => Erasure::Unchecked,
            _ => Erasure::Unknown,
        }
    }

    /// `x as C<A>`: checked when `x`'s type is a `C<A>` already, or
    /// determines `C`'s type arguments (a `Map<K, V>` cast to
    /// `MutableMap<K, V>`); unchecked when an argument it doesn't
    /// determine is written (`Any as List<String>`).
    fn erasure_to_class(&self, value: &Ty, target: &ClassType, stars: &[bool]) -> Erasure {
        let Ty::Class(value_class) = value else {
            return Erasure::Unknown;
        };
        let matches_written = |known: &[Ty]| {
            known
                .iter()
                .zip(target.arguments.iter())
                .zip(stars)
                .all(|((known, written), star)| *star || known == written)
        };
        if let Some(view) = self
            .types
            .all_supertypes(value_class)
            .into_iter()
            .find(|supertype| supertype.class == target.class)
        {
            // An upcast; arguments that differ may still fit by variance,
            // which isn't modelled.
            return if matches_written(&view.arguments) {
                Erasure::Checked
            } else {
                Erasure::Unknown
            };
        }
        let Some(determined) = self.determined_arguments(value_class, target.class) else {
            return Erasure::Unknown;
        };
        let mut erasure = Erasure::Checked;
        for ((known, written), star) in determined.iter().zip(target.arguments.iter()).zip(stars) {
            if *star {
                continue;
            }
            match known {
                Some(known) if known == written => {}
                // Different arguments may fit by variance.
                Some(_) => return Erasure::Unknown,
                // `out T` written as `Any?` takes anything.
                None if self.is_nullable_any(written) => return Erasure::Unknown,
                None => erasure = Erasure::Unchecked,
            }
        }
        erasure
    }

    /// What a value of type `value` says `target`'s type arguments are: the
    /// target's supertype of `value`'s class, unified with `value` —
    /// `ArrayList<E>` seen as `List<E>` against `List<String>` makes `E`
    /// `String`. `None` per argument it leaves open (all of them for an
    /// unrelated `value`); `None` overall when unification isn't plain.
    fn determined_arguments(
        &self,
        value: &ClassType,
        target: ItemLocation,
    ) -> Option<Vec<Option<Ty>>> {
        let own = self.types.self_type(target);
        let mut determined: Vec<Option<Ty>> = vec![None; own.arguments.len()];
        let Some(view) = self
            .types
            .all_supertypes(&own)
            .into_iter()
            .find(|supertype| supertype.class == value.class)
        else {
            return Some(determined);
        };
        for (in_view, given) in view.arguments.iter().zip(value.arguments.iter()) {
            match in_view {
                Ty::TypeParameter { parameter, .. } if parameter.owner == target => {
                    let slot = determined.get_mut(parameter.index as usize)?;
                    match slot {
                        Some(earlier) if earlier != given => return None,
                        _ => *slot = Some(given.clone()),
                    }
                }
                other if mentions_parameter_of(other, target) => return None,
                _ => {}
            }
        }
        Some(determined)
    }

    /// The written target, when its type and arguments are all known (a
    /// `*` aside); use-site variance (`out T`) and arguments on an outer
    /// class aren't modelled.
    fn written_target(&self, target: SyntaxNode<'_>) -> Option<Written> {
        let ty = self.written_type(target);
        let stars = match kotlin_type_ref(self.parse, target) {
            TypeRef::Named { segments, .. } => {
                let (last, outer) = segments.split_last()?;
                if outer.iter().any(|segment| !segment.arguments.is_empty()) {
                    return None;
                }
                let mut stars = Vec::with_capacity(last.arguments.len());
                for argument in last.arguments.iter() {
                    match argument {
                        TypeArgument::Star => stars.push(true),
                        TypeArgument::Type { variance, .. } => {
                            if *variance != hir_def::item_tree::Variance::Invariant {
                                return None;
                            }
                            stars.push(false);
                        }
                    }
                }
                stars
            }
            _ => return None,
        };
        let known = match &ty {
            Ty::Class(class) => {
                class.arguments.len() == stars.len()
                    && class
                        .arguments
                        .iter()
                        .zip(&stars)
                        .all(|(argument, star)| *star || !argument.has_unknown_part())
            }
            Ty::TypeParameter { .. } => stars.is_empty(),
            _ => false,
        };
        known.then_some(Written { ty, stars })
    }

    /// Whether the compiler's type for `operand` is the one inferred here:
    /// a name, a property, `this`, a plain string, or a call of a function
    /// without type parameters (a generic one may take its type from the
    /// cast itself).
    /// Inside a lambda of unknown shape nothing is: a name there may be its
    /// unknown receiver's. A local counts when its type is certain and no
    /// receiver has a member of its name; a receiver's member, when no
    /// local of its name is in scope (which one wins varies with nesting).
    pub(super) fn examinable(&self, operand: SyntaxNode<'_>) -> bool {
        self.examinable_as(operand, false)
    }

    /// semadex: whether at least the class of the compiler's type is the one inferred here: a
    /// generic function may give a class of its own (`listOf(1)` is a `List`, whatever it holds).
    pub(super) fn class_examinable(&self, operand: SyntaxNode<'_>) -> bool {
        self.examinable_as(operand, true)
    }

    fn examinable_as(&self, operand: SyntaxNode<'_>, class_only: bool) -> bool {
        self.judged.examinable(operand, class_only, || {
            self.judge_examinable(operand, class_only)
        })
    }

    fn judge_examinable(&self, operand: SyntaxNode<'_>, class_only: bool) -> bool {
        if self.in_uncertain_scope() {
            return false;
        }
        match operand.kind() {
            "parenthesized_expression" => named_children(operand)
                .next()
                .is_some_and(|inner| self.examinable_as(inner, class_only)),
            "this_expression" => true,
            "simple_identifier" => self.is_certain_name(operand, class_only),
            "navigation_expression" => {
                let is_reference = syntax::has_token(operand, "::");
                let receiver_certain = named_children(operand).next().is_some_and(|receiver| {
                    let name = last_name(operand);
                    let same = name.is_some_and(|name| self.is_same_for_all(name));
                    self.examinable_as(receiver, same)
                });
                !is_reference
                    && receiver_certain
                    && last_name(operand).is_some_and(|name| self.recorded_at(name).is_some())
            }
            // semadex: numbers and templates too: each has one type, but for
            // what a literal of a number converts to (`number_mismatch`).
            "boolean_literal"
            | "character_literal"
            | "integer_literal"
            | "hex_literal"
            | "bin_literal"
            | "long_literal"
            | "real_literal"
            | "unsigned_literal"
            | "string_literal"
            | "line_string_literal"
            | "multiline_string_literal" => true,
            "prefix_expression" => signed_literal(operand).is_some(),
            "equality_expression" | "conjunction_expression" | "disjunction_expression" => true,
            "check_expression" => true,
            // semadex: `x as Node` is one.
            "as_expression" => true,
            "comparison_expression" => !named_children(operand)
                .last()
                .is_some_and(|last| self.parse.text_of(last).starts_with("::")),
            "call_expression" => self.is_plain_call(operand, class_only),
            // semadex: `1 to "a"`.
            "infix_expression" => self.is_plain_infix_call(operand),
            // semadex: `"a" + x` is text, and a sum has the type of its sides.
            "additive_expression" | "multiplicative_expression" => {
                let mut sides = named_children(operand);
                let (left, right) = (sides.next(), sides.next());
                let is_text = left.is_some_and(|left| left.kind().ends_with("string_literal"));
                let is_known = |side: Option<SyntaxNode<'_>>| {
                    side.is_some_and(|side| self.examinable_as(side, class_only))
                };
                is_text || is_known(left) && is_known(right)
            }
            // semadex: `x ?: return` is an `x` that isn't null.
            "elvis_expression" => {
                let mut sides = named_children(operand);
                let left = sides.next();
                sides.next().is_some_and(|right| {
                    right.kind() == "jump_expression" || self.examinable_as(right, class_only)
                }) && left.is_some_and(|left| self.examinable_as(left, class_only))
            }
            // semadex: an element of one of Kotlin's own collections.
            "indexing_expression" => named_children(operand).next().is_some_and(|indexed| {
                let name = match indexed.kind() {
                    "simple_identifier" => Some(indexed),
                    "navigation_expression" => last_name(indexed),
                    _ => None,
                };
                let is_own = name
                    .and_then(|name| self.recorded_at(name))
                    .and_then(|resolved| resolved.ty.class().map(|class| class.class))
                    .is_some_and(|class| {
                        let tree = hir_def::item_tree(self.db, class.container);
                        matches!(
                            tree.package.to_string().as_str(),
                            "kotlin" | "kotlin.collections"
                        )
                    });
                is_own && self.examinable(indexed)
            }),
            _ => false,
        }
    }

    /// A name whose meaning and type are certain (see `examinable`).
    fn is_certain_name(&self, name: SyntaxNode<'_>, class_only: bool) -> bool {
        let Some(resolved) = self.recorded_at(name) else {
            return false;
        };
        let spelled = self.name(name);
        match resolved.reference {
            Reference::Local(local) => {
                // A constructor's `val` parameter is its class's property:
                // the member of its name is itself.
                let is_property = self.local_kind(local) == super::LocalKind::PropertyParameter;
                let shadowing_member = !is_property
                    && !is_given_to_superclass(name)
                    && (0..self.receivers.len()).any(|index| {
                        !self
                            .types
                            .members_named(&self.receiver_type(index), spelled)
                            .is_empty()
                    });
                // Ways that disagree about it leave its type unjudged.
                let unsure = self.is_unsure(super::narrowing::Narrowed::Local(local));
                let known = self.certain_locals.contains(&local)
                    || class_only && self.one_class_locals.contains(&local);
                known && !shadowing_member && !unsure
            }
            Reference::Declaration(_) => self.receivers_known() && !self.any_local_named(spelled),
            _ => false,
        }
    }

    /// semadex: whether `name` is a member whose type doesn't depend on the
    /// type arguments of what it is taken from: `size` of any `List`.
    fn is_same_for_all(&self, name: SyntaxNode<'_>) -> bool {
        let Some(Reference::Declaration(location)) =
            self.recorded_at(name).map(|resolved| resolved.reference)
        else {
            return false;
        };
        let tree = hir_def::item_tree(self.db, location.container);
        let item = tree.item(location.item);
        let ty = match item.kind {
            ItemKind::Property { .. } => Some(self.types.property_type(location)),
            ItemKind::Function => self
                .types
                .signature(crate::signature::Callable::Function(location))
                .filter(|signature| signature.receiver.is_none())
                .map(|signature| signature.result.clone()),
            _ => None,
        };
        let is_member = item.parent.is_some();
        is_member && ty.is_some_and(|ty| !ty.is_unknown() && !ty.has_type_parameter())
    }

    /// A call of a function (or constructor of a class) without type
    /// parameters, resolved with every argument known to fit.
    fn is_plain_call(&self, call: SyntaxNode<'_>, class_only: bool) -> bool {
        let Some(callee) = named_children(call).next() else {
            return false;
        };
        let name = match callee.kind() {
            "simple_identifier" => Some(callee),
            "navigation_expression" => last_name(callee),
            _ => None,
        };
        let Some(name) = name else {
            return false;
        };
        let start = name.start_byte() as u32;
        let is_one_class = class_only && self.one_class_calls.contains(&start);
        if self.uncertain_calls.contains(&start) && !is_one_class {
            return false;
        }
        let Some(Reference::Declaration(location)) =
            self.recorded_at(name).map(|resolved| resolved.reference)
        else {
            return false;
        };
        // Asked once: a chain of calls asks this of each call before.
        let same_for_all = self.is_same_for_all(name);
        let receiver_certain = match callee.kind() {
            "navigation_expression" => named_children(callee)
                .next()
                .is_some_and(|receiver| self.examinable_as(receiver, same_for_all)),
            _ => true,
        };
        let gives_class = || {
            let signature = self
                .types
                .signature(crate::signature::Callable::Function(location));
            signature.is_some_and(|signature| matches!(signature.result, Ty::Class(_)))
        };
        let item = hir_def::item_tree(self.db, location.container);
        let item = item.item(location.item);
        let is_function = matches!(item.kind, ItemKind::Function);
        // A constructor's type parameters are its class's.
        let of_generic_class = match item.kind {
            ItemKind::Constructor => item.parent.is_some_and(|class| {
                let tree = hir_def::item_tree(self.db, location.container);
                !tree.item(class).type_parameters.is_empty()
            }),
            // semadex: the constructor in a class's header.
            ItemKind::Class(_) => !item.type_parameters.is_empty(),
            _ => false,
        };
        let writes_types = named_children(call)
            .filter(|child| child.kind() == "call_suffix")
            .flat_map(|suffix| named_children(suffix))
            .any(|child| child.kind() == "type_arguments");
        if of_generic_class {
            return receiver_certain
                && (class_only
                    || writes_types
                    || self.is_decided_by_arguments(location, None, &Given::of_call(call)));
        }
        let receiver = named_children(callee)
            .next()
            .filter(|_| callee.kind() == "navigation_expression");
        receiver_certain
            && (item.type_parameters.is_empty()
                || is_function && writes_types
                || is_function
                    && !same_for_all
                    && self.is_decided_by_arguments(location, receiver, &Given::of_call(call))
                || class_only && is_function && gives_class()
                || is_function
                    && callee.kind() == "navigation_expression"
                    && !same_for_all
                    && self.is_decided_by_receiver(location))
    }

    /// semadex: `a to b`: the infix call of a function each of whose type
    /// parameters one side decides.
    fn is_plain_infix_call(&self, call: SyntaxNode<'_>) -> bool {
        let mut parts = named_children(call);
        let (Some(left), Some(name), Some(right)) = (parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        if self.uncertain_calls.contains(&(name.start_byte() as u32)) {
            return false;
        }
        let Some(Reference::Declaration(location)) =
            self.recorded_at(name).map(|resolved| resolved.reference)
        else {
            return false;
        };
        let given = Given {
            values: vec![right],
            lambda: None,
        };
        self.is_decided_by_arguments(location, Some(left), &given)
    }

    /// semadex: whether each type parameter in what a function gives is
    /// decided by one thing the call gives it, whose type is certain: the
    /// value of its lambda (`let { it.length }`), an argument that is a `T`
    /// itself (`Pair(name, size)`), or what it is called on. Not one that an
    /// expected type may widen: the `T` of a `MutableList<T>`.
    fn is_decided_by_arguments(
        &self,
        function: ItemLocation,
        receiver: Option<SyntaxNode<'_>>,
        given: &Given<'_>,
    ) -> bool {
        let item = hir_def::item_tree(self.db, function.container);
        let item = item.item(function.item);
        let callable = match (item.kind, item.parent) {
            (ItemKind::Class(_), _) => crate::signature::Callable::Constructor {
                class: function,
                declaration: None,
            },
            (ItemKind::Constructor, Some(class)) => crate::signature::Callable::Constructor {
                class: ItemLocation {
                    container: function.container,
                    item: class,
                },
                declaration: Some(function),
            },
            _ => crate::signature::Callable::Function(function),
        };
        let Some(signature) = self.types.signature(callable) else {
            return false;
        };
        let takes_lambda = |ty: &Ty| matches!(ty, Ty::Function(_));
        // What a lambda is given says nothing of what the call gives it.
        let takes = |ty: &Ty, own| match ty {
            Ty::Function(function) => function.result.mentions(own),
            other => other.mentions(own),
        };
        let lambdas = signature
            .parameters
            .iter()
            .filter(|parameter| takes_lambda(&parameter.ty))
            .count();
        let decides = |ty: &Ty, own| {
            matches!(ty, Ty::TypeParameter { parameter, nullability: Nullability::NotNull }
                if *parameter == own)
        };
        signature
            .type_parameters
            .iter()
            .filter(|own| signature.result.mentions(**own))
            .all(|own| {
                let mut taking = signature
                    .parameters
                    .iter()
                    .enumerate()
                    .filter(|(_, parameter)| takes(&parameter.ty, *own));
                let of_receiver = signature
                    .receiver
                    .as_ref()
                    .is_some_and(|receiver| receiver.mentions(*own));
                let is_certain = match taking.next() {
                    // `first()`, or the `A` of `infix fun <A, B> A.to(that: B)`.
                    None => {
                        of_receiver
                            && receiver.is_some_and(|receiver| self.gives_its_own_type(receiver))
                    }
                    Some((index, parameter)) => {
                        let by_lambda = matches!(&parameter.ty, Ty::Function(function)
                            if self.is_kept(&function.result, *own)
                                && !function.parameters.iter().any(|taken| taken.mentions(*own))
                                && !function.receiver.as_ref()
                                    .is_some_and(|receiver| receiver.mentions(*own)))
                            && lambdas == 1
                            && given.lambda.is_some_and(|lambda| {
                                self.certain_lambdas.contains(&(lambda.start_byte() as u32))
                            });
                        let by_value = decides(&parameter.ty, *own)
                            && !parameter.vararg
                            && given
                                .values
                                .get(index)
                                .is_some_and(|value| self.gives_its_own_type(*value));
                        !of_receiver && (by_lambda || by_value)
                    }
                };
                is_certain && taking.next().is_none() && self.is_kept(&signature.result, *own)
            })
    }

    /// semadex: whether every `parameter` in `ty` is a whole type or goes
    /// where a class only gives it (`out`): a type expected of it, `Any`,
    /// doesn't change whether it fits.
    fn is_kept(&self, ty: &Ty, parameter: TypeParameterId) -> bool {
        let Ty::Class(class) = ty else {
            return matches!(ty, Ty::TypeParameter { .. });
        };
        let tree = hir_def::item_tree(self.db, class.class.container);
        let declared = &tree.item(class.class.item).type_parameters;
        class
            .arguments
            .iter()
            .zip(declared.iter())
            .filter(|(argument, _)| argument.mentions(parameter))
            .all(|(argument, declared)| {
                declared.variance != hir_def::item_tree::Variance::In
                    && self.is_kept(argument, parameter)
            })
    }

    /// semadex: as `gives_its_type`, for a value whose type isn't at hand.
    fn gives_its_own_type(&self, value: SyntaxNode<'_>) -> bool {
        match value.kind() {
            "string_literal"
            | "line_string_literal"
            | "multiline_string_literal"
            | "boolean_literal"
            | "character_literal" => !self.in_uncertain_scope(),
            _ => self.null_knowledge(value) == super::narrowing::NullKnowledge::Followed,
        }
    }

    /// semadex: whether a type parameter bound by `value` alone, of type `ty`,
    /// is that type: it is certain, and no number that converts to another.
    pub(super) fn gives_its_type(&self, value: SyntaxNode<'_>, ty: &Ty) -> bool {
        let null_known = ty.nullability() == Nullability::NotNull
            || self.null_knowledge(value) == super::narrowing::NullKnowledge::Followed;
        matches!(ty, Ty::Class(_)) && null_known && !converts(value) && self.examinable(value)
    }

    /// semadex: whether what a generic extension gives follows from what it
    /// is called on alone: `first()`, `filter { … }` of a `List<T>`, not
    /// `map { … }`, nor `getOrElse(…)`, whose argument may widen `T`.
    fn is_decided_by_receiver(&self, function: ItemLocation) -> bool {
        let Some(signature) = self
            .types
            .signature(crate::signature::Callable::Function(function))
        else {
            return false;
        };
        let Some(receiver) = &signature.receiver else {
            return false;
        };
        let takes = |ty: &Ty, parameter| match ty {
            Ty::Function(function) => function.result.mentions(parameter),
            other => other.mentions(parameter),
        };
        signature.type_parameters.iter().all(|own| {
            receiver.mentions(*own)
                && !signature
                    .parameters
                    .iter()
                    .any(|parameter| takes(&parameter.ty, *own))
        })
    }

    fn class_shape(&self, class: ItemLocation) -> ClassShape {
        let tree = hir_def::item_tree(self.db, class.container);
        let item = tree.item(class.item);
        let ItemKind::Class(kind) = item.kind else {
            return ClassShape::Unknown;
        };
        // Kotlin maps `java.lang` classes to its own (`String`, `Integer`).
        let in_java_package = tree
            .package
            .segments()
            .first()
            .is_some_and(|first| first.as_str() == "java");
        if in_java_package || item.modifiers.contains(Modifiers::EXPECT) {
            return ClassShape::Unknown;
        }
        match kind {
            ClassKind::Interface => ClassShape::Interface,
            ClassKind::Object | ClassKind::CompanionObject => ClassShape::Final,
            ClassKind::Enum | ClassKind::Annotation => ClassShape::Unknown,
            ClassKind::Class if is_java(self.db, class) => {
                if item.modifiers.contains(Modifiers::FINAL) {
                    ClassShape::Final
                } else {
                    ClassShape::Open
                }
            }
            ClassKind::Class => {
                let in_workspace = matches!(class.container, hir_def::ItemContainer::File(_));
                let open = [Modifiers::OPEN, Modifiers::ABSTRACT, Modifiers::SEALED]
                    .into_iter()
                    .any(|modifier| item.modifiers.contains(modifier));
                if open {
                    ClassShape::Open
                } else if in_workspace && !tree.annotations(class.item).is_empty() {
                    ClassShape::Unknown
                } else {
                    ClassShape::Final
                }
            }
        }
    }

    /// Whether a type parameter may stand for a nullable type: none of its
    /// bounds excludes `null` (no bound is `Any?`).
    fn may_be_null(&self, parameter: TypeParameterId) -> bool {
        self.types
            .type_parameter_bounds(parameter)
            .iter()
            .all(|bound| !bound.is_never_null())
    }

    fn is_primitive_number(&self, class: ItemLocation) -> bool {
        PRIMITIVE_NUMBERS.iter().any(
            |name| matches!(self.types.builtin(name), Ty::Class(number) if number.class == class),
        )
    }

    fn is_nullable_any(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Class(class) => {
                class.nullability == Nullability::Nullable && self.types.is_any(class)
            }
            _ => false,
        }
    }

    fn text_of_token(&self, token: SyntaxNode<'_>) -> &str {
        &self.parse.text()[token.byte_range()]
    }
}

/// semadex: the number of `-1`.
pub(super) fn signed_literal(prefix: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let operand = named_children(prefix).last()?;
    let is_number = matches!(
        operand.kind(),
        "integer_literal" | "hex_literal" | "bin_literal" | "long_literal" | "real_literal"
    );
    let signed = syntax::has_token(prefix, "-") || syntax::has_token(prefix, "+");
    (is_number && signed).then_some(operand)
}

/// `ty` when it's known whole and a class or type parameter: a function
/// type, `Nothing` and Java types nested in arguments (`List<String!>`)
/// aren't compared.
fn known_value(ty: &Ty) -> Option<Ty> {
    let known = match ty {
        Ty::Class(class) => class.arguments.iter().all(is_known_argument),
        Ty::TypeParameter { .. } => true,
        Ty::Function(_) | Ty::Nothing { .. } | Ty::Unknown | Ty::Error => false,
    };
    known.then(|| ty.clone())
}

fn is_known_argument(argument: &Ty) -> bool {
    match argument {
        Ty::Class(class) => {
            class.nullability != Nullability::Platform
                && class.arguments.iter().all(is_known_argument)
        }
        Ty::TypeParameter { nullability, .. } => *nullability != Nullability::Platform,
        Ty::Function(_) | Ty::Nothing { .. } | Ty::Unknown | Ty::Error => false,
    }
}

/// A Java type (`String!`) as its widest Kotlin reading: `String?`.
fn upper_bound(ty: Ty) -> Ty {
    match ty.nullability() {
        Nullability::Platform => ty.with_nullability(Nullability::Nullable),
        _ => ty,
    }
}

fn mentions_parameter_of(ty: &Ty, owner: ItemLocation) -> bool {
    match ty {
        Ty::TypeParameter { parameter, .. } => parameter.owner == owner,
        Ty::Class(class) => class
            .arguments
            .iter()
            .any(|argument| mentions_parameter_of(argument, owner)),
        Ty::Function(_) => true,
        Ty::Nothing { .. } | Ty::Unknown | Ty::Error => false,
    }
}

/// The member name of `receiver.name`.
pub(super) fn last_name(navigation: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let suffix = named_children(navigation).last()?;
    named_children(suffix).find(|child| child.kind() == "simple_identifier")
}

/// semadex: whether `name` is in what a class gives its superclass: there
/// is no `this` yet, whose members could be meant.
fn is_given_to_superclass(name: SyntaxNode<'_>) -> bool {
    std::iter::successors(name.parent(), |node| node.parent())
        .take_while(|node| !matches!(node.kind(), "class_body" | "lambda_literal"))
        .any(|node| node.kind() == "delegation_specifier")
}
