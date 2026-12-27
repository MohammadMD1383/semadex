//! Editor features as pure functions over a database snapshot.
//!
//! [`AnalysisHost`] owns the database and takes changes; [`Analysis`] is a
//! snapshot that answers questions on any thread. When a change arrives
//! while a snapshot is still computing, that computation is cancelled and
//! its call returns `Err(Cancelled)` — the editor asks again.

mod assists;
mod code_lens;
mod completion;
mod diagnostics;
mod doc_markdown;
mod document_links;
mod document_symbols;
mod file_interface;
mod file_rename;
mod folding;
mod goto_definition;
mod goto_implementation;
mod goto_type_definition;
mod hierarchy;
mod hover;
mod implicit_uses;
mod inlay_hints;
mod inline_values;
mod java_stubs;
mod labels;
mod navigation_target;
mod near_names;
mod on_type;
mod references;
mod selection_range;
mod semantic_tokens;
mod shape;
mod signature_help;
mod source_actions;
mod statistics;
mod stored_memory;
mod type_parameters;
mod uses;
mod workspace_symbols;

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use hir::{FileChange, FileId, ProjectModel, RootDatabase, SourceDatabase};
use syntax::{SyntaxError, TextRange};

pub use assists::{Assist, FromJava, InJava, JavaChange, JavaParameter};
pub use code_lens::{CodeLens, CodeLensKind, TestTarget};
pub use completion::{CompletionItem, CompletionKind, Completions};
pub use diagnostics::{Check, Diagnostic, DiagnosticsConfig, Fix, Severity, Stability, TextEdit};
pub use document_links::{DocumentLink, LinkTarget};
pub use document_symbols::DocumentSymbol;
pub use file_interface::FileInterface;
pub use file_rename::{FileMove, OutOfSight};
pub use folding::{Fold, FoldKind};
pub use hierarchy::{HierarchyCall, HierarchyItem, HierarchyKey};
pub use hir::salsa::Cancelled;
pub use hover::HoverResult;
pub use inlay_hints::{HintTarget, InlayHint, InlayHintPart};
pub use inline_values::InlineValue;
pub use java_stubs::{JavaStub, StubLine};
pub use navigation_target::{NavigationFile, NavigationTarget, SymbolKind};
pub use on_type::CommentContinuation;
pub use references::{Access, FileRange, Highlight, RenameError, SourceChange};
pub use semantic_tokens::{SemanticToken, TokenKind, TokenModifiers};
pub use shape::{Shape, ShapeChange, ShapeHit};
pub use signature_help::{SignatureHelp, SignatureInformation};
pub use statistics::{BodyStatistics, DeclarationStatistics, UnsettledName};
pub use stored_memory::{StoredKind, StoredMemory};
pub use uses::{Declared, FileUses};
pub use workspace_symbols::{FoundSymbol, LibraryReading, UnreadSymbol};

/// A result that a newer change may have cancelled.
pub type Cancellable<T> = Result<T, Cancelled>;

/// semadex: whether a query met one that is marked as failed ([`AnalysisHost::recover`]).
static ABANDONED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Owns the database; applies changes.
#[derive(Default)]
pub struct AnalysisHost {
    db: RootDatabase,
}

impl AnalysisHost {
    pub fn set_project_model(&mut self, model: Arc<ProjectModel>) {
        self.db.set_project_model(model);
    }

    pub fn apply_change(&mut self, changes: Vec<FileChange>) {
        self.db.apply_change(changes);
    }

    /// Keeps libraries' package declarations, once read, under `directory`
    /// (`None`: nowhere — each is read from its archive).
    pub fn set_library_tree_store(&mut self, directory: Option<std::path::PathBuf>) {
        self.db.set_library_tree_store(directory);
    }

    /// Sets the libraries' indexes, which of them each source set sees, and
    /// which one is the JDK.
    pub fn set_libraries<Index: Into<hir::LibraryIndex>>(
        &mut self,
        libraries: Vec<(hir::LibrarySource, Index)>,
        by_source_set: Vec<Vec<usize>>,
        jdk: Option<usize>,
    ) {
        self.db.set_libraries(libraries, by_source_set, jdk);
    }

    /// Each archive indexed, with its stamp when read: what a reload needn't
    /// read again.
    pub fn library_stamps(&self) -> rustc_hash::FxHashMap<hir::LibrarySource, hir::ArchiveStamp> {
        self.db.library_stamps()
    }

