//! The semantic model as features see it: what a name refers to, what a
//! declaration is and where — one API in front of `hir-def` and `hir-ty`, so features never depend on how the layers below are split.

pub use base_db::{
    ArchiveKind, ArchiveStamp, CompilerOptions, FileChange, FileId, FileRole, IndexedLibrary,
    IndexedPackage, JdkRelease, KotlinVersion, Language, LibraryIndex, LibrarySource, ProjectModel,
    RootDatabase, RootOrigin, SourceDatabase, SourceFile, SourceRoot, SourceSetId, WarningLevel,
    parse, salsa,
};
pub use hir_def::decompiled::MissingSources;
pub use hir_def::def_map::{
    LibraryName, classpath_complete, generated_sources_missing, hidden_top_level, importable_names,
    is_top_level, library_classes_in, library_names_matching, package_exists,
    package_may_be_a_librarys, package_names, package_prefix_exists, packages_declaring, sees,
    sees_jdk_from, visible_top_level,
};
pub use hir_def::expect_actual::{
    Side as MultiplatformSide, expect_actual_family, side_of as multiplatform_side,
};
pub use hir_def::item_tree::OptInLevel;
pub use hir_def::item_tree::{
    ClassKind, Import, ImportTarget, Item, ItemId, ItemKind, ItemRanges, ItemSourceMap, ItemTree,
    Modifiers, Parameter, Signature, TypeArgument, TypeRef, TypeSegment, Variance, Visibility,
};
pub use hir_def::item_tree::{Deprecation, DeprecationLevel};
pub use hir_def::library::{
    INDEX_REVISION, LibrarySourceLocation, SourceOrigin, index_library, is_runtime_image,
    library_archives, library_declaration_archive, library_declaration_source, library_entry_text,
    release_letter,
};
pub use hir_def::library_tree_store::archive_directory as library_tree_directory;
pub use hir_def::resolver::{
    DEFAULT_IMPORT_PACKAGES, PLATFORM_DEFAULT_IMPORT_PACKAGES, Resolution, default_imports_visible,
    imported_scope_known, is_classifier, resolve_import_path, resolve_qualified, resolve_type_path,
    resolve_type_path_in_declaration, sees_android_sdk, top_level_levels,
};
pub use hir_def::{
    ItemContainer, ItemLocation, file_item_source_map, file_item_tree, item_source_map, item_tree,
    source_set_def_map,
};
pub use hir_ty::declaration_checks::{ANONYMOUS, DeclarationFinding, declaration_findings};
pub use hir_ty::deprecation::{DeprecatedUse, deprecated_uses};
pub use hir_ty::infer::{
    ArgumentMismatch, Certainty, InferenceResult, Local, LocalId, LocalKind, MismatchReason,
    MismatchSite, MissingOperator, NameSite, NonExhaustiveWhen, NullCheckKind, RedundantNullCheck,
    Reference, ResolvedName, TypeMismatch, TypeOperationFinding, TypeOperationKind, UnresolvedName,
    UnsafeCall, WhenFinding, declaration_type, infer_file,
};
pub use hir_ty::infer::{
    CompletionScope, PLACEHOLDER, Qualifier, completion_scope, expression_type,
};
pub use hir_ty::infer::{ImplicitCall, LocalFinding, local_findings};
pub use hir_ty::infer::{is_script_by_itself, is_script_of_a_tool};
pub use hir_ty::members::{Member, Types};
pub use hir_ty::opt_in::{OptInUse, opt_in_uses};
pub use hir_ty::overrides::{
    direct_subclasses, implementations, overridden_directly, override_family,
};
// semadex: what the Java stubs are written from.
pub use hir_ty::members::{class_substitution, is_java};
pub use hir_ty::rules::{Rule, RuleFinding, rule_findings};
pub use hir_ty::signature::{Callable, CallableSignature, ParameterSignature};
pub use hir_ty::ty::{ClassType, FunctionType, Substitution, TypeParameterId};
pub use hir_ty::type_references::{TypeReference, type_references};
pub use hir_ty::{
    Nullability, Ty, TypePart, display as display_type, display_parts as display_type_parts,
};
pub use intern::{Name, Path};

