//! The walk's state — scopes, implicit receivers, what's been found — and
//! the declarations and statements it walks through.

use base_db::{SourceDatabase, SourceFile};
use hir_def::ItemLocation;
use hir_def::item_tree::{ItemKind, Modifiers};
use hir_def::resolver::top_level_levels;
use intern::Name;
use rustc_hash::{FxHashMap, FxHashSet};

use super::body_facts::BodyFacts;
use super::flow::Flow;
use super::narrowing::Narrowed;
use super::type_mismatches::Requirement;
use syntax::ast::AstNode;
use syntax::ast::kotlin::{
    ClassParameter, FunctionDeclaration, ParameterBinding, PropertyDeclaration,
};
use syntax::{Parse, SyntaxNode, TextRange, has_token, named_children};

use super::{
    ArgumentMismatch, Certainty, InferenceResult, Local, LocalId, LocalKind, NameSite,
    NullCheckKind, RedundantNullCheck, Reference, ResolvedName, UnresolvedName, UnsafeCall,
};
use crate::members::Types;
use crate::ty::{FunctionType, Nullability, Ty};

/// How deep expressions nest before the walk gives up on them.
pub(super) const MAX_DEPTH: u32 = 160;

/// Names compiler plugins generate, which the model doesn't know: a miss
/// on one says nothing.
const PLUGIN_GENERATED_NAMES: &[&str] = &["serializer"];

/// One level of local names. What's narrowed isn't kept here but in the
/// flow (see `flow`), which outlives blocks.
#[derive(Default)]
struct Scope {
    kind: ScopeKind,
    names: Vec<(Name, LocalId)>,
    /// A declaration's own scope (a function, an initializer): the flow
    /// outside it, put back when it ends — its smart casts stay inside.
    outer_flow: Option<Flow>,
}

/// What a scope belongs to, where that decides what's visible through it.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(super) enum ScopeKind {
    #[default]
    Block,
    /// A class's primary constructor parameters: seen by its initializers,
    /// not by its functions.
    ConstructorParameters,
    /// A function's (or accessor's) own scope.
    Function,
    /// semadex: the primary constructor's parameters of a class in a body:
    /// its functions see those that are properties.
    LocalConstructorParameters,
    /// semadex: what a class in a body, or an anonymous object, declares.
    LocalMembers,
}

/// A value members can be used on without naming it: `this` of a class or
/// of a lambda with a receiver.
#[derive(Clone)]
pub(super) struct ImplicitReceiver {
    pub(super) ty: Ty,
    /// What `this@label` calls it: the class's or the function's name.
    pub(super) label: Option<Name>,
    pub(super) super_of: SuperOf,
    /// How many local scopes were open when it came into scope: locals of
    /// those are outside it, and its members hide them.
    pub(super) scope_depth: usize,
    /// semadex: whether it is a class in a body or an anonymous object. Its
    /// type isn't known, but what it has is: its own members are in a scope,
    /// and what it inherits is a receiver of its own before it. Where the class
    /// starts.
    pub(super) of_local_class: Option<u32>,
}

/// What `super` means where a receiver is in scope.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum SuperOf {
    /// A class body: the class's direct supertypes.
    Class(ItemLocation),
    /// An object literal's body: its supertype, which is its receiver's
    /// type.
    ObjectLiteral,
    /// semadex: a class in a body, or an anonymous object with members of its own: the
    /// `inherited` receivers before it.
    LocalClass { inherited: usize },
    /// No `super` of its own: an extension's or a lambda's receiver, a
    /// companion's, a smart-cast `this`.
    Nothing,
}

/// semadex: a local function whose body isn't walked yet.
#[derive(Clone)]
struct DeclaredFunction {
    local: LocalId,
    has_known_result: bool,
}

pub(crate) struct Inferrer<'db> {
    pub(super) types: Types<'db>,
    pub(super) db: &'db dyn SourceDatabase,
    pub(super) file: SourceFile,
    pub(super) parse: &'db Parse,
    /// Where the walked tree sits in the file.
    placement: super::placement::Placement,
    scopes: Vec<Scope>,
    pub(super) receivers: Vec<ImplicitReceiver>,
    pub(super) result: InferenceResult,
    pub(super) depth: u32,
    /// semadex: the classes declared in function bodies so far, and where
    /// their names mean them.
    local_classes: Vec<(Name, TextRange)>,
    pub(super) builders: Vec<super::builders::Builder>,
    /// semadex: what the bodies of those and of anonymous objects declare,
    /// by the start of the class.
    local_class_members: FxHashMap<u32, Vec<(Name, LocalId)>>,
    /// semadex: the names of theirs that can't be told from what they inherit.
    unclear_members: FxHashSet<(u32, Name)>,
    /// How many scopes of unknown shape enclose the walk.
    uncertain_scopes: u32,
    /// semadex: what the plain `return`s of the function around gave.
    pub(super) returned: Vec<Ty>,
    /// semadex: classes whose Java statics are in scope though `this` isn't:
    /// the supertypes of `object : Base(…)`, in the arguments.
    pub(super) static_scopes: Vec<ItemLocation>,
    /// For completion: the position whose scope to capture.
    pub(super) probe: Option<super::completion::Probe>,
    /// What a plain `return` returns from, innermost last.
    pub(super) return_targets: Vec<ReturnTarget>,
    /// Locals whose type is the compiler's for certain: written, or the
    /// type of an initializer that is (see `examinable`).
    pub(super) certain_locals: FxHashSet<LocalId>,
    /// semadex: what was said of the parts of the expression being judged.
    pub(super) judged: super::judged::Judged,
    /// semadex: those of whose type at least the class is certain.
    pub(super) one_class_locals: FxHashSet<LocalId>,
    /// semadex: where the expression being inferred starts.
    pub(super) at: u32,
    /// semadex: whether the type of what the call resolved next is called on
    /// is the compiler's (see `examinable`).
    pub(super) certain_receiver: bool,
    /// semadex: whether the call resolved next is one overload of several.
    pub(super) guessed_call: bool,
    /// semadex: which parameters of the lambda inferred next have a type
    /// that is certain, by the function it is passed to.
    pub(super) certain_lambda_parameters: Vec<bool>,
    /// semadex: what the value of the lambda inferred next must be.
    pub(super) lambda_requirement: Option<Requirement>,
    /// Where a call was resolved without every argument known to fit, or
    /// chosen among several: by the start of its name.
    pub(super) uncertain_calls: FxHashSet<u32>,
    /// semadex: those of them that give one class whichever overload is meant.
    pub(super) one_class_calls: FxHashSet<u32>,
    /// semadex: what the call resolved last calls.
    pub(super) called: Vec<ItemLocation>,
    pub(super) indexed_target: Option<super::implicit_calls::IndexedTarget>,
    /// semadex: the lambdas, by their start, whose value has the type inferred
    /// here for certain: that of a call with a type for it, `let { it.length }`.
    pub(super) certain_lambdas: FxHashSet<u32>,
    /// What the data flow knows here (see `flow`).
    pub(super) flow: Flow,
    /// The loops around, innermost last, collecting the ways that leave
    /// them by `break` and go on by `continue`.
    pub(super) loops: Vec<super::flow::LoopFrame>,
    /// `val chain = info?.let { … }`: `chain` not null means `info` isn't.
    not_null_implies: FxHashMap<LocalId, Vec<Narrowed>>,
    /// Each stable property path read, by number.
    pub(super) property_paths: Vec<super::property_paths::PropertyPath>,
    pub(super) path_ids: FxHashMap<
        (super::property_paths::PathRoot, ItemLocation),
        super::narrowing::PropertyPathId,
    >,
    /// What the checks after inference need of it (see `validation`).
    pending: super::validation::Pending,
    /// The flow each lambda (by its start) ends with: what holds after a
    /// call that surely runs it in place (`run { x!! }`); dead when it
    /// always leaves the function around (`apply { return x }`).
    pub(super) lambda_ends: FxHashMap<u32, Flow>,
    /// How the data flow saw each property read, by its name's start.
    pub(super) property_reads: FxHashMap<u32, super::property_paths::PropertyRead>,
    /// `val ready = x != null`: what `ready` being true or false narrows.
    pub(super) condition_aliases: FxHashMap<LocalId, super::narrowing::Narrowing>,
}

/// What a plain `return` (no label) inside it returns from.
#[derive(Clone)]
pub(super) enum ReturnTarget {
    /// A function or anonymous function, with the type it writes.
    Function(Option<Ty>),
    /// A lambda: a `return` in it leaves the function around it (an inline
    /// lambda's) — whether it may isn't modelled.
    Lambda,
}

