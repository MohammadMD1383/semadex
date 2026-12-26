//! Diagnostics: each check renders facts the semantic model computed and
//! stays silent whenever something it would need is unknown (see
//! `docs/spec/diagnostics.md`).

mod facts;
pub(crate) mod imports;
pub(crate) mod package;
mod suppression;

use hir::{FileId, FileRole, RootDatabase, RootOrigin, SourceDatabase};
use syntax::{Language, TextRange};

/// A check, by the name settings and the CLI use.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Check {
    Syntax,
    UnresolvedReference,
    MissingImport,
    ArgumentMismatch,
    UnsafeCall,
    NonExhaustiveWhen,
    UnusedImport,
    MissingPackage,
    UnnecessaryNotNullAssertion,
    UnnecessarySafeCall,
    UselessElvis,
    SenselessComparison,
    UnusedVariable,
    CanBeVal,
    Deprecation,
    DeprecationError,
    OptInUsage,
    OptInUsageError,
    UselessCast,
    CastNeverSucceeds,
    UncheckedCast,
    UselessIsCheck,
    RedundantElseInWhen,
    DuplicateBranchCondition,
    ReturnTypeMismatch,
    TypeMismatch,
    ValReassignment,
    MissingReturn,
    NothingToOverride,
    MissingOverride,
    AbstractMemberNotImplemented,
    // semadex: the rules of `hir_ty::rules`.
    InvisibleMember,
    ConflictingDeclarations,
    InvalidDeclaration,
    InvalidOverride,
    InvalidSupertype,
    TypeArguments,
    SuspendCall,
    InvalidConstruction,
    UnresolvedLabel,
    MissingOperator,
    MissingElse,
    UninitializedVariable,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Severity {
    Error,
    Warning,
    /// A warning Kotlin's tools give too — the compiler, or IntelliJ's
    /// extended checks: code that compiles may have it, so the corpus gate
    /// can't call it false.
    Lint,
    /// Shown faded, as code that can go (`unused-import`).
    Unnecessary,
}

/// Whether a check runs by default.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stability {
    /// Passed the corpus gate: on unless disabled.
    Stable,
    /// Off unless experimental checks are enabled.
    Experimental,
}

