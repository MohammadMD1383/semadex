//! Calls: the candidates a callee name has, level by level; matching
//! arguments to parameters; choosing among overloads; inferring the
//! callee's type parameters; typing lambda arguments from the parameter
//! they're passed to.

use std::sync::Arc;

use hir_def::ItemLocation;
use hir_def::item_tree::{ItemKind, Modifiers, Signature};
use hir_def::resolver::Resolution;
use intern::{Name, Path};
use rustc_hash::FxHashMap;
use syntax::{SyntaxNode, has_token, named_children};

use super::declarations::Inferrer;
use super::expressions::Typed;
use super::fit::Fit;
use super::type_mismatches::Requirement;
use super::{ArgumentMismatch, Certainty, LocalId, LocalKind, NameSite, Reference};
use crate::lower::{TypeScope, lower_type};
use crate::members::{Member, class_substitution};
use crate::signature::{Callable, CallableSignature, ParameterSignature};
use crate::ty::{ClassType, FunctionType, Nullability, Substitution, Ty, TypeParameterId};

/// An argument of a call, typed when the call's resolution needs it.
pub(super) struct Argument<'tree> {
    name: Option<Name>,
    /// The `name` of `name = value`, as written.
    label: Option<SyntaxNode<'tree>>,
    value: ArgumentValue<'tree>,
    spread: bool,
    /// After the parentheses: always the last parameter.
    trailing: bool,
    /// The value as written, where a mismatch is shown.
    pub(super) written: Option<SyntaxNode<'tree>>,
    /// semadex: the `a + b` this is the right side of.
    operator: Option<SyntaxNode<'tree>>,
}

enum ArgumentValue<'tree> {
    Typed {
        ty: Ty,
        integer_literal: bool,
    },
    /// An expression not inferred yet: inferred with the parameter's type
    /// as expected once the callee is known (if it's known up front).
    Pending(SyntaxNode<'tree>),
    /// A lambda or anonymous function: inferred last, its parameters typed
    /// from the parameter it's passed to.
    Lambda(SyntaxNode<'tree>),
}

impl Argument<'_> {
    fn typed(ty: Ty) -> Argument<'static> {
        Argument {
            name: None,
            label: None,
            value: ArgumentValue::Typed {
                ty,
                integer_literal: false,
            },
            spread: false,
            trailing: false,
            written: None,
            operator: None,
        }
    }
}

/// One overload a call may mean.
#[derive(Clone)]
struct Candidate {
    callable: Callable,
    signature: Arc<CallableSignature>,
    /// What the receiver binds: a member's class's type parameters.
    substitution: Substitution,
    /// The value an extension is called on (explicit or implicit).
    receiver: Option<Ty>,
    /// The value a member is called on.
    dispatch: Option<Ty>,
}

/// semadex: what a call was found to call, and the value it is called on.
pub(super) struct Chosen<'call> {
    pub(super) location: ItemLocation,
    pub(super) signature: &'call CallableSignature,
    pub(super) on: Option<&'call Ty>,
}

/// semadex: which parameter each argument is for, and its type.
pub(super) type ArgumentTypes = Vec<(usize, Ty)>;

/// A call being resolved: the name it calls (written at `name_node`), its
/// explicit type arguments and the type its value is expected to have.
struct CallSite<'tree, 'call> {
    name_node: Option<SyntaxNode<'tree>>,
    name: Name,
    /// semadex: where a call that fits none is shown without a `name_node`.
    shown: Option<SyntaxNode<'tree>>,
    type_arguments: &'call [Ty],
    expected: Option<&'call Ty>,
}

/// How far resolving a call has got through its levels.
#[derive(Default)]
struct ResolutionProgress {
    /// semadex: the one that was taken, when no other had its shape.
    only: Option<Shaped>,
    /// The declaration of every candidate with the name, of any level.
    seen: Vec<ItemLocation>,
    /// The arguments are typed: by the first level whose shape fits.
    arguments_typed: bool,
    /// The one candidate of a level the arguments' shape fitted, when
    /// their types didn't.
    rejected: Option<(Candidate, Vec<usize>)>,
    /// semadex: every candidate the arguments' shape fitted and their types didn't.
    shaped: Vec<Shaped>,
}

impl Candidate {
    /// A candidate called on nothing: no receiver, no dispatch value.
    fn plain(
        callable: Callable,
        signature: Arc<CallableSignature>,
        substitution: Substitution,
    ) -> Self {
        Candidate {
            callable,
            signature,
            substitution,
            receiver: None,
            dispatch: None,
        }
    }
}

/// A candidate whose parameters the arguments can be matched to: for each
/// argument, the index of its parameter.
struct Shaped {
    candidate: Candidate,
    parameter_of: Vec<usize>,
}

/// Where a call's candidates come from, in the order Kotlin looks.
enum Level {
    /// On a nullable receiver called with a plain `.`: the extensions (of
    /// any level) declared on a nullable receiver. Kotlin calls one of
    /// those before a member, which would need the receiver non-null.
    NullableReceiverExtensions(Ty),
    /// Member functions of a receiver's type.
    Members(Ty),
    /// Constructors of the `inner` classes of a receiver's type
    /// (`outer.Inner()`).
    InnerConstructors(Ty),
    /// Extension functions on a receiver's type declared as members of an
    /// implicit receiver's class (`private fun Map<…>.toList()` in a
    /// class, used inside it).
    MemberExtensions(Ty),
    /// Extension functions on a receiver's type from one of the file's
    /// top-level levels.
    Extensions { receiver: Ty, level: usize },
    /// Constructors of a class.
    Constructors(ItemLocation),
    /// semadex: only those: `: Base(…)`, `this(…)`, an enum's entry.
    Constructing(ItemLocation),
    /// Top-level functions (no receiver) from one of the file's levels.
    TopLevelFunctions(usize),
    /// Java static methods and nested classes' constructors.
    Statics(ItemLocation),
    /// Functions and classes a qualified package name gives.
    Declarations(Vec<ItemLocation>),
    /// semadex: what only the Java class behind a Kotlin one has:
    /// `MutableMap.putIfAbsent`.
    JavaMembers(Ty),
    /// semadex: the static methods of a class and its Java superclasses.
    InheritedStatics(ItemLocation),
}

/// semadex: the first of a simple name's `levels`, up to the members of the
/// implicit receiver that has `depth` others further in.
fn members_down_to(levels: &[Level], depth: usize) -> &[Level] {
    let last = levels
        .iter()
        .enumerate()
        .filter(|(_, level)| matches!(level, Level::Members(_)))
        .nth(depth)
        .map_or(0, |(position, _)| position + 1);
    &levels[..last]
}

/// semadex: the `(` or `{` of the call whose callee (or last callee name) is `callee`.
fn call_sign(callee: SyntaxNode<'_>) -> Option<syntax::TextRange> {
    let mut target = match callee.parent() {
        Some(parent) if parent.kind() == "navigation_suffix" => parent
            .parent()
            .filter(|node| node.kind() == "navigation_expression")?,
        _ => callee,
    };
    while let Some(parent) = target
        .parent()
        .filter(|parent| parent.kind() == "postfix_expression")
    {
        target = parent;
    }
    let suffix =
        syntax::next_named_sibling(target).filter(|sibling| sibling.kind() == "call_suffix")?;
    let sign = named_children(suffix)
        .find_map(|part| match part.kind() {
            "value_arguments" => Some(part),
            "annotated_lambda" => named_children(part)
                .find(|child| child.kind() == "lambda_literal")
                .or(Some(part)),
            _ => None,
        })
        .unwrap_or(suffix);
    let start = sign.start_byte();
    Some(syntax::TextRange::new(start, start + 1))
}

/// The number of top-level levels `top_level_levels` gives.
const TOP_LEVEL_LEVELS: usize = 5;

impl<'db> Inferrer<'db> {
    /// A call expression.
    pub(super) fn call(&mut self, node: SyntaxNode<'_>, expected: Option<&Ty>) -> Ty {
        let mut children = named_children(node);
        let (Some(callee), Some(suffix)) = (children.next(), children.next()) else {
            return Ty::Unknown;
        };
        let callee = super::reassociation::chain_operand(callee).unwrap_or(callee);
        let (mut arguments, type_arguments) = self.arguments_of(suffix);
        match callee.kind() {
            "simple_identifier" => {
                self.simple_call(callee, &mut arguments, &type_arguments, expected)
            }
            "navigation_expression" => {
                self.qualified_call(callee, &mut arguments, &type_arguments, expected)
            }
            _ => {
                let callee_type = self.expression(callee, None);
                self.call_value(callee, None, &callee_type, &mut arguments)
            }
        }
    }

    /// semadex: the function that a value of `ty` is, also by the bound of a
    /// type parameter (`<T : () -> R>`).
    fn as_function(&self, ty: &Ty) -> Option<FunctionType> {
        match ty {
            Ty::Class(class) if self.types.members_named(ty, Name::new("invoke")).is_empty() => {
                self.types.function_supertype(class)
            }
            Ty::Function(function) => Some((**function).clone()),
            Ty::TypeParameter { parameter, .. } => self
                .types
                .type_parameter_bounds(*parameter)
                .iter()
                .find_map(|bound| match bound {
                    Ty::Function(function) => Some((**function).clone()),
                    _ => None,
                }),
            _ => None,
        }
    }