    /// semadex: lets queries be computed again that Salsa takes for failed. It marks a query
    /// that was cancelled in the middle of a cycle like one that panicked, and an edit
    /// elsewhere makes that mark valid for the new revision, so all that need the query are
    /// "cancelled" for good. A mark only counts until the next cancellation, which this is.
    pub fn recover(&mut self) {
        if ABANDONED.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.trigger_lru_eviction();
        }
    }

    /// Drops results beyond each query's limit. Salsa does so only between
    /// revisions on its own; a pass over every file calls this between
    /// batches so it doesn't keep all files' results. Waits for snapshots
    /// to be dropped.
    pub fn trigger_lru_eviction(&mut self) {
        use hir::salsa::Database;
        self.db.trigger_lru_eviction();
    }

    /// What the database keeps, by query and by kind of value, the largest
    /// first. Waits for snapshots to be dropped.
    pub fn stored_memory(&mut self) -> Vec<StoredMemory> {
        stored_memory::stored_memory(&mut self.db)
    }

    /// A snapshot to answer questions with, possibly on another thread.
    pub fn analysis(&self) -> Analysis {
        Analysis {
            db: self.db.clone(),
        }
    }
}

/// A read-only snapshot of the database.
#[derive(Clone)]
pub struct Analysis {
    db: RootDatabase,
}