impl Check {
    pub const ALL: [Check; 43] = [
        Check::Syntax,
        Check::UnresolvedReference,
        Check::MissingImport,
        Check::ArgumentMismatch,
        Check::UnsafeCall,
        Check::NonExhaustiveWhen,
        Check::UnusedImport,
        Check::MissingPackage,
        Check::UnnecessaryNotNullAssertion,
        Check::UnnecessarySafeCall,
        Check::UselessElvis,
        Check::SenselessComparison,
        Check::UnusedVariable,
        Check::CanBeVal,
        Check::Deprecation,
        Check::DeprecationError,
        Check::OptInUsage,
        Check::OptInUsageError,
        Check::UselessCast,
        Check::CastNeverSucceeds,
        Check::UncheckedCast,
        Check::UselessIsCheck,
        Check::RedundantElseInWhen,
        Check::DuplicateBranchCondition,
        Check::ReturnTypeMismatch,
        Check::TypeMismatch,
        Check::ValReassignment,
        Check::MissingReturn,
        Check::NothingToOverride,
        Check::MissingOverride,
        Check::AbstractMemberNotImplemented,
        Check::InvisibleMember,
        Check::ConflictingDeclarations,
        Check::InvalidDeclaration,
        Check::InvalidOverride,
        Check::InvalidSupertype,
        Check::TypeArguments,
        Check::SuspendCall,
        Check::InvalidConstruction,
        Check::UnresolvedLabel,
        Check::MissingOperator,
        Check::MissingElse,
        Check::UninitializedVariable,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Check::Syntax => "syntax",
            Check::UnresolvedReference => "unresolved-reference",
            Check::MissingImport => "missing-import",
            Check::ArgumentMismatch => "argument-mismatch",
            Check::UnsafeCall => "unsafe-call",
            Check::NonExhaustiveWhen => "non-exhaustive-when",
            Check::UnusedImport => "unused-import",
            Check::MissingPackage => "missing-package",
            Check::UnnecessaryNotNullAssertion => "unnecessary-not-null-assertion",
            Check::UnnecessarySafeCall => "unnecessary-safe-call",
            Check::UselessElvis => "useless-elvis",
            Check::SenselessComparison => "senseless-comparison",
            Check::UnusedVariable => "unused-variable",
            Check::CanBeVal => "can-be-val",
            Check::Deprecation => "deprecation",
            Check::DeprecationError => "deprecation-error",
            Check::OptInUsage => "opt-in-usage",
            Check::OptInUsageError => "opt-in-usage-error",
            Check::UselessCast => "useless-cast",
            Check::CastNeverSucceeds => "cast-never-succeeds",
            Check::UncheckedCast => "unchecked-cast",
            Check::UselessIsCheck => "useless-is-check",
            Check::RedundantElseInWhen => "redundant-else-in-when",
            Check::DuplicateBranchCondition => "duplicate-branch-condition",
            Check::ReturnTypeMismatch => "return-type-mismatch",
            Check::TypeMismatch => "type-mismatch",
            Check::ValReassignment => "val-reassignment",
            Check::MissingReturn => "missing-return",
            Check::NothingToOverride => "nothing-to-override",
            Check::MissingOverride => "missing-override",
            Check::AbstractMemberNotImplemented => "abstract-member-not-implemented",
            Check::InvisibleMember => "invisible-member",
            Check::ConflictingDeclarations => "conflicting-declarations",
            Check::InvalidDeclaration => "invalid-declaration",
            Check::InvalidOverride => "invalid-override",
            Check::InvalidSupertype => "invalid-supertype",
            Check::TypeArguments => "type-arguments",
            Check::SuspendCall => "suspend-call",
            Check::InvalidConstruction => "invalid-construction",
            Check::UnresolvedLabel => "unresolved-label",
            Check::MissingOperator => "missing-operator",
            Check::MissingElse => "missing-else",
            Check::UninitializedVariable => "uninitialized-variable",
        }
    }

    pub fn from_name(name: &str) -> Option<Check> {
        Check::ALL.into_iter().find(|check| check.name() == name)
    }

    pub fn severity(self) -> Severity {
        match self {
            Check::Syntax
            | Check::UnresolvedReference
            | Check::MissingImport
            | Check::ArgumentMismatch
            | Check::UnsafeCall
            | Check::NonExhaustiveWhen
            | Check::DeprecationError
            | Check::OptInUsageError
            | Check::ReturnTypeMismatch
            | Check::TypeMismatch
            | Check::ValReassignment
            | Check::MissingReturn
            | Check::NothingToOverride
            | Check::MissingOverride
            | Check::AbstractMemberNotImplemented
            | Check::InvisibleMember
            | Check::ConflictingDeclarations
            | Check::InvalidDeclaration
            | Check::InvalidOverride
            | Check::InvalidSupertype
            | Check::TypeArguments
            | Check::SuspendCall
            | Check::InvalidConstruction
            | Check::UnresolvedLabel
            | Check::MissingOperator
            | Check::MissingElse
            | Check::UninitializedVariable => Severity::Error,
            Check::MissingPackage => Severity::Warning,
            Check::UnnecessaryNotNullAssertion
            | Check::UnnecessarySafeCall
            | Check::UselessElvis
            | Check::SenselessComparison
            | Check::CanBeVal
            | Check::Deprecation
            | Check::OptInUsage
            | Check::UselessCast
            | Check::CastNeverSucceeds
            | Check::UncheckedCast
            | Check::UselessIsCheck
            | Check::RedundantElseInWhen
            | Check::DuplicateBranchCondition => Severity::Lint,
            Check::UnusedImport | Check::UnusedVariable => Severity::Unnecessary,
        }
    }

    /// The names that turn the check off in `@Suppress(…)`: the ones the
    /// Kotlin compiler or IntelliJ give the same finding.
    pub fn suppressed_by(self) -> &'static [&'static str] {
        match self {
            Check::MissingPackage => &["PackageDirectoryMismatch"],
            Check::UnusedImport => &["UnusedImport"],
            Check::UnnecessaryNotNullAssertion => &["UNNECESSARY_NOT_NULL_ASSERTION"],
            Check::UnnecessarySafeCall => &["UNNECESSARY_SAFE_CALL"],
            Check::UselessElvis => &["USELESS_ELVIS"],
            Check::SenselessComparison => &["SENSELESS_COMPARISON"],
            Check::UnusedVariable => &["UNUSED_VARIABLE", "unused"],
            Check::CanBeVal => &["CAN_BE_VAL", "CanBeVal"],
            Check::Deprecation => &["DEPRECATION", "TYPEALIAS_EXPANSION_DEPRECATION"],
            Check::DeprecationError => {
                &["DEPRECATION_ERROR", "TYPEALIAS_EXPANSION_DEPRECATION_ERROR"]
            }
            Check::OptInUsage => &["OPT_IN_USAGE"],
            Check::OptInUsageError => &["OPT_IN_USAGE_ERROR"],
            Check::UselessCast => &["USELESS_CAST"],
            Check::CastNeverSucceeds => &["CAST_NEVER_SUCCEEDS"],
            Check::UncheckedCast => &["UNCHECKED_CAST"],
            Check::UselessIsCheck => &["USELESS_IS_CHECK"],
            Check::RedundantElseInWhen => &["REDUNDANT_ELSE_IN_WHEN"],
            // K1 named it `DUPLICATE_LABEL_IN_WHEN`.
            Check::DuplicateBranchCondition => &[
                "DUPLICATE_BRANCH_CONDITION_IN_WHEN",
                "DUPLICATE_LABEL_IN_WHEN",
            ],
            Check::InvisibleMember => &[
                "INVISIBLE_MEMBER",
                "INVISIBLE_REFERENCE",
                "INVISIBLE_SETTER",
            ],
            Check::ConflictingDeclarations => &[
                "CONFLICTING_OVERLOADS",
                "REDECLARATION",
                "CONFLICTING_JVM_DECLARATIONS",
            ],
            Check::InvalidDeclaration => &[
                "MUST_BE_INITIALIZED",
                "MUST_BE_INITIALIZED_OR_BE_ABSTRACT",
                "NON_ABSTRACT_FUNCTION_WITH_NO_BODY",
            ],
            Check::InvalidOverride => &[
                "CANNOT_WEAKEN_ACCESS_PRIVILEGE",
                "CANNOT_OVERRIDE_INVISIBLE_MEMBER",
                "OVERRIDING_FINAL_MEMBER",
                "RETURN_TYPE_MISMATCH_ON_OVERRIDE",
                "PROPERTY_TYPE_MISMATCH_ON_OVERRIDE",
            ],
            Check::InvalidSupertype => &["FINAL_SUPERTYPE", "SUPERTYPE_NOT_INITIALIZED"],
            Check::TypeArguments => &["UPPER_BOUND_VIOLATED", "WRONG_NUMBER_OF_TYPE_ARGUMENTS"],
            Check::SuspendCall => &["ILLEGAL_SUSPEND_FUNCTION_CALL"],
            Check::InvalidConstruction => &["CREATING_AN_INSTANCE_OF_ABSTRACT_CLASS"],
            Check::UnresolvedLabel => &[
                "UNRESOLVED_LABEL",
                "NOT_A_LOOP_LABEL",
                "BREAK_OR_CONTINUE_OUTSIDE_A_LOOP",
            ],
            // semadex: libraries turn off errors too, where they know better.
            Check::UnresolvedReference | Check::MissingImport => &["UNRESOLVED_REFERENCE"],
            Check::ArgumentMismatch => &[
                "NONE_APPLICABLE",
                "ARGUMENT_TYPE_MISMATCH",
                "TYPE_MISMATCH",
                "NO_VALUE_FOR_PARAMETER",
                "TOO_MANY_ARGUMENTS",
                "NAMED_PARAMETER_NOT_FOUND",
            ],
            Check::UnsafeCall => &["UNSAFE_CALL", "UNSAFE_OPERATOR_CALL"],
            Check::NonExhaustiveWhen => &["NO_ELSE_IN_WHEN"],
            Check::ReturnTypeMismatch => &["RETURN_TYPE_MISMATCH", "TYPE_MISMATCH"],
            Check::TypeMismatch => &[
                "TYPE_MISMATCH",
                "ARGUMENT_TYPE_MISMATCH",
                "ASSIGNMENT_TYPE_MISMATCH",
                "INITIALIZER_TYPE_MISMATCH",
                "NULL_FOR_NONNULL_TYPE",
            ],
            Check::ValReassignment => &["VAL_REASSIGNMENT"],
            Check::MissingReturn => &["NO_RETURN_IN_FUNCTION_WITH_BLOCK_BODY"],
            Check::NothingToOverride => &["NOTHING_TO_OVERRIDE"],
            Check::MissingOverride => &["VIRTUAL_MEMBER_HIDDEN"],
            Check::MissingElse => &["INVALID_IF_AS_EXPRESSION"],
            Check::AbstractMemberNotImplemented => &[
                "ABSTRACT_MEMBER_NOT_IMPLEMENTED",
                "ABSTRACT_CLASS_MEMBER_NOT_IMPLEMENTED",
            ],
            Check::Syntax | Check::MissingOperator => &[],
            Check::UninitializedVariable => &["UNINITIALIZED_VARIABLE"],
        }
    }

    /// The compiler's own name for the warning, when the compiler reports
    /// it — not an IDE-only check: its level follows the source set's
    /// compiler options (`-Werror`, `-nowarn`, `-Xwarning-level`).
    pub fn compiler_warning(self) -> Option<&'static str> {
        match self {
            Check::UnnecessaryNotNullAssertion => Some("UNNECESSARY_NOT_NULL_ASSERTION"),
            Check::UnnecessarySafeCall => Some("UNNECESSARY_SAFE_CALL"),
            Check::UselessElvis => Some("USELESS_ELVIS"),
            Check::SenselessComparison => Some("SENSELESS_COMPARISON"),
            Check::Deprecation => Some("DEPRECATION"),
            Check::OptInUsage => Some("OPT_IN_USAGE"),
            Check::UselessCast => Some("USELESS_CAST"),
            Check::CastNeverSucceeds => Some("CAST_NEVER_SUCCEEDS"),
            Check::UncheckedCast => Some("UNCHECKED_CAST"),
            Check::UselessIsCheck => Some("USELESS_IS_CHECK"),
            Check::RedundantElseInWhen => Some("REDUNDANT_ELSE_IN_WHEN"),
            Check::DuplicateBranchCondition => Some("DUPLICATE_BRANCH_CONDITION_IN_WHEN"),
            _ => None,
        }
    }

    pub fn stability(self) -> Stability {
        // semadex: names nothing has were experimental before.
        Stability::Stable
    }
}