/// The type a type reference is written as, in Kotlin syntax.
/// What the Kotlin compiler is told for `file`'s source set; the
/// defaults for a file outside any.
pub fn compiler_options(db: &dyn SourceDatabase, file: SourceFile) -> CompilerOptions {
    match file.source_set(db) {
        Some(source_set) => db
            .workspace()
            .model(db)
            .source_set(source_set)
            .compiler
            .clone(),
        None => CompilerOptions::default(),
    }
}

/// semadex: `type_ref`, written in the signature of `declaration`, as a type.
pub fn written_type(
    db: &dyn SourceDatabase,
    from: SourceFile,
    declaration: ItemLocation,
    type_ref: &TypeRef,
) -> Ty {
    let scope = hir_ty::TypeScope::of_declaration(db, from, declaration);
    hir_ty::lower_type(db, scope, type_ref)
}

pub fn type_ref_text(type_ref: &TypeRef) -> String {
    hir_def::item_tree::type_text(type_ref)
}

/// Whether the top-level `declaration` is an extension a value of type
/// `receiver` can be used with (from `from`'s point of view).
pub fn extends(
    db: &dyn SourceDatabase,
    from: SourceFile,
    declaration: ItemLocation,
    receiver: &Ty,
) -> bool {
    let types = hir_ty::members::Types::new(db, from);
    let tree = item_tree(db, declaration.container);
    let written = match &tree.item(declaration.item).signature {
        Signature::Function {
            receiver: Some(written),
            ..
        }
        | Signature::Property {
            receiver: Some(written),
            ..
        } => written,
        _ => return false,
    };
    let scope = hir_ty::TypeScope::of_declaration(db, from, declaration);
    let declared = hir_ty::lower_type(db, scope, written);
    let receiver = receiver.clone().non_null();
    types.fits(&receiver, &declared) != hir_ty::infer::Fit::No
        && !is_of_others(&types, &receiver, &declared)
}

/// semadex: whether `value` holds what `expected` doesn't: a `List<Int>` and
/// an `Iterable<Byte>`.
fn is_of_others(types: &Types<'_>, value: &Ty, expected: &Ty) -> bool {
    let Some(expected) = expected.class() else {
        return false;
    };
    let Some(seen) = types.as_supertype(value, expected.class) else {
        return false;
    };
    let no = |one: &Ty, other: &Ty| types.fits(one, other) == hir_ty::infer::Fit::No;
    let mut pairs = seen.arguments.iter().zip(expected.arguments.iter());
    pairs.any(|(own, wanted)| no(own, wanted) && no(wanted, own))
}

/// semadex: whether all that `class` is made of is found.
pub fn hierarchy_complete(db: &dyn SourceDatabase, from: SourceFile, class: ItemLocation) -> bool {
    hir_ty::members::Types::new(db, from).hierarchy_complete(class)
}

/// semadex: what `expect interface Closeable` of common code is on the JVM,
/// where that is another class: `actual typealias Closeable =
/// java.io.Closeable`.
pub fn class_on_jvm(db: &dyn base_db::SourceDatabase, class: ItemLocation) -> ItemLocation {
    if multiplatform_side(db, class) != MultiplatformSide::Expect {
        return class;
    }
    let aliased = |one: ItemLocation| {
        let ItemContainer::File(file) = one.container else {
            return None;
        };
        let on_jvm = sees_jdk_from(db, file);
        on_jvm.then(|| Types::new(db, file).aliased_class(one))?
    };
    expect_actual_family(db, class)
        .into_iter()
        .find_map(aliased)
        .map_or(class, |found| found.class)
}
