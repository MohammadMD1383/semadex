//! A value whose class can't be the one the place it goes to declares —
//! Kotlin's `RETURN_TYPE_MISMATCH`, `INITIALIZER_TYPE_MISMATCH`,
//! `ASSIGNMENT_TYPE_MISMATCH`, `ARGUMENT_TYPE_MISMATCH`: a
//! `ConversionResult` returned from a function declared to give a
//! `BigDecimal`, `val count: Int = "x"`. Like rust-analyzer's
//! `emit_type_mismatch`, one place records them, where a type is required
//! rather than hinted — a [`Requirement`], beside the type inference is
//! merely told to expect. Like rust-analyzer's `CoerceMany`, a requirement
//! on a branching expression (`if`, `when`, `try`, `?:`) passes to the
//! value each branch ends with, so a mismatch is shown on that innermost
//! value. A class mismatch with every supertype known is reported, and
//! one of nullability alone for a local or a call (see `null_mismatch`), not type
//! arguments — and only for a value whose type inference knows as the
//! compiler does (see `examinable`: a generic call's may come from what
//! it's passed to).

use syntax::{SyntaxNode, TextRange, named_children};

use super::declarations::Inferrer;
use super::expressions::Typed;
use super::fit::Fit;
use super::narrowing::NullKnowledge;
use super::{MismatchSite, Reference, TypeMismatch};
use crate::ty::{ClassType, Nullability, Ty};
use hir_def::ItemLocation;
use hir_def::item_tree::{ClassKind, ItemKind, Variance};

/// The classes the compiler converts an integer literal between
/// (`fun f(): Long = 1`).
const NUMBERS: [&str; 10] = [
    "Byte", "Short", "Int", "Long", "Float", "Double", "UByte", "UShort", "UInt", "ULong",
];

/// The type a value must have where it goes (rust-analyzer's
/// `Expectation::HasType`), and what makes it so.
#[derive(Clone, Debug)]
pub(crate) struct Requirement {
    pub(super) site: MismatchSite,
    pub(super) ty: Ty,
}

impl Requirement {
    pub(super) fn new(site: MismatchSite, ty: &Ty) -> Requirement {
        Requirement {
            site,
            ty: ty.clone(),
        }
    }
}

/// What the place a value goes says of it — rust-analyzer's
/// `Expectation`: a type to guide inference (`hint`), and, where the value
/// must have a type rather than may, the requirement it's checked against.
#[derive(Clone, Copy, Default)]
pub(super) struct Expectation<'a> {
    pub(super) hint: Option<&'a Ty>,
    pub(super) requirement: Option<&'a Requirement>,
}

impl<'a> Expectation<'a> {
    /// Only a type to guide inference.
    pub(super) fn hint(hint: Option<&'a Ty>) -> Expectation<'a> {
        Expectation {
            hint,
            requirement: None,
        }
    }
}

/// How an expression meets a requirement.
enum Meets {
    /// Its value is checked.
    Itself,
    /// Its parenthesized expression does.
    Inner,
    /// The value each of its branches ends with does.
    Branches,
    /// semadex: a lambda, whose last value the requirement's function gives.
    Lambda,
}

fn meets(node: SyntaxNode<'_>) -> Meets {
    match node.kind() {
        "parenthesized_expression" => Meets::Inner,
        "if_expression" | "when_expression" | "try_expression" | "elvis_expression" => {
            Meets::Branches
        }
        "lambda_literal" => Meets::Lambda,
        _ => Meets::Itself,
    }
}

/// Statements that aren't a value to check: declarations, labels, comments.
pub(super) fn is_value_statement(node: SyntaxNode<'_>) -> bool {
    !matches!(
        node.kind(),
        "property_declaration"
            | "function_declaration"
            | "class_declaration"
            | "object_declaration"
            | "label"
            | "line_comment"
            | "multiline_comment"
            | "statements"
            | "assignment"
            | "for_statement"
            | "while_statement"
            | "do_while_statement"
    )
}

impl Inferrer<'_> {
    /// Infers `value` (with `hint` to guide inference), which must meet
    /// `requirement`.
    pub(super) fn required(
        &mut self,
        value: SyntaxNode<'_>,
        hint: Option<&Ty>,
        requirement: Requirement,
    ) -> Ty {
        let expectation = Expectation {
            hint,
            requirement: Some(&requirement),
        };
        let typed = self.typed_with(value, expectation);
        self.value_of(typed)
    }