/// Which checks run.
#[derive(Clone, Debug, Default)]
pub struct DiagnosticsConfig {
    pub disabled: Vec<Check>,
    /// Run experimental checks too.
    pub experimental: bool,
    /// Run only these (when not empty).
    pub only: Vec<Check>,
}

impl DiagnosticsConfig {
    /// Whether any check needs more than the syntax tree.
    pub fn runs_more_than_syntax(&self) -> bool {
        self.only.is_empty() || self.only.iter().any(|check| *check != Check::Syntax)
    }

    pub fn runs(&self, check: Check) -> bool {
        if !self.only.is_empty() {
            return self.only.contains(&check);
        }
        let enabled = check.stability() == Stability::Stable || self.experimental;
        enabled && !self.disabled.contains(&check)
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Diagnostic {
    pub check: Check,
    /// The check's, unless the compiler options change it (a warning the
    /// build makes an error).
    pub severity: Severity,
    pub range: TextRange,
    pub message: String,
    pub fixes: Vec<Fix>,
}

/// An edit that resolves a diagnostic.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Fix {
    pub label: String,
    pub edits: Vec<TextEdit>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TextEdit {
    pub range: TextRange,
    pub new_text: String,
}

/// What is reported in a file, by where it belongs: only the project's
/// own sources are judged in full. A library's file or generated code
/// isn't the user's to fix; a file outside every source root has no
/// classpath to be judged against, but is still read as Kotlin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reported {
    Everything,
    SyntaxOnly,
    Nothing,
}

impl Reported {
    fn in_file(role: FileRole) -> Reported {
        match role {
            FileRole::InSourceSet(root) => match root.origin {
                RootOrigin::Written | RootOrigin::Script => Reported::Everything,
                RootOrigin::Generated => Reported::Nothing,
            },
            FileRole::Library => Reported::Nothing,
            FileRole::Outside => Reported::SyntaxOnly,
        }
    }
}

pub(crate) fn diagnostics(
    db: &RootDatabase,
    file: FileId,
    config: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let reported = Reported::in_file(source.role(db));
    if reported == Reported::Nothing {
        return Vec::new();
    }
    let parse = hir::parse(db, source);
    let mut found = Vec::new();
    if config.runs(Check::Syntax) {
        found.extend(parse.errors().into_iter().map(|error| Diagnostic {
            check: Check::Syntax,
            severity: Check::Syntax.severity(),
            range: error.range,
            message: error.message,
            fixes: Vec::new(),
        }));
    }
    // A file that doesn't parse cleanly would make every other check guess.
    // Before the workspace loads, only syntax is asked for.
    let semantic = reported == Reported::Everything
        && source.language(db) == Language::Kotlin
        && parse.errors().is_empty()
        && config.runs_more_than_syntax();
    if semantic {
        found.extend(imports::diagnostics(db, source, &parse, config));
        found.extend(facts::diagnostics(db, source, config));
        if config.runs(Check::MissingPackage) {
            found.extend(package::missing_package(db, source, &parse));
        }
    }
    let suppressions = suppression::suppressions(&parse);
    found.retain(|diagnostic| !suppressions.suppress(diagnostic));
    let options = hir::compiler_options(db, source);
    found.retain_mut(|diagnostic| {
        let Some(name) = diagnostic.check.compiler_warning() else {
            return true;
        };
        match options.warning_level(name) {
            hir::WarningLevel::Warning => true,
            hir::WarningLevel::Error => {
                diagnostic.severity = Severity::Error;
                true
            }
            hir::WarningLevel::Disabled => false,
        }
    });
    found.sort_by_key(|diagnostic| (diagnostic.range.start, diagnostic.check));
    found
}
