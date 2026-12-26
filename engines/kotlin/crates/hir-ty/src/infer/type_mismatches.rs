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
use hir_def::item_tree::Variance;

/// The classes the compiler converts an integer literal between
/// (`fun f(): Long = 1`).
const NUMBERS: [&str; 10] = [
    "Byte", "Short", "Int", "Long", "Float", "Double", "UByte", "UShort", "UInt", "ULong",
];

/// The type a value must have where it goes (rust-analyzer's
/// `Expectation::HasType`), and what makes it so.
#[derive(Clone, Debug)]
pub(crate) struct Requirement {
    site: MismatchSite,
    ty: Ty,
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
            range: salient_range(value),
            expected: expected.clone(),
            actual: actual.clone(),
        });
        self.record_type_mismatch(value.start_byte() as u32, finding);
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

    /// Whether `value`, of type `actual`, surely can't go where `expected` does.
    pub(super) fn is_certain_mismatch(
        &self,
        value: SyntaxNode<'_>,
        actual: &Ty,
        expected: &Ty,
    ) -> bool {
        // A Java value's type (`T!`) may come through generics this
        // inference doesn't follow (a builder's `build(): T`).
        let from_java = actual.nullability() == Nullability::Platform;
        // A nullable name where a nullable value goes may be smart-cast to
        // `Nothing?` (`if (token == null) copy(token = token)`).
        let both_nullable = actual.nullability() == Nullability::Nullable
            && expected.nullability() == Nullability::Nullable;
        let may_be_null_only =
            both_nullable && matches!(value.kind(), "simple_identifier" | "navigation_expression");
        // The class comparison first: whether the value is certain asks
        // receivers for members, and almost every value fits anyway.
        let class_mismatch = !from_java
            && !may_be_null_only
            && ((self.class_mismatch(actual, expected) && self.class_examinable(value))
                || (self.argument_mismatch(actual, expected) && self.examinable(value)));
        class_mismatch
            || self.is_null_misplaced(value, expected)
            // semadex: no literal is a `T`, whatever `T` stands for.
            || matches!(expected, Ty::TypeParameter { .. })
                && matches!(
                    value.kind(),
                    "string_literal" | "integer_literal" | "boolean_literal" | "real_literal"
                )
                && !self.in_uncertain_scope()
            || !from_java && self.number_mismatch(value, actual, expected)
            || self.null_mismatch(value, actual, expected)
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
            Some("simple_identifier" | "navigation_expression" | "call_expression") => {
                from != to && self.examinable(value)
            }
            _ => false,
        }
    }

    fn number_name(&self, class: hir_def::ItemLocation) -> Option<&'static str> {
        NUMBERS.into_iter().find(
            |name| matches!(self.types.builtin(name), Ty::Class(number) if number.class == class),
        )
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