impl Analysis {
    fn with_db<T>(&self, query: impl FnOnce(&RootDatabase) -> T) -> Cancellable<T> {
        let result = Cancelled::catch(AssertUnwindSafe(|| query(&self.db)));
        if let Err(Cancelled::PropagatedPanic) = result {
            ABANDONED.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        result
    }

    /// What other files' analysis reads of `file` (`None`: no such file).
    pub fn file_interface(&self, file: FileId) -> Cancellable<Option<FileInterface>> {
        self.with_db(|db| file_interface::file_interface(db, file))
    }

    /// semadex: what `file` looks like from Java, `stem` being its name
    /// without `.kt`.
    pub fn java_stubs(&self, file: FileId, stem: &str) -> Cancellable<Arc<Vec<JavaStub>>> {
        self.with_db(|db| match db.source_file(file) {
            Some(source) => java_stubs::java_stubs(db, source, stem.to_owned()),
            None => Arc::default(),
        })
    }

    /// semadex: the code of a file that has a shape.
    pub fn shape_hits(&self, file: FileId, shape: &Shape) -> Cancellable<Vec<ShapeHit>> {
        self.with_db(|db| shape::find(db, file, shape))
    }

    /// semadex: what replacing code of a shape changes in a file, or why it
    /// can't be done.
    pub fn shape_change(
        &self,
        file: FileId,
        shape: &Shape,
    ) -> Cancellable<Result<ShapeChange, String>> {
        self.with_db(|db| shape::replace(db, file, shape))
    }

    /// Every file of the workspace's source sets.
    pub fn workspace_files(&self) -> Cancellable<Vec<FileId>> {
        self.with_db(|db| {
            db.all_files()
                .into_iter()
                .map(|file| file.file_id(db))
                .collect()
        })
    }

    pub fn file_text(&self, file: FileId) -> Cancellable<Option<Arc<str>>> {
        self.with_db(|db| db.source_file(file).map(|source| source.text(db).clone()))
    }

    /// Where the parser couldn't make sense of the file.
    pub fn syntax_errors(&self, file: FileId) -> Cancellable<Vec<SyntaxError>> {
        self.with_db(|db| match db.source_file(file) {
            Some(source) => hir::parse(db, source).errors(),
            None => Vec::new(),
        })
    }

    /// What can be written at `offset`.
    pub fn completions(&self, file: FileId, offset: usize) -> Cancellable<Completions> {
        self.with_db(|db| completion::completions(db, file, offset))
    }

    /// semadex: what `file` uses of the workspace.
    pub fn file_uses(&self, file: FileId) -> Cancellable<FileUses> {
        self.with_db(|db| uses::file_uses(db, file))
    }

    /// Every place the name at `offset` refers to the same thing.
    pub fn references(
        &self,
        file: FileId,
        offset: usize,
        include_declaration: bool,
    ) -> Cancellable<Vec<FileRange>> {
        self.with_db(|db| references::references_of_family(db, file, offset, include_declaration))
    }

    /// semadex: where it may be used too, after a value whose type isn't known.
    pub fn unsure_uses(&self, file: FileId, offset: usize) -> Cancellable<Vec<FileRange>> {
        self.with_db(|db| references::unsure_uses(db, file, offset))
    }

    /// The occurrences in `file` of what the name at `offset` means, writes
    /// told apart.
    pub fn highlights(&self, file: FileId, offset: usize) -> Cancellable<Vec<Highlight>> {
        self.with_db(|db| references::highlights(db, file, offset))
    }

    /// The range of the name at `offset` when it can be renamed.
    /// What renaming or moving `moves`' files changes in the code (see
    /// `file_rename`), as edits to the files before they move.
    /// semadex: the uses that the move takes out of sight.
    pub fn out_of_sight(&self, moves: &[FileMove]) -> Cancellable<Vec<OutOfSight>> {
        self.with_db(|db| file_rename::out_of_sight(db, moves))
    }

    pub fn will_rename_files(&self, moves: &[FileMove]) -> Cancellable<SourceChange> {
        self.with_db(|db| file_rename::will_rename_files(db, moves))
    }

    pub fn prepare_rename(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Result<TextRange, RenameError>> {
        self.with_db(|db| references::prepare_rename(db, file, offset))
    }

    /// The edits renaming the name at `offset` everywhere.
    pub fn rename(
        &self,
        file: FileId,
        offset: usize,
        new_name: &str,
    ) -> Cancellable<Result<SourceChange, RenameError>> {
        self.with_db(|db| references::rename(db, file, offset, new_name))
    }

    /// What each name in `file` is, for colouring.
    pub fn semantic_tokens(&self, file: FileId) -> Cancellable<Vec<SemanticToken>> {
        self.with_db(|db| semantic_tokens::semantic_tokens(db, file))
    }

    /// The regions of `file` an editor can fold.
    pub fn folding_ranges(&self, file: FileId) -> Cancellable<Vec<Fold>> {
        self.with_db(|db| folding::folding_ranges(db, file))
    }

    /// semadex: what can be done with the code in a range.
    /// With `changes_java` the client changes Java code along.
    pub fn assists(
        &self,
        file: FileId,
        range: TextRange,
        changes_java: bool,
    ) -> Cancellable<Vec<Assist>> {
        self.with_db(|db| assists::assists(db, file, range, changes_java))
    }

    /// semadex: a name for the file that the selected declaration could be moved to.
    pub fn movable(&self, file: FileId, range: TextRange) -> Cancellable<Option<String>> {
        self.with_db(|db| assists::movable(db, file, range))
    }

    /// semadex: that declaration moved from the file at `from` to the one at `path`, which is `to` if it is there.
    pub fn relocated(
        &self,
        file: FileId,
        range: TextRange,
        from: &std::path::Path,
        path: &std::path::Path,
        to: Option<FileId>,
        changes_java: bool,
    ) -> Cancellable<Result<(SourceChange, Vec<InJava>), String>> {
        self.with_db(|db| assists::relocated(db, file, range, from, path, to, changes_java))
    }

    /// semadex: the change of an assist, with the name that was chosen, or why it can't be done.
    pub fn resolve_assist(
        &self,
        file: FileId,
        range: TextRange,
        id: &str,
        name: Option<&str>,
        changes_java: bool,
    ) -> Cancellable<Result<(SourceChange, Vec<InJava>), String>> {
        self.with_db(|db| assists::resolve(db, file, range, id, name, changes_java))
    }

    /// semadex: what Kotlin code needs when a method of Java, whose name is at a place, gets other
    /// parameters. Of the `old` ones it is said which takes any number of values.
    pub fn follow_java_signature(
        &self,
        file: FileId,
        offset: usize,
        old: &[(String, bool)],
        new: &[FromJava],
    ) -> Cancellable<Result<SourceChange, String>> {
        self.with_db(|db| assists::follow_java(db, file, offset, old, new))
    }

    /// The edits that organize `file`'s imports; none when they are.
    pub fn organize_imports(&self, file: FileId) -> Cancellable<Vec<TextEdit>> {
        self.with_db(|db| source_actions::organize_imports(db, file))
    }

    /// The edits that fix what is certainly wrong with `file`'s imports and
    /// `package` line; none when nothing is.
    pub fn fix_all(&self, file: FileId) -> Cancellable<Vec<TextEdit>> {
        self.with_db(|db| source_actions::fix_all(db, file))
    }

    /// The web addresses in `file`'s comments and the names its KDoc links
    /// to.
    pub fn document_links(&self, file: FileId) -> Cancellable<Vec<DocumentLink>> {
        self.with_db(|db| document_links::document_links(db, file))
    }

    /// Where the KDoc name starting at `offset` is declared.
    pub fn resolve_document_link(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Option<NavigationTarget>> {
        self.with_db(|db| document_links::resolve_document_link(db, file, offset))
    }

    /// The names in `visible` whose values a debugger stopped at
    /// `stopped_at` shows: its frame's parameters and locals, up to the
    /// line it's stopped on.
    pub fn inline_values(
        &self,
        file: FileId,
        visible: TextRange,
        stopped_at: usize,
    ) -> Cancellable<Vec<InlineValue>> {
        self.with_db(|db| inline_values::inline_values(db, file, visible, stopped_at))
    }

    /// The `{ … }` the `}` just before `offset` closes.
    pub fn closed_block(&self, file: FileId, offset: usize) -> Cancellable<Option<TextRange>> {
        self.with_db(|db| on_type::closed_block(db, file, offset))
    }

    /// How a line just started at `offset` inside a block comment goes on.
    pub fn comment_continuation(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Option<CommentContinuation>> {
        self.with_db(|db| on_type::comment_continuation(db, file, offset))
    }

    /// For each offset, the ranges "expand selection" grows through, from
    /// the innermost out.
    pub fn selection_ranges(
        &self,
        file: FileId,
        offsets: &[usize],
    ) -> Cancellable<Vec<Vec<TextRange>>> {
        self.with_db(|db| selection_range::selection_ranges(db, file, offsets))
    }

    /// The lenses over `file`'s declarations: reference counts to resolve,
    /// test runs.
    pub fn code_lenses(&self, file: FileId) -> Cancellable<Vec<CodeLens>> {
        self.with_db(|db| code_lens::code_lenses(db, file))
    }

    /// The signatures of the call around `offset`.
    pub fn signature_help(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Option<SignatureHelp>> {
        self.with_db(|db| signature_help::signature_help(db, file, offset))
    }

    /// The diagnostics of `file` the configuration enables.
    pub fn diagnostics(
        &self,
        file: FileId,
        config: &DiagnosticsConfig,
    ) -> Cancellable<Vec<Diagnostic>> {
        self.with_db(|db| diagnostics::diagnostics(db, file, config))
    }

    /// The file's declarations as a tree.
    pub fn document_symbols(&self, file: FileId) -> Cancellable<Vec<DocumentSymbol>> {
        self.with_db(|db| document_symbols::document_symbols(db, file))
    }

    /// Workspace declarations whose names match `query`.
    pub fn workspace_symbols(
        &self,
        query: &str,
        limit: usize,
        reading: LibraryReading,
    ) -> Cancellable<Vec<FoundSymbol>> {
        self.with_db(|db| workspace_symbols::workspace_symbols(db, query, limit, reading))
    }

    /// Every library's archives: each compiled one, and its sources.
    pub fn library_archives(&self) -> Cancellable<Vec<std::path::PathBuf>> {
        self.with_db(|db| hir::library_archives(db))
    }

    /// The text of the file `entry` of `archive` a library declaration is
    /// shown from (a [`NavigationFile::Library`]'s).
    pub fn library_entry_text(
        &self,
        archive: &std::path::Path,
        entry: &str,
    ) -> Cancellable<Option<std::sync::Arc<str>>> {
        self.with_db(|db| hir::library_entry_text(db, archive, entry))
    }

    /// Where the library class `package.name` a query found unread is.
    pub fn resolve_workspace_symbol(
        &self,
        package: &str,
        name: &str,
    ) -> Cancellable<Option<NavigationTarget>> {
        self.with_db(|db| workspace_symbols::resolve_workspace_symbol(db, package, name))
    }

    /// What the name at `offset` is: its signature, documentation, place.
    pub fn hover(&self, file: FileId, offset: usize) -> Cancellable<Option<HoverResult>> {
        self.with_db(|db| hover::hover(db, file, offset))
    }

    /// Inferred types of the locals in `range` (the whole file when
    /// `None`) that don't write one.
    pub fn inlay_hints(
        &self,
        file: FileId,
        range: Option<TextRange>,
    ) -> Cancellable<Vec<InlayHint>> {
        self.with_db(|db| inlay_hints::inlay_hints(db, file, range))
    }

    /// Where each part of the hint at `offset` leads (see
    /// [`HintTarget::LibraryDeclaration`]).
    pub fn resolve_inlay_hint(
        &self,
        file: FileId,
        offset: u32,
    ) -> Cancellable<Vec<Option<NavigationTarget>>> {
        self.with_db(|db| inlay_hints::resolve_inlay_hint(db, file, offset))
    }

    /// The declarations the name at `offset` refers to.
    pub fn goto_definition(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Vec<NavigationTarget>> {
        self.with_db(|db| goto_definition::goto_definition(db, file, offset))
    }

    /// What the completion item `label` offered at `offset` names, as
    /// `completionItem/resolve` documents it: its whole signature, its
    /// documentation, where it's declared.
    pub fn completion_documentation(
        &self,
        file: FileId,
        offset: usize,
        label: &str,
    ) -> Cancellable<Option<String>> {
        self.with_db(|db| completion::documentation(db, file, offset, label))
    }

    /// The classes of the type of what's named at `offset`.
    pub fn goto_type_definition(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Vec<NavigationTarget>> {
        self.with_db(|db| goto_type_definition::goto_type_definition(db, file, offset))
    }

    /// What implements the declaration named at `offset`: a class's
    /// subclasses, a member's overrides, an `expect`'s `actual`s.
    /// Where the name at `offset` is declared for every platform: an
    /// `actual`'s `expect`, else its definition.
    pub fn goto_declaration(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Vec<NavigationTarget>> {
        self.with_db(|db| goto_definition::goto_declaration(db, file, offset))
    }

    /// The class at `offset`, to show the hierarchy of.
    pub fn prepare_type_hierarchy(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Vec<HierarchyItem>> {
        self.with_db(|db| hierarchy::prepare_type_hierarchy(db, file, offset))
    }

    /// A class's direct supertypes (`key` resolved from `from`).
    pub fn supertypes(&self, from: FileId, key: &HierarchyKey) -> Cancellable<Vec<HierarchyItem>> {
        self.with_db(|db| hierarchy::supertypes(db, from, key))
    }

    /// The workspace classes extending a class directly.
    pub fn subtypes(&self, from: FileId, key: &HierarchyKey) -> Cancellable<Vec<HierarchyItem>> {
        self.with_db(|db| hierarchy::subtypes(db, from, key))
    }

    /// The function at `offset`, to show the calls of.
    pub fn prepare_call_hierarchy(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Vec<HierarchyItem>> {
        self.with_db(|db| hierarchy::prepare_call_hierarchy(db, file, offset))
    }

    /// Who calls a function, grouped by caller.
    pub fn incoming_calls(&self, key: &HierarchyKey) -> Cancellable<Vec<HierarchyCall>> {
        self.with_db(|db| hierarchy::incoming_calls(db, key))
    }

    /// What a function calls, grouped by callee.
    pub fn outgoing_calls(&self, key: &HierarchyKey) -> Cancellable<Vec<HierarchyCall>> {
        self.with_db(|db| hierarchy::outgoing_calls(db, key))
    }

    /// What the member named at `offset` overrides directly.
    pub fn goto_super(&self, file: FileId, offset: usize) -> Cancellable<Vec<NavigationTarget>> {
        self.with_db(|db| goto_definition::goto_super(db, file, offset))
    }

    pub fn goto_implementation(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Vec<NavigationTarget>> {
        self.with_db(|db| goto_implementation::goto_implementation(db, file, offset))
    }

    /// Computes `files`' item trees so later queries find them cached.
    pub fn prime_item_trees(&self, files: &[FileId]) -> Cancellable<()> {
        self.with_db(|db| statistics::prime_item_trees(db, files))
    }

    /// Workspace-wide declaration and resolution counts.
    pub fn declaration_statistics(&self) -> Cancellable<DeclarationStatistics> {
        self.with_db(statistics::declaration_statistics)
    }

    /// What inference resolves in the bodies of `files`.
    pub fn body_statistics(&self, files: &[FileId]) -> Cancellable<BodyStatistics> {
        self.with_db(|db| statistics::body_statistics(db, files))
    }

    /// The names in `file`'s bodies inference left unresolved or with
    /// several candidates.
    pub fn unsettled_names(&self, file: FileId) -> Cancellable<Vec<UnsettledName>> {
        self.with_db(|db| statistics::unsettled_names(db, file))
    }

    /// The range of the declaration name at `offset`, when there is one.
    pub fn declaration_name_at(
        &self,
        file: FileId,
        offset: usize,
    ) -> Cancellable<Option<TextRange>> {
        self.with_db(|db| {
            let source = db.source_file(file)?;
            let tree = hir::file_item_tree(db, source);
            let source_map = hir::file_item_source_map(db, source);
            tree.indexed_items()
                .map(|(item, _)| source_map.ranges(item).name_range)
                .find(|name_range| name_range.contains(offset))
        })
    }
}

#[cfg(test)]
mod tests;