    /// `node` inferred where `requirement` holds: checked itself, or
    /// through what it gives its value from.
    pub(super) fn typed_required(
        &mut self,
        node: SyntaxNode<'_>,
        expected: Option<&Ty>,
        requirement: &Requirement,
    ) -> Typed {
        match meets(node) {
            Meets::Inner => match named_children(node).next() {
                Some(inner) => self.typed_with(
                    inner,
                    Expectation {
                        hint: expected,
                        requirement: Some(requirement),
                    },
                ),
                None => Typed::Value(Ty::Unknown),
            },
            Meets::Branches => Typed::Value(self.branching(node, expected, requirement)),
            Meets::Lambda => {
                let result = match &requirement.ty {
                    Ty::Function(function)
                        if matches!(function.result, Ty::Class(_))
                            && !function.result.has_type_parameter()
                            && !self.is_unit(&function.result) =>
                    {
                        Some(Requirement::new(MismatchSite::Return, &function.result))
                    }
                    _ => None,
                };
                self.lambda_requirement = result;
                let typed = self.typed_inner(node, expected);
                self.lambda_requirement = None;
                typed
            }
            Meets::Itself => {
                let typed = self.typed_inner(node, expected);
                let ty = self.value_of(typed.clone());
                self.check_value(requirement.site, node, &ty, &requirement.ty);
                typed
            }
        }
    }

    /// A branch body whose value must meet `requirement`, when there is one.
    pub(super) fn body_required(
        &mut self,
        body: SyntaxNode<'_>,
        expected: Option<&Ty>,
        requirement: Option<Requirement>,
    ) -> Ty {
        let Some(requirement) = requirement else {
            return self.body(body, expected);
        };
        let content: Vec<SyntaxNode<'_>> = named_children(body).collect();
        match content[..] {
            [only] if only.kind() == "statements" => self.block_required(only, Some(requirement)),
            [only] if body.kind() == "control_structure_body" && is_value_statement(only) => {
                self.push_scope();
                let ty = self.required(only, expected, requirement);
                self.pop_scope();
                ty
            }
            _ => self.body(body, expected),
        }
    }

    /// A block whose last statement's value must meet `requirement`.
    pub(super) fn block_required(
        &mut self,
        node: SyntaxNode<'_>,
        requirement: Option<Requirement>,
    ) -> Ty {
        self.push_scope();
        let ty = self.statements_required(node, requirement);
        self.pop_scope();
        ty
    }

    /// Statements whose last one's value must meet `requirement`.
    pub(super) fn statements_required(
        &mut self,
        node: SyntaxNode<'_>,
        requirement: Option<Requirement>,
    ) -> Ty {
        let Some(requirement) = requirement else {
            return self.statements(node);
        };
        if node.kind() != "statements" {
            return self.statements(node);
        }
        let statements: Vec<SyntaxNode<'_>> = named_children(node).collect();
        let Some((&last, leading)) = statements.split_last() else {
            return self.types.builtin("Unit");
        };
        for statement in leading {
            self.statement(*statement);
        }
        if !is_value_statement(last) {
            return self.statement(last);
        }
        let ty = self.required(last, None, requirement);
        self.end_way(&ty);
        ty
    }

    /// Records `value`, of type `actual`, where `site` requires `expected`,
    /// when its class can't be `expected`'s.
    pub(super) fn check_value(
        &mut self,
        site: MismatchSite,
        value: SyntaxNode<'_>,
        actual: &Ty,
        expected: &Ty,
    ) {
        if self.check_elements(value, expected) {
            return;
        }
        let mismatch = self.is_certain_mismatch(value, actual, expected);
        let finding = mismatch.then(|| TypeMismatch {
            site,
            range: match self.given_by_lambda(value) {
                Some(last) => salient_range(last),
                None => salient_range(value),
            },
            expected: expected.clone(),
            actual: actual.clone(),
        });
        self.record_type_mismatch(value.start_byte() as u32, finding);
    }