    /// semadex: a value called: a function, or what has an `invoke`. `None`
    /// when it has none.
    fn invoke_value(
        &mut self,
        callee: Option<SyntaxNode<'_>>,
        value: Ty,
        arguments: &mut [Argument<'_>],
    ) -> Option<Ty> {
        if let Some(function) = self.as_function(&value) {
            return Some(self.invoke(Some(function), arguments));
        }
        if value.is_unknown() {
            return Some(self.invoke(None, arguments));
        }
        let levels = self.receiver_levels(&value);
        let name = Name::new("invoke");
        let site = NameSite::Member(value);
        self.called.clear();
        let result = self.resolve(None, name, site, levels, arguments, &[], None);
        // `(` or the lambda after the value.
        if let Some(at) = callee.and_then(call_sign) {
            self.record_implicit_call(at, name, result.is_some());
        }
        if result.is_none() {
            self.invoke(None, arguments);
        }
        result
    }

    /// semadex: calls `value`, which `callee` names as `reference`.
    fn call_value(
        &mut self,
        callee: SyntaxNode<'_>,
        reference: Option<Reference>,
        value: &Ty,
        arguments: &mut [Argument<'_>],
    ) -> Ty {
        let result = self.invoke_value(Some(callee), value.clone(), arguments);
        let is_callable = result.is_some();
        let result = result.unwrap_or(Ty::Unknown);
        if let Some(reference) = reference {
            self.record(callee, reference, result.clone());
        }
        if !is_callable {
            self.check_operator(callee, callee, value, "invoke");
        }
        result
    }

    fn call_local(
        &mut self,
        callee: SyntaxNode<'_>,
        local: LocalId,
        arguments: &mut [Argument<'_>],
    ) -> Ty {
        let local_type = self.local_type(local);
        if let Ty::Function(function) = &local_type {
            let function = (**function).clone();
            let result = self.invoke(Some(function.clone()), arguments);
            self.record(callee, Reference::Local(local), result.clone());
            self.check_invoked(callee, local, &function, arguments);
            return result;
        }
        self.call_value(
            callee,
            Some(Reference::Local(local)),
            &local_type,
            arguments,
        )
    }

    /// `name(…)`: a local function value, or what the scope levels have.
    fn simple_call(
        &mut self,
        callee: SyntaxNode<'_>,
        arguments: &mut [Argument<'_>],
        type_arguments: &[Ty],
        expected: Option<&Ty>,
    ) -> Ty {
        if self.probed(callee) {
            self.capture(None);
        }
        let name = self.name(callee);
        // semadex: a local function value that doesn't take the arguments
        // isn't what is called when a function does (`where { … }` with
        // `where: Builder.() -> Op`).
        let mut local = self.lookup_local(name);
        if let Some(found) = local
            && let Ty::Function(function) = self.local_type(found)
            && match self.local_kind(found) {
                // Its parameters may have defaults.
                LocalKind::Function => function.parameters.len() < arguments.len(),
                _ => function.parameters.len() != arguments.len(),
            }
        {
            let levels = self.simple_levels(name, callee.start_byte());
            if self.any_shape_fits(&levels, name, arguments) {
                local = None;
            }
        }
        // semadex: nor is one of a `(T) -> R` given what is no `T`.
        if let Some(found) = local
            && self.local_kind(found) != LocalKind::Function
            && let Ty::Function(function) = self.local_type(found)
            && function
                .parameters
                .iter()
                .any(|parameter| matches!(parameter, Ty::TypeParameter { .. }))
        {
            let levels = self.simple_levels(name, callee.start_byte());
            if self.any_shape_fits(&levels, name, arguments) {
                self.type_pending(arguments);
                let is_other = |(argument, parameter): (&Argument<'_>, &Ty)| {
                    matches!(
                        (&argument.value, parameter),
                        (
                            ArgumentValue::Typed {
                                ty: Ty::Class(_) | Ty::Function(_),
                                ..
                            },
                            Ty::TypeParameter { .. }
                        )
                    )
                };
                let mut given = arguments.iter().zip(&function.parameters);
                if given.any(is_other) {
                    local = None;
                }
            }
        }
        // semadex: nor is one that can't be called at all (`val index =
        // index(key)`).
        if let Some(found) = local
            && !self.may_be_called(found)
        {
            local = None;
        }
        if let Some(local) = local {
            return self.call_local(callee, local, arguments);
        }
        let levels = self.simple_levels(name, callee.start_byte());
        // A function and a property of function type may share the name
        // (`fun notFound()` next to `val notFound: (InputStream) -> R`):
        // the property is called when no function takes the arguments.
        // semadex: it comes before the functions of the scopes further out.
        let property = self.function_property_in_scope(name);
        let has_property = property.is_some();
        let property = property
            .map(|(location, function, depth)| {
                (location, function, members_down_to(&levels, depth))
            })
            .or_else(|| self.function_property_at_top_level(name, &levels));
        if let Some((location, function, nearer)) = property
            && arguments.iter().all(|argument| argument.name.is_none())
            && let Some(function) = function.taking(arguments.len())
            && !self.any_shape_fits(nearer, name, arguments)
        {
            let result = self.invoke(Some(function), arguments);
            self.record(callee, Reference::Declaration(location), result.clone());
            return result;
        }
        let reported = self.argument_mismatch_count();
        let result = self.resolve(
            Some(callee),
            name,
            NameSite::Scope,
            levels,
            arguments,
            type_arguments,
            expected,
        );
        // semadex: a function that doesn't take the arguments leaves them to
        // the property of its name.
        let is_property = has_property && result.as_ref().is_some_and(Ty::is_unknown);
        if is_property {
            self.retract_mismatches(reported, arguments);
        } else if let Some(result) = result {
            if let Some(resolved) = self.recorded_at(callee)
                && let Reference::Declaration(location) = resolved.reference
            {
                self.check_implicit_receiver_not_null(callee, location);
            }
            return result;
        }
        // A property of function type, called: `handler(event)`.
        let callee_value = self.identifier(callee);
        if let Typed::Value(ty) = &callee_value
            && !ty.is_unknown()
        {
            return self.call_value(callee, None, ty, arguments);
        }
        self.type_remaining(arguments);
        match callee_value {
            // Nothing has the name.
            Typed::Value(Ty::Error) => Ty::Error,
            _ => Ty::Unknown,
        }
    }

    /// semadex: judges what a local function, or a local that holds one, is
    /// given.
    fn check_invoked(
        &mut self,
        callee: SyntaxNode<'_>,
        local: LocalId,
        function: &FunctionType,
        arguments: &[Argument<'_>],
    ) {
        let is_declared = self.local_kind(local) == LocalKind::Function;
        let is_known = is_declared || self.certain_locals.contains(&local);
        let in_order = arguments
            .iter()
            .all(|argument| argument.name.is_none() && !argument.spread);
        if !is_known || !in_order || function.receiver.is_some() || self.in_uncertain_scope() {
            return;
        }
        // One declared may have defaults and a `vararg`, which its type
        // doesn't say.
        if is_declared {
            let range = self.local_range(local);
            let declaration = self
                .parse
                .root()
                .descendant_for_byte_range(range.start as usize, range.end as usize)
                .and_then(|name| name.parent());
            let has_vararg = declaration.is_none_or(|declaration| {
                named_children(declaration)
                    .filter(|part| part.kind() == "function_value_parameters")
                    .any(|parameters| self.text(parameters).contains("vararg"))
            });
            if has_vararg || arguments.iter().any(|argument| argument.trailing) {
                return;
            }
        } else if arguments.len() != function.parameters.len() {
            self.record_argument_mismatch(ArgumentMismatch {
                range: syntax::TextRange::of(callee),
                candidates: Box::new([]),
                reason: super::MismatchReason::NoneFits,
            });
            return;
        }
        for (argument, declared) in arguments.iter().zip(&function.parameters) {
            if let (ArgumentValue::Typed { ty, .. }, Some(written)) =
                (&argument.value, argument.written)
                && !declared.has_type_parameter()
                && !declared.is_unknown()
            {
                self.check_value(super::MismatchSite::Argument, written, ty, declared);
            }
        }
    }

    /// semadex: whether a local is a function, has an `invoke`, or isn't
    /// known.
    fn may_be_called(&mut self, local: LocalId) -> bool {
        let ty = self.local_type(local);
        if self.as_function(&ty).is_some() || ty.is_unknown() {
            return true;
        }
        let invoke = Name::new("invoke");
        self.receiver_levels(&ty)
            .iter()
            .any(|level| !self.level_candidates(level, invoke).is_empty())
    }

    /// The innermost implicit receiver's property `name`, when its type is
    /// a function type, and how many receivers are further in.
    fn function_property_in_scope(
        &mut self,
        name: Name,
    ) -> Option<(ItemLocation, FunctionType, usize)> {
        let receivers: Vec<Ty> = (0..self.receivers.len())
            .rev()
            .map(|index| self.receiver_type(index))
            .collect();
        for (depth, receiver) in receivers.into_iter().enumerate() {
            if let Some((location, ty)) = self.property_of(&receiver, name) {
                return match ty {
                    Ty::Function(function) => Some((location, *function, depth)),
                    _ => None,
                };
            }
        }
        None
    }

    /// semadex: the top-level property `name`, when its type is a function
    /// type, and those of `levels` that come before calling it (`val run =
    /// { n: Int -> n }` hides Kotlin's `run`).
    fn function_property_at_top_level<'levels>(
        &mut self,
        name: Name,
        levels: &'levels [Level],
    ) -> Option<(ItemLocation, FunctionType, &'levels [Level])> {
        let declared = self.top_level(name);
        let is_property = |location: &&ItemLocation| {
            matches!(self.item_kind(**location), ItemKind::Property { .. })
        };
        let (own, location) = declared
            .iter()
            .enumerate()
            .find_map(|(level, found)| Some((level, *found.iter().find(is_property)?)))?;
        let Ty::Function(function) = self.types.property_type(location) else {
            return None;
        };
        let end = levels
            .iter()
            .position(|level| matches!(level, Level::TopLevelFunctions(level) if *level == own))?;
        Some((location, *function, &levels[..=end]))
    }

    /// Whether any function `levels` give for `name` takes the arguments'
    /// shape (count, names).
    fn any_shape_fits(&mut self, levels: &[Level], name: Name, arguments: &[Argument<'_>]) -> bool {
        levels.iter().any(|level| {
            self.level_candidates(level, name)
                .iter()
                .any(|candidate| match_arguments(&candidate.signature, arguments).is_some())
        })
    }

    /// `receiver.name(…)` and `receiver?.name(…)`.
    fn qualified_call(
        &mut self,
        callee: SyntaxNode<'_>,
        arguments: &mut [Argument<'_>],
        type_arguments: &[Ty],
        expected: Option<&Ty>,
    ) -> Ty {
        let mut parts = named_children(callee);
        let (Some(receiver_node), Some(suffix)) = (parts.next(), parts.next()) else {
            self.type_remaining(arguments);
            return Ty::Unknown;
        };
        let name_node = named_children(suffix).find(|child| child.kind() == "simple_identifier");
        let member = name_node.map(|name| self.name(name));
        // semadex: `this.name(…)` of a class in a body.
        if let (Some(name_node), Some(member)) = (name_node, member)
            && let Some(local) = self.local_member_of(receiver_node, member)
        {
            self.expression(receiver_node, None);
            return self.call_local(name_node, local, arguments);
        }
        let mut receiver = self.member_receiver(receiver_node, member);
        // semadex: what a class in a body inherits is called as what has it, but an
        // extension gets the class itself.
        let mut is_inherited = false;
        if let (Some(member), true) = (member, self.is_of_local_class(receiver_node))
            && let Typed::Value(Ty::Class(_)) = &receiver
        {
            let levels = self.qualified_levels(&receiver, false, member);
            let members = levels.unwrap_or_default().into_iter();
            let members: Vec<Level> = members
                .filter(|level| matches!(level, Level::Members(_)))
                .collect();
            is_inherited = self.any_shape_fits(&members, member, arguments);
            if !is_inherited {
                receiver = Typed::Value(Ty::Unknown);
            }
        }
        if is_inherited {
            self.enter_uncertain_scope();
        }
        let safe = has_token(suffix, "?.");
        // `x?.let { … x … }`: past the receiver, the call runs only when
        // `x` isn't null.
        // `x?.f(…)`: two ways on — `x` was null, or the call ran with it not.
        let safely_called = safe.then(|| self.not_null_chain(receiver_node));
        let null_way = safely_called.as_ref().map(|_| self.flow.clone());
        if let Some(not_null) = &safely_called {
            self.narrow(not_null);
        }
        let is_certain = matches!(receiver, Typed::Value(_)) && self.examinable(receiver_node);
        let outer = std::mem::replace(&mut self.certain_receiver, is_certain);
        let ty = self.qualified_call_on(
            receiver_node,
            suffix,
            receiver,
            name_node,
            arguments,
            type_arguments,
            expected,
        );
        self.certain_receiver = outer;
        if is_inherited {
            self.leave_uncertain_scope();
        }
        if let Some(null_way) = null_way {
            let call_way = std::mem::take(&mut self.flow);
            self.flow = self.merge(vec![null_way, call_way]);
        }
        ty
    }

    /// Where a member called on `receiver` is looked for: its members and
    /// the extensions it can use (`x?.f()`: on `x` not null), a class's
    /// statics, a package's declarations. `None` when the receiver's type
    /// isn't known.
    fn qualified_levels(&mut self, receiver: &Typed, safe: bool, name: Name) -> Option<Vec<Level>> {
        match receiver {
            Typed::Value(Ty::Unknown | Ty::Error) => None,
            Typed::Value(receiver_type) => {
                let mut levels = Vec::new();
                if !safe && receiver_type.nullability() == Nullability::Nullable {
                    levels.push(Level::NullableReceiverExtensions(receiver_type.clone()));
                }
                let called_on = if safe {
                    receiver_type.clone().without_question_mark()
                } else {
                    receiver_type.clone()
                };
                levels.extend(self.receiver_levels(&called_on));
                Some(levels)
            }
            Typed::Class(class) => Some(self.static_levels(*class)),
            Typed::Package(package) => {
                let found = hir_def::def_map::visible_top_level(self.db, self.file, package, name);
                Some(vec![Level::Declarations(found)])
            }
        }
    }

    /// A member property of `receiver` named `name` whose value is a
    /// function: what calling it would invoke.
    fn invocable_property(
        &mut self,
        receiver: &Typed,
        name: Name,
    ) -> Option<(ItemLocation, Box<FunctionType>)> {
        let receiver_type = &self.value_of(receiver.clone());
        match self.property_of(receiver_type, name) {
            Some((location, Ty::Function(function))) => Some((location, function)),
            _ => None,
        }
    }

    /// A member call no function resolved: a property of function type
    /// invoked, a local or a receiver's extension property of function type
    /// — else the name is recorded unresolved (on a known receiver).
    fn member_call_fallback(
        &mut self,
        name_node: SyntaxNode<'_>,
        receiver: &Typed,
        name: Name,
        arguments: &mut [Argument<'_>],
    ) -> Ty {
        if let Some((location, function)) = self.invocable_property(receiver, name) {
            let result = self.invoke(Some(*function), arguments);
            self.record(name_node, Reference::Declaration(location), result.clone());
            return result;
        }
        // semadex: a property with an `invoke`: `theme.danger(text)`.
        let receiver_type = self.value_of(receiver.clone());
        if let Some((location, ty)) = self.property_of(&receiver_type, name) {
            let reference = Reference::Declaration(location);
            return self.call_value(name_node, Some(reference), &ty, arguments);
        }
        if let Some((local, function)) = self.local_extension(receiver, false, name) {
            let result = self.invoke(Some(function), arguments);
            self.record(name_node, Reference::Local(local), result.clone());
            return result;
        }
        if let Some((location, function)) = self.receiver_property_extension(receiver, name) {
            let result = self.invoke(Some(function), arguments);
            self.record(name_node, Reference::Declaration(location), result.clone());
            return result;
        }
        self.type_remaining(arguments);
        // A function value's members (`invoke`) aren't modelled.
        if matches!(receiver, Typed::Value(Ty::Function(_))) {
            return Ty::Unknown;
        }
        self.record_unresolved(name_node, name_site(receiver))
    }

    /// `receiver.name(arguments)` once `receiver` is inferred.
    #[allow(clippy::too_many_arguments)]
    fn qualified_call_on(
        &mut self,
        receiver_node: SyntaxNode<'_>,
        suffix: SyntaxNode<'_>,
        receiver: Typed,
        name_node: Option<SyntaxNode<'_>>,
        arguments: &mut [Argument<'_>],
        type_arguments: &[Ty],
        expected: Option<&Ty>,
    ) -> Ty {
        let safe = has_token(suffix, "?.");
        self.check_safe_call(receiver_node, &receiver, suffix);
        let Some(name_node) = name_node else {
            self.type_remaining(arguments);
            return Ty::Unknown;
        };
        if self.probed(name_node) {
            self.capture(Some(&receiver));
        }
        let name = self.name(name_node);
        // `block.invoke(…)` / `block?.invoke(…)` calls the function value.
        if let Typed::Value(value) = &receiver
            && name.as_str() == "invoke"
            && let Some(function) = self.as_function(value)
        {
            // semadex: `block.invoke()` of a `(() -> Unit)?`.
            if !safe
                && matches!(value, Ty::Function(_))
                && value.nullability() == Nullability::Nullable
                && !self.has_nullable_extension(value, "invoke")
            {
                self.record_unsafe_receiver(receiver_node, value, name_node, true);
            }
            let result = self.invoke(Some(function), arguments);
            return if safe { result.nullable() } else { result };
        }
        let Some(levels) = self.qualified_levels(&receiver, safe, name) else {
            self.type_remaining(arguments);
            return Ty::Unknown;
        };
        // semadex: a local comes before what is declared outside:
        // `text.transform()` of a parameter `transform: String.() -> String`.
        if let Some((local, function)) = self.local_extension(&receiver, safe, name)
            && function.parameters.len() == arguments.len()
            && !self.any_shape_fits(members_down_to(&levels, 0), name, arguments)
        {
            let result = self.invoke(Some(function), arguments);
            self.record(name_node, Reference::Local(local), result.clone());
            return if safe { result.nullable() } else { result };
        }
        // A member property of function type is called before an extension
        // function of the name (`builder.test(scope, client)` for `var
        // test: suspend Scope.(Client) -> Unit`, its receiver the first
        // argument) — when no function takes the arguments.
        let invocable_property = self.invocable_property(&receiver, name);
        if let Some((location, function)) = &invocable_property
            && function.parameters.len() + usize::from(function.receiver.is_some())
                == arguments.len()
            && !self.any_shape_fits(&levels, name, arguments)
        {
            let (location, function) = (*location, function.clone());
            let result = self.invoke(Some(*function), arguments);
            self.record(name_node, Reference::Declaration(location), result.clone());
            return if safe { result.nullable() } else { result };
        }
        // A function of the name was taken over a property of function type
        // by the arguments' shape; Kotlin also weighs their types and may
        // invoke the property (`config.transform(node)` for `var transform:
        // (Node) -> String` beside `fun transform(block)`).
        let property_may_be_invoked = invocable_property.is_some();
        let site = name_site(&receiver);
        let reported = self.argument_mismatch_count();
        let result = self.resolve(
            Some(name_node),
            name,
            site,
            levels,
            arguments,
            type_arguments,
            expected,
        );
        if property_may_be_invoked {
            self.mark_call_certainty(Some(name_node), false);
            self.retract_mismatches(reported, arguments);
        }
        if !safe
            && let Typed::Value(receiver_type) = &receiver
            && let Some(resolved) = self.recorded_at(name_node)
            && let Reference::Declaration(location) = resolved.reference
        {
            self.check_receiver_not_null(receiver_node, receiver_type, name_node, location);
        }
        let result = match result {
            // semadex: an array's `clone` gives an array.
            Some(_) if name.as_str() == "clone" && self.is_array(&receiver) => {
                self.value_of(receiver.clone()).non_null()
            }
            Some(result) => result,
            None => {
                let called_on = match &receiver {
                    Typed::Value(ty) if safe => Typed::Value(ty.clone().without_question_mark()),
                    other => other.clone(),
                };
                self.member_call_fallback(name_node, &called_on, name, arguments)
            }
        };
        if safe { result.nullable() } else { result }
    }

    fn is_array(&self, receiver: &Typed) -> bool {
        let Typed::Value(Ty::Class(class)) = receiver else {
            return false;
        };
        let tree = hir_def::item_tree(self.db, class.class.container);
        tree.item(class.class.item).name.as_str().ends_with("Array")
            && tree.package.to_string() == "kotlin"
    }

    /// `left name right`.
    pub(super) fn infix_call(
        &mut self,
        receiver: Ty,
        function: SyntaxNode<'_>,
        right: SyntaxNode<'_>,
        right_type: Option<Ty>,
    ) -> Ty {
        let name = self.name(function);
        let mut arguments = vec![Argument {
            name: None,
            label: None,
            value: match right_type {
                Some(ty) => ArgumentValue::Typed {
                    ty,
                    integer_literal: false,
                },
                None => ArgumentValue::Pending(right),
            },
            spread: false,
            trailing: false,
            written: Some(right),
            operator: None,
        }];
        if receiver.is_unknown() {
            self.type_remaining(&mut arguments);
            return Ty::Unknown;
        }
        let levels = self.receiver_levels(&receiver);
        let site = NameSite::Member(receiver.clone());
        match self.resolve(
            Some(function),
            name,
            site,
            levels,
            &mut arguments,
            &[],
            None,
        ) {
            Some(result) => result,
            // semadex: also a local function: `infix fun Int.over(…)`.
            None => {
                let receiver = Typed::Value(receiver);
                self.member_call_fallback(function, &receiver, name, &mut arguments)
            }
        }
    }

    /// The result of the operator function `name` of a value of type
    /// `receiver` given arguments of `argument_types` (`plus`, `get`,
    /// `iterator`, `componentN`, `getValue`), if one fits.
    pub(super) fn operator_result(
        &mut self,
        receiver: &Ty,
        name: &str,
        argument_types: Vec<Ty>,
    ) -> Option<Ty> {
        if receiver.is_unknown() {
            return None;
        }
        let name = Name::new(name);
        let mut arguments: Vec<Argument<'_>> =
            argument_types.into_iter().map(Argument::typed).collect();
        let levels = self.receiver_levels(receiver);
        let site = NameSite::Member(receiver.clone());
        let result = self.resolve(None, name, site, levels, &mut arguments, &[], None);
        result.or_else(|| self.data_class_component(receiver, name))
    }

    /// semadex: whether a value of `receiver`, which may be null, can be
    /// called `name` on as it is.
    pub(super) fn has_nullable_extension(&mut self, receiver: &Ty, name: &str) -> bool {
        let level = Level::NullableReceiverExtensions(receiver.clone());
        !self.level_candidates(&level, Name::new(name)).is_empty()
    }

    /// semadex: `left + right`: judges the right side against what the
    /// operator takes.
    pub(super) fn binary_operator_result<'tree>(
        &mut self,
        operation: SyntaxNode<'tree>,
        left: &Ty,
        function: &str,
        right: SyntaxNode<'tree>,
        right_type: Ty,
    ) -> Option<Ty> {
        if left.is_unknown() {
            return None;
        }
        let name = Name::new(function);
        self.called.clear();
        let mut argument = Argument::typed(right_type);
        argument.written = Some(right);
        argument.operator = Some(operation);
        let levels = self.receiver_levels(left);
        let site = NameSite::Member(left.clone());
        let result = self.resolve(None, name, site, levels, &mut [argument], &[], None);
        if let Some(sign) = super::reassociation::operator_sign(operation) {
            self.record_implicit_call(syntax::TextRange::of(sign), name, result.is_some());
        }
        result
    }

    /// `componentN()` of a workspace data class: its N-th constructor
    /// property.
    fn data_class_component(&mut self, receiver: &Ty, name: Name) -> Option<Ty> {
        let index: usize = name.as_str().strip_prefix("component")?.parse().ok()?;
        let class_type = receiver.class()?;
        let tree = hir_def::item_tree(self.db, class_type.class.container);
        let class = tree.item(class_type.class.item);
        if !class.modifiers.contains(Modifiers::DATA) {
            return None;
        }
        let Signature::Class {
            primary_constructor: Some(parameters),
            ..
        } = &class.signature
        else {
            return None;
        };
        let parameter = parameters.get(index.checked_sub(1)?)?;
        let scope = TypeScope::of_declaration(self.db, self.file, class_type.class);
        let ty = lower_type(self.db, scope, parameter.type_ref.as_ref()?);
        let property = self.constructor_property(class_type.class, parameter.name);
        self.called = property.into_iter().collect();
        Some(ty.substitute(&class_substitution(class_type)))
    }

    // --- candidates -------------------------------------------------------

    /// The levels of an unqualified call: each implicit receiver's members,
    /// member extensions another implicit receiver's class declares for it
    /// (`with(template) { apply() }` for `fun Outer.apply()` in
    /// `Template`), and extensions, innermost first; constructors of the
    /// class the name means; top-level functions.
    fn simple_levels(&mut self, name: Name, offset: usize) -> Vec<Level> {
        let mut levels = Vec::new();
        let mut out_of_reach = Vec::new();
        for index in (0..self.receivers.len()).rev() {
            let receiver = self.receiver_type(index);
            // semadex: the instance around a class that isn't `inner`.
            if self.is_out_of_reach(index) {
                if let Some(class) = receiver.class() {
                    levels.push(Level::InheritedStatics(class.class));
                }
                out_of_reach.push(Level::Members(receiver));
                continue;
            }
            levels.push(Level::Members(receiver.clone()));
            // semadex: an object made in place has them by what it extends.
            levels.push(Level::InnerConstructors(receiver.clone()));
            if let Some(class) = receiver.class() {
                levels.push(Level::InheritedStatics(class.class));
            }
            levels.push(Level::MemberExtensions(receiver.clone()));
            for level in 0..TOP_LEVEL_LEVELS {
                levels.push(Level::Extensions {
                    receiver: receiver.clone(),
                    level,
                });
            }
        }
        // semadex: before what is imported (`: Base(getDefault())`).
        for class in self.static_scopes.iter().rev() {
            levels.push(Level::InheritedStatics(*class));
        }
        match self.resolve_type_path_at(&Path::new([name]), offset) {
            // semadex: among the functions imported or declared beside it.
            Resolution::Declaration(class)
                if self.top_level(name).iter().any(|declarations| {
                    declarations.contains(&class)
                        && declarations
                            .iter()
                            .any(|other| self.item_kind(*other) == ItemKind::Function)
                }) => {}
            Resolution::Declaration(class) => levels.push(Level::Constructors(class)),
            Resolution::Ambiguous(classes) => {
                for class in classes {
                    levels.push(Level::Constructors(class));
                }
            }
            _ => {}
        }
        for level in 0..TOP_LEVEL_LEVELS {
            levels.push(Level::TopLevelFunctions(level));
        }
        for index in (0..self.receivers.len()).rev() {
            levels.push(Level::JavaMembers(self.receiver_type(index)));
        }
        levels.extend(out_of_reach);
        levels
    }

    fn receiver_levels(&self, receiver: &Ty) -> Vec<Level> {
        let mut levels = vec![
            Level::Members(receiver.clone()),
            Level::InnerConstructors(receiver.clone()),
            Level::MemberExtensions(receiver.clone()),
        ];
        for level in 0..TOP_LEVEL_LEVELS {
            levels.push(Level::Extensions {
                receiver: receiver.clone(),
                level,
            });
        }
        levels.push(Level::JavaMembers(receiver.clone()));
        levels
    }

    /// A local extension function `fun T.name(…)` declared in the body,
    /// called on a value: its type, the receiver taken.
    /// An implicit receiver's property of extension function type the
    /// explicit receiver can be called with: `origin.content()` for
    /// `val content: HttpResponse.() -> ByteReadChannel` of the class.
    fn receiver_property_extension(
        &mut self,
        receiver: &Typed,
        name: Name,
    ) -> Option<(ItemLocation, FunctionType)> {
        let receiver_type = &self.value_of(receiver.clone());
        let (location, function, _) = self.function_property_in_scope(name)?;
        let declared_receiver = function.receiver.as_ref()?;
        let receiver_fits = self.types.fits(receiver_type, declared_receiver) != Fit::No;
        receiver_fits.then_some((location, function))
    }

    fn local_extension(
        &self,
        receiver: &Typed,
        safe: bool,
        name: Name,
    ) -> Option<(LocalId, FunctionType)> {
        let mut receiver_type = self.value_of(receiver.clone());
        if safe {
            receiver_type = receiver_type.without_question_mark();
        }
        let local = self.lookup_local(name)?;
        let Ty::Function(function) = self.local_type(local) else {
            return None;
        };
        let declared_receiver = function.receiver.as_ref()?;
        let receiver_fits = self.types.fits(&receiver_type, declared_receiver) != Fit::No;
        receiver_fits.then_some((local, *function))
    }

    /// `Class.name(…)`: statics and nested classes, then the companion's
    /// (or the object's own) members and extensions.
    fn static_levels(&self, class: ItemLocation) -> Vec<Level> {
        let mut levels = vec![Level::Statics(class)];
        if let Some(instance) = self.types.object_instance(class) {
            levels.extend(self.receiver_levels(&Ty::Class(instance)));
        }
        levels
    }

    fn level_candidates(&mut self, level: &Level, name: Name) -> Vec<Candidate> {
        match level {
            Level::Members(receiver) => self.member_candidates(receiver, name),
            Level::MemberExtensions(receiver) => self.member_extension_candidates(receiver, name),
            Level::Extensions { receiver, level } => {
                let levels = self.top_level(name);
                let Some(declarations) = levels.get(*level) else {
                    return Vec::new();
                };
                let candidates: Vec<Candidate> = declarations
                    .iter()
                    .filter_map(|location| self.extension_candidate(*location, receiver))
                    .collect();
                // semadex: `fun Box<Boolean>.convert()` isn't for a
                // `Box<String>` when another one is.
                let is_for_others: Vec<bool> = candidates
                    .iter()
                    .map(|candidate| self.is_for_other_arguments(candidate, receiver))
                    .collect();
                if !is_for_others.contains(&true) || !is_for_others.contains(&false) {
                    return candidates;
                }
                candidates
                    .into_iter()
                    .zip(is_for_others)
                    .filter_map(|(candidate, is_for_others)| (!is_for_others).then_some(candidate))
                    .collect()
            }
            Level::NullableReceiverExtensions(receiver) => {
                self.nullable_receiver_extension_candidates(receiver, name)
            }
            Level::InnerConstructors(receiver) => self
                .types
                .inner_classes_named(receiver, name)
                .into_iter()
                .flat_map(|class| self.constructor_candidates(class))
                .collect(),
            Level::Constructing(class) => self.constructor_candidates(*class),
            Level::Constructors(class) => self.constructor_level_candidates(*class),
            Level::TopLevelFunctions(level) => {
                let levels = self.top_level(name);
                let Some(declarations) = levels.get(*level) else {
                    return Vec::new();
                };
                let declarations = declarations.clone();
                self.plain_candidates(&declarations)
            }
            Level::Statics(class) => {
                let statics = self.types.static_members_named(*class, name);
                let mut candidates = self.plain_candidates(&statics);
                // `valueOf` and `values` of an enum.
                candidates.extend(self.generated_candidates(
                    *class,
                    name,
                    &Substitution::default(),
                ));
                candidates
            }
            Level::Declarations(declarations) => {
                let declarations = declarations.clone();
                self.plain_candidates(&declarations)
            }
            Level::InheritedStatics(class) => {
                let mut statics = self.types.static_members_named(*class, name);
                statics.retain(|found| self.item_kind(*found) == ItemKind::Function);
                self.plain_candidates(&statics)
            }
            Level::JavaMembers(receiver) => {
                let views = self.types.java_views(receiver);
                // Kotlin's collections hide it.
                if name.as_str() == "toArray" {
                    return Vec::new();
                }
                for view in views {
                    let mut found = self.member_candidates(&view, name);
                    // `java.util.Set.add` is what `MutableSet.add` says it is,
                    // and a `List` has none.
                    found.retain(|candidate| {
                        let taken = candidate.signature.parameters.len();
                        !self.types.is_declared_by_kotlin(&view, name, taken)
                    });
                    if !found.is_empty() {
                        return found;
                    }
                }
                Vec::new()
            }
        }
    }

    /// The member functions of `receiver`'s type named `name` — else the
    /// ones the compiler generates for its class (a data class's `copy`).
    fn member_candidates(&mut self, receiver: &Ty, name: Name) -> Vec<Candidate> {
        let members = self.types.members_named(receiver, name);
        let candidates: Vec<Candidate> = members
            .into_iter()
            .filter(|member| self.item_kind(member.location) == ItemKind::Function)
            .filter_map(|member| self.member_candidate(member, receiver))
            .collect();
        if !candidates.is_empty() {
            return candidates;
        }
        let Some(class_type) = receiver.class() else {
            return candidates;
        };
        let substitution = crate::members::class_substitution(class_type);
        self.generated_candidates(class_type.class, name, &substitution)
    }

    /// The functions the compiler generates for `class` named `name`
    /// (`copy`, `valueOf`, `values`), with the class's type parameters
    /// bound by `substitution`.
    fn generated_candidates(
        &self,
        class: ItemLocation,
        name: Name,
        substitution: &Substitution,
    ) -> Vec<Candidate> {
        self.types
            .generated_functions(class, name)
            .into_iter()
            .filter_map(|callable| {
                let signature = self.types.signature(callable)?;
                Some(Candidate::plain(callable, signature, substitution.clone()))
            })
            .collect()
    }

    /// Extensions declared as members of an implicit receiver's class
    /// (`with(scope) { value.extension() }`), innermost receiver first,
    /// whose declared receiver `receiver` may fit.
    fn member_extension_candidates(&mut self, receiver: &Ty, name: Name) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        for index in (0..self.receivers.len()).rev() {
            let dispatch = self.receiver_type(index);
            for member in self.types.members_named(&dispatch, name) {
                if self.item_kind(member.location) != ItemKind::Function {
                    continue;
                }
                let callable = Callable::Function(member.location);
                let Some(signature) = self.types.signature(callable) else {
                    continue;
                };
                let Some(declared) = &signature.receiver else {
                    continue;
                };
                let declared = declared.substitute(&member.substitution);
                if self.types.fits(&receiver.clone().non_null(), &declared) == Fit::No {
                    continue;
                }
                candidates.push(Candidate {
                    receiver: Some(receiver.clone()),
                    ..Candidate::plain(callable, signature.clone(), member.substitution)
                });
            }
        }
        candidates
    }

    /// The extensions of every level whose declared receiver is nullable:
    /// what a nullable receiver may call without `?.`.
    fn nullable_receiver_extension_candidates(
        &mut self,
        receiver: &Ty,
        name: Name,
    ) -> Vec<Candidate> {
        let mut found = self.member_extension_candidates(receiver, name);
        for level in 0..TOP_LEVEL_LEVELS {
            let extensions = Level::Extensions {
                receiver: receiver.clone(),
                level,
            };
            found.extend(self.level_candidates(&extensions, name));
        }
        found.retain(|candidate| {
            candidate
                .signature
                .receiver
                .as_ref()
                .is_some_and(|declared| declared.nullability() == Nullability::Nullable)
        });
        found
    }

    /// What naming a class calls: its constructors, its SAM constructor (a
    /// fun interface's), and its companion's `invoke` operators.
    fn constructor_level_candidates(&mut self, class: ItemLocation) -> Vec<Candidate> {
        let mut candidates = self.constructor_candidates(class);
        if let Some(sam_constructor) = self.types.sam_constructor(class)
            && let Some(signature) = self.types.signature(sam_constructor)
        {
            candidates.push(Candidate::plain(
                sam_constructor,
                signature,
                Substitution::default(),
            ));
        }
        candidates.extend(self.invoke_candidates(class));
        candidates
    }

    /// Functions without a receiver, and constructors of the classes among
    /// `declarations`.
    fn plain_candidates(&mut self, declarations: &[ItemLocation]) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        for location in declarations {
            match self.item_kind(*location) {
                ItemKind::Function => {
                    let Some(signature) = self.types.signature(Callable::Function(*location))
                    else {
                        continue;
                    };
                    if signature.receiver.is_some() {
                        continue;
                    }
                    candidates.push(Candidate {
                        callable: Callable::Function(*location),
                        signature,
                        substitution: self.imported_substitution(*location),
                        receiver: None,
                        dispatch: None,
                    });
                }
                kind if kind.is_classifier() => {
                    candidates.extend(self.constructor_level_candidates(*location))
                }
                _ => {}
            }
        }
        candidates
    }

    fn member_candidate(&self, member: Member, receiver: &Ty) -> Option<Candidate> {
        let mut signature = self.types.signature(Callable::Function(member.location))?;
        if signature.receiver.is_some() {
            // A member extension needs both receivers; not modelled.
            return None;
        }
        // An override takes its default values from what it overrides.
        let inherited = self.types.inherited_defaults(receiver, member.location);
        if inherited.iter().any(|has_default| *has_default) {
            let mut with_defaults = (*signature).clone();
            for (parameter, inherited) in with_defaults.parameters.iter_mut().zip(inherited) {
                parameter.has_default |= inherited;
            }
            signature = Arc::new(with_defaults);
        }
        Some(Candidate {
            callable: Callable::Function(member.location),
            signature,
            substitution: member.substitution,
            receiver: None,
            dispatch: Some(receiver.clone()),
        })
    }

    /// semadex: whether an extension's receiver is `receiver`'s class with
    /// type arguments that can't be `receiver`'s.
    fn is_for_other_arguments(&self, candidate: &Candidate, receiver: &Ty) -> bool {
        let Some(Ty::Class(declared)) = &candidate.signature.receiver else {
            return false;
        };
        let Some(given) = self.types.as_supertype(receiver, declared.class) else {
            return false;
        };
        given
            .arguments
            .iter()
            .zip(declared.arguments.iter())
            .any(|(given, declared)| match (given, declared) {
                (Ty::Class(_), Ty::Class(_)) => {
                    self.types.fits(given, declared) == Fit::No
                        && self.types.fits(declared, given) == Fit::No
                }
                // `Option<T>` in a function of `T` isn't an `Option<Boolean>`.
                (Ty::TypeParameter { parameter, .. }, Ty::Class(class)) => {
                    let bounds = self.types.type_parameter_bounds(*parameter);
                    !self.types.is_any(class)
                        && bounds
                            .iter()
                            .all(|bound| self.types.fits(bound, declared) == Fit::No)
                }
                _ => false,
            })
    }

    /// semadex: whether an extension declared on `declared` is one of
    /// `receiver`. A class with a supertype that isn't found may be a
    /// `declared` through it, but then it as well may have a member of the
    /// extension's name: nothing is said.
    pub(super) fn may_extend(&self, receiver: &Ty, declared: &Ty) -> bool {
        match self.types.fits(receiver, declared) {
            Fit::No => false,
            Fit::Yes => true,
            Fit::Unknown => match (receiver, declared) {
                (Ty::Class(receiver), Ty::Class(declared)) => {
                    self.types.unaliased(receiver.class) == self.types.unaliased(declared.class)
                        || self.types.hierarchy_complete(receiver.class)
                }
                // Only a function type has a function's extensions: no
                // `fun interface` is made of a receiver.
                (Ty::Function(_), Ty::Class(declared)) => self.types.may_be_function_type(declared),
                // A type parameter has the extensions of its bounds.
                (Ty::TypeParameter { parameter, .. }, Ty::Class(_)) => {
                    let bounds = self.types.type_parameter_bounds(*parameter);
                    bounds.iter().any(|bound| match bound {
                        Ty::Class(_) | Ty::Function(_) | Ty::TypeParameter { .. } => {
                            bound != receiver && self.may_extend(bound, declared)
                        }
                        _ => true,
                    })
                }
                // `C.first()` with `C : Map<K, V>` isn't a list's.
                (Ty::Class(_), Ty::TypeParameter { parameter, .. }) => {
                    let value = receiver.clone().non_null();
                    let bounds = self.types.type_parameter_bounds(*parameter);
                    bounds.iter().all(|bound| match bound {
                        Ty::Class(_) => self.may_extend(&value, bound),
                        _ => true,
                    })
                }
                _ => true,
            },
        }
    }

    fn extension_candidate(&self, location: ItemLocation, receiver: &Ty) -> Option<Candidate> {
        if self.item_kind(location) != ItemKind::Function {
            return None;
        }
        let signature = self.types.signature(Callable::Function(location))?;
        let declared = signature.receiver.as_ref()?;
        // An extension on a type parameter (`T.let`, `A.to`) takes the
        // receiver as it is: `T` is `X?` for an `X?`.
        let declared_takes_nullable = declared.nullability() == crate::Nullability::Nullable
            || matches!(declared, Ty::TypeParameter { .. });
        let value = if declared_takes_nullable {
            receiver.clone()
        } else {
            receiver.clone().without_question_mark()
        };
        if !self.may_extend(&value, declared) {
            return None;
        }
        let candidate = Candidate {
            callable: Callable::Function(location),
            signature,
            substitution: self.imported_substitution(location),
            receiver: Some(value),
            dispatch: None,
        };
        // semadex: `Range<Instant>.random()` isn't an `IntRange`'s.
        (!self.is_for_other_arguments(&candidate, receiver)).then_some(candidate)
    }

    /// semadex: a function imported from an object may be of a generic class
    /// that the object extends: nothing says what its type parameters are.
    fn imported_substitution(&self, function: ItemLocation) -> Substitution {
        let tree = hir_def::item_tree(self.db, function.container);
        let Some(class) = tree.item(function.item).parent else {
            return Substitution::default();
        };
        let mut class = self.types.self_type(ItemLocation {
            container: function.container,
            item: class,
        });
        for argument in &mut class.arguments {
            *argument = Ty::Unknown;
        }
        crate::members::class_substitution(&class)
    }

    /// `Name(…)` of an object, or of a class with a companion, that has an
    /// `operator fun invoke` — a member, or an extension on it in scope
    /// (`operator fun SavedStateHandle.Companion.invoke(route)`): calls that.
    fn invoke_candidates(&mut self, class: ItemLocation) -> Vec<Candidate> {
        let Some(instance) = self.types.object_instance(class) else {
            return Vec::new();
        };
        let instance = Ty::Class(instance);
        let invoke = Name::new("invoke");
        let mut candidates: Vec<Candidate> = self
            .types
            .members_named(&instance, invoke)
            .into_iter()
            .filter(|member| self.item_kind(member.location) == ItemKind::Function)
            .filter_map(|member| self.member_candidate(member, &instance))
            .collect();
        for level in 0..TOP_LEVEL_LEVELS {
            let extensions = Level::Extensions {
                receiver: instance.clone(),
                level,
            };
            candidates.extend(self.level_candidates(&extensions, invoke));
        }
        candidates
    }

    /// The constructors of `class` (a type alias's class's, through the
    /// alias).
    fn constructor_candidates(&self, class: ItemLocation) -> Vec<Candidate> {
        let class = self.types.unaliased(class);
        self.types
            .constructors(class)
            .into_iter()
            .filter_map(|callable| {
                Some(Candidate {
                    callable,
                    signature: self.types.signature(callable)?,
                    substitution: Substitution::default(),
                    receiver: None,
                    dispatch: None,
                })
            })
            .collect()
    }

    // --- resolution -------------------------------------------------------

    /// Resolves a call among the candidates `levels` give: the first level
    /// with a candidate that fits wins. Records what `name_node` means and
    /// returns the call's type; `None` when nothing has the name (the
    /// arguments are then left untyped).
    #[allow(clippy::too_many_arguments)]
    fn resolve(
        &mut self,
        name_node: Option<SyntaxNode<'_>>,
        name: Name,
        site: NameSite,
        levels: Vec<Level>,
        arguments: &mut [Argument<'_>],
        type_arguments: &[Ty],
        expected: Option<&Ty>,
    ) -> Option<Ty> {
        let call = CallSite {
            name_node,
            name,
            shown: None,
            type_arguments,
            expected,
        };
        self.resolve_site(&call, site, levels, arguments)
    }

    /// semadex: judges what a constructor is given that isn't called like a
    /// function: a superclass's, `this(…)`, `super(…)`, an enum entry's.
    pub(super) fn construct(
        &mut self,
        name_node: SyntaxNode<'_>,
        class: ItemLocation,
        type_arguments: &[Ty],
        given: SyntaxNode<'_>,
    ) {
        let (mut arguments, _) = self.arguments_of(given);
        let name = hir_def::item_tree(self.db, class.container)
            .item(class.item)
            .name;
        let known = type_arguments.iter().all(|given| !given.is_unknown());
        let call = CallSite {
            name_node: None,
            name,
            shown: (known && !self.is_multiplatform(class)).then_some(name_node),
            type_arguments: if known { type_arguments } else { &[] },
            expected: None,
        };
        let levels = vec![Level::Constructing(class)];
        self.called.clear();
        let result = self.resolve_site(&call, NameSite::Constructor, levels, &mut arguments);
        let keyword = ["this", "super"]
            .into_iter()
            .find_map(|word| syntax::token(name_node, word));
        let at = syntax::TextRange::of(keyword.unwrap_or(name_node));
        self.record_implicit_call(at, Name::new("constructor"), result.is_some());
        if result.is_none() {
            self.type_remaining(&mut arguments);
        }
    }

    fn resolve_site(
        &mut self,
        call: &CallSite<'_, '_>,
        site: NameSite,
        levels: Vec<Level>,
        arguments: &mut [Argument<'_>],
    ) -> Option<Ty> {
        let mut progress = ResolutionProgress::default();
        // semadex: private ones of other classes only when nothing else fits, and
        // so those that say it of themselves.
        // As `String.plus(Any?)` for `"a" plus field`: it isn't `infix`.
        let mut private = Vec::new();
        let is_infix = call
            .name_node
            .and_then(|name| name.parent())
            .is_some_and(|around| around.kind() == "infix_expression");
        for (index, level) in levels.iter().enumerate() {
            let shaped = self.shaped_candidates(level, call, arguments, &mut progress.seen);
            let (hidden, shaped): (Vec<Shaped>, Vec<Shaped>) =
                shaped.into_iter().partition(|one| {
                    let location = one.candidate.callable.location();
                    self.is_private_elsewhere(location)
                        || self.gives_way(location)
                        || is_infix && !self.may_be_infix(location)
                });
            if !hidden.is_empty() {
                private.push(hidden);
            }
            if shaped.is_empty() {
                continue;
            }
            if let Some(result) = self.resolve_level(shaped, call, arguments, &mut progress) {
                let further = if private.is_empty() {
                    &levels[index + 1..]
                } else {
                    &levels
                };
                self.check_only_choice(call, &site, further, arguments, progress);
                return Some(result);
            }
        }
        for shaped in private {
            if let Some(result) = self.resolve_level(shaped, call, arguments, &mut progress) {
                return Some(result);
            }
        }
        if progress.seen.is_empty() {
            return None;
        }
        Some(self.resolve_failed(call, &site, arguments, progress))
    }

    /// semadex: judges the arguments of a call that one function takes by their
    /// classes, not by what those hold (a `List<String>` for a `List<Long>`):
    /// when none `further` out could be meant instead.
    fn check_only_choice(
        &mut self,
        call: &CallSite<'_, '_>,
        site: &NameSite,
        further: &[Level],
        arguments: &[Argument<'_>],
        mut progress: ResolutionProgress,
    ) {
        let Some(only) = progress.only.take() else {
            return;
        };
        let is_only = self.surely_rejects(&only.candidate, &only.parameter_of, arguments)
            && progress.seen.len() == 1
            && self.lookup_certainty(call.name, site) == Certainty::Certain
            && self.declaring_classes_written_whole(&progress.seen)
            && self.imported_names_known(call.name)
            && further.iter().all(|level| {
                self.shaped_candidates(level, call, arguments, &mut progress.seen)
                    .iter()
                    .all(|other| other.candidate.callable == only.candidate.callable)
            });
        if is_only {
            self.check_arguments(
                &only.candidate,
                &only.parameter_of,
                arguments,
                call.type_arguments,
            );
        }
    }

    /// semadex: whether a function is `infix`, by itself or by what it overrides.
    fn may_be_infix(&self, location: ItemLocation) -> bool {
        let tree = hir_def::item_tree(self.db, location.container);
        let modifiers = tree.item(location.item).modifiers;
        modifiers.contains(Modifiers::INFIX) || modifiers.contains(Modifiers::OVERRIDE)
    }

    /// semadex: whether every other function is preferred to this one.
    fn gives_way(&self, location: ItemLocation) -> bool {
        hir_def::item_tree(self.db, location.container)
            .item(location.item)
            .modifiers
            .contains(Modifiers::LOW_PRIORITY)
    }

    /// A level's candidates the arguments' shape fits (their count, names,
    /// the explicit type arguments); every candidate's declaration is
    /// noted in `seen`.
    fn shaped_candidates(
        &mut self,
        level: &Level,
        call: &CallSite<'_, '_>,
        arguments: &[Argument<'_>],
        seen: &mut Vec<ItemLocation>,
    ) -> Vec<Shaped> {
        let candidates = self.level_candidates(level, call.name);
        for candidate in &candidates {
            let location = candidate.callable.location();
            if !seen.contains(&location) {
                seen.push(location);
            }
        }
        let mut shaped: Vec<Shaped> = candidates
            .into_iter()
            .filter(|candidate| takes_type_arguments(candidate, call.type_arguments))
            .filter_map(|candidate| {
                let parameter_of = match_arguments(&candidate.signature, arguments)?;
                Some(Shaped {
                    candidate,
                    parameter_of,
                })
            })
            .collect();
        // semadex: one that this code can't see is meant only when there is no other.
        if shaped.len() > 1 {
            let is_hidden = |shaped: &Shaped| {
                let location = shaped.candidate.callable.location();
                self.is_private_elsewhere(location) || self.is_protected_elsewhere(location)
            };
            let hidden: Vec<bool> = shaped.iter().map(is_hidden).collect();
            if hidden.contains(&false) {
                let mut hidden = hidden.into_iter();
                shaped.retain(|_| hidden.next() == Some(false));
            }
        }
        shaped
    }

    /// The call resolved among one level's shaped candidates: the only one
    /// (its arguments typed against it), else the most specific of those
    /// the arguments fit, else all the equally specific ones. `None` when
    /// none takes the arguments: the next level is tried.
    fn resolve_level(
        &mut self,
        shaped: Vec<Shaped>,
        call: &CallSite<'_, '_>,
        arguments: &mut [Argument<'_>],
        progress: &mut ResolutionProgress,
    ) -> Option<Ty> {
        if !progress.arguments_typed && shaped.len() == 1 {
            let only = shaped.into_iter().next().expect("one candidate");
            progress.arguments_typed = true;
            let Some(result) = self
                .complete(
                    &only,
                    arguments,
                    call.type_arguments,
                    call.expected,
                    Some(call.name),
                )
                .filter(|_| !self.rejects_type_argument(&only, arguments, call.type_arguments))
            else {
                progress.rejected = Some((only.candidate.clone(), only.parameter_of.clone()));
                progress.shaped.push(only);
                return None;
            };
            self.mark_call_certainty(call.name_node, !self.receiver_is_guessed(&only));
            // semadex: `print(listOf(1))` where strings are wanted.
            for (argument, index) in arguments.iter().zip(&only.parameter_of) {
                let declared = &only.candidate.signature.parameters[*index].ty;
                if let Some(written) = argument.written
                    && !declared.has_type_parameter()
                    && !self.is_multiplatform(only.candidate.callable.location())
                {
                    self.check_elements(written, declared);
                }
            }
            self.check_input_types(call.name, &only, arguments);
            self.check_named_functions(call.name_node, &only, arguments);
            self.record_chosen(call, &only, arguments, &result);
            progress.only = Some(only);
            return Some(result);
        }
        if !progress.arguments_typed {
            self.type_pending(arguments);
            progress.arguments_typed = true;
        }
        let (applicable, rejected): (Vec<Shaped>, Vec<Shaped>) = shaped
            .into_iter()
            .partition(|shaped| self.arguments_fit(shaped, arguments) != Fit::No);
        if applicable.is_empty() {
            progress.shaped.extend(rejected);
            return None;
        }
        // semadex: whichever is chosen, the class is the same.
        let result_class = |shaped: &Shaped| {
            let class = shaped.candidate.signature.result.class();
            class.map(|class| class.class)
        };
        let first_class = result_class(&applicable[0]);
        let is_one_class = first_class.is_some()
            && applicable
                .iter()
                .all(|one| result_class(one) == first_class);
        let several_applicable = applicable.len() > 1;
        // semadex: what each takes, to tell a choice that leaves no doubt:
        // `String.trim()` where `CharSequence.trim()` fits too.
        let taken: Vec<Vec<Ty>> = applicable
            .iter()
            .map(|shaped| self.taken_types(shaped))
            .collect();
        let generics: Vec<Vec<TypeParameterId>> = applicable
            .iter()
            .map(|shaped| shaped.candidate.signature.type_parameters.clone())
            .collect();
        let best = self.most_specific(applicable, arguments);
        if let [only] = &best[..] {
            // Chosen among several by specificity, which isn't
            // modelled as fully as the compiler's.
            let guessed = self.receiver_is_guessed(only);
            let own = self.taken_types(only);
            let is_generic = !only.candidate.signature.type_parameters.is_empty();
            let is_surely_closest = is_generic
                && self.arguments_fit(only, arguments) == Fit::Yes
                && taken.iter().zip(&generics).all(|(other, generics)| {
                    *other == own || self.is_same_further_up(&own, other, generics)
                });
            let is_surely_best = !is_generic
                && self.arguments_fit(only, arguments) == Fit::Yes
                && taken.iter().all(|other| {
                    other.iter().zip(&own).all(|(other, own)| {
                        own == other
                            || !own.has_type_parameter()
                                && !other.has_type_parameter()
                                // `List<Int>` isn't told from `List<String>`.
                                && other.class().is_none_or(|other| other.arguments.is_empty())
                                && self.types.fits(own, other) == Fit::Yes
                    })
                });
            let several_applicable = several_applicable && !is_surely_best && !is_surely_closest;
            self.mark_call_certainty(call.name_node, !several_applicable && !guessed);
            if let Some(name_node) = call.name_node
                && is_one_class
                && !guessed
            {
                self.one_class_calls.insert(name_node.start_byte() as u32);
            }
            self.guessed_call = several_applicable || guessed;
            let result = self
                .complete(
                    only,
                    arguments,
                    call.type_arguments,
                    call.expected,
                    Some(call.name),
                )
                .unwrap_or(Ty::Unknown);
            if !several_applicable {
                self.check_input_types(call.name, only, arguments);
            }
            self.record_chosen(call, only, arguments, &result);
            return Some(result);
        }
        self.check_ambiguity(call, &best, arguments);
        for shaped in &best {
            let candidate = &shaped.candidate;
            if let Some(on) = candidate.receiver.as_ref().or(candidate.dispatch.as_ref()) {
                self.unclear_builder_call(call.name_node, on);
            }
        }
        let result = self.ambiguous(
            &best,
            arguments,
            call.type_arguments,
            call.expected,
            call.name,
        );
        let locations: Box<[ItemLocation]> = best
            .iter()
            .map(|shaped| shaped.candidate.callable.location())
            .collect();
        self.record_callee(call.name_node, Reference::Candidates(locations), &result);
        Some(result)
    }

    /// semadex: `name.let(::parse)` where `parse` can't take what `let` gives
    /// it: the value the call is on.
    fn check_named_functions(
        &mut self,
        name_node: Option<SyntaxNode<'_>>,
        chosen: &Shaped,
        arguments: &[Argument<'_>],
    ) {
        let candidate = &chosen.candidate;
        let called_on = name_node
            .and_then(|name| name.parent())
            .and_then(|suffix| suffix.parent())
            .filter(|callee| callee.kind() == "navigation_expression")
            .and_then(|callee| named_children(callee).next());
        let (Some(called_on), Some(declared), Some(actual)) = (
            called_on,
            &candidate.signature.receiver,
            &candidate.receiver,
        ) else {
            return;
        };
        let mut known = Substitution::default();
        let parameters = &candidate.signature.type_parameters;
        self.types.unify(declared, actual, parameters, &mut known);
        for (argument, index) in arguments.iter().zip(&chosen.parameter_of) {
            let (ArgumentValue::Typed { ty, .. }, Some(written)) =
                (&argument.value, argument.written)
            else {
                continue;
            };
            let wanted = candidate.signature.parameters[*index].ty.substitute(&known);
            let (Ty::Function(given), Ty::Function(wanted_function)) = (ty, &wanted) else {
                continue;
            };
            let same_shape = given.receiver.is_none()
                && wanted_function.receiver.is_none()
                && given.parameters.len() == wanted_function.parameters.len();
            let is_wrong = written.kind() == "callable_reference"
                && same_shape
                && wanted_function
                    .parameters
                    .iter()
                    .zip(&given.parameters)
                    .any(|(value, taken)| self.cannot_be_given(value, taken))
                && self.null_knowledge(called_on) == super::narrowing::NullKnowledge::Followed;
            if is_wrong {
                self.record_wrong_function(written, ty, &wanted);
            }
        }
    }

    /// semadex: `names.contains(1)`: Kotlin's own extensions that look for a
    /// value take one of any type, but not one that surely isn't among them
    /// (their `T` is `@OnlyInputTypes`, which the metadata doesn't tell).
    fn check_input_types(&mut self, name: Name, chosen: &Shaped, arguments: &[Argument<'_>]) {
        let looks_for_one = [
            "contains",
            "containsKey",
            "containsValue",
            "get",
            "remove",
            "indexOf",
            "lastIndexOf",
        ]
        .contains(&name.as_str());
        let (true, [argument]) = (looks_for_one, arguments) else {
            return;
        };
        let candidate = &chosen.candidate;
        let tree = hir_def::item_tree(self.db, candidate.callable.location().container);
        let is_own = tree.package.to_string() == "kotlin.collections";
        let (ArgumentValue::Typed { ty, .. }, Some(written)) = (&argument.value, argument.written)
        else {
            return;
        };
        let (true, Some(declared), Some(actual)) =
            (is_own, &candidate.signature.receiver, &candidate.receiver)
        else {
            return;
        };
        let Ty::TypeParameter { parameter, .. } = candidate.signature.parameters[0].ty else {
            return;
        };
        let mut held = Substitution::default();
        let parameters = &candidate.signature.type_parameters;
        self.types.unify(declared, actual, parameters, &mut held);
        if let Some(held) = held.get(parameter) {
            self.check_is_among(written, ty, held);
        }
    }

    /// semadex: whether every function `name` that a value of type `receiver` may be
    /// called with is Kotlin's own.
    pub(super) fn has_only_own_operator(&mut self, receiver: &Ty, name: &str) -> bool {
        let name = Name::new(name);
        self.receiver_levels(receiver).iter().all(|level| {
            self.level_candidates(level, name).iter().all(|candidate| {
                let location = candidate.callable.location();
                let package = &hir_def::item_tree(self.db, location.container).package;
                matches!(
                    package.to_string().as_str(),
                    "kotlin" | "kotlin.collections" | "java.util"
                )
            })
        })
    }

    /// semadex: `over(null)` of an `over(String?)` and an `over(Int?)`: all take
    /// the arguments and none is closer than each of the others.
    fn check_ambiguity(
        &mut self,
        call: &CallSite<'_, '_>,
        best: &[Shaped],
        arguments: &[Argument<'_>],
    ) {
        let Some(name_node) = call.name_node else {
            return;
        };
        let is_plain = |shaped: &Shaped| {
            let signature = &shaped.candidate.signature;
            signature.type_parameters.is_empty()
                && signature.parameters.len() == arguments.len()
                && !signature
                    .parameters
                    .iter()
                    .any(|parameter| parameter.vararg)
                && !self.is_multiplatform(shaped.candidate.callable.location())
                && !self.gives_way(shaped.candidate.callable.location())
                && self.arguments_fit(shaped, arguments) == Fit::Yes
        };
        let known = arguments.iter().all(|argument| {
            argument.written.is_some_and(|written| {
                matches!(argument.value, ArgumentValue::Typed { .. })
                    && (written.kind() == "null_literal" || self.examinable(written))
            })
        });
        // Of two that take a number written down, the one for `Int` is closer.
        let is_null_given = arguments
            .iter()
            .filter_map(|argument| argument.written)
            .any(|written| written.kind() == "null_literal");
        let converts = arguments
            .iter()
            .filter_map(|argument| argument.written)
            .any(super::type_operations::converts);
        if !known
            || !is_null_given
            || converts
            || self.in_uncertain_scope()
            || !best.iter().all(is_plain)
        {
            return;
        }
        let taken: Vec<Vec<Ty>> = best.iter().map(|shaped| self.taken_types(shaped)).collect();
        let is_closer = |one: &[Ty], other: &[Ty]| {
            one.iter()
                .zip(other)
                .all(|(one, other)| self.types.fits(one, other) != Fit::No)
        };
        let has_closest = taken
            .iter()
            .any(|one| taken.iter().all(|other| is_closer(one, other)));
        if !has_closest {
            self.record_argument_mismatch(ArgumentMismatch {
                range: syntax::TextRange::of(name_node),
                candidates: best
                    .iter()
                    .map(|shaped| shaped.candidate.callable.location())
                    .collect(),
                reason: super::MismatchReason::Ambiguous,
            });
        }
    }

    /// semadex: what a candidate is called on and given, by its declaration.
    fn taken_types(&self, shaped: &Shaped) -> Vec<Ty> {
        let signature = &shaped.candidate.signature;
        let receiver = signature.receiver.clone().unwrap_or(Ty::Unknown);
        std::iter::once(receiver)
            .chain(shaped.parameter_of.iter().map(|index| {
                signature.parameters[*index]
                    .ty
                    .substitute(&shaped.candidate.substitution)
            }))
            .collect()
    }

    /// semadex: whether `other` takes what `own` does, but on a supertype of
    /// its receiver: `Iterable<T>.first()` beside `List<T>.first()`.
    fn is_same_further_up(&self, own: &[Ty], other: &[Ty], generics: &[TypeParameterId]) -> bool {
        let ([receiver, own @ ..], [further @ Ty::Class(class), other @ ..]) = (own, other) else {
            return false;
        };
        let Some(receiver) = self.types.as_supertype(receiver, class.class) else {
            return false;
        };
        let mut names = FxHashMap::default();
        let nullability = class.nullability;
        let receiver = Ty::Class(ClassType {
            nullability,
            ..receiver
        });
        let mut is_same = |own: &Ty, other: &Ty| is_renamed(own, other, generics, &mut names);
        is_same(&receiver, further)
            && own.len() == other.len()
            && own
                .iter()
                .zip(other)
                .all(|(own, other)| is_same(own, other))
    }

    /// semadex: whether an extension was taken although its receiver may not
    /// fit: a `Sequence<A>` where a `Sequence<Validated<A>>` is extended.
    fn receiver_is_guessed(&self, shaped: &Shaped) -> bool {
        let (Some(value), Some(declared)) = (
            &shaped.candidate.receiver,
            &shaped.candidate.signature.receiver,
        ) else {
            return false;
        };
        self.is_guess(value, declared)
    }

    fn is_guess(&self, value: &Ty, declared: &Ty) -> bool {
        match (value, declared) {
            (Ty::TypeParameter { .. }, Ty::Class(class)) => {
                self.types.fits(value, &Ty::Class(class.clone())) != Fit::Yes
            }
            (Ty::Class(_), Ty::Class(class)) => self
                .types
                .as_supertype(value, class.class)
                .is_none_or(|value| {
                    value
                        .arguments
                        .iter()
                        .zip(class.arguments.iter())
                        .any(|(value, declared)| self.is_guess(value, declared))
                }),
            _ => false,
        }
    }

    /// What the call resolved to: its name and its arguments' labels.
    fn record_chosen(
        &mut self,
        call: &CallSite<'_, '_>,
        chosen: &Shaped,
        arguments: &[Argument<'_>],
        result: &Ty,
    ) {
        self.record_labels(chosen, arguments);
        let candidate = &chosen.candidate;
        let known = Chosen {
            location: candidate.callable.location(),
            signature: &candidate.signature,
            on: candidate.receiver.as_ref().or(candidate.dispatch.as_ref()),
        };
        let types: ArgumentTypes = arguments
            .iter()
            .zip(&chosen.parameter_of)
            .map(|(argument, index)| match &argument.value {
                ArgumentValue::Typed { ty, .. } if !argument.spread => (*index, ty.clone()),
                _ => (*index, Ty::Unknown),
            })
            .collect();
        self.note_builder_call(call.name_node, call.name, &known, &types);
        self.record_callee(
            call.name_node,
            Reference::Declaration(chosen.candidate.callable.location()),
            result,
        );
    }

    /// No candidate with the name takes the arguments: when the name surely
    /// means nothing else, the arguments are judged against its only
    /// candidate, or a call no candidate's shape fits is reported. The
    /// name refers to all the candidates; the call's type isn't known.
    fn resolve_failed(
        &mut self,
        call: &CallSite<'_, '_>,
        site: &NameSite,
        arguments: &mut [Argument<'_>],
        progress: ResolutionProgress,
    ) -> Ty {
        let no_shape_fits = !progress.arguments_typed;
        self.type_remaining(arguments);
        let lookup_certain = self.lookup_certainty(call.name, site) == Certainty::Certain
            && self.declaring_classes_written_whole(&progress.seen)
            && self.imported_names_known(call.name);
        let only_candidate = progress.seen.len() == 1;
        if let (true, Some((candidate, parameter_of))) = (only_candidate, &progress.rejected)
            && lookup_certain
        {
            self.check_arguments(candidate, parameter_of, arguments, call.type_arguments);
        }
        // semadex: also when every one its shape fits surely doesn't take an argument.
        let none_fits = |this: &Self| {
            let is_generic_alone = progress.shaped.iter().any(|shaped| {
                this.breaks_own_bound(&shaped.candidate, &shaped.parameter_of, arguments)
            });
            (!only_candidate || is_generic_alone)
                && progress.shaped.iter().all(|shaped| {
                    this.surely_rejects(&shaped.candidate, &shaped.parameter_of, arguments)
                })
        };
        let operator = arguments.first().and_then(|argument| argument.operator);
        if let Some(name_node) = call.name_node.or(call.shown).or(operator)
            && lookup_certain
            && (no_shape_fits || none_fits(self))
        {
            self.record_argument_mismatch(ArgumentMismatch {
                range: syntax::TextRange::of(name_node),
                candidates: progress.seen.clone().into_boxed_slice(),
                reason: super::MismatchReason::NoneFits,
            });
        }
        self.record_callee(
            call.name_node,
            Reference::Candidates(progress.seen.into_boxed_slice()),
            &Ty::Unknown,
        );
        Ty::Unknown
    }

    /// Remembers a call whose resolution may not be the compiler's: its
    /// value isn't judged against what it's passed to.
    fn mark_call_certainty(&mut self, name_node: Option<SyntaxNode<'_>>, certain: bool) {
        let Some(name_node) = name_node else {
            return;
        };
        let start = name_node.start_byte() as u32;
        if certain {
            self.uncertain_calls.remove(&start);
        } else {
            self.uncertain_calls.insert(start);
        }
    }

    /// The arguments of the one function a call can mean whose classes
    /// can't be their parameters' — parameters whose types don't depend on
    /// the call (no type parameter of the function's or unbound of its
    /// class's), not `vararg`.
    fn check_arguments(
        &mut self,
        candidate: &Candidate,
        parameter_of: &[usize],
        arguments: &[Argument<'_>],
        type_arguments: &[Ty],
    ) {
        // A multiplatform `expect` (or `actual`) declaration may have
        // counterparts and extensions this resolution doesn't weigh.
        if self.is_multiplatform(candidate.callable.location()) {
            return;
        }
        for (argument, parameter_index) in arguments.iter().zip(parameter_of) {
            let parameter = &candidate.signature.parameters[*parameter_index];
            let (ArgumentValue::Typed { ty, .. }, Some(written)) =
                (&argument.value, argument.written)
            else {
                continue;
            };
            let declared = self.declared_for(candidate, &parameter.ty, type_arguments);
            // semadex: a class tells enough, whatever it is of.
            let independent = matches!(declared, Ty::Function(_) | Ty::Class(_))
                || !declared.has_type_parameter() && !declared.is_unknown();
            let named_vararg = parameter.vararg && argument.name.is_some();
            if named_vararg || argument.spread || !independent {
                continue;
            }
            self.check_value(super::MismatchSite::Argument, written, ty, &declared);
        }
    }

    /// semadex: what an argument for a parameter of type `written` has to be:
    /// a `String` in `make<String>(1)`, a `Number` where `T : Number`.
    fn declared_for(&self, candidate: &Candidate, written: &Ty, type_arguments: &[Ty]) -> Ty {
        let declared = written.substitute(&candidate.substitution);
        let own = &candidate.signature.type_parameters;
        if !type_arguments.is_empty() && own.len() == type_arguments.len() {
            let mut given = Substitution::default();
            for (parameter, argument) in own.iter().zip(type_arguments) {
                given.insert(*parameter, argument.clone());
            }
            return declared.substitute(&given);
        }
        if let Ty::TypeParameter {
            parameter,
            nullability,
        } = &declared
            && let [bound] = &self.types.type_parameter_bounds(*parameter)[..]
            && own.contains(parameter)
            && !bound.has_type_parameter()
        {
            return match nullability {
                Nullability::NotNull => bound.clone(),
                _ => bound.clone().nullable(),
            };
        }
        declared
    }

    /// semadex: whether an argument surely isn't what its type parameter
    /// was given or is bound to.
    fn rejects_type_argument(
        &self,
        shaped: &Shaped,
        arguments: &[Argument<'_>],
        type_arguments: &[Ty],
    ) -> bool {
        let signature = &shaped.candidate.signature;
        if signature.type_parameters.is_empty()
            || self.is_multiplatform(shaped.candidate.callable.location())
        {
            return false;
        }
        arguments
            .iter()
            .zip(&shaped.parameter_of)
            .any(|(argument, index)| {
                let parameter = &signature.parameters[*index];
                let (ArgumentValue::Typed { ty, .. }, Some(written)) =
                    (&argument.value, argument.written)
                else {
                    return false;
                };
                let is_own = matches!(&parameter.ty, Ty::TypeParameter { .. });
                let declared = self.declared_for(&shaped.candidate, &parameter.ty, type_arguments);
                is_own
                    && !argument.spread
                    && !(parameter.vararg && argument.name.is_some())
                    && !declared.has_type_parameter()
                    && !declared.is_unknown()
                    && self.is_certain_mismatch(written, ty, &declared)
            })
    }

    /// semadex: whether an argument's class can't be its parameter's.
    fn surely_rejects(
        &self,
        candidate: &Candidate,
        parameter_of: &[usize],
        arguments: &[Argument<'_>],
    ) -> bool {
        if self.is_multiplatform(candidate.callable.location()) {
            return false;
        }
        if self.breaks_own_bound(candidate, parameter_of, arguments) {
            return arguments
                .iter()
                .filter_map(|argument| argument.written)
                .all(|written| self.class_examinable(written));
        }
        arguments
            .iter()
            .zip(parameter_of)
            .any(|(argument, parameter_index)| {
                let parameter = &candidate.signature.parameters[*parameter_index];
                let (ArgumentValue::Typed { ty, .. }, Some(written)) =
                    (&argument.value, argument.written)
                else {
                    return false;
                };
                let declared = parameter.ty.substitute(&candidate.substitution);
                // A named `vararg` takes an array.
                let is_array = parameter.vararg && argument.name.is_some();
                !argument.spread
                    && !is_array
                    && (matches!(declared, Ty::Function(_) | Ty::Class(_))
                        || !declared.has_type_parameter())
                    && self.is_certain_mismatch(written, ty, &declared)
            })
    }

    /// Whether `location` or a class around it is `expect` or `actual`.
    fn is_multiplatform(&self, location: ItemLocation) -> bool {
        let tree = hir_def::item_tree(self.db, location.container);
        let mut current = Some(location.item);
        while let Some(item) = current {
            let modifiers = tree.item(item).modifiers;
            let marked = modifiers.contains(hir_def::item_tree::Modifiers::EXPECT)
                || modifiers.contains(hir_def::item_tree::Modifiers::ACTUAL);
            if marked {
                return true;
            }
            current = tree.item(item).parent;
        }
        false
    }

    fn record_callee(
        &mut self,
        name_node: Option<SyntaxNode<'_>>,
        reference: Reference,
        result: &Ty,
    ) {
        self.called = match &reference {
            Reference::Declaration(location) => vec![*location],
            Reference::Candidates(locations) => locations.to_vec(),
            _ => Vec::new(),
        };
        if let Some(name_node) = name_node {
            // semadex: `V("abc")` or `O("abc")` calls a companion's or object's
            // `operator fun invoke` without spelling `invoke`.
            if self.text(name_node) != "invoke"
                && let Some(at) = call_sign(name_node)
            {
                let invokes: Vec<ItemLocation> = self
                    .called
                    .iter()
                    .copied()
                    .filter(|location| {
                        let tree = hir_def::item_tree(self.db, location.container);
                        let item = tree.item(location.item);
                        item.kind == ItemKind::Function && item.name.as_str() == "invoke"
                    })
                    .collect();
                self.set_implicit_call(at, Name::new("invoke"), invokes);
            }
            self.record(name_node, reference, result.clone());
        }
    }

    /// Infers the call of `shaped`: binds its type parameters from the
    /// explicit type arguments, the receiver, the arguments (inferred here
    /// with their parameters' types expected) and the expected type; then
    /// infers the lambdas. `None` when an argument doesn't fit — the
    /// lambdas are then left for the next candidate.
    fn complete(
        &mut self,
        shaped: &Shaped,
        arguments: &mut [Argument<'_>],
        type_arguments: &[Ty],
        expected: Option<&Ty>,
        label: Option<Name>,
    ) -> Option<Ty> {
        let candidate = &shaped.candidate;
        let certain_receiver = std::mem::take(&mut self.certain_receiver);
        let guessed = std::mem::take(&mut self.guessed_call);
        let parameters = &candidate.signature.type_parameters;
        let mut substitution = candidate.substitution.clone();
        for (parameter, argument) in parameters.iter().zip(type_arguments) {
            substitution.insert(*parameter, argument.clone());
        }
        if let (Some(declared), Some(actual)) = (&candidate.signature.receiver, &candidate.receiver)
        {
            let declared = declared.substitute(&substitution);
            self.types
                .unify(&declared, actual, parameters, &mut substitution);
        }
        // semadex: what the receiver alone says of the lambdas' parameters.
        let known = (!guessed && (candidate.receiver.is_none() || certain_receiver))
            .then(|| substitution.clone());
        for (argument, parameter_index) in arguments.iter_mut().zip(&shaped.parameter_of) {
            let parameter = &candidate.signature.parameters[*parameter_index];
            if let ArgumentValue::Pending(node) = argument.value {
                let expected_argument = if argument.spread {
                    None
                } else {
                    Some(erase(&parameter.ty.substitute(&substitution), parameters))
                };
                let ty = self.expression(node, expected_argument.as_ref());
                argument.value = ArgumentValue::Typed {
                    integer_literal: is_integer_literal(node),
                    ty,
                };
            }
            // Against the declared `T`, not `T` as an earlier argument
            // bound it: each argument is a lower bound (`listOf(circle,
            // square)` makes `T` a `Shape`).
            if let ArgumentValue::Typed { ty, .. } = &argument.value
                && !argument.spread
            {
                self.types
                    .unify(&parameter.ty, ty, parameters, &mut substitution);
            }
        }
        if self.arguments_fit_with(shaped, arguments, &substitution) == Fit::No {
            return None;
        }
        // semadex: what the call gives by itself, and what is wanted of it.
        let mut own = substitution.clone();
        if let Some(expected) = expected {
            let declared = candidate.signature.result.substitute(&substitution);
            self.types
                .unify(&declared, expected, parameters, &mut substitution);
        }
        let wanted = substitution.clone();
        for (argument, parameter_index) in arguments.iter_mut().zip(&shaped.parameter_of) {
            let ArgumentValue::Lambda(node) = argument.value else {
                continue;
            };
            let parameter = &candidate.signature.parameters[*parameter_index];
            let declared = parameter.ty.substitute(&substitution);
            let expected_lambda = erase(&declared, parameters);
            self.certain_lambda_parameters = match (&known, &parameter.ty) {
                (Some(known), Ty::Function(function)) => function
                    .parameters
                    .iter()
                    .map(|ty| {
                        let ty = ty.substitute(known);
                        !ty.has_type_parameter() && !ty.has_unknown_part()
                    })
                    .collect(),
                _ => Vec::new(),
            };
            // `filter { … }` wants a `Boolean` whatever it goes through.
            let result = match &parameter.ty {
                Ty::Function(function) if !guessed => Some(&function.result),
                _ => None,
            };
            self.lambda_requirement = result
                .filter(|result| {
                    matches!(result, Ty::Class(_))
                        && !result.has_type_parameter()
                        && !self.is_unit(result)
                        && !self.is_multiplatform(candidate.callable.location())
                })
                .map(|result| Requirement::new(super::MismatchSite::Return, result));
            let is_builder = self.begin_builder(&declared, &expected_lambda, parameters);
            let ty = self.function_value(node, Some(&expected_lambda), label);
            self.lambda_requirement = None;
            if is_builder {
                self.end_builder(&mut substitution);
            }
            // Against the declared `() -> T`, not `() -> X` with `T` already
            // bound: a lambda giving `X?` makes `T` nullable.
            self.types
                .unify(&parameter.ty, &ty, parameters, &mut substitution);
            self.types.unify(&parameter.ty, &ty, parameters, &mut own);
            argument.value = ArgumentValue::Typed {
                ty,
                integer_literal: false,
            };
        }
        // semadex: `val size: Int = with(name) { this }` is a text whatever is
        // wanted, not what a text and a number have in common.
        for parameter in parameters {
            let (Some(given), Some(wanted)) = (own.get(*parameter), wanted.get(*parameter)) else {
                continue;
            };
            let differs = matches!((given, wanted), (Ty::Class(_), Ty::Class(_)))
                && self.types.fits(given, wanted) == Fit::No;
            if differs {
                substitution.insert(*parameter, given.clone());
            }
        }
        // `<R, T : R> Result<T>.getOrElse(…): R`: `R` is at least `T` too,
        // which binding it from the arguments doesn't see — unknown.
        for parameter in parameters {
            let bounds_another = parameters.iter().any(|other| {
                other != parameter
                    && self
                        .types
                        .type_parameter_bounds(*other)
                        .iter()
                        .any(|bound| bound.mentions(*parameter))
            });
            if bounds_another {
                substitution.forget(*parameter);
            }
        }
        let result = erase(
            &candidate.signature.result.substitute(&substitution),
            parameters,
        );
        if !result.is_unknown() {
            return Some(result);
        }
        Some(
            self.approximated_result(candidate, &substitution)
                .unwrap_or(result),
        )
    }

    /// A member's result that is a type parameter a star in the type it's
    /// called on binds (`isEqualTo(…)`'s `SELF` on AssertJ's
    /// `AbstractStringAssert<?>`), approximated as the compiler captures
    /// the star when the receiver's class's parameter is that class's own
    /// type (`SELF : AbstractStringAssert<SELF>`): the type it's called on.
    fn approximated_result(
        &self,
        candidate: &Candidate,
        substitution: &Substitution,
    ) -> Option<Ty> {
        let Ty::TypeParameter {
            parameter,
            nullability,
        } = &candidate.signature.result
        else {
            return None;
        };
        let bound_to_star = substitution.get(*parameter).is_some_and(Ty::is_unknown);
        let Some(Ty::Class(receiver)) = candidate.dispatch.as_ref().filter(|_| bound_to_star)
        else {
            return None;
        };
        // Which of the receiver's class's own parameters the result's is.
        let own = self.types.self_type(receiver.class);
        let as_declaring = self.types.as_supertype(&Ty::Class(own), parameter.owner)?;
        let Ty::TypeParameter {
            parameter: receiver_parameter,
            ..
        } = as_declaring.arguments.get(parameter.index as usize)?
        else {
            return None;
        };
        let starred = receiver
            .arguments
            .get(receiver_parameter.index as usize)
            .is_some_and(Ty::is_unknown);
        if receiver_parameter.owner != receiver.class || !starred {
            return None;
        }
        let bound = self
            .types
            .type_parameter_bounds(*receiver_parameter)
            .first()
            .cloned()?;
        // Only a class's own type: a star and a type that didn't resolve
        // are both unknown here, and another bound (`Any`) would say less
        // than nothing.
        bound
            .mentions(*receiver_parameter)
            .then(|| Ty::Class(receiver.clone()).with_nullability(*nullability))
    }

    /// What each `name =` of the chosen call names: a constructor's
    /// property (`val` parameter) when there is one, else the callee.
    fn record_labels(&mut self, shaped: &Shaped, arguments: &[Argument<'_>]) {
        for (argument, index) in arguments.iter().zip(&shaped.parameter_of) {
            let Some(label) = argument.label else {
                continue;
            };
            let parameter = &shaped.candidate.signature.parameters[*index];
            let class = match shaped.candidate.callable {
                Callable::Constructor { class, .. } | Callable::Generated { class, .. } => {
                    Some(class)
                }
                Callable::Function(_) => None,
            };
            let property = class.and_then(|class| {
                let tree = hir_def::item_tree(self.db, class.container);
                tree.named(Some(class.item), parameter.name)
                    .iter()
                    .find(|child| matches!(tree.item(**child).kind, ItemKind::Property { .. }))
                    .map(|child| ItemLocation {
                        container: class.container,
                        item: *child,
                    })
            });
            let target = property.unwrap_or(shaped.candidate.callable.location());
            let ty = parameter.ty.substitute(&shaped.candidate.substitution);
            self.record(label, Reference::Declaration(target), ty);
        }
    }

    /// Several overloads fit equally: the lambdas are inferred against the
    /// first; the call's type is theirs if they all agree.
    fn ambiguous(
        &mut self,
        best: &[Shaped],
        arguments: &mut [Argument<'_>],
        type_arguments: &[Ty],
        expected: Option<&Ty>,
        name: Name,
    ) -> Ty {
        let results: Vec<Ty> = best
            .iter()
            .map(|shaped| {
                erase(
                    &shaped
                        .candidate
                        .signature
                        .result
                        .substitute(&shaped.candidate.substitution),
                    &shaped.candidate.signature.type_parameters,
                )
            })
            .collect();
        // Erasing type parameters loses `T` vs `T?`: compare that apart.
        let nullabilities: Vec<Nullability> = best
            .iter()
            .map(|shaped| shaped.candidate.signature.result.nullability())
            .collect();
        self.guessed_call = true;
        let first = self
            .complete(&best[0], arguments, type_arguments, expected, Some(name))
            .unwrap_or(Ty::Unknown);
        self.type_remaining(arguments);
        let results_agree = results.iter().all(|result| *result == results[0]);
        let nullabilities_agree = nullabilities
            .iter()
            .all(|nullability| *nullability == nullabilities[0]);
        if results_agree && nullabilities_agree {
            first
        } else {
            Ty::Unknown
        }
    }

    /// semadex: whether an argument that is a function goes where `shaped`
    /// takes a class.
    fn converts_a_function(&self, shaped: &Shaped, arguments: &[Argument<'_>]) -> bool {
        arguments
            .iter()
            .zip(&shaped.parameter_of)
            .any(|(argument, index)| {
                let is_function = match &argument.value {
                    ArgumentValue::Typed { ty, .. } => matches!(ty, Ty::Function(_)),
                    ArgumentValue::Pending(node) => node.kind() == "callable_reference",
                    ArgumentValue::Lambda(_) => true,
                };
                let parameter = &shaped.candidate.signature.parameters[*index].ty;
                is_function && matches!(parameter, Ty::Class(class) if !self.types.is_any(class))
            })
    }

    /// Of the candidates that fit, those no other is more specific than;
    /// then a non-`vararg` one over a `vararg` one.
    fn most_specific(
        &self,
        mut applicable: Vec<Shaped>,
        arguments: &[Argument<'_>],
    ) -> Vec<Shaped> {
        // semadex: one that takes the function as it is comes before one that
        // makes a `fun interface` of it.
        let converts: Vec<bool> = applicable
            .iter()
            .map(|shaped| self.converts_a_function(shaped, arguments))
            .collect();
        if converts.contains(&false) {
            let mut converts = converts.iter();
            applicable.retain(|_| converts.next() == Some(&false));
        }
        // An extension's receiver counts as its first parameter:
        // `List<T>.first()` is more specific than `Iterable<T>.first()`.
        let parameter_types: Vec<Vec<Option<Ty>>> =
            applicable
                .iter()
                .map(|shaped| {
                    let receiver = shaped.candidate.signature.receiver.clone();
                    std::iter::once(receiver)
                        .chain(arguments.iter().zip(&shaped.parameter_of).map(
                            |(argument, index)| {
                                let parameter = &shaped.candidate.signature.parameters[*index];
                                let is_lambda = matches!(argument.value, ArgumentValue::Lambda(_));
                                (!is_lambda).then(|| {
                                    parameter.ty.substitute(&shaped.candidate.substitution)
                                })
                            },
                        ))
                        .collect()
                })
                .collect();
        // A parameter is at least as specific as another when what it takes
        // fits the other — and anything fits a type parameter of the other
        // callee's own that its bounds allow.
        let at_least_as_specific = |first: usize, second: usize| {
            let second_parameters = &applicable[second].candidate.signature.type_parameters;
            parameter_types[first]
                .iter()
                .zip(&parameter_types[second])
                .all(
                    |(first_type, second_type)| match (first_type, second_type) {
                        (Some(first_type), Some(second_type)) => {
                            first_type == second_type
                                || self.types.fits(first_type, second_type) == Fit::Yes
                                || self.within_bounds(first_type, second_type, second_parameters)
                        }
                        _ => true,
                    },
                )
        };
        // Each ordered pair once.
        let count = applicable.len();
        let specific: Vec<Vec<bool>> = (0..count)
            .map(|first| {
                (0..count)
                    .map(|second| first != second && at_least_as_specific(first, second))
                    .collect()
            })
            .collect();
        let not_beaten: Vec<usize> = (0..count)
            .filter(|candidate| {
                !(0..count).any(|other| specific[other][*candidate] && !specific[*candidate][other])
            })
            .collect();
        let mut best: Vec<Shaped> = applicable
            .into_iter()
            .enumerate()
            .filter(|(index, _)| not_beaten.contains(index))
            .map(|(_, shaped)| shaped)
            .collect();
        let uses_vararg = |shaped: &Shaped| {
            shaped
                .parameter_of
                .iter()
                .any(|index| shaped.candidate.signature.parameters[*index].vararg)
        };
        if best.len() > 1 && best.iter().any(|shaped| !uses_vararg(shaped)) {
            best.retain(|shaped| !uses_vararg(shaped));
        }
        let defaults_used = |shaped: &Shaped| {
            shaped.candidate.signature.parameters.len() - dedup_count(&shaped.parameter_of)
        };
        if best.len() > 1 {
            let fewest = best.iter().map(defaults_used).min().unwrap_or(0);
            best.retain(|shaped| defaults_used(shaped) == fewest);
        }
        if best.len() > 1
            && best
                .iter()
                .any(|shaped| shaped.candidate.signature.type_parameters.is_empty())
        {
            best.retain(|shaped| shaped.candidate.signature.type_parameters.is_empty());
        }
        // Java's `f(int)` and `f(Integer)` both take `Int`: for an argument
        // that isn't null, the primitive one.
        let not_null_parameters = |shaped: &Shaped| {
            shaped
                .parameter_of
                .iter()
                .filter(|index| {
                    shaped.candidate.signature.parameters[**index]
                        .ty
                        .nullability()
                        == crate::Nullability::NotNull
                })
                .count()
        };
        if best.len() > 1 {
            let most = best.iter().map(not_null_parameters).max().unwrap_or(0);
            best.retain(|shaped| not_null_parameters(shaped) == most);
        }
        let mut unique: Vec<Shaped> = Vec::new();
        for shaped in best {
            let location = shaped.candidate.callable.location();
            if !unique
                .iter()
                .any(|kept| kept.candidate.callable.location() == location)
            {
                unique.push(shaped);
            }
        }
        unique
    }

    /// For an argument passed where the callee's own type parameter is
    /// expected: `No` when it can't satisfy the parameter's bounds
    /// (`<T extends Comparable<T>> f(T)` given a non-comparable value), else
    /// `Unknown`. `None` when the parameter isn't a callee type parameter.
    fn bounds_fit(&self, ty: &Ty, declared: &Ty, parameters: &[TypeParameterId]) -> Option<Fit> {
        let Ty::TypeParameter { parameter, .. } = declared else {
            return None;
        };
        if !parameters.contains(parameter) {
            return None;
        }
        let value = ty.clone().non_null();
        let violates = self
            .types
            .type_parameter_bounds(*parameter)
            .iter()
            .any(|bound| self.types.fits(&value, &bound.clone().non_null()) == Fit::No);
        Some(if violates { Fit::No } else { Fit::Unknown })
    }

    /// Whether `ty` is something the callee type parameter `parameter_type`
    /// (one of `parameters`) can stand for, by its bounds.
    fn within_bounds(&self, ty: &Ty, parameter_type: &Ty, parameters: &[TypeParameterId]) -> bool {
        let Ty::TypeParameter { parameter, .. } = parameter_type else {
            return false;
        };
        if !parameters.contains(parameter) {
            return false;
        }
        self.types
            .type_parameter_bounds(*parameter)
            .iter()
            .all(|bound| self.types.fits(ty, bound) != Fit::No)
    }

    fn arguments_fit(&self, shaped: &Shaped, arguments: &[Argument<'_>]) -> Fit {
        self.arguments_fit_with(shaped, arguments, &shaped.candidate.substitution)
    }

    /// semadex: whether two values given for one `T : Comparable<T>` have no
    /// type in common that is comparable with itself: `maxOf("a", 1)`.
    fn breaks_own_bound(
        &self,
        candidate: &Candidate,
        parameter_of: &[usize],
        arguments: &[Argument<'_>],
    ) -> bool {
        let signature = &candidate.signature;
        signature.type_parameters.iter().any(|own| {
            let is_own = |ty: &Ty| {
                matches!(ty, Ty::TypeParameter { parameter, .. } if parameter == own)
            };
            let bounds = self.types.type_parameter_bounds(*own);
            let Some(Ty::Class(bound)) = bounds.iter().find(
                |bound| matches!(bound, Ty::Class(class) if class.arguments.len() == 1 && is_own(&class.arguments[0])),
            ) else {
                return false;
            };
            let receiver = signature
                .receiver
                .as_ref()
                .filter(|receiver| is_own(receiver))
                .and(candidate.receiver.as_ref());
            let given = arguments.iter().zip(parameter_of).filter_map(|(argument, index)| {
                match &argument.value {
                    ArgumentValue::Typed { ty, .. } if !argument.spread => {
                        is_own(&signature.parameters[*index].ty).then_some(ty)
                    }
                    _ => None,
                }
            });
            let values: Vec<&ClassType> = receiver
                .into_iter()
                .chain(given)
                .filter_map(|ty| match ty {
                    Ty::Class(class) => Some(class),
                    _ => None,
                })
                .collect();
            let Some((first, others)) = values.split_first() else {
                return false;
            };
            others
                .iter()
                .any(|other| !self.have_common(first, other, bound.class))
        })
    }

    /// Whether a supertype of both, or one of them, is a `bound` of itself.
    fn have_common(&self, first: &ClassType, second: &ClassType, bound: ItemLocation) -> bool {
        let is_known = |class: &ClassType| {
            self.types.hierarchy_complete(class.class) && !self.is_expect(class.class)
        };
        if first.class == second.class || !is_known(first) || !is_known(second) {
            return true;
        }
        let of_second = self.types.all_supertypes(second);
        self.types.all_supertypes(first).iter().any(|supertype| {
            let is_common = of_second.iter().any(|other| other.class == supertype.class);
            is_common
                && supertype.class != bound
                && self
                    .types
                    .as_supertype(&Ty::Class(supertype.clone()), bound)
                    .is_some()
        })
    }

    /// How the (typed) arguments fit their parameters, the callee's type
    /// parameters bound by `substitution` (unbound ones fit anything).
    fn arguments_fit_with(
        &self,
        shaped: &Shaped,
        arguments: &[Argument<'_>],
        substitution: &Substitution,
    ) -> Fit {
        let mut fit = Fit::Yes;
        for (argument, index) in arguments.iter().zip(&shaped.parameter_of) {
            let parameter = &shaped.candidate.signature.parameters[*index];
            let declared = parameter.ty.substitute(substitution);
            let argument_fit = match &argument.value {
                // semadex: `f(*all)` is no call of `f(all: List<Int>)`.
                _ if argument.spread && !parameter.vararg => Fit::No,
                _ if argument.spread => Fit::Unknown,
                ArgumentValue::Typed {
                    ty,
                    integer_literal,
                } => {
                    if *integer_literal && self.takes_integer_literal(&declared) {
                        Fit::Yes
                    } else if let Some(bounds_fit) =
                        self.bounds_fit(ty, &declared, &shaped.candidate.signature.type_parameters)
                    {
                        bounds_fit
                    } else {
                        self.types.fits(ty, &declared)
                    }
                }
                ArgumentValue::Lambda(node) => self.lambda_fits(*node, &declared),
                ArgumentValue::Pending(_) => Fit::Unknown,
            };
            fit = fit.and(argument_fit);
        }
        if fit != Fit::No
            && self.breaks_own_bound(&shaped.candidate, &shaped.parameter_of, arguments)
        {
            return Fit::No;
        }
        fit
    }

    /// Integer literals become `Long`, `Short` or `Byte` where one is
    /// expected.
    fn takes_integer_literal(&self, expected: &Ty) -> bool {
        let Some(class) = expected.class() else {
            return false;
        };
        ["Int", "Long", "Short", "Byte"].iter().any(|name| {
            matches!(self.types.builtin(name), Ty::Class(builtin) if builtin.class == class.class)
        })
    }

    /// Whether a lambda can be passed where `expected` is: a function type
    /// taking as many parameters as it declares (`it` counts as one or
    /// none), or something it may convert to.
    fn lambda_fits(&self, node: SyntaxNode<'_>, expected: &Ty) -> Fit {
        let function = match expected {
            Ty::Function(function) => (**function).clone(),
            Ty::Class(class) => match self.types.functional_interface_type(class) {
                Some(function) => function,
                None => return self.lambda_fits_class(class),
            },
            Ty::Nothing { .. } => return Fit::No,
            Ty::TypeParameter { .. } | Ty::Unknown | Ty::Error => return Fit::Unknown,
        };
        let declared = declared_lambda_parameters(node);
        let fits = match declared {
            // `{ … }` takes no parameter, or one as `it`.
            None => function.parameters.len() <= 1,
            Some(count) => count == function.parameters.len(),
        };
        if fits { Fit::Yes } else { Fit::No }
    }

    /// A lambda where a class that isn't a functional interface is
    /// expected: only `Any` and the function types' own classes may take
    /// one.
    fn lambda_fits_class(&self, class: &crate::ty::ClassType) -> Fit {
        let tree = hir_def::item_tree(self.db, class.class.container);
        let name = tree.item(class.class.item).name;
        let is_kotlin = tree
            .package
            .segments()
            .first()
            .is_some_and(|first| first.as_str() == "kotlin");
        let may_be_function = is_kotlin
            && (name.as_str() == "Any"
                || name.as_str().starts_with("Function")
                || name.as_str().starts_with("KFunction"));
        if may_be_function {
            Fit::Unknown
        } else {
            Fit::No
        }
    }

    /// Infers the arguments not inferred yet, without expected types.
    fn type_pending(&mut self, arguments: &mut [Argument<'_>]) {
        for argument in arguments.iter_mut() {
            if let ArgumentValue::Pending(node) = argument.value {
                let ty = self.expression(node, None);
                argument.value = ArgumentValue::Typed {
                    ty,
                    integer_literal: is_integer_literal(node),
                };
            }
        }
    }

    /// Infers every argument not inferred yet, lambdas included.
    pub(super) fn type_remaining(&mut self, arguments: &mut [Argument<'_>]) {
        self.type_pending(arguments);
        for argument in arguments.iter_mut() {
            if let ArgumentValue::Lambda(node) = argument.value {
                let ty = self.function_value(node, None, None);
                argument.value = ArgumentValue::Typed {
                    ty,
                    integer_literal: false,
                };
            }
        }
    }

    /// Calls a value of function type: arguments inferred against its
    /// parameters (its receiver first, when it has one).
    fn invoke(&mut self, function: Option<FunctionType>, arguments: &mut [Argument<'_>]) -> Ty {
        let Some(function) = function else {
            self.type_remaining(arguments);
            return Ty::Unknown;
        };
        let parameters: Vec<Ty> = function
            .receiver
            .iter()
            .chain(function.parameters.iter())
            .cloned()
            .collect();
        let offset = parameters.len().saturating_sub(
            arguments
                .iter()
                .filter(|argument| argument.name.is_none())
                .count(),
        );
        for (index, argument) in arguments.iter_mut().enumerate() {
            let expected = parameters.get(index + offset).cloned();
            match argument.value {
                ArgumentValue::Pending(node) => {
                    let ty = self.expression(node, expected.as_ref());
                    argument.value = ArgumentValue::Typed {
                        ty,
                        integer_literal: false,
                    };
                }
                ArgumentValue::Lambda(node) => {
                    let ty = self.function_value(node, expected.as_ref(), None);
                    argument.value = ArgumentValue::Typed {
                        ty,
                        integer_literal: false,
                    };
                }
                ArgumentValue::Typed { .. } => {}
            }
        }
        function.result
    }

    /// A lambda or anonymous function argument.
    fn function_value(
        &mut self,
        node: SyntaxNode<'_>,
        expected: Option<&Ty>,
        label: Option<Name>,
    ) -> Ty {
        match node.kind() {
            "lambda_literal" => self.lambda(node, expected, label),
            _ => self.expression(node, expected),
        }
    }

    // --- arguments --------------------------------------------------------

    /// A call suffix's arguments (the trailing lambda last) and explicit
    /// type arguments.
    fn arguments_of<'tree>(&self, suffix: SyntaxNode<'tree>) -> (Vec<Argument<'tree>>, Vec<Ty>) {
        let mut arguments = Vec::new();
        let mut type_arguments = Vec::new();
        for part in named_children(suffix) {
            match part.kind() {
                "type_arguments" => {
                    for projection in named_children(part) {
                        let ty = self
                            .type_child(projection)
                            .map(|written| self.written_type(written))
                            .unwrap_or(Ty::Unknown);
                        type_arguments.push(ty);
                    }
                }
                "value_arguments" => {
                    // semadex: the rest of an object's supertypes, which the
                    // grammar takes for arguments, comes with the object.
                    let mut rest = Vec::new();
                    for argument in
                        named_children(part).filter(|child| child.kind() == "value_argument")
                    {
                        if rest.contains(&argument) {
                            continue;
                        }
                        rest.extend(syntax::ast::kotlin::object_continued(argument));
                        if let Some(parsed) = self.argument(argument) {
                            arguments.push(parsed);
                        }
                    }
                }
                "annotated_lambda" => {
                    if let Some(lambda) =
                        named_children(part).find(|child| child.kind() == "lambda_literal")
                    {
                        arguments.push(Argument {
                            name: None,
                            label: None,
                            value: ArgumentValue::Lambda(lambda),
                            spread: false,
                            trailing: true,
                            written: Some(lambda),
                            operator: None,
                        });
                    }
                }
                _ => {}
            }
        }
        (arguments, type_arguments)
    }

    fn argument<'tree>(&self, node: SyntaxNode<'tree>) -> Option<Argument<'tree>> {
        let children: Vec<SyntaxNode<'tree>> = named_children(node).collect();
        let is_named = has_token(node, "=") && children.len() >= 2;
        let name = is_named.then(|| self.name(children[0]));
        let label = is_named.then(|| children[0]);
        let mut value = *children.last()?;
        let mut spread = false;
        if value.kind() == "spread_expression" {
            spread = true;
            value = named_children(value).last()?;
        }
        let lambda_node = match value.kind() {
            "lambda_literal" | "anonymous_function" => Some(value),
            "annotated_lambda" => {
                named_children(value).find(|child| child.kind() == "lambda_literal")
            }
            _ => None,
        };
        Some(Argument {
            name,
            label,
            value: match lambda_node {
                Some(lambda) => ArgumentValue::Lambda(lambda),
                None => ArgumentValue::Pending(value),
            },
            spread,
            trailing: false,
            written: Some(value),
            operator: None,
        })
    }

    // --- callable references ----------------------------------------------

    /// `::name`, `Type::name`, `value::name`.
    pub(super) fn callable_reference(&mut self, node: SyntaxNode<'_>) -> Ty {
        let children: Vec<SyntaxNode<'_>> = named_children(node).collect();
        let Some(&name_node) = children
            .iter()
            .rev()
            .find(|child| child.kind() == "simple_identifier")
        else {
            return self.class_literal(node, &children);
        };
        let name = self.name(name_node);
        let receiver = children
            .iter()
            .find(|child| child.start_byte() < name_node.start_byte())
            .copied();
        // semadex: the grammar calls a bare name before `::` a type, whatever
        // it is: `repository::save`.
        let named_value = receiver
            .filter(|receiver| receiver.kind() == "type_identifier")
            .and_then(|receiver| self.value_before_reference(receiver));
        let is_value = named_value.is_some();
        let receiver_type = named_value.or_else(|| {
            receiver.map(|receiver| match receiver.kind() {
                "type_identifier" | "user_type" | "nullable_type" => self.written_type(receiver),
                _ => self.expression(receiver, None),
            })
        });
        let names_type = !is_value && receiver.is_some_and(|node| self.names_type(node));
        if self.probed(name_node) {
            let before = receiver_type.clone();
            self.capture_after(before.map(|ty| super::Qualifier::Reference(ty, names_type)));
        }
        let mut is_static = false;
        let declarations: Vec<ItemLocation> = match &receiver_type {
            Some(receiver_type) => {
                let class = names_type
                    .then(|| receiver_type.class())
                    .flatten()
                    .map(|class| class.class);
                let found = self.referable(receiver_type, class, name);
                is_static = found.1;
                found.0
            }
            None => {
                if let Some(local) = self.lookup_local(name) {
                    let ty = self.local_type(local);
                    self.record(name_node, Reference::Local(local), ty.clone());
                    return ty;
                }
                let levels = self.simple_levels(name, name_node.start_byte());
                let mut found = self.first_level_locations(&levels, name);
                if found.is_empty()
                    && let Some((location, _)) = self.reference_property(name)
                {
                    found.push(location);
                }
                found
            }
        };
        match &declarations[..] {
            [] => {
                let site = match &receiver_type {
                    Some(receiver_type) => NameSite::Member(receiver_type.clone()),
                    None => NameSite::Scope,
                };
                self.record_unresolved(name_node, site)
            }
            [only] => {
                let receiver_type = receiver_type.as_ref().filter(|_| !is_static);
                let mut ty = self.reference_type(*only, receiver_type);
                // semadex: a value's own function doesn't take the value again.
                let is_bound = receiver.is_some() && !names_type
                    || receiver_type.and_then(Ty::class).is_some_and(|class| {
                        use hir_def::item_tree::ClassKind::{CompanionObject, Object};
                        matches!(
                            self.item_kind(class.class),
                            ItemKind::Class(Object | CompanionObject)
                        )
                    });
                if let Ty::Function(function) = &mut ty
                    && is_bound
                {
                    function.receiver = None;
                }
                self.record(name_node, Reference::Declaration(*only), ty.clone());
                ty
            }
            several => {
                self.record(
                    name_node,
                    Reference::Candidates(several.into()),
                    Ty::Unknown,
                );
                Ty::Unknown
            }
        }
    }

    /// semadex: the type of the value that the bare name before a `::` is,
    /// `None` for a type's name.
    fn value_before_reference(&mut self, node: SyntaxNode<'_>) -> Option<Ty> {
        let name = self.name(node);
        if self.lookup_value_local(name).is_none() {
            // A type of the name isn't judged here, and a name that is nothing
            // may be a type parameter.
            let is_property = matches!(self.written_type(node), Ty::Error)
                && (self.property_in_scope(name) || self.top_level_property(name).is_some());
            if !is_property {
                return None;
            }
        }
        match self.identifier(node) {
            super::expressions::Typed::Value(ty) => Some(ty),
            _ => None,
        }
    }

    /// semadex: whether a receiver or a class around has a property `name`.
    fn property_in_scope(&mut self, name: Name) -> bool {
        let around = self.static_scopes.clone().into_iter();
        let types: Vec<Ty> = (0..self.receivers.len())
            .map(|index| self.receiver_type(index))
            .chain(around.map(|class| Ty::Class(self.types.self_type(class))))
            .collect();
        types.iter().any(|ty| self.property_of(ty, name).is_some())
    }

    /// semadex: what `receiver::name` can mean, and whether it is no member
    /// of a value: `System::getenv`, `Result::Success`, and what the
    /// companion object of `class` has.
    pub(super) fn referable(
        &mut self,
        receiver_type: &Ty,
        class: Option<ItemLocation>,
        name: Name,
    ) -> (Vec<ItemLocation>, bool) {
        let mut found: Vec<ItemLocation> = self
            .types
            .members_named(receiver_type, name)
            .into_iter()
            .map(|member| member.location)
            .collect();
        if found.is_empty() {
            found.extend(
                self.property_of(receiver_type, name)
                    .map(|(location, _)| location),
            );
        }
        if found.is_empty() {
            let levels = self.receiver_levels(receiver_type);
            found.extend(self.first_level_locations(&levels, name));
        }
        let Some(class) = class.filter(|_| found.is_empty()) else {
            return (found, false);
        };
        found.extend(self.types.static_members_named(class, name));
        if found.is_empty() {
            let levels = self.static_levels(class);
            found.extend(self.first_level_locations(&levels, name));
        }
        if found.is_empty()
            && let Some(instance) = self.types.object_instance(class)
        {
            found.extend(
                self.property_of(&Ty::Class(instance), name)
                    .map(|(location, _)| location),
            );
        }
        let is_static = !found.is_empty();
        (found, is_static)
    }

    /// Whether what is before `::` is a type: `V::open`, not `v::open`.
    fn names_type(&self, node: SyntaxNode<'_>) -> bool {
        matches!(
            node.kind(),
            "type_identifier" | "user_type" | "nullable_type"
        )
    }

    /// `Type::class` (and `value::class`): a `KClass` of the type.
    fn class_literal(&mut self, node: SyntaxNode<'_>, children: &[SyntaxNode<'_>]) -> Ty {
        if !has_token(node, "class") {
            return Ty::Unknown;
        }
        let Some(&receiver) = children.first() else {
            return Ty::Unknown;
        };
        let named_value = Some(receiver)
            .filter(|receiver| receiver.kind() == "type_identifier")
            .and_then(|receiver| self.value_before_reference(receiver));
        let class = match (named_value, receiver.kind()) {
            (Some(value), _) => value.non_null(),
            (None, "type_identifier" | "user_type" | "nullable_type") => {
                self.written_type(receiver)
            }
            _ => self.expression(receiver, None).non_null(),
        };
        crate::lower::builtin(
            self.db,
            self.file,
            crate::lower::KnownPackage::KotlinReflect,
            "KClass",
            vec![class],
        )
    }

    /// A property a bare `::name` can mean: of an implicit receiver, or
    /// top-level.
    fn reference_property(&mut self, name: Name) -> Option<(ItemLocation, Ty)> {
        for index in (0..self.receivers.len()).rev() {
            let receiver = self.receiver_type(index);
            if let Some(found) = self.property_of(&receiver, name) {
                return Some(found);
            }
        }
        // semadex: `::topLevel`
        self.top_level_property(name)
    }

    fn first_level_locations(&mut self, levels: &[Level], name: Name) -> Vec<ItemLocation> {
        for level in levels {
            let candidates = self.level_candidates(level, name);
            if !candidates.is_empty() {
                let mut locations: Vec<ItemLocation> = Vec::new();
                for candidate in candidates {
                    let location = candidate.callable.location();
                    if !locations.contains(&location) {
                        locations.push(location);
                    }
                }
                return locations;
            }
        }
        Vec::new()
    }

    /// The function type of a reference to a single declaration.
    fn reference_type(&self, location: ItemLocation, receiver: Option<&Ty>) -> Ty {
        if self.item_kind(location) != ItemKind::Function {
            return Ty::Unknown;
        }
        let Some(signature) = self.types.signature(Callable::Function(location)) else {
            return Ty::Unknown;
        };
        // semadex: `storage::get` of a `Storage<String>` gives a `String`.
        let name = hir_def::item_tree(self.db, location.container)
            .item(location.item)
            .name;
        let substitution = receiver
            .into_iter()
            .flat_map(|receiver| self.types.members_named(receiver, name))
            .find(|member| member.location == location)
            .map(|member| member.substitution)
            .unwrap_or_default();
        let erase_all = |ty: &Ty| erase(&ty.substitute(&substitution), &signature.type_parameters);
        Ty::Function(Box::new(FunctionType {
            receiver: receiver
                .cloned()
                .or(signature.receiver.as_ref().map(erase_all)),
            parameters: signature
                .parameters
                .iter()
                .map(|parameter| erase_all(&parameter.ty))
                .collect(),
            result: erase_all(&signature.result),
            suspend: false,
            nullability: crate::Nullability::NotNull,
        }))
    }
}

/// Matches arguments to `signature`'s parameters: positional ones in order
/// (a `vararg` takes all that follow), named ones by name, a trailing
/// lambda to the last. `None` when they don't match: too many, an unknown
/// name, a parameter given twice, or one without a default left out.
/// Whether a function takes the type arguments written (`f<T>(…)`): as
/// many as it declares, or none written. Kotlin doesn't call a function
/// with type arguments it has no parameters for.
fn takes_type_arguments(candidate: &Candidate, type_arguments: &[Ty]) -> bool {
    let is_function = matches!(candidate.callable, Callable::Function(_));
    type_arguments.is_empty()
        || !is_function
        || candidate.signature.type_parameters.len() == type_arguments.len()
}

fn match_arguments(
    signature: &CallableSignature,
    arguments: &[Argument<'_>],
) -> Option<Vec<usize>> {
    let parameters = &signature.parameters;
    // On the stack: a call's parameters are a handful.
    let mut given: smallvec::SmallVec<[bool; 16]> = smallvec::smallvec![false; parameters.len()];
    let mut parameter_of = Vec::with_capacity(arguments.len());
    let mut position = 0;
    for argument in arguments {
        let index = if argument.trailing {
            // semadex: a `vararg` takes no lambda after the parentheses.
            let last = parameters.len().checked_sub(1)?;
            if parameters[last].vararg {
                return None;
            }
            last
        } else if let Some(name) = argument.name {
            if signature.java {
                return None;
            }
            let index = parameters
                .iter()
                .position(|parameter| parameter.name == name)?;
            // A named argument in its own position counts as positional for
            // the ones after it (`f(a = 1, 2)`).
            // semadex: a `vararg` named takes the one value, an array.
            if index == position {
                position += 1;
            }
            index
        } else {
            let index = position;
            let parameter: &ParameterSignature = parameters.get(index)?;
            if !parameter.vararg {
                position += 1;
            }
            index
        };
        if given[index] && !parameters[index].vararg {
            return None;
        }
        given[index] = true;
        parameter_of.push(index);
    }
    let all_given = parameters
        .iter()
        .zip(&given)
        .all(|(parameter, given)| *given || parameter.has_default || parameter.vararg);
    all_given.then_some(parameter_of)
}

/// How many distinct parameters the arguments went to — counted in place:
/// a call's arguments are a handful.
fn dedup_count(parameter_of: &[usize]) -> usize {
    parameter_of
        .iter()
        .enumerate()
        .filter(|(position, parameter)| !parameter_of[..*position].contains(parameter))
        .count()
}

/// How many parameters a lambda declares; `None` when it declares none
/// (taking zero, or one as `it`).
fn declared_lambda_parameters(node: SyntaxNode<'_>) -> Option<usize> {
    if node.kind() != "lambda_literal" {
        return None;
    }
    named_children(node)
        .find(|child| child.kind() == "lambda_parameters")
        .map(|parameters| named_children(parameters).count())
}

fn is_integer_literal(node: SyntaxNode<'_>) -> bool {
    match node.kind() {
        "integer_literal" | "hex_literal" | "bin_literal" => true,
        "prefix_expression" => named_children(node).last().is_some_and(is_integer_literal),
        _ => false,
    }
}

/// `ty` with the type parameters in `parameters` — a callee's, not bound
/// by its call — made unknown.
pub(super) fn erase(ty: &Ty, parameters: &[TypeParameterId]) -> Ty {
    if parameters.is_empty() {
        return ty.clone();
    }
    let mut unknown = Substitution::default();
    for parameter in parameters {
        unknown.insert(*parameter, Ty::Unknown);
    }
    ty.substitute(&unknown)
}

/// Where a name looked up on `receiver` is: a member of its type, a
/// class's static, a package's declaration.
fn name_site(receiver: &Typed) -> NameSite {
    match receiver {
        Typed::Value(receiver_type) => NameSite::Member(receiver_type.clone()),
        Typed::Class(class) => NameSite::Static(*class),
        Typed::Package(_) => NameSite::Package,
    }
}

/// semadex: whether `other` is `own` with other names for its type
/// parameters, `generics`; `names` has what each stands for so far.
fn is_renamed(
    own: &Ty,
    other: &Ty,
    generics: &[TypeParameterId],
    names: &mut FxHashMap<TypeParameterId, Ty>,
) -> bool {
    match (own, other) {
        (
            Ty::TypeParameter { nullability, .. },
            Ty::TypeParameter {
                parameter,
                nullability: other_nullability,
            },
        ) if generics.contains(parameter) => {
            nullability == other_nullability
                && names.entry(*parameter).or_insert_with(|| own.clone()) == own
        }
        (Ty::Class(own), Ty::Class(other)) => {
            own.class == other.class
                && own.nullability == other.nullability
                && own.arguments.len() == other.arguments.len()
                && own
                    .arguments
                    .iter()
                    .zip(&other.arguments)
                    .all(|(own, other)| is_renamed(own, other, generics, names))
        }
        (Ty::Unknown | Ty::Error, _) => false,
        _ => own == other,
    }
}

#[cfg(test)]
mod tests {
    use super::dedup_count;

    #[test]
    fn distinct_parameters_are_counted_once_each() {
        assert_eq!(dedup_count(&[]), 0);
        assert_eq!(dedup_count(&[2]), 1);
        assert_eq!(
            dedup_count(&[0, 1, 1, 1, 3, 0]),
            3,
            "a vararg takes several arguments"
        );
    }
}