impl<'db> Inferrer<'db> {
    /// An inferrer of `parse`, `file`'s whole tree.
    pub(crate) fn new(
        db: &'db dyn SourceDatabase,
        file: SourceFile,
        parse: &'db Parse,
    ) -> Inferrer<'db> {
        Self::placed(db, file, parse, super::placement::Placement::file(db, file))
    }

    /// An inferrer of `parse`, which sits in `file` as `placement` says.
    pub(crate) fn placed(
        db: &'db dyn SourceDatabase,
        file: SourceFile,
        parse: &'db Parse,
        placement: super::placement::Placement,
    ) -> Inferrer<'db> {
        let is_whole_file = matches!(placement, super::placement::Placement::File { .. });
        Inferrer {
            types: Types::new(db, file),
            db,
            file,
            parse,
            placement,
            scopes: vec![Scope::default()],
            receivers: Vec::new(),
            result: InferenceResult::default(),
            depth: 0,
            // A script's implicit receivers (Gradle's DSL) aren't modelled.
            static_scopes: Vec::new(),
            returned: Vec::new(),
            local_classes: Vec::new(),
            builders: Vec::new(),
            local_class_members: FxHashMap::default(),
            unclear_members: FxHashSet::default(),
            uncertain_scopes: u32::from(is_whole_file && is_script_of_a_tool(db, file, parse)),
            probe: None,
            return_targets: Vec::new(),
            certain_locals: FxHashSet::default(),
            judged: super::judged::Judged::default(),
            one_class_locals: FxHashSet::default(),
            at: u32::MAX,
            lambda_requirement: None,
            certain_receiver: false,
            guessed_call: false,
            certain_lambda_parameters: Vec::new(),
            uncertain_calls: FxHashSet::default(),
            one_class_calls: FxHashSet::default(),
            called: Vec::new(),
            indexed_target: None,
            certain_lambdas: FxHashSet::default(),
            flow: Flow::default(),
            loops: Vec::new(),
            not_null_implies: FxHashMap::default(),
            property_paths: Vec::new(),
            path_ids: FxHashMap::default(),
            property_reads: FxHashMap::default(),
            lambda_ends: FxHashMap::default(),
            pending: super::validation::Pending::default(),
            condition_aliases: FxHashMap::default(),
        }
    }

    /// What inference found, with the checks that need only that run on
    /// it.
    pub(crate) fn finish(mut self) -> InferenceResult {
        let findings = super::validation::validate(&self.facts(), &self.pending);
        self.result.add_findings(findings);
        self.result
    }

    /// `receiver.member` where the receiver may be null and the data flow
    /// doesn't follow it: whether anything around checks it is told after
    /// inference.
    pub(super) fn record_unfollowed_receiver(
        &mut self,
        receiver: SyntaxNode<'_>,
        call: UnsafeCall,
    ) {
        let unfollowed = super::validation::UnfollowedReceiver {
            receiver: super::validation::NodeSpan::of(receiver),
            call,
        };
        self.pending
            .unfollowed_receivers
            .insert(unfollowed.call.range.start, unfollowed);
    }

    /// The type of the subject of the `when` at `node`, for the checks
    /// after inference.
    pub(super) fn record_when_subject(&mut self, node: SyntaxNode<'_>, subject_type: &Ty) {
        self.pending
            .when_subjects
            .insert(node.start_byte() as u32, subject_type.clone());
    }

    /// Whether `node`'s branches cover every case of `subject_type`
    /// without its `else`.
    pub(super) fn covers_all_cases(&self, node: SyntaxNode<'_>, subject_type: &Ty) -> bool {
        self.facts().covers_all_cases(node, subject_type)
    }

    // --- names and text -------------------------------------------------

    pub(super) fn text(&self, node: SyntaxNode<'_>) -> &'db str {
        &self.parse.text()[node.byte_range()]
    }

    pub(super) fn name(&self, node: SyntaxNode<'_>) -> Name {
        Name::new(self.text(node).trim_matches('`'))
    }

    /// The workspace declaration a node declares.
    pub(super) fn item_of(&self, node: SyntaxNode<'_>) -> Option<ItemLocation> {
        let range = TextRange {
            start: self.original_offset(node.start_byte() as u32),
            end: self.original_offset(node.end_byte() as u32),
        };
        self.placement
            .item_spanning(range)
            .map(|index| ItemLocation::in_file(self.file, index))
    }

    pub(super) fn item_kind(&self, location: ItemLocation) -> ItemKind {
        hir_def::item_tree(self.db, location.container)
            .item(location.item)
            .kind
    }

    /// Whether the classes declaring `candidates` (a class standing for its
    /// constructors, or a member) are written whole: a constructor or
    /// method Lombok adds isn't among the ones written. (What a supertype
    /// that doesn't resolve may declare is the receivers' question.)
    pub(super) fn declaring_classes_written_whole(&self, candidates: &[ItemLocation]) -> bool {
        candidates.iter().all(|candidate| {
            let tree = hir_def::item_tree(self.db, candidate.container);
            let item = tree.item(candidate.item);
            let declaring_class = match item.kind {
                ItemKind::Class(_) => Some(item),
                _ => item.parent.map(|parent| tree.item(parent)),
            };
            declaring_class.is_none_or(|class| !class.modifiers.contains(Modifiers::ADDED_MEMBERS))
        })
    }

    /// Whether every level `name` could still come from beyond the ones
    /// searched is known: Kotlin goes on to the imports and libraries when
    /// no candidate found so far takes a call's arguments, so a call no
    /// candidate fits is a fact only when they're all known — no import of
    /// the name is broken, no library is missing.
    pub(super) fn imported_names_known(&self, name: Name) -> bool {
        hir_def::resolver::imported_scope_known(self.db, self.file)
            && !hir_def::resolver::import_of_name_unresolved(self.db, self.file, name)
    }

    /// The top-level declarations named `name` this file sees, by level.
    pub(super) fn top_level(&mut self, name: Name) -> std::sync::Arc<[Vec<ItemLocation>]> {
        top_level_levels(self.db, self.file, name)
    }

    /// A type written in this file.
    pub(super) fn written_type(&self, node: SyntaxNode<'_>) -> Ty {
        if self.names_local_class(node) {
            return Ty::Unknown;
        }
        self.facts().written_type(node)
    }

    fn is_local_class(&self, name: Name, offset: usize) -> bool {
        self.local_classes
            .iter()
            .any(|(local, block)| *local == name && block.contains(offset))
    }

    /// semadex: whether the type written at `node` mentions a class of the
    /// function around, which isn't modelled: it isn't the class of the same
    /// name that the file imports.
    fn names_local_class(&self, node: SyntaxNode<'_>) -> bool {
        !self.local_classes.is_empty()
            && syntax::descendants(node)
                .filter(|part| part.kind() == "type_identifier")
                .any(|part| self.is_local_class(self.name(part), part.start_byte()))
    }

    /// What the type name `path` written at `offset` of the walked text
    /// refers to.
    pub(super) fn resolve_type_path_at(
        &self,
        path: &intern::Path,
        offset: usize,
    ) -> hir_def::resolver::Resolution {
        let first = path.segments().first();
        if first.is_some_and(|first| self.is_local_class(*first, offset)) {
            return hir_def::resolver::Resolution::Unresolved;
        }
        self.placement
            .resolve_type_path(self.db, self.file, path, offset)
    }

    /// What's inferred so far, for the checks that read only that.
    pub(super) fn facts(&self) -> BodyFacts<'_, 'db> {
        BodyFacts {
            db: self.db,
            file: self.file,
            parse: self.parse,
            placement: &self.placement,
            types: &self.types,
            result: &self.result,
        }
    }

    pub(super) fn type_child<'tree>(&self, node: SyntaxNode<'tree>) -> Option<SyntaxNode<'tree>> {
        named_children(node).find(|child| syntax::ast::kotlin::is_type(*child))
    }

    // --- recording ------------------------------------------------------

    pub(super) fn record(&mut self, name: SyntaxNode<'_>, reference: Reference, ty: Ty) {
        let start = name.start_byte() as u32;
        let is_qualified = name
            .parent()
            .is_some_and(|parent| parent.kind() == "navigation_suffix");
        // A lambda inferred again overwrites what was said of its names.
        if matches!(reference, Reference::Declaration(_))
            && !is_qualified
            && (self.in_uncertain_scope() || !self.receivers_known())
        {
            self.result.uncertain_names.insert(start);
        } else {
            self.result.uncertain_names.remove(&start);
        }
        self.result
            .names
            .insert(name.start_byte() as u32, ResolvedName { reference, ty });
    }

    /// What was recorded for the name `node`, if anything.
    pub(super) fn recorded_at(&self, node: SyntaxNode<'_>) -> Option<ResolvedName> {
        self.result.names.get(&(node.start_byte() as u32)).cloned()
    }

    /// semadex: the type of what `kotlin` gives a script by `name`.
    pub(super) fn given_to_script(&self, name: Name) -> Option<Ty> {
        if !is_script_by_itself(self.db, self.file) {
            return None;
        }
        let (package, class, arguments) = match name.as_str() {
            "args" => {
                let string = self.types.builtin("String");
                (crate::lower::KnownPackage::Kotlin, "Array", vec![string])
            }
            "__FILE__" | "__SCRIPT_FILE__" => {
                (crate::lower::KnownPackage::JavaIo, "File", Vec::new())
            }
            _ => return None,
        };
        Some(crate::lower::builtin(
            self.db, self.file, package, class, arguments,
        ))
    }

    /// Records that nothing has the name `name` at `site`; the name's
    /// value is an error.
    pub(super) fn record_unresolved(&mut self, name: SyntaxNode<'_>, site: NameSite) -> Ty {
        let spelled = self.name(name);
        let certainty = if self.is_of_unsure(name) {
            Certainty::Uncertain
        } else {
            self.lookup_certainty(spelled, &site)
        };
        self.result.unresolved.push(UnresolvedName {
            range: TextRange::of(name),
            name: spelled,
            site,
            certainty,
        });
        Ty::Error
    }

    /// semadex: whether `name` is a member of a value that is more than its
    /// type here says (after `x is Int || x is Long`, a `Number`).
    fn is_of_unsure(&self, name: SyntaxNode<'_>) -> bool {
        let receiver = name
            .parent()
            .filter(|suffix| suffix.kind() == "navigation_suffix")
            .and_then(|suffix| suffix.parent())
            .and_then(|navigation| named_children(navigation).next());
        receiver
            .and_then(|receiver| self.narrowable(receiver))
            .is_some_and(|narrowed| self.is_unsure(narrowed))
    }

    pub(super) fn record_local_override(&mut self, name: TextRange, overridden: Vec<ItemLocation>) {
        let is_known = |known: &(TextRange, Box<[ItemLocation]>)| known.0 == name;
        if !overridden.is_empty() && !self.result.local_overrides.iter().any(is_known) {
            self.result.local_overrides.push((name, overridden.into()));
        }
    }

    pub(super) fn record_local_class_finding(
        &mut self,
        finding: crate::declaration_checks::DeclarationFinding,
    ) {
        // A lambda's body may be inferred more than once.
        if !self.result.local_class_findings.contains(&finding) {
            self.result.local_class_findings.push(finding);
        }
    }

    pub(super) fn record_missing_operator(&mut self, missing: super::MissingOperator) {
        let at = (missing.range.start, missing.range.end);
        self.result.missing_operators.insert(at, missing);
    }

    pub(super) fn record_argument_mismatch(&mut self, mismatch: ArgumentMismatch) {
        self.result.argument_mismatches.push(mismatch);
    }

    /// Records `check` when `value`'s type can't be null: after smart
    /// casts for a value that can't change (a `val`, a parameter, a stable
    /// property), whose narrowing is the compiler's; as declared for a
    /// `var` (one a lambda or a loop writes isn't smart-cast).
    pub(super) fn check_null_check(
        &mut self,
        value: SyntaxNode<'_>,
        inferred: &Ty,
        kind: NullCheckKind,
        range: TextRange,
    ) {
        let follows_smart_casts = self
            .narrowable(value)
            .is_some_and(|narrowed| self.is_stable(narrowed) && !self.is_unsure(narrowed));
        let declared = if follows_smart_casts {
            inferred.clone()
        } else {
            self.type_before_smart_casts(value, inferred)
        };
        // A call's value is judged only when its type is the compiler's:
        // a generic call's may come from a projection this model drops
        // (`first()` of a `MutableList<in Int>` is an `Int?` there).
        let uncertain_call = value.kind() == "call_expression" && !self.examinable(value);
        if declared.is_never_null() && !uncertain_call {
            self.result.redundant_null_checks.push(RedundantNullCheck {
                kind,
                range,
                ty: declared,
            });
        }
    }

    /// `value`'s type as declared: a local's own, not one a smart cast gave
    /// it; anything else's as inferred.
    fn type_before_smart_casts(&self, value: SyntaxNode<'_>, inferred: &Ty) -> Ty {
        match value.kind() {
            "parenthesized_expression" => match named_children(value).next() {
                Some(inner) => self.type_before_smart_casts(inner, inferred),
                None => Ty::Unknown,
            },
            "simple_identifier" => match self.recorded_at(value).map(|name| name.reference) {
                Some(Reference::Local(local)) => self.result.locals[local.0 as usize].ty.clone(),
                Some(_) => self
                    .declared_property_type(value)
                    .unwrap_or_else(|| inferred.clone()),
                None => Ty::Unknown,
            },
            "navigation_expression" => super::property_paths::property_name(value)
                .and_then(|name| self.declared_property_type(name))
                .map(|declared| {
                    // `a?.b`: null when `a` is.
                    let read_safely = inferred.nullability() == Nullability::Nullable;
                    if read_safely {
                        declared.nullable()
                    } else {
                        declared
                    }
                })
                .unwrap_or_else(|| inferred.clone()),
            _ => inferred.clone(),
        }
    }

    pub(super) fn record_unsafe_call(&mut self, call: UnsafeCall) {
        self.result.unsafe_calls.push(call);
    }

    pub(super) fn argument_mismatch_count(&self) -> usize {
        self.result.argument_mismatches.len()
    }

    /// semadex: takes back what was said of a call that means something else:
    /// the calls after the first `kept`, and its `arguments`.
    pub(super) fn retract_mismatches(
        &mut self,
        kept: usize,
        arguments: &[super::call::Argument<'_>],
    ) {
        self.result.argument_mismatches.truncate(kept);
        for written in arguments.iter().filter_map(|argument| argument.written) {
            let start = written.start_byte() as u32;
            self.result.type_mismatches.remove(&start);
        }
    }

    pub(super) fn record_type_mismatch(
        &mut self,
        start: u32,
        mismatch: Option<super::TypeMismatch>,
    ) {
        self.result.type_mismatches.insert(start, mismatch);
    }

    pub(super) fn record_type_operation(
        &mut self,
        start: u32,
        finding: Option<super::TypeOperationFinding>,
    ) {
        self.result.type_operations.insert(start, finding);
    }

    /// Whether a lookup of `name` at `site`, here, searched everything there
    /// is: no scope of unknown shape around, every receiver's class
    /// hierarchy resolved, and not a name compiler plugins generate.
    pub(super) fn lookup_certainty(&self, name: Name, site: &NameSite) -> Certainty {
        let generated_by_plugin = PLUGIN_GENERATED_NAMES.contains(&name.as_str());
        let is_local_class = self.local_classes.iter().any(|(local, _)| *local == name);
        if is_local_class || self.uncertain_scopes > 0 || generated_by_plugin {
            return Certainty::Uncertain;
        }
        let receivers_known = self
            .receivers
            .iter()
            .enumerate()
            .all(|(index, _)| self.is_fully_known(&self.receiver_type(index)));
        if *site == NameSite::Constructor {
            return Certainty::Certain;
        }
        let site_known = match site {
            NameSite::Member(receiver) => self.is_fully_known(receiver),
            NameSite::Static(class) => self.types.hierarchy_complete(*class),
            NameSite::Scope | NameSite::Package | NameSite::Constructor => true,
        };
        if receivers_known && site_known {
            Certainty::Certain
        } else {
            Certainty::Uncertain
        }
    }

    /// A type whose members are all known: not unknown, and every
    /// supertype in its hierarchy resolves (a type parameter's: its
    /// bounds').
    fn is_fully_known(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Unknown | Ty::Error => false,
            Ty::Class(class) => self.types.hierarchy_complete(class.class),
            // A bound that is another type parameter is judged where that
            // one is used (bounds may refer to each other in a cycle).
            Ty::TypeParameter { parameter, .. } => self
                .types
                .type_parameter_bounds(*parameter)
                .iter()
                .all(|bound| match bound {
                    Ty::TypeParameter { .. } => true,
                    other => self.is_fully_known(other),
                }),
            Ty::Function(_) | Ty::Nothing { .. } => true,
        }
    }

    /// Enters a scope whose shape isn't known (a lambda that may have a
    /// receiver); names missed inside it are uncertain.
    pub(super) fn enter_uncertain_scope(&mut self) {
        self.uncertain_scopes += 1;
    }

    pub(super) fn leave_uncertain_scope(&mut self) {
        self.uncertain_scopes -= 1;
    }

    // --- scopes ---------------------------------------------------------

    pub(super) fn push_scope(&mut self) {
        self.scopes.push(Scope::default());
    }

    /// A function's or constructor's scope: a declaration of its own,
    /// whose smart casts stay inside.
    pub(super) fn push_scope_of(&mut self, kind: ScopeKind) {
        let isolated = kind != ScopeKind::Block;
        self.scopes.push(Scope {
            kind,
            outer_flow: isolated.then(|| self.flow.clone()),
            ..Scope::default()
        });
    }

    /// A block scope whose smart casts stay inside: a member property's
    /// initializer.
    pub(super) fn push_isolated_scope(&mut self) {
        self.scopes.push(Scope {
            outer_flow: Some(self.flow.clone()),
            ..Scope::default()
        });
    }

    pub(super) fn pop_scope(&mut self) {
        let popped = self.scopes.pop();
        if let Some(outer) = popped.and_then(|scope| scope.outer_flow) {
            self.flow = outer;
        }
        if self.scopes.is_empty() {
            self.scopes.push(Scope::default());
        }
    }

    pub(super) fn declare(
        &mut self,
        name: Name,
        name_range: TextRange,
        ty: Ty,
        kind: LocalKind,
    ) -> LocalId {
        let id = LocalId(self.result.locals.len() as u32);
        self.result.locals.push(Local {
            name,
            name_range,
            ty,
            kind,
        });
        self.result.local_declarations.insert(name_range.start, id);
        self.scopes
            .last_mut()
            .expect("there's always a scope")
            .names
            .push((name, id));
        id
    }

    /// Declares the local a `simple_identifier` node names.
    pub(super) fn declare_node(
        &mut self,
        name: SyntaxNode<'_>,
        ty: Ty,
        kind: LocalKind,
    ) -> LocalId {
        let spelled = self.name(name);
        self.declare(spelled, TextRange::of(name), ty, kind)
    }

    /// The local `name` means here. Kotlin looks at the locals of the
    /// declaration it's in before any implicit receiver; a primary
    /// constructor's parameters, seen by an initializer, are outside that
    /// declaration, so a receiver that came into scope inside it hides them
    /// (`channel` in `val receiver = produce { channel.send(x) }` is the
    /// `ProducerScope`'s, not the constructor parameter's).
    pub(super) fn lookup_local(&self, name: Name) -> Option<LocalId> {
        self.lookup_local_where(name, |_| true)
    }

    /// The local a name means as a value: a local function is called or
    /// referenced (`::name`), never read as a value, so a variable of the
    /// name in an outer scope is the one (`var cookie` beside `fun
    /// Builder.cookie()`).
    pub(super) fn lookup_value_local(&self, name: Name) -> Option<LocalId> {
        self.lookup_local_where(name, |kind| kind != LocalKind::Function)
    }

    fn lookup_local_where(
        &self,
        name: Name,
        accepts: impl Fn(LocalKind) -> bool,
    ) -> Option<LocalId> {
        let (local, depth, kind) = self.innermost_local(name, &accepts)?;
        // semadex: a lambda in the class with a receiver of its own.
        if matches!(
            kind,
            ScopeKind::LocalMembers | ScopeKind::LocalConstructorParameters
        ) {
            let hidden = self
                .receivers
                .iter()
                .enumerate()
                .filter(|(_, receiver)| receiver.scope_depth > depth + 1)
                .any(|(index, receiver)| {
                    let ty = self.receiver_type(index);
                    match ty {
                        Ty::Unknown => receiver.of_local_class.is_none(),
                        _ => !self.types.members_named(&ty, name).is_empty(),
                    }
                });
            return (!hidden).then_some(local);
        }
        if kind != ScopeKind::ConstructorParameters {
            return Some(local);
        }
        // semadex: those of a class around one that isn't `inner`.
        let of_unreachable_class = (0..self.receivers.len())
            .any(|index| self.receivers[index].scope_depth == depth && self.is_out_of_reach(index));
        if of_unreachable_class {
            return None;
        }
        let hidden = self
            .receivers
            .iter()
            // A lambda's receiver comes right after the lambda's scope, a
            // class's right before its constructor parameters': only a
            // receiver of a scope nested in theirs hides them.
            .enumerate()
            .filter(|(_, receiver)| receiver.scope_depth > depth + 1)
            .any(|(index, _)| {
                !self
                    .types
                    .members_named(&self.receiver_type(index), name)
                    .is_empty()
            });
        if hidden { None } else { Some(local) }
    }

    /// Whether any scope around declares a local `name`, visible here or
    /// not: a receiver's member of that name is then ambiguous (which one
    /// wins depends on nesting rules not all modelled).
    /// A constructor's `val` parameter doesn't count: it's the property.
    pub(super) fn any_local_named(&self, name: Name) -> bool {
        self.scopes.iter().any(|scope| {
            scope.names.iter().any(|(declared, local)| {
                *declared == name && self.local_kind(*local) != LocalKind::PropertyParameter
            })
        })
    }

    /// Whether every implicit receiver's class is known: a lambda's `T.()`
    /// receiver may have members of any name.
    pub(super) fn receivers_known(&self) -> bool {
        self.receivers
            .iter()
            .enumerate()
            .all(|(index, _)| matches!(self.receiver_type(index), Ty::Class(_)))
    }

    /// The innermost local named `name`, the depth of its scope and the
    /// scope's kind.
    fn innermost_local(
        &self,
        name: Name,
        accepts: &impl Fn(LocalKind) -> bool,
    ) -> Option<(LocalId, usize, ScopeKind)> {
        let mut inside_function = false;
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            let hidden = inside_function && scope.kind == ScopeKind::ConstructorParameters;
            if !hidden
                && let Some((_, id)) = scope.names.iter().rev().find(|(declared, id)| {
                    *declared == name
                        && accepts(self.result.locals[id.0 as usize].kind)
                        && !(inside_function && self.is_only_for_initializers(scope, *id))
                })
            {
                return Some((*id, depth, scope.kind));
            }
            inside_function |= scope.kind == ScopeKind::Function;
        }
        None
    }

    /// semadex: a parameter of a local class's constructor that is no
    /// property: its functions don't see it.
    fn is_only_for_initializers(&self, scope: &Scope, local: LocalId) -> bool {
        scope.kind == ScopeKind::LocalConstructorParameters
            && self.local_kind(local) != LocalKind::PropertyParameter
    }

    pub(super) fn local_declaration(&self, local: LocalId) -> &Local {
        self.result.local(local)
    }

    /// Every local visible here, innermost first; a shadowed one left out.
    pub(super) fn visible_locals(&self) -> Vec<LocalId> {
        let mut visible: Vec<LocalId> = Vec::new();
        let mut seen: Vec<Name> = Vec::new();
        let mut inside_function = false;
        for scope in self.scopes.iter().rev() {
            let hidden = inside_function && scope.kind == ScopeKind::ConstructorParameters;
            if !hidden {
                for (name, id) in scope.names.iter().rev() {
                    let is_out = inside_function && self.is_only_for_initializers(scope, *id);
                    if !is_out && !seen.contains(name) {
                        seen.push(*name);
                        visible.push(*id);
                    }
                }
            }
            inside_function |= scope.kind == ScopeKind::Function;
        }
        visible
    }

    /// A local's type here: its declared or inferred type, or what a smart
    /// cast in force narrowed it to.
    /// What a `vararg` parameter is in its function: an `IntArray` for
    /// `vararg Int` (a primitive's own array), else an `Array<T>`.
    fn vararg_array(&self, element: &Ty) -> Ty {
        const PRIMITIVES: [&str; 8] = [
            "Int", "Long", "Short", "Byte", "Char", "Boolean", "Float", "Double",
        ];
        let primitive = PRIMITIVES.into_iter().find(|name| {
            matches!(
                (self.types.builtin(name), element),
                (Ty::Class(primitive), Ty::Class(class))
                    if primitive.class == class.class && class.nullability == Nullability::NotNull
            )
        });
        match primitive {
            Some(name) => self.types.builtin(&format!("{name}Array")),
            None => crate::lower::builtin(
                self.db,
                self.file,
                crate::lower::KnownPackage::Kotlin,
                "Array",
                vec![element.clone()],
            ),
        }
    }

    /// semadex: whether `location` is private in a class or file this code
    /// isn't in: a name means it only when it can mean nothing else.
    pub(super) fn is_private_elsewhere(&self, location: ItemLocation) -> bool {
        let tree = hir_def::item_tree(self.db, location.container);
        let item = tree.item(location.item);
        let unknown_place = self.at == u32::MAX;
        if unknown_place || item.visibility != hir_def::item_tree::Visibility::Private {
            return false;
        }
        match location.container {
            hir_def::ItemContainer::File(file) if file == self.file => {
                item.parent.is_some_and(|owner| {
                    let owner = match tree.item(owner) {
                        companion
                            if companion.kind
                                == ItemKind::Class(
                                    hir_def::item_tree::ClassKind::CompanionObject,
                                ) =>
                        {
                            companion.parent.unwrap_or(owner)
                        }
                        _ => owner,
                    };
                    !self
                        .placement
                        .is_inside(self.db, file, owner, self.at as usize)
                })
            }
            _ => true,
        }
    }

    /// semadex: whether `location` is protected and no class around has it.
    pub(super) fn is_protected_elsewhere(&self, location: ItemLocation) -> bool {
        let tree = hir_def::item_tree(self.db, location.container);
        let item = tree.item(location.item);
        let Some(owner) = item.parent else {
            return false;
        };
        let owner = ItemLocation {
            container: location.container,
            item: owner,
        };
        // Java's is for the whole package.
        let is_shared = || {
            let own = hir_def::item_tree(self.db, hir_def::ItemContainer::File(self.file));
            crate::members::is_java(self.db, owner) && own.package == tree.package
        };
        item.visibility == hir_def::item_tree::Visibility::Protected
            && !is_shared()
            && !self.receivers.iter().any(|receiver| {
                // The receiver of a lambda is no class around.
                let SuperOf::Class(around) = receiver.super_of else {
                    return false;
                };
                around == owner
                    || !self.types.hierarchy_complete(around)
                    || self
                        .types
                        .all_supertypes(&self.types.self_type(around))
                        .iter()
                        .any(|above| above.class == owner)
            })
    }

    /// semadex: where a local's name is declared.
    pub(super) fn local_range(&self, local: LocalId) -> TextRange {
        self.result.locals[local.0 as usize].name_range
    }

    /// Records that `local`'s type is the compiler's, unless it's unknown.
    pub(super) fn mark_certain_if_known(&mut self, local: LocalId, ty: &Ty) {
        if !ty.is_unknown() {
            self.certain_locals.insert(local);
        }
    }

    /// Inside a lambda whose receiver isn't known, or the like: a name may
    /// be that receiver's member rather than what it resolved to here.
    pub(super) fn in_uncertain_scope(&self) -> bool {
        self.uncertain_scopes > 0
    }

    pub(super) fn local_kind(&self, local: LocalId) -> LocalKind {
        self.result.locals[local.0 as usize].kind
    }

    /// A local's type as declared, before any smart cast.
    pub(super) fn local_declared_type(&self, local: LocalId) -> Ty {
        self.result.locals[local.0 as usize].ty.clone()
    }

    /// Whether a local's declaration writes its type: `var count: Int`, a
    /// constructor's `var` parameter — not `var count = 1`.
    pub(super) fn local_declaration_writes_type(&self, local: LocalId) -> bool {
        let declared = &self.result.locals[local.0 as usize];
        match declared.kind {
            LocalKind::PropertyParameter => true,
            LocalKind::Variable => {
                let range = declared.name_range;
                self.parse
                    .root()
                    .named_descendant_for_byte_range(range.start as usize, range.end as usize)
                    .and_then(|name| name.parent())
                    .filter(|declaration| declaration.kind() == "variable_declaration")
                    .is_some_and(|declaration| self.type_child(declaration).is_some())
            }
            _ => false,
        }
    }

    pub(super) fn local_type(&self, local: LocalId) -> Ty {
        self.narrowed_type(Narrowed::Local(local))
    }

    /// The values a local narrowed to not null vouches for: what its
    /// initializer's safe chain went through, transitively.
    pub(super) fn implied_not_null(&self, narrowings: &[(Narrowed, Ty)]) -> Vec<(Narrowed, Ty)> {
        if self.not_null_implies.is_empty() {
            return Vec::new();
        }
        let mut implied: Vec<(Narrowed, Ty)> = Vec::new();
        let mut pending: Vec<Narrowed> = narrowings
            .iter()
            .filter(|(_, ty)| self.excludes_null(ty))
            .map(|(narrowed, _)| *narrowed)
            .collect();
        while let Some(current) = pending.pop() {
            let Narrowed::Local(local) = current else {
                continue;
            };
            for vouched in self.not_null_implies.get(&local).into_iter().flatten() {
                if implied.iter().any(|(known, _)| known == vouched) {
                    continue;
                }
                implied.push((*vouched, self.narrowed_type(*vouched).non_null()));
                pending.push(*vouched);
            }
        }
        implied
    }

    /// Remembers what `local`, a `val` initialized by a condition, narrows
    /// where it's used as one (`val ready = x != null; if (ready) x.f()`):
    /// of a `var`, until it's assigned again (see `forget_aliased`).
    fn remember_condition_alias(&mut self, local: LocalId, narrowing: super::narrowing::Narrowing) {
        let kept = |narrowings: Vec<(Narrowed, Ty)>, inferrer: &Self| -> Vec<(Narrowed, Ty)> {
            narrowings
                .into_iter()
                .filter(|(narrowed, _)| {
                    let reassignable = matches!(
                        narrowed,
                        Narrowed::Local(local) if inferrer.local_kind(*local) == LocalKind::Variable
                    );
                    inferrer.is_stable(*narrowed) || reassignable
                })
                .collect()
        };
        let alias = super::narrowing::Narrowing {
            when_true: kept(narrowing.when_true, self),
            when_false: kept(narrowing.when_false, self),
        };
        self.condition_aliases.insert(local, alias);
    }

    /// `variable` is assigned: what a condition said of its old value no
    /// longer holds.
    pub(super) fn forget_aliased(&mut self, variable: LocalId) {
        let assigned = Narrowed::Local(variable);
        for alias in self.condition_aliases.values_mut() {
            alias
                .when_true
                .retain(|(narrowed, _)| *narrowed != assigned);
            alias
                .when_false
                .retain(|(narrowed, _)| *narrowed != assigned);
        }
    }

    /// A value that can't change once set: a `val`, a parameter, `this`,
    /// or a stable property of one (only those get a path).
    pub(super) fn is_stable(&self, narrowed: Narrowed) -> bool {
        match narrowed {
            Narrowed::Local(local) => matches!(
                self.local_kind(local),
                LocalKind::Value
                    | LocalKind::Parameter
                    | LocalKind::LambdaParameter
                    | LocalKind::ImplicitIt
            ),
            Narrowed::Property(_) | Narrowed::Receiver(_) => true,
        }
    }

    /// Remembers that `local`, a `val` whose initializer is a safe chain
    /// through values that can't change (`val chain = info?.let { … }`),
    /// is not null only when they aren't.
    fn remember_not_null_implication(&mut self, local: LocalId, initializer: SyntaxNode<'_>) {
        let vouched: Vec<Narrowed> = self
            .not_null_chain(initializer)
            .into_iter()
            .map(|(narrowed, _)| narrowed)
            .filter(|narrowed| self.is_stable(*narrowed) && *narrowed != Narrowed::Local(local))
            .collect();
        if !vouched.is_empty() {
            self.not_null_implies.insert(local, vouched);
        }
    }

    /// semadex: whether the implicit receiver at `index` is the instance of a
    /// class around one that has no such instance: a nested class that isn't
    /// `inner`, a companion.
    pub(super) fn is_out_of_reach(&self, index: usize) -> bool {
        if !matches!(self.receivers[index].super_of, SuperOf::Class(_)) {
            return false;
        }
        let nested =
            self.receivers[index + 1..]
                .iter()
                .find_map(|receiver| match receiver.super_of {
                    SuperOf::Class(class) => Some(class),
                    _ => None,
                });
        nested.is_some_and(|class| {
            let tree = hir_def::item_tree(self.db, class.container);
            let item = tree.item(class.item);
            matches!(item.kind, hir_def::item_tree::ItemKind::Class(_))
                && !item.modifiers.contains(Modifiers::INNER)
        })
    }

    pub(super) fn push_receiver(&mut self, ty: Ty, label: Option<Name>) {
        self.receivers.push(ImplicitReceiver {
            ty,
            label,
            super_of: SuperOf::Nothing,
            scope_depth: self.scopes.len(),
            of_local_class: None,
        });
    }

    /// A class body's (or an object literal's) `this`, which `super` refers
    /// past.
    pub(super) fn push_body_receiver(&mut self, ty: Ty, label: Option<Name>, super_of: SuperOf) {
        self.receivers.push(ImplicitReceiver {
            ty,
            label,
            super_of,
            scope_depth: self.scopes.len(),
            of_local_class: None,
        });
    }

    pub(super) fn pop_receiver(&mut self) {
        self.receivers.pop();
    }

    // --- declarations ---------------------------------------------------

    /// Walks every declaration of the file.
    pub(crate) fn file_declarations(&mut self) {
        let root = self.parse.root();
        if is_script(self.parse) {
            self.script_statements(root);
        } else {
            for child in named_children(root) {
                self.declaration(child);
            }
        }
        self.annotations(TextRange::of(root));
    }

    /// semadex: what a script does, in order, then its functions and classes,
    /// which see the names that a `val (a, b) = …` after them gives.
    fn script_statements(&mut self, root: SyntaxNode<'_>) {
        let mut declared = Vec::new();
        let mut skipped = None;
        for child in named_children(root) {
            if skipped == Some(child) {
                continue;
            }
            match child.kind() {
                "class_declaration" | "object_declaration" | "function_declaration" => {
                    declared.push(child);
                }
                "property_declaration" => {
                    let is_destructuring = named_children(child)
                        .any(|part| part.kind() == "multi_variable_declaration");
                    if is_destructuring {
                        self.local_property(child);
                    } else {
                        self.declaration(child);
                    }
                }
                kind if is_statement(kind) => {
                    skipped = loose_body(child);
                    self.statement(child);
                }
                _ => {}
            }
        }
        self.at = u32::MAX;
        self.flow = Flow::default();
        for node in declared {
            self.declaration(node);
        }
    }

    /// Walks a unit's snippet (see `units`): the declaration `node` in the
    /// classes around it — or, for the file's own unit, what's at its top
    /// level — then the annotations of its own text, `own`.
    pub(crate) fn unit_declarations(&mut self, node: Option<SyntaxNode<'_>>, own: TextRange) {
        let Some(node) = node else {
            self.file_declarations();
            return;
        };
        self.enter_enclosing_classes(node);
        self.declaration(node);
        // Annotations are walked as the whole file's are: outside every
        // declaration.
        self.receivers.clear();
        self.scopes.truncate(1);
        self.annotations(own);
    }

    /// Every annotation's arguments: `name =` labels mean the annotation's
    /// members, values are expressions. What's in scope there (a class's
    /// constants for its members' annotations) isn't tracked, so misses
    /// are uncertain.
    fn annotations(&mut self, within: TextRange) {
        let annotations: Vec<SyntaxNode<'_>> = syntax::descendants(self.parse.root())
            .filter(|node| node.kind() == "annotation")
            .filter(|node| within.contains_range(TextRange::of(*node)))
            .collect();
        let mut written = Vec::new();
        self.enter_uncertain_scope();
        for annotation in annotations {
            // semadex: `@Name` without arguments.
            if let Some(name) = named_children(annotation).find(|child| child.kind() == "user_type")
                && let Some(class) = self.written_type(name).class().map(|class| class.class)
            {
                written.push((name, class, Vec::new()));
            }
            let Some(invocation) =
                named_children(annotation).find(|child| child.kind() == "constructor_invocation")
            else {
                continue;
            };
            let class = named_children(invocation)
                .find(|child| child.kind() == "user_type")
                .and_then(|written| self.written_type(written).class().map(|class| class.class));
            let mut given = Vec::new();
            for arguments in
                named_children(invocation).filter(|child| child.kind() == "value_arguments")
            {
                for argument in
                    named_children(arguments).filter(|child| child.kind() == "value_argument")
                {
                    let children: Vec<SyntaxNode<'_>> = named_children(argument).collect();
                    let is_named = has_token(argument, "=") && children.len() >= 2;
                    if let (true, Some(class)) = (is_named, class) {
                        self.annotation_label(class, children[0]);
                    }
                    if let Some(value) = children.last() {
                        let ty = self.expression(*value, None);
                        given.push((is_named.then(|| self.name(children[0])), *value, ty));
                    }
                }
            }
            if let Some(class) = class
                && let Some(name) =
                    named_children(invocation).find(|child| child.kind() == "user_type")
            {
                written.push((name, class, given));
            }
        }
        self.leave_uncertain_scope();
        for (name, class, given) in written {
            self.check_annotation(name, class, &given);
        }
    }

    /// semadex: whether a Kotlin annotation gets what it needs, and values
    /// of the right type where they are written down as literals.
    fn check_annotation(
        &mut self,
        annotation: SyntaxNode<'_>,
        class: ItemLocation,
        given: &[(Option<Name>, SyntaxNode<'_>, Ty)],
    ) {
        if crate::members::is_java(self.db, class) || self.is_expect(class) {
            return;
        }
        let constructors = self.types.constructors(class);
        let [constructor] = &constructors[..] else {
            return;
        };
        let Some(signature) = self.types.signature(*constructor) else {
            return;
        };
        let mut missing: Vec<bool> = signature
            .parameters
            .iter()
            .map(|parameter| !parameter.has_default && !parameter.vararg)
            .collect();
        let mut position = 0;
        let mut fits = true;
        for (name, value, ty) in given {
            let index = match name {
                Some(name) => signature
                    .parameters
                    .iter()
                    .position(|parameter| parameter.name == *name),
                None => Some(position).filter(|index| *index < signature.parameters.len()),
            };
            let Some(index) = index else {
                fits = false;
                break;
            };
            let parameter = &signature.parameters[index];
            missing[index] = false;
            if name.is_none() && !parameter.vararg {
                position += 1;
            }
            let is_array = parameter.vararg && name.is_some();
            if value.kind().ends_with("literal")
                && value.kind() != "collection_literal"
                && !is_array
            {
                self.check_value(super::MismatchSite::Argument, *value, ty, &parameter.ty);
            }
        }
        if !fits || missing.contains(&true) {
            let range = named_children(annotation)
                .filter(|part| part.kind() == "type_identifier")
                .last()
                .map_or(TextRange::of(annotation), TextRange::of);
            self.record_argument_mismatch(ArgumentMismatch {
                range,
                candidates: Box::new([class]),
                reason: super::MismatchReason::NoneFits,
            });
        }
    }

    /// `name` of `@Annotation(name = …)`: the annotation's member (a Java
    /// annotation's method, a Kotlin one's constructor property).
    fn annotation_label(&mut self, class: ItemLocation, label: SyntaxNode<'_>) {
        let name = self.name(label);
        let tree = hir_def::item_tree(self.db, class.container);
        let member = tree
            .item(class.item)
            .children
            .iter()
            .find(|child| {
                let child = tree.item(**child);
                child.name == name
                    && matches!(child.kind, ItemKind::Function | ItemKind::Property { .. })
            })
            .map(|child| ItemLocation {
                container: class.container,
                item: *child,
            });
        if let Some(member) = member {
            self.record(label, Reference::Declaration(member), Ty::Unknown);
        }
    }

    /// The type of the declaration spanning `range`, inferred from its body.
    pub(crate) fn declaration_type(&mut self, range: TextRange) -> Ty {
        let root = self.parse.root();
        let Some(node) = root
            .descendant_for_byte_range(range.start as usize, range.end as usize)
            .and_then(|found| ancestor_spanning(found, range))
        else {
            return Ty::Unknown;
        };
        self.enter_enclosing_classes(node);
        match node.kind() {
            "function_declaration" => match function_result(node) {
                FunctionResult::Written(written) => self.written_type(written),
                FunctionResult::Block => self.types.builtin("Unit"),
                FunctionResult::Missing => Ty::Unknown,
                FunctionResult::Expression => self.function(node),
            },
            "property_declaration" => self.member_property(node),
            _ => Ty::Unknown,
        }
    }

    /// Pushes the receivers of the classes around `node`, outermost first.
    pub(super) fn enter_enclosing_classes(&mut self, node: SyntaxNode<'_>) {
        let mut classes = Vec::new();
        let mut current = node.parent();
        while let Some(ancestor) = current {
            if matches!(
                ancestor.kind(),
                "class_declaration" | "object_declaration" | "companion_object"
            ) {
                classes.push(ancestor);
            }
            current = ancestor.parent();
        }
        for class in classes.into_iter().rev() {
            if let Some(location) = self.item_of(class) {
                self.push_class_receivers(location);
            }
            // Its initializers see its constructor's parameters.
            self.push_scope_of(ScopeKind::ConstructorParameters);
            let constructor =
                named_children(class).find(|child| child.kind() == "primary_constructor");
            for parameter in constructor.into_iter().flat_map(|constructor| {
                named_children(constructor).filter(|child| child.kind() == "class_parameter")
            }) {
                let ty = self
                    .type_child(parameter)
                    .map(|written| self.written_type(written))
                    .unwrap_or(Ty::Unknown);
                if let Some(name) =
                    named_children(parameter).find(|child| child.kind() == "simple_identifier")
                {
                    self.declare_node(name, ty, class_parameter_kind(parameter));
                }
            }
        }
    }

    pub(super) fn declaration(&mut self, node: SyntaxNode<'_>) {
        match node.kind() {
            "class_declaration" | "object_declaration" | "companion_object" => self.class(node),
            "function_declaration" => {
                self.function(node);
            }
            "property_declaration" => {
                self.member_property(node);
            }
            "secondary_constructor" => self.secondary_constructor(node),
            "anonymous_initializer" => {
                for child in named_children(node) {
                    self.block(child);
                }
            }
            _ => {}
        }
    }

    /// `this` of the class, and of its companion object below it.
    /// `this` of the class, below it its companion object, and below that
    /// the companions of its superclasses (whose members a subclass uses
    /// unqualified too).
    fn push_class_receivers(&mut self, class: ItemLocation) -> usize {
        let mut pushed = 0;
        let mut companions: Vec<ItemLocation> = self.types.companion(class).into_iter().collect();
        for supertype in self
            .types
            .all_supertypes(&self.types.self_type(class))
            .iter()
            .skip(1)
        {
            companions.extend(self.types.companion(supertype.class));
        }
        for companion in companions.into_iter().rev() {
            let ty = Ty::Class(self.types.self_type(companion));
            self.push_receiver(ty, None);
            pushed += 1;
        }
        let tree = hir_def::item_tree(self.db, class.container);
        let label = tree.item(class.item).name;
        let ty = Ty::Class(self.types.self_type(class));
        self.push_body_receiver(ty, Some(label), SuperOf::Class(class));
        pushed + 1
    }

    fn class(&mut self, node: SyntaxNode<'_>) {
        let pushed = match self.item_of(node) {
            Some(class) => self.push_class_receivers(class),
            None => 0,
        };
        // semadex: a local class's members aren't modelled.
        let is_local = pushed == 0;
        if is_local {
            self.remember_local_class(node);
            self.enter_uncertain_scope();
        }
        let outer_receivers = self.receivers.len();
        self.push_scope_of(match is_local {
            true => ScopeKind::LocalConstructorParameters,
            false => ScopeKind::ConstructorParameters,
        });
        for child in named_children(node) {
            match child.kind() {
                "primary_constructor" => self.constructor_parameters(child),
                "delegation_specifier" | "delegation_specifiers" => {
                    // semadex: there is no `this` of the class yet, only the
                    // statics of a Java superclass.
                    let has_statics = is_local || self.extends_java(node);
                    let this = (!has_statics).then(|| self.receivers.pop()).flatten();
                    self.delegation(child);
                    self.receivers.extend(this);
                }
                "class_body" if is_local => {
                    let supertypes = self.supertypes_written_in(node);
                    let depth = self.scopes.len() - 1;
                    self.push_local_class_receivers(node, &supertypes, depth);
                    self.remember_members(node);
                    self.local_class_body(node, child, &supertypes);
                    self.receivers.truncate(outer_receivers);
                }
                "class_body" | "enum_class_body" => self.class_body(child),
                _ => {}
            }
        }
        if is_local {
            self.remember_members(node);
        }
        self.pop_scope();
        if is_local {
            self.check_local_class(node);
            self.leave_uncertain_scope();
        }
        for _ in 0..pushed {
            self.pop_receiver();
        }
    }

    fn supertypes_written_in(&self, class: SyntaxNode<'_>) -> Vec<Ty> {
        named_children(class)
            .filter(|child| child.kind().starts_with("delegation_specifier"))
            .flat_map(|child| match child.kind() {
                "delegation_specifiers" => named_children(child).collect(),
                _ => vec![child],
            })
            .filter_map(|specifier| {
                syntax::descendants(specifier).find(|part| part.kind() == "user_type")
            })
            .map(|written| self.written_type(written))
            .collect()
    }

    pub(super) fn scope_count(&self) -> usize {
        self.scopes.len()
    }

    /// semadex: what a class in a body, or an anonymous object, inherits, and then
    /// its own `this`, as of the scope at `depth`.
    pub(super) fn push_local_class_receivers(
        &mut self,
        class: SyntaxNode<'_>,
        supertypes: &[Ty],
        depth: usize,
    ) {
        let first = self.receivers.len();
        for supertype in supertypes {
            let Ty::Class(inherited) = supertype else {
                continue;
            };
            for above in self.types.all_supertypes(inherited).iter().rev() {
                if let Some(companion) = self.types.companion(above.class) {
                    let ty = Ty::Class(self.types.self_type(companion));
                    self.push_receiver(ty, None);
                }
            }
        }
        for supertype in supertypes {
            self.push_receiver(supertype.clone(), None);
        }
        let label = named_children(class)
            .find(|child| child.kind() == "type_identifier")
            .map(|name| self.name(name));
        let inherited = supertypes.len();
        self.push_body_receiver(Ty::Unknown, label, SuperOf::LocalClass { inherited });
        for receiver in &mut self.receivers[first..] {
            receiver.scope_depth = depth;
            receiver.of_local_class = Some(class.start_byte() as u32);
        }
    }

    /// semadex: the body of a class in a body or of an anonymous object, whose members have
    /// no items: they are locals of a scope around it. Left out is what
    /// can't be told apart by its name, and what overrides: that is the
    /// member it overrides.
    pub(super) fn local_class_body(
        &mut self,
        class: SyntaxNode<'_>,
        body: SyntaxNode<'_>,
        supertypes: &[Ty],
    ) {
        let members: Vec<SyntaxNode<'_>> = named_children(body).collect();
        let mut named: Vec<(Name, SyntaxNode<'_>)> = Vec::new();
        for member in &members {
            let declares = match member.kind() {
                "function_declaration" => Some(*member),
                "property_declaration" => {
                    named_children(*member).find(|child| child.kind() == "variable_declaration")
                }
                _ => None,
            };
            let name = declares.and_then(|declares| {
                named_children(declares).find(|child| child.kind() == "simple_identifier")
            });
            if let Some(name) = name {
                named.push((self.name(name), *member));
            }
        }
        let is_own = |(name, member): &(Name, SyntaxNode<'_>)| {
            let is_property = member.kind() == "property_declaration";
            let extends = is_property
                && PropertyDeclaration::new_unchecked(*member)
                    .receiver()
                    .is_some();
            let is_one = named.iter().filter(|(other, _)| other == name).count() == 1;
            is_one
                && !extends
                && !self.says_modifier(*member, "override")
                && supertypes
                    .iter()
                    .flat_map(|supertype| self.types.members_named(supertype, *name))
                    .all(|inherited| {
                        let kind = self.item_kind(inherited.location);
                        is_property == (kind == ItemKind::Function)
                    })
        };
        let own: Vec<SyntaxNode<'_>> = named
            .iter()
            .filter(|named| is_own(named))
            .map(|(_, member)| *member)
            .collect();
        let start = class.start_byte() as u32;
        for (name, member) in &named {
            if !own.contains(member) && !self.says_modifier(*member, "override") {
                self.unclear_members.insert((start, *name));
            }
        }
        self.push_scope_of(ScopeKind::LocalMembers);
        let mut functions = Vec::new();
        for member in &own {
            if member.kind() == "function_declaration" {
                functions.push((*member, self.declare_local_function(*member)));
            }
        }
        // Properties and initializers go in the order they are in, and see
        // what comes before them; functions see all.
        for member in &members {
            match member.kind() {
                "function_declaration" | "secondary_constructor" => {}
                "property_declaration" => {
                    let ty = self.member_property(*member);
                    if own.contains(member) {
                        self.declare_local_member(*member, &ty);
                    }
                }
                _ => self.declaration(*member),
            }
        }
        // Its own functions may be given others of the class.
        self.remember_members(class);
        // Those whose type is that of their value go first, for the others that call them.
        let has_known_result = |member: &SyntaxNode<'_>| {
            let declared = functions.iter().find(|(function, _)| function == member);
            declared
                .is_none_or(|(_, declared)| declared.as_ref().is_some_and(|it| it.has_known_result))
        };
        let (known, inferred): (Vec<&SyntaxNode<'_>>, Vec<&SyntaxNode<'_>>) =
            members.iter().partition(|member| has_known_result(member));
        for member in inferred.into_iter().chain(known) {
            let declared = functions.iter().find(|(function, _)| function == member);
            match (member.kind(), declared) {
                ("function_declaration", Some((_, Some(declared)))) => {
                    self.local_function_body(*member, declared.clone());
                }
                ("function_declaration" | "secondary_constructor", _) => self.declaration(*member),
                _ => {}
            }
        }
        self.pop_scope();
    }

    fn says_modifier(&self, declaration: SyntaxNode<'_>, modifier: &str) -> bool {
        named_children(declaration)
            .filter(|part| part.kind() == "modifiers")
            .any(|modifiers| syntax::descendants(modifiers).any(|part| self.text(part) == modifier))
    }

    fn declare_local_member(&mut self, property: SyntaxNode<'_>, ty: &Ty) {
        let name = named_children(property)
            .find(|child| child.kind() == "variable_declaration")
            .and_then(|variable| {
                named_children(variable).find(|child| child.kind() == "simple_identifier")
            });
        let Some(name) = name else { return };
        let is_var = named_children(property)
            .find(|child| child.kind() == "binding_pattern_kind")
            .is_some_and(|kind| has_token(kind, "var"));
        let may_change = is_var
            || !accessors(property).is_empty()
            || named_children(property).any(|part| part.kind() == "property_delegate")
            || self.says_modifier(property, "open");
        let kind = match may_change {
            true => LocalKind::MemberVariable,
            false => LocalKind::Value,
        };
        let is_written = named_children(property)
            .find(|child| child.kind() == "variable_declaration")
            .is_some_and(|variable| self.type_child(variable).is_some());
        let certain = is_written
            || initializer_of(property).is_some_and(|initializer| self.examinable(initializer));
        let local = self.declare_node(name, ty.clone(), kind);
        if certain {
            self.mark_certain_if_known(local, ty);
        }
    }

    /// semadex: `name` of the class in a body, or the anonymous object, that
    /// `receiver` is a value of.
    pub(super) fn local_member_of(&self, receiver: SyntaxNode<'_>, name: Name) -> Option<LocalId> {
        if receiver.kind() != "this_expression" {
            let class = self.local_class_of(receiver)?;
            let members = self.local_class_members.get(&(class.start_byte() as u32))?;
            return find_named(members, name);
        }
        let around = &self.receivers[self.this_receiver(receiver)?];
        around.of_local_class?;
        // The parameters of the constructor, and in them the members.
        let within = self.scopes.get(around.scope_depth..)?;
        within
            .iter()
            .take(2)
            .find_map(|scope| find_named(&self.own_members(scope), name))
    }

    /// semadex: of what the class that `receiver` is a value of inherits, the one type
    /// that has `member`.
    pub(super) fn inherited_by_local(&self, receiver: SyntaxNode<'_>, member: Name) -> Ty {
        let found = match receiver.kind() {
            "this_expression" => self.this_receiver(receiver).and_then(|index| {
                let class = self.receivers[index].of_local_class?;
                Some((class, self.supertypes_of_local(index)))
            }),
            _ => self
                .local_class_of(receiver)
                .map(|class| (class.start_byte() as u32, self.supertypes_written_in(class))),
        };
        let Some((class, supertypes)) = found else {
            return Ty::Unknown;
        };
        if supertypes.contains(&Ty::Unknown) || self.unclear_members.contains(&(class, member)) {
            return Ty::Unknown;
        }
        let mut having = supertypes
            .into_iter()
            .filter(|supertype| !self.types.members_named(supertype, member).is_empty());
        match (having.next(), having.next()) {
            (Some(only), None) => only,
            _ => Ty::Unknown,
        }
    }

    /// semadex: whether code gives a class in a body, or an anonymous object, that has
    /// members of its own.
    pub(super) fn is_of_local_class(&self, value: SyntaxNode<'_>) -> bool {
        match value.kind() {
            "this_expression" => self
                .this_receiver(value)
                .is_some_and(|index| self.receivers[index].of_local_class.is_some()),
            _ => self.local_class_of(value).is_some_and(|class| {
                self.local_class_members
                    .contains_key(&(class.start_byte() as u32))
            }),
        }
    }

    pub(super) fn supertypes_of_local(&self, receiver: usize) -> Vec<Ty> {
        match self.receivers[receiver].super_of {
            SuperOf::LocalClass { inherited } => self.receivers[receiver - inherited..receiver]
                .iter()
                .map(|receiver| receiver.ty.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// semadex: what a class has of `scope`, one of the two that its body is in.
    fn own_members(&self, scope: &Scope) -> Vec<(Name, LocalId)> {
        let is_member = |local: LocalId| match scope.kind {
            ScopeKind::LocalMembers => true,
            ScopeKind::LocalConstructorParameters => !self.is_only_for_initializers(scope, local),
            _ => false,
        };
        let named = scope.names.iter().copied();
        named.filter(|(_, local)| is_member(*local)).collect()
    }

    fn remember_members(&mut self, class: SyntaxNode<'_>) {
        let members = self.scopes.last().map(|scope| self.own_members(scope));
        let known = self
            .local_class_members
            .entry(class.start_byte() as u32)
            .or_default();
        for member in members.unwrap_or_default() {
            if !known.contains(&member) {
                known.push(member);
            }
        }
    }

    /// semadex: the class in a body, or the anonymous object, that code gives a
    /// value of: `L()`, a local that is one from the start, or says so.
    fn local_class_of<'tree>(&self, value: SyntaxNode<'tree>) -> Option<SyntaxNode<'tree>>
    where
        'db: 'tree,
    {
        self.local_class_declared_before(value, usize::MAX)
    }

    /// Follows only names that are declared before `limit`: in `val it = it`, the
    /// second one is another than what the name means here.
    fn local_class_declared_before<'tree>(
        &self,
        value: SyntaxNode<'tree>,
        limit: usize,
    ) -> Option<SyntaxNode<'tree>>
    where
        'db: 'tree,
    {
        let root = self.parse.root();
        let declared_as = |name: Name| {
            let local = self.lookup_local(name)?;
            let range = self.local_range(local);
            let declared = root
                .named_descendant_for_byte_range(range.start as usize, range.end as usize)?
                .parent()?;
            Some((self.local_kind(local), declared))
        };
        let class_named = |name: Name| match declared_as(name)? {
            (LocalKind::Class, class) => Some(class),
            _ => None,
        };
        match value.kind() {
            "object_literal" => Some(value),
            "parenthesized_expression" => {
                self.local_class_declared_before(named_children(value).next()?, limit)
            }
            "call_expression" => {
                let callee = named_children(value).next()?;
                let is_name = callee.kind() == "simple_identifier";
                class_named(self.name(is_name.then_some(callee)?))
            }
            "simple_identifier" => {
                let (kind, declared) = declared_as(self.name(value))?;
                if declared.start_byte() >= limit {
                    return None;
                }
                if let Some(written) = self.type_child(declared) {
                    let written = match written.kind() {
                        "nullable_type" => named_children(written).next()?,
                        _ => written,
                    };
                    return class_named(Name::new(self.text(written)));
                }
                let is_property = kind == LocalKind::Value || kind == LocalKind::MemberVariable;
                let property = declared.parent().filter(|_| is_property)?;
                self.local_class_declared_before(initializer_of(property)?, declared.start_byte())
            }
            _ => None,
        }
    }

    fn extends_java(&self, class: SyntaxNode<'_>) -> bool {
        self.item_of(class).is_some_and(|class| {
            self.types
                .all_supertypes(&self.types.self_type(class))
                .iter()
                .any(|supertype| crate::members::is_java(self.db, supertype.class))
        })
    }

    fn remember_local_class(&mut self, class: SyntaxNode<'_>) {
        let name = named_children(class).find(|child| child.kind() == "type_identifier");
        if let (Some(name), Some(block)) = (name, class.parent()) {
            let name = self.name(name);
            self.local_classes.push((name, TextRange::of(block)));
        }
    }

    /// The parameters are all declared before any default value is
    /// inferred: a name in a default means a parameter — even one declared
    /// after it — before a member of the class.
    fn constructor_parameters(&mut self, node: SyntaxNode<'_>) {
        let parameters: Vec<SyntaxNode<'_>> = named_children(node)
            .filter(|child| child.kind() == "class_parameter")
            .collect();
        let mut types = Vec::with_capacity(parameters.len());
        for parameter in &parameters {
            let ty = self
                .type_child(*parameter)
                .map(|written| self.written_type(written))
                .unwrap_or(Ty::Unknown);
            // semadex: `vararg val x: T` is an array.
            let is_vararg = named_children(*parameter)
                .filter(|child| child.kind() == "modifiers")
                .flat_map(named_children)
                .any(|modifier| has_token(modifier, "vararg"));
            let ty = match is_vararg {
                true => self.vararg_array(&ty),
                false => ty,
            };
            if let Some(name) =
                named_children(*parameter).find(|child| child.kind() == "simple_identifier")
            {
                let local = self.declare_node(name, ty.clone(), class_parameter_kind(*parameter));
                self.mark_certain_if_known(local, &ty);
            }
            types.push(ty);
        }
        for (parameter, ty) in parameters.iter().zip(&types) {
            let default = named_children(*parameter)
                .skip_while(|child| !syntax::ast::kotlin::is_type(*child))
                .nth(1);
            if let Some(default) = default {
                let requirement = Requirement::new(super::MismatchSite::Initializer, ty);
                self.required(default, Some(ty), requirement);
            }
        }
    }

    /// A supertype list: constructor calls' arguments and `by` delegates.
    pub(super) fn delegation(&mut self, node: SyntaxNode<'_>) {
        for descendant in named_children(node) {
            match descendant.kind() {
                "delegation_specifier" => self.delegation(descendant),
                "constructor_invocation" => {
                    let written = named_children(descendant)
                        .find(|child| child.kind() == "user_type")
                        .map(|written| (written, self.written_type(written)));
                    match &written {
                        Some((name, Ty::Class(class))) => {
                            let last = named_children(*name)
                                .filter(|part| part.kind() == "type_identifier")
                                .last();
                            let name = last.unwrap_or(*name);
                            self.construct(name, class.class, &class.arguments, descendant);
                        }
                        _ => self.walk_arguments_in(descendant),
                    }
                }
                "explicit_delegation" => {
                    if let Some(delegate) = named_children(descendant).last() {
                        self.expression(delegate, None);
                    }
                }
                _ => {}
            }
        }
    }

    fn class_body(&mut self, node: SyntaxNode<'_>) {
        for child in named_children(node) {
            match child.kind() {
                "enum_entry" => self.enum_entry(child),
                _ => self.declaration(child),
            }
        }
    }

    fn enum_entry(&mut self, node: SyntaxNode<'_>) {
        let class = self.enclosing_class(node);
        match (named_children(node).next(), class) {
            (Some(name), Some(class)) => self.construct(name, class, &[], node),
            _ => self.walk_arguments_in(node),
        }
        for body in named_children(node).filter(|child| child.kind() == "class_body") {
            self.class_body(body);
        }
    }

    fn secondary_constructor(&mut self, node: SyntaxNode<'_>) {
        self.push_scope_of(ScopeKind::Function);
        for child in named_children(node) {
            match child.kind() {
                "function_value_parameters" => self.parameters(child),
                "constructor_delegation_call" => {
                    let own = self.enclosing_class(node);
                    let target = match own {
                        Some(class) if has_token(child, "super") => {
                            let own_type = self.types.self_type(class);
                            self.types
                                .direct_supertypes(&own_type)
                                .into_iter()
                                .find(|class| !self.types.constructors(class.class).is_empty())
                        }
                        Some(class) => Some(self.types.self_type(class)),
                        None => None,
                    };
                    match target {
                        Some(class) => self.construct(child, class.class, &class.arguments, child),
                        None => self.walk_arguments_in(child),
                    }
                }
                "statements" | "block" => {
                    self.block(child);
                }
                _ => {}
            }
        }
        self.pop_scope();
    }

    /// A function's parameters, declared as locals; their default values
    /// inferred.
    /// A function's parameters, all declared before any default value is
    /// inferred (see [`Self::constructor_parameters`]).
    fn parameters(&mut self, node: SyntaxNode<'_>) {
        let mut vararg = false;
        let mut defaults: Vec<(SyntaxNode<'_>, Ty)> = Vec::new();
        let mut last_type = Ty::Unknown;
        for child in named_children(node) {
            match child.kind() {
                "parameter_modifiers" => {
                    vararg = named_children(child).any(|modifier| has_token(modifier, "vararg"));
                }
                "parameter" => {
                    let written = self
                        .type_child(child)
                        .map(|written| self.written_type(written))
                        .unwrap_or(Ty::Unknown);
                    let ty = if vararg {
                        self.vararg_array(&written)
                    } else {
                        written.clone()
                    };
                    if let Some(name) =
                        named_children(child).find(|part| part.kind() == "simple_identifier")
                    {
                        let local = self.declare_node(name, ty.clone(), LocalKind::Parameter);
                        self.mark_certain_if_known(local, &written);
                    }
                    // semadex: the default of a `vararg` is an array.
                    last_type = ty;
                    vararg = false;
                }
                _ => defaults.push((child, last_type.clone())),
            }
        }
        for (default, expected) in defaults {
            let requirement = Requirement::new(super::MismatchSite::Initializer, &expected);
            self.required(default, Some(&expected), requirement);
        }
    }

    /// A declaration's context parameters (`context(state: Provider.State)`,
    /// Kotlin 2.2), declared as locals of its body. `_` ones are only
    /// passed on, never named.
    fn context_parameters(&mut self, declaration: SyntaxNode<'_>) {
        let Some(modifiers) = named_children(declaration).find(|child| child.kind() == "modifiers")
        else {
            return;
        };
        let parameters = named_children(modifiers)
            .filter(|child| child.kind() == "context_parameters")
            .flat_map(named_children)
            .filter(|child| child.kind() == "context_parameter")
            .flat_map(named_children)
            .filter(|child| child.kind() == "parameter");
        for parameter in parameters {
            let Some(name) =
                named_children(parameter).find(|part| part.kind() == "simple_identifier")
            else {
                continue;
            };
            if self.parse.text_of(name) == "_" {
                continue;
            }
            let ty = self
                .type_child(parameter)
                .map(|written| self.written_type(written))
                .unwrap_or(Ty::Unknown);
            self.declare_node(name, ty, LocalKind::Parameter);
        }
    }

    /// A function, local or not; returns its result type (written, or its
    /// expression body's).
    pub(super) fn function(&mut self, node: SyntaxNode<'_>) -> Ty {
        // An anonymous function has the same parts.
        let declaration = FunctionDeclaration::new_unchecked(node);
        let label = declaration.name().map(|name| self.name(name));
        let receiver_type = declaration
            .receiver()
            .map(|receiver| self.written_type(receiver));
        let return_type = declaration
            .return_type()
            .map(|written| self.written_type(written));
        let pushed_receiver = receiver_type.is_some();
        if let Some(receiver) = receiver_type {
            self.push_receiver(receiver, label);
        }
        self.push_scope_of(ScopeKind::Function);
        self.context_parameters(node);
        for child in named_children(node) {
            if child.kind() == "function_value_parameters" {
                self.parameters(child);
            }
        }
        let body = named_children(node).find(|child| child.kind() == "function_body");
        // semadex: a block without a type returns `Unit`.
        let returns = match body {
            Some(body) if return_type.is_none() && has_token(body, "{") => {
                Some(self.types.builtin("Unit"))
            }
            _ => return_type.clone(),
        };
        self.return_targets.push(ReturnTarget::Function(returns));
        let outer_returned = std::mem::take(&mut self.returned);
        let result = match body {
            Some(body) => self.function_body(body, return_type.as_ref()),
            None => return_type.clone().unwrap_or(Ty::Unknown),
        };
        self.return_targets.pop();
        let returned = std::mem::replace(&mut self.returned, outer_returned);
        // `fun next() = apply { index++; return this }`.
        let result = match (&return_type, body) {
            (None, Some(body)) if !returned.is_empty() && !has_token(body, "{") => {
                let mut ways = vec![result];
                ways.extend(returned);
                self.types.common_type(&ways)
            }
            _ => result,
        };
        self.pop_scope();
        if pushed_receiver {
            self.pop_receiver();
        }
        return_type.unwrap_or(result)
    }

    /// `= expression` gives its type; a block gives `Unit`.
    fn function_body(&mut self, body: SyntaxNode<'_>, expected: Option<&Ty>) -> Ty {
        let is_block = has_token(body, "{");
        let content = named_children(body).next();
        if is_block {
            let end = match content {
                Some(statements) => self.block_end(statements),
                None => BlockEnd::Reachable,
            };
            let returns_value = expected.is_some_and(|ty| !self.is_unit(ty) && !ty.is_unknown());
            if let (BlockEnd::Reachable, true, Some(brace)) =
                (end, returns_value, syntax::token(body, "}"))
            {
                self.result.missing_returns.push(TextRange::of(brace));
            }
            return self.types.builtin("Unit");
        }
        match content {
            Some(expression) => match expected {
                Some(expected) => self.required(
                    expression,
                    Some(expected),
                    Requirement::new(super::MismatchSite::Return, expected),
                ),
                None => self.expression(expression, None),
            },
            None => Ty::Unknown,
        }
    }

    /// A block, and whether its end is reached: not when a statement jumps
    /// (its type is `Nothing`), not known when one's type isn't (an
    /// unresolved call may be one that never returns).
    fn block_end(&mut self, statements: SyntaxNode<'_>) -> BlockEnd {
        self.push_scope();
        let mut end = BlockEnd::Reachable;
        let each: Vec<SyntaxNode<'_>> = if statements.kind() == "statements" {
            named_children(statements).collect()
        } else {
            vec![statements]
        };
        let mut skipped = None;
        for statement in each {
            if skipped == Some(statement) {
                continue;
            }
            skipped = loose_body(statement);
            let ty = self.statement(statement);
            end = match (end, &ty) {
                (BlockEnd::Unreachable, _) | (_, Ty::Nothing { nullable: false }) => {
                    BlockEnd::Unreachable
                }
                (_, Ty::Unknown | Ty::Error) => BlockEnd::Unknown,
                (known, _) => known,
            };
        }
        self.pop_scope();
        end
    }

    /// A property declared in a class or file: its type, written or
    /// inferred from what initializes it.
    fn member_property(&mut self, node: SyntaxNode<'_>) -> Ty {
        let (receiver_type, written) = self.property_types(node);
        let pushed_receiver = receiver_type.is_some();
        if let Some(receiver) = receiver_type {
            self.push_receiver(receiver, None);
        }
        // Smart casts in one member's initializer stay there.
        self.push_isolated_scope();
        let initialized = self
            .property_initializer(node, written.as_ref())
            .map(|initialized| initialized.ty);
        let field = self.explicit_backing_field(node, written.as_ref());
        self.pop_scope();
        let stored = written.clone().or(initialized.clone());
        // `field` in its accessors is the field declared, else the value
        // the property stores.
        let field_in_accessors = field.clone().or(stored.clone());
        let mut from_getter = None;
        self.push_isolated_scope();
        self.context_parameters(node);
        for accessor in accessors(node) {
            match accessor.kind() {
                "getter" => from_getter = self.getter(accessor, field_in_accessors.as_ref()),
                _ => self.setter(accessor, field_in_accessors.as_ref()),
            }
        }
        self.pop_scope();
        if pushed_receiver {
            self.pop_receiver();
        }
        stored.or(field).or(from_getter).unwrap_or(Ty::Unknown)
    }

    /// The type of the backing field `property` declares (`field = …`):
    /// written (`field: Int = 0`), else its initializer's, inferred as a
    /// value of the property's type `written` (`mutableListOf()` is a
    /// `MutableList<String>` for a `List<String>`). `None` without one.
    fn explicit_backing_field(
        &mut self,
        property: SyntaxNode<'_>,
        written: Option<&Ty>,
    ) -> Option<Ty> {
        let field = PropertyDeclaration::new_unchecked(property).backing_field()?;
        let field_written = field.type_node().map(|node| self.written_type(node));
        let initialized = field.initializer().map(|initializer| match &field_written {
            Some(field_written) => self.required(
                initializer,
                Some(field_written),
                Requirement::new(super::MismatchSite::Initializer, field_written),
            ),
            None => self.expression(initializer, written),
        });
        field_written.or(initialized)
    }

    /// The type of the backing field the property at `range` declares;
    /// `None` without one (see [`super::backing_field_type`]).
    pub(crate) fn backing_field_type(&mut self, range: TextRange) -> Option<Ty> {
        let root = self.parse.root();
        let node = root
            .descendant_for_byte_range(range.start as usize, range.end as usize)
            .and_then(|found| ancestor_spanning(found, range))
            .filter(|node| node.kind() == "property_declaration")?;
        self.enter_enclosing_classes(node);
        let (receiver_type, written) = self.property_types(node);
        if let Some(receiver) = receiver_type {
            self.push_receiver(receiver, None);
        }
        self.explicit_backing_field(node, written.as_ref())
    }

    /// A getter's body, with `field` in scope; an expression body's type
    /// (what an unwritten property type comes from).
    fn getter(&mut self, node: SyntaxNode<'_>, stored: Option<&Ty>) -> Option<Ty> {
        let body = named_children(node).find(|part| part.kind() == "function_body")?;
        self.push_scope_of(ScopeKind::Function);
        self.declare_backing_field(node, stored);
        // semadex: a `return` in it is its own.
        self.return_targets.push(ReturnTarget::Function(None));
        let ty = self.function_body(body, stored);
        self.return_targets.pop();
        self.pop_scope();
        has_token(body, "=").then_some(ty)
    }

    /// `field` of the property whose accessor `accessor` is.
    fn declare_backing_field(&mut self, accessor: SyntaxNode<'_>, stored: Option<&Ty>) {
        let ty = stored.cloned().unwrap_or(Ty::Unknown);
        let at = TextRange::new(accessor.start_byte(), accessor.start_byte());
        self.declare(Name::new("field"), at, ty, LocalKind::BackingField);
    }

    fn setter(&mut self, node: SyntaxNode<'_>, stored: Option<&Ty>) {
        self.push_scope_of(ScopeKind::Function);
        self.declare_backing_field(node, stored);
        let property_type = stored.cloned();
        for child in named_children(node) {
            match child.kind() {
                "parameter_with_optional_type" | "simple_identifier" => {
                    let name = if child.kind() == "simple_identifier" {
                        Some(child)
                    } else {
                        named_children(child).find(|part| part.kind() == "simple_identifier")
                    };
                    if let Some(name) = name {
                        let ty = property_type.clone().unwrap_or(Ty::Unknown);
                        self.declare_node(name, ty, LocalKind::Parameter);
                    }
                }
                "function_body" => {
                    self.return_targets.push(ReturnTarget::Function(None));
                    self.function_body(child, None);
                    self.return_targets.pop();
                }
                _ => {}
            }
        }
        self.pop_scope();
    }

    /// The extension receiver and the written type of a property.
    fn property_types(&self, node: SyntaxNode<'_>) -> (Option<Ty>, Option<Ty>) {
        let receiver = PropertyDeclaration::new_unchecked(node)
            .receiver()
            .map(|receiver| self.written_type(receiver));
        let written = named_children(node)
            .find(|child| child.kind() == "variable_declaration")
            .and_then(|variable| self.type_child(variable))
            .map(|written| self.written_type(written));
        (receiver, written)
    }

    /// The type an initializer (`= value`) or delegate (`by lazy { … }`)
    /// gives a property.
    fn property_initializer(
        &mut self,
        node: SyntaxNode<'_>,
        written: Option<&Ty>,
    ) -> Option<Initialized> {
        let mut after_variable = false;
        for child in named_children(node) {
            match child.kind() {
                "variable_declaration" | "multi_variable_declaration" => after_variable = true,
                "property_delegate" => {
                    let delegate = named_children(child).last()?;
                    let given = self.expression(delegate, None);
                    // semadex: `provideDelegate` makes what the property reads.
                    let delegate_type = self
                        .operator_result(
                            &given,
                            "provideDelegate",
                            vec![Ty::Nothing { nullable: true }, Ty::Unknown],
                        )
                        .unwrap_or_else(|| given.clone());
                    self.record_delegate_calls(delegate, &delegate_type, &given);
                    let function = "getValue";
                    if !matches!(delegate_type, Ty::Function(_))
                        && self
                            .operator_result(&delegate_type, function, vec![Ty::Unknown; 2])
                            .is_none()
                    {
                        self.check_operator(delegate, delegate, &delegate_type, function);
                    }
                    return Some(Initialized::value(self.delegated_type(&delegate_type)));
                }
                "getter"
                | "setter"
                | "modifiers"
                | "type_constraints"
                | "binding_pattern_kind"
                | "backing_field" => {}
                // `val ready = (x != null)`: a condition, and what it narrows.
                _ if after_variable && written.is_none() && is_condition(child) => {
                    let narrowing = self.condition(child);
                    return Some(Initialized {
                        ty: self.types.builtin("Boolean"),
                        condition: Some(narrowing),
                    });
                }
                _ if after_variable => {
                    let ty = match written {
                        Some(written) => self.required(
                            child,
                            Some(written),
                            Requirement::new(super::MismatchSite::Initializer, written),
                        ),
                        None => self.expression(child, None),
                    };
                    return Some(Initialized::value(ty));
                }
                _ => {}
            }
        }
        None
    }

    /// The value type of a delegated property: what its delegate's
    /// `getValue` returns (`Lazy<T>` → `T`).
    fn delegated_type(&mut self, delegate: &Ty) -> Ty {
        self.operator_result(
            delegate,
            "getValue",
            vec![Ty::Nothing { nullable: true }, Ty::Unknown],
        )
        .unwrap_or(Ty::Unknown)
    }

    // --- statements -----------------------------------------------------

    /// A block of statements in a new scope; its value is the last
    /// statement's.
    pub(super) fn block(&mut self, node: SyntaxNode<'_>) -> Ty {
        self.push_scope();
        let ty = self.statements(node);
        self.pop_scope();
        ty
    }

    /// Statements in the current scope.
    pub(super) fn statements(&mut self, node: SyntaxNode<'_>) -> Ty {
        if node.kind() != "statements" {
            return self.statement(node);
        }
        let mut last = self.types.builtin("Unit");
        let mut skipped = None;
        for statement in named_children(node) {
            if skipped == Some(statement) {
                continue;
            }
            skipped = loose_body(statement);
            last = self.statement(statement);
        }
        last
    }

    /// A statement; when it never completes (`return`, `throw`, a call
    /// returning `Nothing`), no way goes on past it.
    pub(super) fn statement(&mut self, node: SyntaxNode<'_>) -> Ty {
        self.at = node.start_byte() as u32;
        let ty = self.statement_of_kind(node);
        self.end_way(&ty);
        ty
    }

    fn statement_of_kind(&mut self, node: SyntaxNode<'_>) -> Ty {
        match node.kind() {
            "property_declaration" => {
                self.local_property(node);
                self.types.builtin("Unit")
            }
            "function_declaration" => {
                self.local_function(node);
                self.types.builtin("Unit")
            }
            "class_declaration" | "object_declaration" => {
                // semadex: first, because the class may name itself.
                if let Some(name) =
                    named_children(node).find(|child| child.kind() == "type_identifier")
                {
                    self.declare_node(name, Ty::Unknown, LocalKind::Class);
                }
                self.class(node);
                self.types.builtin("Unit")
            }
            "label" | "line_comment" | "multiline_comment" => self.types.builtin("Unit"),
            "statements" => self.block(node),
            _ => self.expression(node, None),
        }
    }

    fn local_property(&mut self, node: SyntaxNode<'_>) {
        let (_, written) = self.property_types(node);
        let initialized = self.property_initializer(node, written.as_ref());
        let (initialized, condition) = match initialized {
            Some(initialized) => (Some(initialized.ty), initialized.condition),
            None => (None, None),
        };
        let mutable = named_children(node)
            .find(|child| child.kind() == "binding_pattern_kind")
            .is_some_and(|kind| has_token(kind, "var"));
        let kind = if mutable {
            LocalKind::Variable
        } else {
            LocalKind::Value
        };
        let value_type = written
            .clone()
            .or(initialized.clone())
            .unwrap_or(Ty::Unknown);
        let certain = written.is_some()
            || initializer_of(node).is_some_and(|initializer| self.examinable(initializer));
        let is_one_class = !certain
            && matches!(value_type, Ty::Class(_))
            && initializer_of(node).is_some_and(|initializer| self.class_examinable(initializer));
        for child in named_children(node) {
            match child.kind() {
                "variable_declaration" => {
                    if let Some(name) =
                        named_children(child).find(|part| part.kind() == "simple_identifier")
                    {
                        let local = self.declare_node(name, value_type.clone(), kind);
                        if certain {
                            self.mark_certain_if_known(local, &value_type);
                        }
                        if is_one_class {
                            self.one_class_locals.insert(local);
                        }
                        // semadex: `val x: String? = "a"` is a `String?` here, unlike after
                        // `x = "a"`.
                        let initializer = initializer_of(node).filter(|_| kind == LocalKind::Value);
                        if let Some(initializer) = initializer {
                            self.remember_not_null_implication(local, initializer);
                        }
                        if let (LocalKind::Value, Some(condition)) = (kind, condition.clone()) {
                            self.remember_condition_alias(local, condition);
                        }
                    }
                }
                "multi_variable_declaration" => self.destructure(child, &value_type, kind, certain),
                _ => {}
            }
        }
    }

    /// `(a, b)` of a value: each gets its `componentN()`. semadex: whose types
    /// are the compiler's when the value's is, `certain`.
    pub(super) fn destructure(
        &mut self,
        node: SyntaxNode<'_>,
        value: &Ty,
        kind: LocalKind,
        certain: bool,
    ) {
        let variables: Vec<SyntaxNode<'_>> = named_children(node)
            .filter(|child| child.kind() == "variable_declaration")
            .collect();
        for (index, variable) in variables.into_iter().enumerate() {
            let written = self
                .type_child(variable)
                .map(|written| self.written_type(written));
            let component = format!("component{}", index + 1);
            let name = named_children(variable)
                .find(|part| part.kind() == "simple_identifier")
                .filter(|name| self.text(*name) != "_")
                .map(TextRange::of);
            let taken = self.implicit_call(name, value, &component, Vec::new());
            let given = taken.filter(|_| written.is_none());
            // semadex: `val (a, b) = 5`.
            if written.is_none()
                && given.is_none()
                && kind != LocalKind::LambdaParameter
                && let Ty::Class(class) = value
                && value.nullability() == crate::ty::Nullability::NotNull
                && self.types.hierarchy_complete(class.class)
                && !self.is_expect(class.class)
                && hir_def::def_map::classpath_complete(self.db, self.file)
                && self.lookup_certainty(Name::new(&component), &NameSite::Member(value.clone()))
                    == Certainty::Certain
            {
                self.record_missing_operator(super::MissingOperator {
                    range: TextRange::of(variable),
                    function: component.clone(),
                    receiver: value.clone(),
                });
            }
            // semadex: `singleOrNull().let { (a, b) -> … }`.
            if index == 0
                && certain
                && kind == LocalKind::LambdaParameter
                && let Ty::Class(class) = value
                && value.nullability() == crate::ty::Nullability::Nullable
                && self.types.hierarchy_complete(class.class)
                && hir_def::def_map::classpath_complete(self.db, self.file)
                && !self.has_nullable_extension(value, &component)
            {
                self.record_missing_operator(super::MissingOperator {
                    range: TextRange::of(variable),
                    function: component.clone(),
                    receiver: value.clone(),
                });
            }
            let certain = certain || written.is_some();
            let ty = written.or(given).unwrap_or(Ty::Unknown);
            if let Some(name) =
                named_children(variable).find(|part| part.kind() == "simple_identifier")
                && self.text(name) != "_"
            {
                let local = self.declare_node(name, ty.clone(), kind);
                if certain {
                    self.mark_certain_if_known(local, &ty);
                }
            }
        }
    }

    fn local_function(&mut self, node: SyntaxNode<'_>) {
        if let Some(declared) = self.declare_local_function(node) {
            self.local_function_body(node, declared);
        }
    }

    fn declare_local_function(&mut self, node: SyntaxNode<'_>) -> Option<DeclaredFunction> {
        let name = named_children(node).find(|child| child.kind() == "simple_identifier")?;
        // Declared first: a local function may call itself.
        let parameters: Vec<Ty> = named_children(node)
            .find(|child| child.kind() == "function_value_parameters")
            .map(|parameters| {
                named_children(parameters)
                    .filter(|child| child.kind() == "parameter")
                    .map(|parameter| {
                        self.type_child(parameter)
                            .map(|written| self.written_type(written))
                            .unwrap_or(Ty::Unknown)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let declaration = FunctionDeclaration::new_unchecked(node);
        let written_result = declaration
            .return_type()
            .map(|written| self.written_type(written));
        let receiver = declaration
            .receiver()
            .map(|receiver| self.written_type(receiver));
        let has_block_body = named_children(node)
            .find(|child| child.kind() == "function_body")
            .is_some_and(|body| has_token(body, "{"));
        let declared_result = match (&written_result, has_block_body) {
            (Some(written), _) => written.clone(),
            (None, true) => self.types.builtin("Unit"),
            (None, false) => Ty::Unknown,
        };
        let id = self.declare_node(
            name,
            Ty::Function(Box::new(FunctionType {
                receiver,
                parameters,
                result: declared_result,
                suspend: false,
                nullability: Nullability::NotNull,
            })),
            LocalKind::Function,
        );
        Some(DeclaredFunction {
            local: id,
            has_known_result: written_result.is_some() || has_block_body,
        })
    }

    fn local_function_body(&mut self, node: SyntaxNode<'_>, declared: DeclaredFunction) {
        let result = self.function(node);
        if !declared.has_known_result
            && let Ty::Function(function) = &mut self.result.locals[declared.local.0 as usize].ty
        {
            function.result = result;
        }
    }

    /// semadex: the class whose body `node` is written in.
    fn enclosing_class(&self, node: SyntaxNode<'_>) -> Option<ItemLocation> {
        let class = std::iter::successors(node.parent(), SyntaxNode::parent)
            .find(|parent| parent.kind() == "class_declaration")?;
        self.item_of(class)
    }

    /// semadex: walks the arguments of a constructor nothing is known of.
    fn walk_arguments_in(&mut self, node: SyntaxNode<'_>) {
        for arguments in named_children(node).filter(|part| part.kind() == "value_arguments") {
            self.walk_arguments(arguments);
        }
    }

    /// Walks a `value_arguments` node whose call isn't resolved.
    pub(super) fn walk_arguments(&mut self, node: SyntaxNode<'_>) {
        for argument in named_children(node) {
            if let Some(value) = named_children(argument).last() {
                self.expression(value, None);
            }
        }
    }
}

/// semadex: a script that some program runs, which may give it more names
/// than are known here (Gradle's).
pub fn is_script_of_a_tool(db: &dyn SourceDatabase, file: SourceFile, parse: &Parse) -> bool {
    is_script(parse) && !is_script_by_itself(db, file)
}

/// semadex: whether `file` is a script that `kotlin` runs, which gives it no
/// names but known ones.
pub fn is_script_by_itself(db: &dyn SourceDatabase, file: SourceFile) -> bool {
    matches!(
        file.role(db),
        base_db::FileRole::InSourceSet(root) if root.origin == base_db::RootOrigin::Script
    )
}

/// A script (`.kts`): statements at the top level, which a regular file
/// can't have, or a first line that says what runs it.
pub fn is_script(parse: &Parse) -> bool {
    named_children(parse.root()).any(|child| {
        child.kind() == "shebang_line" || child.is_error() || is_statement(child.kind())
    })
}

/// Whether a node of `kind` at the top level is something only a script has.
fn is_statement(kind: &str) -> bool {
    !matches!(
        kind,
        "package_header"
            | "import_list"
            | "import_header"
            | "file_annotation"
            | "line_comment"
            | "multiline_comment"
            | "class_declaration"
            | "object_declaration"
            | "function_declaration"
            | "property_declaration"
            // semadex: the grammar puts an accessor on its own line beside its property.
            | "getter"
            | "setter"
            | "type_alias"
            | "shebang_line"
            | "ERROR"
    )
}

/// The node at or above `node` that spans exactly `range`.
fn ancestor_spanning(node: SyntaxNode<'_>, range: TextRange) -> Option<SyntaxNode<'_>> {
    let mut current = Some(node);
    while let Some(candidate) = current {
        if TextRange::of(candidate) == range {
            return Some(candidate);
        }
        if (candidate.end_byte() - candidate.start_byte()) > (range.end - range.start) as usize {
            return None;
        }
        current = candidate.parent();
    }
    None
}

/// A primary-constructor parameter's kind: `val`/`var` makes it a property
/// too.
/// semadex: the body of a `for` without braces on the next line, which the
/// grammar puts after the loop.
pub(super) fn loose_body(node: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let is_loop = node.kind() == "for_statement";
    let has_body = named_children(node).any(|child| child.kind() == "control_structure_body");
    if !is_loop || has_body || has_token(node, ";") {
        return None;
    }
    node.next_named_sibling()
}

fn class_parameter_kind(parameter: SyntaxNode<'_>) -> LocalKind {
    match ClassParameter::new_unchecked(parameter).binding() {
        ParameterBinding::None => LocalKind::Parameter,
        ParameterBinding::Val | ParameterBinding::Var => LocalKind::PropertyParameter,
    }
}

/// A property's accessors: the grammar puts a `get()`/`set()` on its own
/// line after the declaration, as its sibling; on the declaration's line,
/// as its child.
fn accessors(property: SyntaxNode<'_>) -> Vec<SyntaxNode<'_>> {
    syntax::ast::kotlin::PropertyDeclaration::new_unchecked(property).accessors()
}

/// What a function's result type comes from.
enum FunctionResult<'tree> {
    /// `: T`.
    Written(SyntaxNode<'tree>),
    /// `{ … }` without `: T`: `Unit`, whatever the body does.
    Block,
    /// `= expression`: inferred from the body.
    Expression,
    /// No body (abstract) and no type.
    Missing,
}

fn function_result(node: SyntaxNode<'_>) -> FunctionResult<'_> {
    if let Some(written) = FunctionDeclaration::new_unchecked(node).return_type() {
        return FunctionResult::Written(written);
    }
    match named_children(node).find(|child| child.kind() == "function_body") {
        Some(body) if has_token(body, "{") => FunctionResult::Block,
        Some(_) => FunctionResult::Expression,
        None => FunctionResult::Missing,
    }
}

fn find_named(members: &[(Name, LocalId)], name: Name) -> Option<LocalId> {
    let found = members.iter().find(|(declared, _)| *declared == name);
    found.map(|(_, local)| *local)
}

/// A property's initializer: the expression after its name (not a
/// delegate, accessors or modifiers).
pub(crate) fn initializer_of(property: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let mut after_variable = false;
    for child in named_children(property) {
        match child.kind() {
            "variable_declaration" | "multi_variable_declaration" => after_variable = true,
            "property_delegate"
            | "getter"
            | "setter"
            | "modifiers"
            | "type_constraints"
            | "binding_pattern_kind" => {}
            _ if after_variable => return Some(child),
            _ => {}
        }
    }
    None
}

/// How a block's end is reached, as far as its statements' types tell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BlockEnd {
    Reachable,
    /// A statement jumps: `return`, `throw`, a call that never returns.
    Unreachable,
    /// A statement's type isn't known.
    Unknown,
}

/// What a property's initializer gave: its type, and — when it's a
/// condition (`val ready = x != null`) — what its being true or false
/// narrows.
struct Initialized {
    ty: Ty,
    condition: Option<super::narrowing::Narrowing>,
}

impl Initialized {
    fn value(ty: Ty) -> Initialized {
        Initialized {
            ty,
            condition: None,
        }
    }
}

/// An expression that is a condition in itself: a comparison, a type
/// check, `&&`, `||`, `!`, in parentheses or not.
fn is_condition(node: SyntaxNode<'_>) -> bool {
    match node.kind() {
        "parenthesized_expression" => named_children(node).next().is_some_and(is_condition),
        "equality_expression"
        | "check_expression"
        | "conjunction_expression"
        | "disjunction_expression" => true,
        "prefix_expression" => has_token(node, "!"),
        _ => false,
    }
}