    /// semadex: the last expression of the lambda of `with(x) { …; y }`,
    /// `x.run { … }`: what the call gives is what that is.
    fn given_by_lambda<'tree>(&self, call: SyntaxNode<'tree>) -> Option<SyntaxNode<'tree>> {
        if call.kind() != "call_expression" {
            return None;
        }
        let callee = named_children(call).next()?;
        let name = match callee.kind() {
            "simple_identifier" => callee,
            "navigation_expression" => member_name(callee)?,
            _ => return None,
        };
        let super::Reference::Declaration(function) = self.recorded_at(name)?.reference else {
            return None;
        };
        let signature = self
            .types
            .signature(crate::signature::Callable::Function(function))?;
        let Ty::TypeParameter {
            parameter: given, ..
        } = &signature.result
        else {
            return None;
        };
        let Ty::Function(taken) = &signature.parameters.last()?.ty else {
            return None;
        };
        let is_given =
            matches!(&taken.result, Ty::TypeParameter { parameter, .. } if parameter == given);
        let suffix = named_children(call).last()?;
        let lambda = named_children(suffix).find(|part| part.kind() == "annotated_lambda")?;
        let body = syntax::descendants(lambda)
            .find(|part| part.kind() == "lambda_literal")
            .and_then(|literal| named_children(literal).find(|part| part.kind() == "statements"))?;
        named_children(body)
            .last()
            .filter(|last| is_given && is_value_statement(*last))
    }

    /// semadex: records what `wrong_element` finds; `false` when it finds
    /// nothing.
    pub(super) fn check_elements(&mut self, value: SyntaxNode<'_>, expected: &Ty) -> bool {
        let Some((element, actual, expected)) = self.wrong_element(value, expected) else {
            return false;
        };
        let finding = TypeMismatch {
            site: MismatchSite::Argument,
            range: TextRange::of(element),
            expected,
            actual,
        };
        self.record_type_mismatch(element.start_byte() as u32, Some(finding));
        true
    }

    /// semadex: the literal in `listOf(1)` that can't be an element of the
    /// `List<String>` it goes to, with its type and the element's. For any
    /// function that takes a `T` and gives a class of `T`s.
    fn wrong_element<'tree>(
        &self,
        value: SyntaxNode<'tree>,
        expected: &Ty,
    ) -> Option<(SyntaxNode<'tree>, Ty, Ty)> {
        if value.kind() != "call_expression" || self.in_uncertain_scope() {
            return None;
        }
        let Ty::Class(expected_class) = expected else {
            return None;
        };
        let mut parts = named_children(value);
        let callee = parts
            .next()
            .filter(|callee| callee.kind() == "simple_identifier")?;
        let suffix = parts.next()?;
        if named_children(suffix).any(|part| part.kind() == "type_arguments") {
            return None;
        }
        let Reference::Declaration(location) = self.recorded_at(callee)?.reference else {
            return None;
        };
        let signature = self
            .types
            .signature(crate::signature::Callable::Function(location))?;
        let ([parameter], [_]) = (&signature.parameters[..], &signature.type_parameters[..]) else {
            return None;
        };
        let element = &parameter.ty;
        if !matches!(element, Ty::TypeParameter { .. }) || signature.java {
            return None;
        }
        let given = self
            .types
            .as_supertype(&signature.result, expected_class.class)?;
        let [required] = given
            .arguments
            .iter()
            .zip(&expected_class.arguments)
            .filter(|(argument, _)| *argument == element)
            .map(|(_, required)| required)
            .collect::<Vec<_>>()[..]
        else {
            return None;
        };
        named_children(suffix)
            .filter(|part| part.kind() == "value_arguments")
            .flat_map(named_children)
            .filter_map(|argument| named_children(argument).next())
            .find_map(|literal| {
                let ty = self.types.builtin(match literal.kind() {
                    "string_literal" => "String",
                    "boolean_literal" => "Boolean",
                    "integer_literal" => "Int",
                    _ => return None,
                });
                let is_wrong = self.is_certain_mismatch(literal, &ty, required);
                is_wrong.then(|| (literal, ty, required.clone()))
            })
    }

    /// semadex: whether `value` calls a Java method that gives a class written
    /// in it, no type parameter.
    fn is_written_by_java(&self, value: SyntaxNode<'_>) -> bool {
        let callee = named_children(value)
            .next()
            .filter(|_| value.kind() == "call_expression");
        let name = callee.and_then(|callee| match callee.kind() {
            "simple_identifier" => Some(callee),
            "navigation_expression" => member_name(callee),
            _ => None,
        });
        let Some(Reference::Declaration(location)) = name
            .and_then(|name| self.recorded_at(name))
            .map(|resolved| resolved.reference)
        else {
            return false;
        };
        self.types
            .signature(crate::signature::Callable::Function(location))
            .is_some_and(|signature| {
                matches!(signature.result, Ty::Class(_)) && !signature.result.has_type_parameter()
            })
    }

    /// Whether `value`, of type `actual`, surely can't go where `expected` does.
    pub(super) fn is_certain_mismatch(
        &self,
        value: SyntaxNode<'_>,
        actual: &Ty,
        expected: &Ty,
    ) -> bool {
        // A Java value's type (`T!`) may come through generics this
        // inference doesn't follow (a builder's `build(): T`).
        // One whose method writes its class (`String getProperty(…)`) is known.
        let from_java =
            actual.nullability() == Nullability::Platform && !self.is_written_by_java(value);
        // A nullable name where a nullable value goes may be smart-cast to
        // `Nothing?` (`if (token == null) copy(token = token)`).
        let both_nullable = actual.nullability() == Nullability::Nullable
            && expected.nullability() == Nullability::Nullable;
        let may_be_null_only = || {
            both_nullable
                && matches!(value.kind(), "simple_identifier" | "navigation_expression")
                && self.is_tested(value, &["== null", "is Nothing", "= "])
        };
        // The class comparison first: whether the value is certain asks
        // receivers for members, and almost every value fits anyway.
        let class_mismatch = !from_java
            && ((self.class_mismatch(actual, expected) && self.class_examinable(value))
                || (self.argument_mismatch(actual, expected) && self.examinable(value)))
            && !may_be_null_only();
        class_mismatch
            || self.is_null_misplaced(value, expected)
            // semadex: no literal is a `T`, whatever `T` stands for.
            || matches!(expected, Ty::TypeParameter { .. })
                && matches!(
                    value.kind(),
                    "string_literal" | "integer_literal" | "boolean_literal" | "real_literal"
                )
                && !self.in_uncertain_scope()
            // semadex: a text where a function goes, or the other way round.
            || !from_java
                && matches!(
                    (actual, expected),
                    (Ty::Class(_), Ty::Function(_)) | (Ty::Function(_), Ty::Class(_))
                )
                && self.types.fits(&actual.clone().non_null(), expected) == Fit::No
                && self.examinable(value)
            || !from_java && self.number_mismatch(value, actual, expected)
            || self.null_mismatch(value, actual, expected)
    }

    /// semadex: whether the declaration around `value` compares it with one of
    /// `tests` anywhere, which may leave it another type than its own.
    fn is_tested(&self, value: SyntaxNode<'_>, tests: &[&str]) -> bool {
        let around = std::iter::successors(value.parent(), |node| node.parent());
        let Some(declaration) = around
            .filter(|node| {
                matches!(
                    node.kind(),
                    "function_declaration" | "property_declaration" | "anonymous_initializer"
                )
            })
            .last()
        else {
            return true;
        };
        let name = self.parse.text_of(value);
        let text = self.parse.text_of(declaration);
        // `when (x) { null -> …; is String -> … }` leaves the name out.
        let in_when =
            text.contains(&format!("({name})")) && (text.contains("null") || text.contains("is "));
        in_when
            || tests
                .iter()
                .any(|test| text.contains(&format!("{name} {test}")))
    }

    /// semadex: `text == 1`, for the types the compiler judges by their
    /// class alone: numbers, `Char`, `Boolean`, `String` and enums.
    pub(super) fn check_compared(
        &mut self,
        (left, left_type): (SyntaxNode<'_>, &Ty),
        (right, right_type): (SyntaxNode<'_>, &Ty),
    ) {
        // A literal keeps its own type here: `long == 1` is an error too.
        let int = self.types.builtin("Int");
        let is_int = right.kind() == "integer_literal"
            && integer(self.parse.text_of(right)).is_some_and(|value| value <= i32::MAX as u128);
        let right_type = if is_int { &int } else { right_type };
        let (Ty::Class(left_class), Ty::Class(right_class)) = (left_type, right_type) else {
            return;
        };
        let is_enum = |class: ItemLocation| {
            hir_def::item_tree(self.db, class.container)
                .item(class.item)
                .kind
                == ItemKind::Class(ClassKind::Enum)
        };
        let is_plain = |class: ItemLocation| {
            self.is_number(class)
                || ["Char", "Boolean", "String"].into_iter().any(
                    |name| matches!(self.types.builtin(name), Ty::Class(plain) if plain.class == class),
                )
        };
        let (left_plain, right_plain) = (is_plain(left_class.class), is_plain(right_class.class));
        let differ = left_class.class != right_class.class
            && (left_plain && (right_plain || is_enum(right_class.class))
                || right_plain && is_enum(left_class.class));
        let is_certain = |value: SyntaxNode<'_>| {
            self.class_examinable(value)
                && (value.kind().ends_with("literal") || !self.is_tested(value, &["is ", "as "]))
        };
        if differ && is_certain(left) && is_certain(right) {
            let finding = TypeMismatch {
                site: MismatchSite::Comparison,
                range: TextRange::of(right),
                expected: left_type.clone(),
                actual: right_type.clone(),
            };
            self.record_type_mismatch(right.start_byte() as u32, Some(finding));
        }
    }

    /// semadex: `null` where a value that can't be null goes.
    fn is_null_misplaced(&self, value: SyntaxNode<'_>, expected: &Ty) -> bool {
        value.kind() == "null_literal"
            && matches!(expected, Ty::Class(_) | Ty::Function(_))
            && expected.nullability() == Nullability::NotNull
            && !self.in_uncertain_scope()
    }

    /// semadex: a number where one of another class goes. Only a literal
    /// converts: an integer's to any signed one it fits in.
    fn number_mismatch(&self, value: SyntaxNode<'_>, actual: &Ty, expected: &Ty) -> bool {
        let (Ty::Class(actual_class), Ty::Class(expected_class)) = (actual, expected) else {
            return false;
        };
        let (Some(from), Some(to)) = (
            self.number_name(actual_class.class),
            self.number_name(expected_class.class),
        ) else {
            return false;
        };
        let literal = match value.kind() {
            "prefix_expression" => super::type_operations::signed_literal(value),
            _ => Some(value),
        };
        match literal.map(|literal| literal.kind()) {
            Some("integer_literal" | "hex_literal" | "bin_literal") => {
                let limit: Option<u128> = match to {
                    "Byte" => Some(1 << 7),
                    "Short" => Some(1 << 15),
                    "Int" => Some(1 << 31),
                    "Long" => Some(1 << 63),
                    _ => None,
                };
                let Some(limit) = limit else {
                    return true;
                };
                let negative = self.parse.text_of(value).starts_with('-');
                let number = literal.and_then(|literal| integer(self.parse.text_of(literal)));
                number.is_some_and(|number| number > limit || number == limit && !negative)
            }
            Some("unsigned_literal") => from != to && (from == "ULong" || !to.starts_with('U')),
            Some("long_literal" | "real_literal") => from != to,
            Some(
                "simple_identifier"
                | "navigation_expression"
                | "call_expression"
                | "indexing_expression",
            ) => from != to && self.examinable(value),
            // `size + 1`; `1 + 1` is a number of any type.
            Some("additive_expression" | "multiplicative_expression") => {
                from != to && !super::type_operations::converts(value) && self.examinable(value)
            }
            _ => false,
        }
    }

    fn number_name(&self, class: hir_def::ItemLocation) -> Option<&'static str> {
        NUMBERS.into_iter().find(
            |name| matches!(self.types.builtin(name), Ty::Class(number) if number.class == class),
        )
    }

    /// semadex: whether a function that takes a `taken` can't be called with a `value`.
    pub(super) fn cannot_be_given(&self, value: &Ty, taken: &Ty) -> bool {
        let only_null_differs = value.nullability() == Nullability::Nullable
            && matches!((value, taken), (Ty::Class(_), Ty::Class(_)))
            && taken.nullability() == Nullability::NotNull
            && self.types.fits(&value.clone().non_null(), taken) == Fit::Yes;
        only_null_differs || self.class_mismatch(value, taken)
    }

    pub(super) fn record_wrong_function(
        &mut self,
        value: SyntaxNode<'_>,
        actual: &Ty,
        expected: &Ty,
    ) {
        let finding = TypeMismatch {
            site: MismatchSite::Argument,
            range: TextRange::of(value),
            expected: expected.clone(),
            actual: actual.clone(),
        };
        self.record_type_mismatch(value.start_byte() as u32, Some(finding));
    }

    /// semadex: a value looked for among others (`1 in names`, `ages[name]`),
    /// of a class none of them, of type `held`, can be of.
    pub(super) fn check_is_among(&mut self, value: SyntaxNode<'_>, ty: &Ty, held: &Ty) {
        let is_wrong = self.class_mismatch(ty, held)
            && self.class_mismatch(held, ty)
            && self.class_examinable(value);
        if is_wrong {
            let finding = TypeMismatch {
                site: MismatchSite::Argument,
                range: salient_range(value),
                expected: held.clone(),
                actual: ty.clone(),
            };
            self.record_type_mismatch(value.start_byte() as u32, Some(finding));
        }
    }

    /// semadex: what Kotlin's own lists, arrays and maps are indexed with.
    pub(super) fn check_index(
        &mut self,
        access: IndexAccess,
        indexed: SyntaxNode<'_>,
        ty: &Ty,
        (index, index_type): (SyntaxNode<'_>, &Ty),
    ) {
        let Ty::Class(class) = ty else {
            return;
        };
        let tree = hir_def::item_tree(self.db, class.class.container);
        let name = tree.item(class.class.item).name;
        let by_key = match (tree.package.to_string().as_str(), name.as_str()) {
            ("kotlin.collections", "Map" | "MutableMap") => true,
            ("kotlin.collections", "List" | "MutableList") | ("kotlin", "Array" | "String") => {
                false
            }
            _ => return,
        };
        let function = match access {
            IndexAccess::Read => "get",
            IndexAccess::Write => "set",
        };
        if !self.has_only_own_operator(ty, function) {
            return;
        }
        match (by_key, access, class.arguments.first()) {
            (false, ..) => {
                let int = self.types.builtin("Int");
                self.check_value(MismatchSite::Argument, index, index_type, &int);
            }
            (true, _, Some(key)) if key.is_unknown() || !self.examinable(indexed) => {}
            (true, IndexAccess::Read, Some(key)) => self.check_is_among(index, index_type, key),
            (true, IndexAccess::Write, Some(key)) => {
                self.check_value(MismatchSite::Argument, index, index_type, key);
            }
            (true, _, None) => {}
        }
    }

    /// semadex: a condition's value, which must be a `Boolean`.
    pub(super) fn check_condition(&mut self, condition: SyntaxNode<'_>, ty: &Ty) {
        let boolean = self.types.builtin("Boolean");
        self.check_value(MismatchSite::Condition, condition, ty, &boolean);
    }

    /// semadex: a type written where only some can be.
    pub(super) fn check_written(
        &mut self,
        site: MismatchSite,
        written: SyntaxNode<'_>,
        actual: &Ty,
        expected: &Ty,
    ) {
        let mismatch = self.class_mismatch(actual, expected);
        let finding = mismatch.then(|| TypeMismatch {
            site,
            range: TextRange::of(written),
            expected: expected.clone(),
            actual: actual.clone(),
        });
        self.record_type_mismatch(written.start_byte() as u32, finding);
    }

    /// semadex: an operator, `operation`, for which `operand`'s type surely
    /// has no function `function`: neither a member nor an extension.
    pub(super) fn check_operator(
        &mut self,
        operation: SyntaxNode<'_>,
        operand: SyntaxNode<'_>,
        ty: &Ty,
        function: &str,
    ) {
        let receiver = match ty.nullability() {
            Nullability::NotNull => ty.clone(),
            // What a value that may be null has without its `?` isn't enough.
            Nullability::Nullable if self.null_knowledge(operand) == NullKnowledge::Followed => {
                ty.clone()
            }
            _ => return,
        };
        let may_be_null = receiver.nullability() == Nullability::Nullable;
        if may_be_null && self.has_nullable_extension(&receiver, function) {
            return;
        }
        let known = matches!(&receiver, Ty::Class(class) if !self.is_expect(class.class))
            && hir_def::def_map::classpath_complete(self.db, self.file)
            && self.lookup_certainty(
                intern::Name::new(function),
                &super::NameSite::Member(receiver.clone()),
            ) == super::Certainty::Certain
            && self.class_examinable(operand);
        if known {
            self.record_missing_operator(super::MissingOperator {
                range: TextRange::of(operation),
                function: function.to_owned(),
                receiver,
            });
        }
    }

    /// semadex: what `for` goes through has to have an `iterator()`.
    pub(super) fn check_iterated(&mut self, iterated: SyntaxNode<'_>, ty: &Ty) {
        let known = matches!(ty, Ty::Class(class)
            if ty.nullability() == Nullability::NotNull
                && self.types.hierarchy_complete(class.class)
                && !self.is_expect(class.class))
            && !self.in_uncertain_scope()
            && hir_def::def_map::classpath_complete(self.db, self.file)
            && self.examinable(iterated);
        let finding =
            (known && self.operator_result(ty, "iterator", Vec::new()).is_none()).then(|| {
                TypeMismatch {
                    site: MismatchSite::Iterated,
                    range: salient_range(iterated),
                    expected: ty.clone(),
                    actual: ty.clone(),
                }
            });
        if finding.is_some() {
            self.record_type_mismatch(iterated.start_byte() as u32, finding);
        }
    }

    /// A value that may be null where one that can't goes: its class
    /// fits, its `?` doesn't. Only a value whose nullability its type says
    /// for certain (see `null_knowledge`).
    fn null_mismatch(&self, value: SyntaxNode<'_>, actual: &Ty, expected: &Ty) -> bool {
        let only_null_differs = actual.nullability() == Nullability::Nullable
            && expected.nullability() == Nullability::NotNull
            && matches!(expected, Ty::Class(_))
            && self.types.fits(&actual.clone().non_null(), expected) == Fit::Yes;
        only_null_differs && self.null_knowledge(value) == NullKnowledge::Followed
    }

    /// Whether no value of `actual`'s class is an `expected`, ignoring
    /// nullability and type arguments. A mutable collection takes its
    /// read-only one: Java's `java.util.List` is Kotlin's `(Mutable)List`,
    /// which a `List` may be passed as. A class of the same qualified name
    /// is the same class (one library on the classpath twice).
    fn class_mismatch(&self, actual: &Ty, expected: &Ty) -> bool {
        let (Ty::Class(actual_class), Ty::Class(expected_class)) = (actual, expected) else {
            return false;
        };
        let numbers = self.is_number(actual_class.class) && self.is_number(expected_class.class);
        // An `expect` class may be an `actual typealias` to another
        // (`ProxyConfig` = `java.net.Proxy`).
        let expected_class_is_expect =
            self.is_expect(actual_class.class) || self.is_expect(expected_class.class);
        if numbers || expected_class_is_expect {
            return false;
        }
        let required = match self.types.read_only_collection(expected_class) {
            Some(read_only) => crate::ty::ClassType {
                class: read_only,
                arguments: expected_class.arguments.clone(),
                nullability: Nullability::NotNull,
            },
            None => crate::ty::ClassType {
                nullability: Nullability::NotNull,
                ..expected_class.clone()
            },
        };
        let fit = self
            .types
            .fits(&actual.clone().non_null(), &Ty::Class(required.clone()));
        fit == Fit::No && !self.has_supertype_named_like(actual_class, required.class)
    }

    /// A value whose class fits the required one but one of whose type
    /// arguments can't be the required one's: `List<Car>` where a
    /// `List<Dog>` goes. Only for a type parameter declared `out` or `in`
    /// (`List<out E>`, `Comparable<in T>`): a use-site projection
    /// (`MutableList<out Animal>`) isn't kept, and on an invariant
    /// parameter it would change the answer.
    fn argument_mismatch(&self, actual: &Ty, expected: &Ty) -> bool {
        let (Ty::Class(actual_class), Ty::Class(expected_class)) = (actual, expected) else {
            return false;
        };
        let expect_class =
            self.is_expect(actual_class.class) || self.is_expect(expected_class.class);
        if expect_class {
            return false;
        }
        let required = match self.types.read_only_collection(expected_class) {
            Some(read_only) => ClassType {
                class: read_only,
                ..expected_class.clone()
            },
            None => expected_class.clone(),
        };
        let Some(as_required) = self.types.as_supertype(actual, required.class) else {
            return false;
        };
        let tree = hir_def::item_tree(self.db, required.class.container);
        let parameters = &tree.item(required.class.item).type_parameters;
        let arguments = as_required.arguments.iter().zip(required.arguments.iter());
        arguments
            .zip(parameters.iter())
            .any(
                |((actual_argument, required_argument), parameter)| match parameter.variance {
                    Variance::Out => self.cannot_be(actual_argument, required_argument),
                    Variance::In => self.cannot_be(required_argument, actual_argument),
                    Variance::Invariant => false,
                },
            )
    }

    /// Whether a value of type `value` surely can't go where `expected`
    /// does, both known for certain (no star, type parameter, Java or
    /// function type in them).
    fn cannot_be(&self, value: &Ty, expected: &Ty) -> bool {
        let judged = |ty: &Ty| {
            matches!(ty, Ty::Class(_))
                && !ty.has_type_parameter()
                && ty.nullability() != Nullability::Platform
        };
        if !judged(value) || !judged(expected) {
            return false;
        }
        match self.types.fits(value, expected) {
            Fit::No => match (value, expected) {
                (Ty::Class(value_class), Ty::Class(expected_class)) => {
                    let differ_in_null_only = value_class.class == expected_class.class;
                    differ_in_null_only
                        || !self.has_supertype_named_like(value_class, expected_class.class)
                }
                _ => false,
            },
            Fit::Yes => self.argument_mismatch(value, expected),
            Fit::Unknown => false,
        }
    }

    /// Whether `class_type` or a supertype has `class`'s qualified name.
    fn has_supertype_named_like(
        &self,
        class_type: &crate::ty::ClassType,
        class: hir_def::ItemLocation,
    ) -> bool {
        let wanted = qualified_name(self.db, class);
        self.types
            .all_supertypes(class_type)
            .iter()
            .any(|supertype| qualified_name(self.db, supertype.class) == wanted)
    }

    pub(super) fn is_expect(&self, class: hir_def::ItemLocation) -> bool {
        hir_def::item_tree(self.db, class.container)
            .item(class.item)
            .modifiers
            .contains(hir_def::item_tree::Modifiers::EXPECT)
    }

    fn is_number(&self, class: hir_def::ItemLocation) -> bool {
        self.number_name(class).is_some()
    }
}

/// semadex: what `values[index]` is there for.
#[derive(Clone, Copy)]
pub(super) enum IndexAccess {
    Read,
    Write,
}

/// The number an integer's literal writes (`1_000`, `0xFF`, `0b11`).
pub(super) fn integer(literal: &str) -> Option<u128> {
    let digits = literal.replace('_', "");
    let digits = digits.trim_end_matches(['L', 'l', 'u', 'U']);
    match digits.get(..2) {
        Some("0x" | "0X") => u128::from_str_radix(&digits[2..], 16).ok(),
        Some("0b" | "0B") => u128::from_str_radix(&digits[2..], 2).ok(),
        _ => digits.parse().ok(),
    }
}

/// `package.Outer.Name`.
fn qualified_name(db: &dyn base_db::SourceDatabase, class: hir_def::ItemLocation) -> String {
    let tree = hir_def::item_tree(db, class.container);
    format!("{}.{}", tree.package, crate::display::class_name(db, class))
}

/// Where to show a mismatch, as rust-analyzer narrows it: the member name
/// of `a.b.f(…)` or `a.b`, not the whole (often multi-line) chain.
fn salient_range(value: SyntaxNode<'_>) -> TextRange {
    let salient = match value.kind() {
        "call_expression" => named_children(value)
            .next()
            .filter(|callee| callee.kind() == "navigation_expression")
            .and_then(member_name),
        "navigation_expression" => member_name(value),
        _ => None,
    };
    TextRange::of(salient.unwrap_or(value))
}

/// The member name of `receiver.name`.
fn member_name(navigation: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let suffix = named_children(navigation).last()?;
    named_children(suffix).find(|child| child.kind() == "simple_identifier")
}
