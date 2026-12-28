//! The language server: LSP over stdio.
//!
//! One main thread owns the editor state (open documents, the file system
//! view, the database host). Requests run on a thread pool, each against a
//! database snapshot; an edit cancels snapshots still computing, and their
//! requests are answered "content modified" (a diagnostic pull "server
//! cancelled, pull again"). Loading the workspace runs in
//! the background and reports progress.

mod agent;
mod code_actions;
mod code_lens;
pub(crate) mod convert;
mod editing;
mod formatting;
mod gradle_export;
mod handlers;
mod hierarchy;
mod included_formatter;
mod invalidate;
mod java_stubs;
mod jdk_download;
pub(crate) mod library_sources;
mod maven_export;
mod model_export;
mod notes;
mod progress;
mod pull_diagnostics;
mod semantic_tokens;
mod settings;
mod shape;
#[cfg(test)]
mod tests;
mod uses;
mod workspace_builds;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, select};
use ide::AnalysisHost;
use lsp_server::{Connection, ExtractError, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::Notification as _;
use lsp_types::request::Request as _;
use lsp_types::{
    InitializeParams, InitializeResult, OneOf, ServerCapabilities, ServerInfo,
    TextDocumentSyncCapability, TextDocumentSyncKind, WorkDoneProgress, WorkDoneProgressBegin,
    WorkDoneProgressCreateParams, WorkDoneProgressEnd, notification, request,
};
use project_model::ProjectModel;
use rustc_hash::FxHashMap;
use vfs::{FileId, Vfs};

use crate::load::{self, LoadedFiles};
use crate::log::{Context, Event, FileRef, Hashed, SafeToken};

pub(crate) use convert::uri_of;
pub(crate) use library_sources::cache_directory;

/// The progress token of workspace loading (one per load: a reload may
/// start while one is running).
const LOADING_TOKEN: &str = "kotlin-analyzer/loading";
const EXPORT_TOKEN: &str = "kotlin-analyzer/gradle";
const JDK_TOKEN: &str = "kotlin-analyzer/jdk-download";

/// `workspace/executeCommand`: reload the project model and re-read the
/// workspace's files.
pub const RELOAD_COMMAND: &str = "kotlin-analyzer.reloadWorkspace";

/// `workspace/executeCommand`: download a JDK into `~/.jdks` — asking which,
/// or, with arguments `[vendor, release]`, that one (`docs/spec/jdk.md`).
pub const DOWNLOAD_JDK_COMMAND: &str = "kotlin-analyzer.downloadJdk";

/// `workspace/executeCommand`: delete the project's caches and read it as
/// for the first time (`invalidate`).
pub const INVALIDATE_COMMAND: &str = "kotlin-analyzer.invalidateCachesAndRestart";

/// How a session ended. LSP: an `exit` not preceded by `shutdown` (or a
/// client that just went away) ends with exit code 1.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ending {
    AfterShutdown,
    WithoutShutdown,
}

pub fn run() -> Result<Ending, String> {
    crate::log::enable_output();
    let (connection, io_threads) = Connection::stdio();
    let ending = run_on(&connection)?;
    drop(connection);
    io_threads.join().map_err(|error| error.to_string())?;
    Ok(ending)
}

/// Serves `connection` until the client says `exit` (or goes away).
pub(crate) fn run_on(connection: &Connection) -> Result<Ending, String> {
    run_on_with_java(connection, project_model::jdk::JavaEnvironment::current())
}

/// [`run_on`], with `java` for where the JDK is.
pub(crate) fn run_on_with_java(
    connection: &Connection,
    java: project_model::jdk::JavaEnvironment,
) -> Result<Ending, String> {
    let (initialize_id, initialize_params) = connection
        .initialize_start()
        .map_err(|error| error.to_string())?;
    // `workspace.diagnostics.refreshSupport` (LSP 3.17), which
    // `lsp_types`' capabilities don't have.
    let diagnostics_refresh =
        initialize_params["capabilities"]["workspace"]["diagnostics"]["refreshSupport"]
            .as_bool()
            .unwrap_or(false);
    let library_documents =
        library_sources::LibraryDocuments::of(&initialize_params["capabilities"]);
    let params: InitializeParams =
        serde_json::from_value(initialize_params).map_err(|error| error.to_string())?;
    let folders = workspace_folders(&params);
    let root = folders[0].clone();
    let project_json = params
        .initialization_options
        .as_ref()
        .and_then(|options| options.get("projectJson"))
        .and_then(|path| path.as_str())
        .map(PathBuf::from);
    let diagnostics_config = settings::diagnostics_config(params.initialization_options.as_ref());
    let formatting = settings::formatting_config(params.initialization_options.as_ref());
    let code_lens_config = settings::code_lens_config(params.initialization_options.as_ref());
    let agent_sockets = settings::agent_socket_directory(params.initialization_options.as_ref());
    let exports = settings::exports(params.initialization_options.as_ref());
    let offer_jdk_download = params
        .initialization_options
        .as_ref()
        .and_then(|options| options.get("offerJdkDownload"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let log_level = settings::log_level(params.initialization_options.as_ref());
    crate::log::start_session(&root, log_level);
    log_session_start(&params, &root, &diagnostics_config, &formatting, exports);
    let encoding = position_encoding(&params.capabilities);
    let result = InitializeResult {
        capabilities: lsp_types::ServerCapabilities {
            position_encoding: Some(match encoding {
                vfs::ColumnUnit::Utf8 => lsp_types::PositionEncodingKind::UTF8,
                vfs::ColumnUnit::Utf16 => lsp_types::PositionEncodingKind::UTF16,
            }),
            ..capabilities()
        },
        server_info: Some(ServerInfo {
            name: "kotlin-analyzer".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }),
    };
    let mut result = serde_json::to_value(result).map_err(|error| error.to_string())?;
    // LSP 3.17's type hierarchy and 3.18's formatting of several ranges at
    // once, which `lsp_types`' capabilities don't have.
    result["capabilities"]["typeHierarchyProvider"] = serde_json::Value::Bool(true);
    result["capabilities"]["documentRangeFormattingProvider"] =
        serde_json::json!({ "rangesSupport": true });
    if library_documents == library_sources::LibraryDocuments::Virtual {
        result["capabilities"]["workspace"]["textDocumentContent"] =
            serde_json::json!({ "schemes": [convert::LIBRARY_SCHEME] });
    }
    connection
        .initialize_finish(initialize_id, result)
        .map_err(|error| error.to_string())?;
    let mut state = GlobalState::new(connection.sender.clone(), root, project_json);
    state.folders = folders;
    state.encoding = encoding;
    state.pull_diagnostics = params
        .capabilities
        .text_document
        .as_ref()
        .is_some_and(|text_document| text_document.diagnostic.is_some());
    state.diagnostics_refresh = diagnostics_refresh;
    state.refreshes = ClientRefreshes::of(&params.capabilities);
    state.applies_edits = params
        .capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.apply_edit)
        .unwrap_or(false);
    if watches_files(&params.capabilities) {
        state.register_file_watchers();
    }
    state.diagnostics_config = Arc::new(diagnostics_config);
    state.formatting = Arc::new(formatting);
    state.code_lens_config = code_lens_config;
    state.code_actions = code_actions::CodeActionSupport::of(&params.capabilities);
    state.resolves_symbol_ranges = resolves_symbol_ranges(&params.capabilities);
    state.library_documents = library_documents;
    if let Some(directory) = agent_sockets {
        state.agent_sockets = agent::listen(&directory, &state.folders, &state.task_sender);
    }
    state.exports = exports;
    state.jdk_missing = java.runtime().is_none();
    state.java = java;
    state.start_loading();
    state.start_export();
    if offer_jdk_download {
        state.offer_jdk_download_if_missing();
    }
    let ending = state.main_loop(&connection.receiver);
    Event::info("session-ended")
        .text(
            "ending",
            match ending {
                Ok(Ending::AfterShutdown) => "after-shutdown",
                Ok(Ending::WithoutShutdown) => "without-shutdown",
                Err(_) => "connection-error",
            },
        )
        .count("requests", state.requests_received)
        .count("panics", crate::log::panics_so_far())
        .emit();
    ending
}

/// The session's first event: this build, the machine, the client and the
/// settings — what any report needs first.
fn log_session_start(
    params: &InitializeParams,
    root: &std::path::Path,
    diagnostics: &ide::DiagnosticsConfig,
    formatting: &formatting::FormattingConfig,
    exports: workspace_builds::Exports,
) {
    let client = params.client_info.as_ref();
    let disabled: Vec<&'static str> = diagnostics
        .disabled
        .iter()
        .map(|check| check.name())
        .collect();
    let threads = std::thread::available_parallelism().map_or(0, std::num::NonZero::get);
    Event::info("session-started")
        .text("version", env!("CARGO_PKG_VERSION"))
        .text("os", std::env::consts::OS)
        .text("arch", std::env::consts::ARCH)
        .count("cpus", threads)
        .token(
            "client",
            SafeToken::of(client.map_or("unknown", |client| client.name.as_str())),
        )
        .token(
            "client-version",
            SafeToken::of(
                client
                    .and_then(|client| client.version.as_deref())
                    .unwrap_or("unknown"),
            ),
        )
        .hash("workspace", Hashed::of(&root.to_string_lossy()))
        .flag("gradle-export", exports.gradle)
        .flag("maven-export", exports.maven)
        .flag("experimental-checks", diagnostics.experimental)
        .texts("disabled-checks", disabled)
        .text("formatter", formatting.formatter_name())
        .emit();
    if let Some(location) = crate::log::file_location() {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr().lock(),
            "kotlin-analyzer: this session's log is {location}"
        );
    }
}

fn capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(
            TextDocumentSyncKind::INCREMENTAL,
        )),
        definition_provider: Some(OneOf::Left(true)),
        declaration_provider: Some(lsp_types::DeclarationCapability::Simple(true)),
        call_hierarchy_provider: Some(lsp_types::CallHierarchyServerCapability::Simple(true)),
        diagnostic_provider: Some(lsp_types::DiagnosticServerCapabilities::Options(
            lsp_types::DiagnosticOptions {
                identifier: Some("kotlin-analyzer".to_owned()),
                inter_file_dependencies: true,
                workspace_diagnostics: true,
                work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
            },
        )),
        implementation_provider: Some(lsp_types::ImplementationProviderCapability::Simple(true)),
        type_definition_provider: Some(lsp_types::TypeDefinitionProviderCapability::Simple(true)),
        hover_provider: Some(lsp_types::HoverProviderCapability::Simple(true)),
        code_action_provider: Some(lsp_types::CodeActionProviderCapability::Options(
            lsp_types::CodeActionOptions {
                code_action_kinds: Some(code_actions::kinds()),
                resolve_provider: Some(true),
                work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
            },
        )),
        completion_provider: Some(lsp_types::CompletionOptions {
            trigger_characters: Some(vec![".".to_owned(), ":".to_owned()]),
            resolve_provider: Some(true),
            ..lsp_types::CompletionOptions::default()
        }),
        signature_help_provider: Some(lsp_types::SignatureHelpOptions {
            trigger_characters: Some(vec!["(".to_owned(), ",".to_owned()]),
            retrigger_characters: Some(vec![",".to_owned()]),
            ..lsp_types::SignatureHelpOptions::default()
        }),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Right(lsp_types::RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        })),
        folding_range_provider: Some(lsp_types::FoldingRangeProviderCapability::Simple(true)),
        selection_range_provider: Some(lsp_types::SelectionRangeProviderCapability::Simple(true)),
        code_lens_provider: Some(lsp_types::CodeLensOptions {
            resolve_provider: Some(true),
        }),
        semantic_tokens_provider: Some(
            lsp_types::SemanticTokensServerCapabilities::SemanticTokensOptions(
                lsp_types::SemanticTokensOptions {
                    legend: editing::semantic_tokens_legend(),
                    full: Some(lsp_types::SemanticTokensFullOptions::Delta { delta: Some(true) }),
                    range: Some(true),
                    ..lsp_types::SemanticTokensOptions::default()
                },
            ),
        ),
        inlay_hint_provider: Some(OneOf::Right(
            lsp_types::InlayHintServerCapabilities::Options(lsp_types::InlayHintOptions {
                resolve_provider: Some(true),
                ..lsp_types::InlayHintOptions::default()
            }),
        )),
        document_symbol_provider: Some(OneOf::Left(true)),
        inline_value_provider: Some(OneOf::Left(true)),
        document_link_provider: Some(lsp_types::DocumentLinkOptions {
            resolve_provider: Some(true),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        }),
        document_formatting_provider: Some(OneOf::Left(true)),
        document_range_formatting_provider: Some(OneOf::Left(true)),
        document_on_type_formatting_provider: Some(lsp_types::DocumentOnTypeFormattingOptions {
            first_trigger_character: formatting::TYPED_FIRST.to_owned(),
            more_trigger_character: Some(vec![formatting::TYPED_MORE.to_owned()]),
        }),
        workspace_symbol_provider: Some(OneOf::Right(lsp_types::WorkspaceSymbolOptions {
            resolve_provider: Some(true),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        })),
        workspace: Some(lsp_types::WorkspaceServerCapabilities {
            workspace_folders: Some(lsp_types::WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(OneOf::Left(true)),
            }),
            file_operations: Some(lsp_types::WorkspaceFileOperationsServerCapabilities {
                will_rename: Some(kotlin_files_and_folders()),
                did_rename: Some(kotlin_files_and_folders()),
                did_create: Some(kotlin_files_and_folders()),
                did_delete: Some(kotlin_files_and_folders()),
                ..lsp_types::WorkspaceFileOperationsServerCapabilities::default()
            }),
        }),
        execute_command_provider: Some(lsp_types::ExecuteCommandOptions {
            commands: vec![
                RELOAD_COMMAND.to_owned(),
                DOWNLOAD_JDK_COMMAND.to_owned(),
                INVALIDATE_COMMAND.to_owned(),
            ],
            ..lsp_types::ExecuteCommandOptions::default()
        }),
        // semadex: a formatting request needs the document and nothing else.
        experimental: Some(serde_json::json!({ "formatsWhileLoading": true })),
        ..ServerCapabilities::default()
    }
}

/// Whether the client asks for a workspace symbol's range only when one
/// is chosen (`workspaceSymbol/resolve`).
fn resolves_symbol_ranges(capabilities: &lsp_types::ClientCapabilities) -> bool {
    capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.symbol.as_ref())
        .and_then(|symbol| symbol.resolve_support.as_ref())
        .is_some_and(|support| {
            support
                .properties
                .iter()
                .any(|property| property == "location.range")
        })
}

/// UTF-8 columns when the client offers them — the text's own unit,
/// nothing to count — else UTF-16, LSP's default.
fn position_encoding(capabilities: &lsp_types::ClientCapabilities) -> vfs::ColumnUnit {
    let offered = capabilities
        .general
        .as_ref()
        .and_then(|general| general.position_encodings.as_ref());
    let utf8 =
        offered.is_some_and(|encodings| encodings.contains(&lsp_types::PositionEncodingKind::UTF8));
    if utf8 {
        vfs::ColumnUnit::Utf8
    } else {
        vfs::ColumnUnit::Utf16
    }
}

/// What file operations the server wants to hear of: Kotlin files, and
/// folders (which may hold some).
fn kotlin_files_and_folders() -> lsp_types::FileOperationRegistrationOptions {
    let filter = |glob: &str, matches| lsp_types::FileOperationFilter {
        scheme: Some("file".to_owned()),
        pattern: lsp_types::FileOperationPattern {
            glob: glob.to_owned(),
            matches: Some(matches),
            options: None,
        },
    };
    lsp_types::FileOperationRegistrationOptions {
        filters: vec![
            filter("**/*.{kt,kts}", lsp_types::FileOperationPatternKind::File),
            filter("**/*", lsp_types::FileOperationPatternKind::Folder),
        ],
    }
}

/// The workspace folders; without any, the (deprecated) root URI, else the
/// current directory — the first is the primary one (the log's, a given
/// model file's).
fn workspace_folders(params: &InitializeParams) -> Vec<PathBuf> {
    let folders: Vec<PathBuf> = params
        .workspace_folders
        .iter()
        .flatten()
        .filter_map(|folder| convert::path_of(&folder.uri))
        .collect();
    if folders.is_empty() {
        vec![workspace_root(params)]
    } else {
        folders
    }
}

/// The first workspace folder, else the (deprecated) root URI, else the
/// current directory.
fn workspace_root(params: &InitializeParams) -> PathBuf {
    let from_folders = params
        .workspace_folders
        .as_ref()
        .and_then(|folders| folders.first())
        .and_then(|folder| convert::path_of(&folder.uri));
    #[allow(deprecated)]
    let from_root_uri = params.root_uri.as_ref().and_then(convert::path_of);
    from_folders
        .or(from_root_uri)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// What the export's progress says while it runs the build at `root`:
/// `gradle kotlinAnalyzerModel`, with the build's name when there are
/// several.
/// What a file changed on disk does to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ModelChange {
    /// The workspace is read again at once: the model file, or a POM
    /// (the modules and directories it gives).
    reload: bool,
    /// The build is exported again: a build file.
    export: bool,
}

impl ModelChange {
    fn of(path: &std::path::Path, is_model_file: bool) -> ModelChange {
        if is_model_file {
            return ModelChange {
                reload: true,
                export: false,
            };
        }
        let maven_build_file = project_model::maven::is_build_file(path);
        let direct_build_file = project_model::bazel::is_build_file(path)
            || project_model::amper::is_build_file(path)
            || project_model::ant::is_build_file(path);
        ModelChange {
            reload: (maven_build_file && project_model::maven::is_pom(path)) || direct_build_file,
            export: maven_build_file || gradle_export::is_build_file(path),
        }
    }

    fn touches_the_model(self) -> bool {
        self.reload || self.export
    }
}

fn export_message(root: &std::path::Path, index: usize, count: usize) -> String {
    if count == 1 {
        return "gradle kotlinAnalyzerModel".to_owned();
    }
    let name = root.file_name().map_or_else(
        || root.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    format!("{name} ({}/{count})", index + 1)
}

/// Work finished off the main thread.
enum Task {
    Response(Response),
    /// A load finished; `generation` tells it from a later one.
    Loaded {
        generation: u64,
        loaded: Result<LoadedFiles, LoadFailure>,
    },
    /// The background Gradle exports (one per build) finished, after `took`.
    ModelExported {
        exports: Vec<model_export::Export>,
        took: Duration,
    },
    /// A request on the background pool is done (answered, cancelled or
    /// failed).
    BackgroundFinished,
    /// Progress of work off the main thread, to send (see `progress`).
    Progress {
        token: String,
        /// The progress begins: ask the client to create its token first.
        create: bool,
        progress: WorkDoneProgress,
    },
    /// An agent's query, from a socket (see `agent`).
    Agent {
        request: crate::agent::protocol::AgentRequest,
        replier: agent::Replier,
    },
    /// A workspace check's first step ended: what to check.
    CheckPlanned {
        request: RequestId,
        plan: ide::Cancellable<pull_diagnostics::WorkspacePlan>,
    },
    /// A batch of a workspace check ended.
    CheckBatch {
        request: RequestId,
        reports: ide::Cancellable<Vec<lsp_types::WorkspaceDocumentDiagnosticReport>>,
    },
    /// A JDK download ended (see `jdk_download`).
    JdkDownloaded {
        installed: Result<jdk_download::InstalledJdk, jdk_download::Failure>,
        took: Duration,
    },
    Diagnostics {
        file: FileId,
        version: i32,
        /// Which computation for the file it is: only the latest asked
        /// for is published (an earlier one may finish later).
        generation: u64,
        diagnostics: Vec<lsp_types::Diagnostic>,
    },
}

/// Whether the client watches files for the server when asked to.
fn watches_files(capabilities: &lsp_types::ClientCapabilities) -> bool {
    capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.did_change_watched_files.as_ref())
        .and_then(|watched| watched.dynamic_registration)
        .unwrap_or(false)
}

/// What the client can be asked to request again once the workspace has
/// loaded (tokens and hints computed before then knew less).
#[derive(Clone, Copy, Default)]
struct ClientRefreshes {
    semantic_tokens: bool,
    inlay_hints: bool,
    code_lenses: bool,
}

impl ClientRefreshes {
    fn of(capabilities: &lsp_types::ClientCapabilities) -> ClientRefreshes {
        let workspace = capabilities.workspace.as_ref();
        ClientRefreshes {
            semantic_tokens: workspace
                .and_then(|workspace| workspace.semantic_tokens.as_ref())
                .and_then(|tokens| tokens.refresh_support)
                .unwrap_or(false),
            inlay_hints: workspace
                .and_then(|workspace| workspace.inlay_hint.as_ref())
                .and_then(|hints| hints.refresh_support)
                .unwrap_or(false),
            code_lenses: workspace
                .and_then(|workspace| workspace.code_lens.as_ref())
                .and_then(|lenses| lenses.refresh_support)
                .unwrap_or(false),
        }
    }
}

struct GlobalState {
    sender: Sender<Message>,
    /// The primary workspace folder.
    root: PathBuf,
    /// Every workspace folder, the primary first: read as one workspace.
    folders: Vec<PathBuf>,
    /// Where the exported project model is, when not in the workspace.
    project_json: Option<PathBuf>,
    host: AnalysisHost,
    vfs: Vfs,
    model: Arc<ProjectModel>,
    /// Open documents and their versions.
    open_documents: FxHashMap<FileId, i32>,
    loaded: bool,
    pool: rayon::ThreadPool,
    /// Workspace-wide work (checking every file) runs here, on half the
    /// threads: what the user is waiting for — hover, completion — never
    /// queues behind it.
    background_pool: rayon::ThreadPool,
    /// Numbers the progress of each workspace check.
    next_check: u64,
    /// How many requests run on the background pool.
    background_running: usize,
    /// When to tell the user everything is ready.
    readiness: Readiness,
    task_sender: Sender<Task>,
    task_receiver: Receiver<Task>,
    /// Paths by file id, shared with request threads.
    paths: Arc<Vec<PathBuf>>,
    next_request: i32,
    shutdown_requested: bool,
    /// Which checks run, from the client's settings.
    diagnostics_config: Arc<ide::DiagnosticsConfig>,
    /// How documents are formatted, from the client's settings.
    formatting: Arc<formatting::FormattingConfig>,
    /// Which code lenses the client wants.
    code_lens_config: code_lens::CodeLensConfig,
    code_actions: code_actions::CodeActionSupport,
    resolves_symbol_ranges: bool,
    library_documents: library_sources::LibraryDocuments,
    /// The sockets agents ask on, one per workspace folder no other host
    /// listens for.
    agent_sockets: Vec<agent::ListeningSocket>,
    /// Agents' queries that came before the workspace loaded.
    pending_agent_requests: Vec<(crate::agent::protocol::AgentRequest, agent::Replier)>,
    /// Whether the server may run Gradle to export the model.
    exports: workspace_builds::Exports,
    exporting: bool,
    /// The latest load started: only its result is applied.
    load_generation: u64,
    /// The latest diagnostics computation asked for, per open file.
    diagnostics_generations: FxHashMap<FileId, u64>,
    next_diagnostics_generation: u64,
    refreshes: ClientRefreshes,
    /// The client applies the server's edits (`workspace/applyEdit`).
    applies_edits: bool,
    /// For the log: how many requests the client sent.
    requests_received: u64,
    /// The requests sent to the pool and not answered yet, each with what
    /// tells its job it was cancelled.
    in_flight: FxHashMap<RequestId, Arc<AtomicBool>>,
    /// The semantic tokens last sent per open file (see `semantic_tokens`).
    sent_tokens: Arc<semantic_tokens::SentTokens>,
    /// What a position's column counts, as agreed with the client.
    encoding: vfs::ColumnUnit,
    /// How many times the model (a load) or the settings changed: part of
    /// a pull diagnostics report's id, with what `report_basis` keeps.
    revision: u64,
    /// What the pull diagnostics reports were made from, per file.
    report_basis: Arc<std::sync::Mutex<pull_diagnostics::ReportBasis>>,
    /// The client asks for diagnostics (`textDocument/diagnostic`) rather
    /// than being sent them; and whether it can be asked to ask again.
    pull_diagnostics: bool,
    diagnostics_refresh: bool,
    /// Where the JDK is looked for.
    java: project_model::jdk::JavaEnvironment,
    /// No JDK runs programs: the server offers to download one.
    jdk_missing: bool,
    /// Where a load from scratch (after the caches were invalidated) is.
    fresh_load: FreshLoad,
    /// The workspace checks (`workspace/diagnostic`) in progress, by request.
    workspace_checks: FxHashMap<RequestId, WorkspaceCheck>,
    /// How many of their batches are being checked.
    check_batches_running: usize,
    /// The questions about downloading a JDK the client hasn't answered.
    jdk_questions: FxHashMap<RequestId, jdk_download::JdkQuestion>,
    downloading_jdk: bool,
}

/// semadex: whether a build of Gradle or Maven writes such a file.
fn is_generated(path: &std::path::Path) -> bool {
    let parts: Vec<&str> = path.iter().filter_map(|part| part.to_str()).collect();
    parts.windows(2).any(|pair| match pair[0] {
        "build" => pair[1] == "generated",
        "target" => pair[1].starts_with("generated-"),
        _ => false,
    })
}

impl GlobalState {
    fn new(sender: Sender<Message>, root: PathBuf, project_json: Option<PathBuf>) -> GlobalState {
        let (task_sender, task_receiver) = crossbeam_channel::unbounded();
        let threads = std::thread::available_parallelism()
            .map(|count| count.get().min(8))
            .unwrap_or(4);
        GlobalState {
            sender,
            model: Arc::new(ProjectModel::empty(root.clone())),
            folders: vec![root.clone()],
            root,
            project_json,
            host: AnalysisHost::default(),
            vfs: Vfs::default(),
            open_documents: FxHashMap::default(),
            loaded: false,
            pool: rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .thread_name(|index| format!("kotlin-analyzer-worker-{index}"))
                // A job's panic is caught (and logged) where it runs; this
                // keeps one that slips through from aborting the server.
                .panic_handler(|_| {})
                .build()
                .expect("a thread pool of a few threads can be built"),
            background_pool: rayon::ThreadPoolBuilder::new()
                .num_threads((threads / 2).max(1))
                .thread_name(|index| format!("kotlin-analyzer-background-{index}"))
                .panic_handler(|_| {})
                .build()
                .expect("a thread pool of a few threads can be built"),
            next_check: 0,
            background_running: 0,
            readiness: Readiness::default(),
            task_sender,
            task_receiver,
            paths: Arc::default(),
            next_request: 0,
            shutdown_requested: false,
            diagnostics_config: Arc::default(),
            formatting: Arc::default(),
            code_lens_config: code_lens::CodeLensConfig::default(),
            code_actions: code_actions::CodeActionSupport::default(),
            resolves_symbol_ranges: false,
            library_documents: library_sources::LibraryDocuments::Files,
            agent_sockets: Vec::new(),
            pending_agent_requests: Vec::new(),
            exports: workspace_builds::Exports::default(),
            exporting: false,
            load_generation: 0,
            diagnostics_generations: FxHashMap::default(),
            next_diagnostics_generation: 0,
            refreshes: ClientRefreshes::default(),
            applies_edits: false,
            requests_received: 0,
            in_flight: FxHashMap::default(),
            sent_tokens: Arc::default(),
            encoding: vfs::ColumnUnit::Utf16,
            revision: 0,
            report_basis: Arc::default(),
            pull_diagnostics: false,
            diagnostics_refresh: false,
            java: project_model::jdk::JavaEnvironment::default(),
            jdk_missing: false,
            jdk_questions: FxHashMap::default(),
            fresh_load: FreshLoad::None,
            workspace_checks: FxHashMap::default(),
            check_batches_running: 0,
            downloading_jdk: false,
        }
    }

    fn main_loop(&mut self, receiver: &Receiver<Message>) -> Result<Ending, String> {
        loop {
            let settled = self
                .readiness
                .settle
                .clone()
                .unwrap_or_else(crossbeam_channel::never);
            let shown = self
                .readiness
                .shown
                .as_ref()
                .map_or_else(crossbeam_channel::never, |(timer, _)| timer.clone());
            select! {
                recv(settled) -> _ => {
                    self.readiness.settle = None;
                    self.on_settled();
                }
                recv(shown) -> _ => {
                    if let Some((_, token)) = self.readiness.shown.take() {
                        self.progress_on(&token, WorkDoneProgress::End(WorkDoneProgressEnd { message: None }));
                    }
                }
                recv(receiver) -> message => {
                    let Ok(message) = message else { return Ok(Ending::WithoutShutdown) };
                    match message {
                        Message::Request(request) => {
                            if request.method == request::Shutdown::METHOD {
                                Event::info("shutdown-requested").emit();
                                self.shutdown_requested = true;
                                self.respond(Response::new_ok(request.id, ()));
                                continue;
                            }
                            self.on_request(request);
                        }
                        Message::Notification(notification) => {
                            if notification.method == notification::Exit::METHOD {
                                return Ok(if self.shutdown_requested {
                                    Ending::AfterShutdown
                                } else {
                                    Ending::WithoutShutdown
                                });
                            }
                            self.on_notification(notification);
                        }
                        Message::Response(response) => self.on_response(response),
                    }
                }
                recv(self.task_receiver) -> task => {
                    let Ok(task) = task else { return Ok(Ending::WithoutShutdown) };
                    self.on_task(task);
                }
            }
        }
    }

    /// Reads the workspace from disk in the background; a load started
    /// later supersedes this one.
    fn start_loading(&mut self) {
        self.load_generation += 1;
        let generation = self.load_generation;
        // A load from scratch knows of no library indexed before.
        let fresh = self.fresh_load != FreshLoad::None;
        if fresh {
            self.fresh_load = FreshLoad::Loading { generation };
        }
        let token = loading_token(generation);
        self.send_request::<request::WorkDoneProgressCreate>(WorkDoneProgressCreateParams {
            token: lsp_types::NumberOrString::String(token.clone()),
        });
        self.progress_on(
            &token,
            WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title: progress::title("Loading workspace"),
                cancellable: Some(false),
                message: Some(self.root.display().to_string()),
                percentage: None,
            }),
        );
        let project_json = self.model_file();
        // What the last load indexed: unchanged archives aren't read again.
        let indexed = if fresh {
            load::IndexedStamps::default()
        } else {
            self.host.library_stamps()
        };
        let client_folders = self.folders.clone();
        let model_files = self.model_files();
        Event::info("load-started")
            .count("generation", generation)
            .text("model", self.model_source(project_json.is_some()))
            .count("folders", client_folders.len())
            .emit();
        let sender = self.task_sender.clone();
        let progress = progress::Progress::begun(self.task_sender.clone(), token);
        let java = self.java.clone();
        std::thread::Builder::new()
            .name("kotlin-analyzer-loader".to_owned())
            .spawn(move || {
                // A panic (logged by the hook) still ends the load: the
                // editor isn't left waiting for it.
                let loaded = crate::log::within(Context::Loading { generation }, || {
                    std::panic::catch_unwind(|| {
                        #[cfg(test)]
                        if client_folders[0].join("panic-while-loading").exists() {
                            panic!("a test panic while loading");
                        }
                        let folders: Vec<(PathBuf, Option<PathBuf>)> = model_files
                            .builds(&client_folders)
                            .into_iter()
                            .map(|build| {
                                let model_file = model_files.model_file_of(&build);
                                (build, model_file)
                            })
                            .collect();
                        load::read_workspaces_reporting(&folders, &indexed, &java, &|step| {
                            let (message, percentage) = match step {
                                load::LoadStep::ReadingModel => {
                                    ("Reading the project model".to_owned(), None)
                                }
                                load::LoadStep::ReadingFiles { count } => {
                                    (format!("Reading {count} files"), None)
                                }
                                load::LoadStep::IndexingLibraries { indexed, total } => (
                                    format!("Indexing libraries {indexed}/{total}"),
                                    progress::percentage(indexed, total),
                                ),
                            };
                            progress.report(message, percentage);
                        })
                    })
                });
                let loaded = match loaded {
                    Ok(Ok(loaded)) => Ok(loaded),
                    Ok(Err(error)) => Err(LoadFailure::Model(error)),
                    Err(_) => Err(LoadFailure::Panicked),
                };
                let _ = sender.send(Task::Loaded { generation, loaded });
            })
            .expect("a thread can be spawned");
    }

    /// Where the model a load reads comes from, for the log.
    fn model_source(&self, has_model_file: bool) -> &'static str {
        if self.project_json.is_some() {
            "given-project-json"
        } else if project_model::project_json_in(&self.root).is_file() {
            "workspace-project-json"
        } else if has_model_file {
            "exported-gradle-model"
        } else {
            "directory-conventions"
        }
    }

    /// The model file to load: the one given, the workspace's own, or the
    /// one exported to the cache (when there is one).
    fn model_file(&self) -> Option<PathBuf> {
        self.model_files().model_file_of(&self.root)
    }

    fn model_files(&self) -> workspace_builds::ModelFiles {
        workspace_builds::ModelFiles {
            root: self.root.clone(),
            project_json: self.project_json.clone(),
            exports: self.exports,
        }
    }

    /// Exports the builds' models in the background when they would come
    /// from the cache and aren't current there (the build files are walked
    /// off the main thread); an export that changed one reloads.
    fn start_export(&mut self) {
        let any_export = self.exports.gradle || self.exports.maven;
        if !any_export || self.exporting {
            return;
        }
        self.exporting = true;
        let client_folders = self.folders.clone();
        let model_files = self.model_files();
        let sender = self.task_sender.clone();
        std::thread::Builder::new()
            .name("kotlin-analyzer-gradle".to_owned())
            .spawn(move || {
                let started = Instant::now();
                // Each build the folders hold whose model isn't given.
                let builds = model_files.builds_to_export(&client_folders);
                Event::info("model-export-started")
                    .count("builds", builds.len())
                    .emit();
                let progress = progress::Progress::deferred(
                    sender.clone(),
                    EXPORT_TOKEN.to_owned(),
                    "Exporting the build model",
                    Duration::ZERO,
                );
                let exports: Vec<model_export::Export> = builds
                    .iter()
                    .enumerate()
                    .map(|(index, build)| {
                        progress.report(export_message(&build.root, index, builds.len()), None);
                        crate::log::within(Context::ModelExport, || {
                            std::panic::catch_unwind(|| {
                                model_export::export_if_stale(
                                    build.tool,
                                    &build.root,
                                    &build.cached,
                                )
                            })
                        })
                        .unwrap_or_else(|_| {
                            model_export::Export::Failed(model_export::ExportFailure::panicked())
                        })
                    })
                    .collect();
                progress.end(Some(model_export::outcome_of(&exports).to_owned()));
                let took = started.elapsed();
                let _ = sender.send(Task::ModelExported { exports, took });
            })
            .expect("a thread can be spawned");
    }

    fn on_task(&mut self, task: Task) {
        match task {
            Task::Response(response) => {
                // A request the client cancelled was answered then.
                if self.in_flight.remove(&response.id).is_some() {
                    self.respond(response);
                }
            }
            Task::ModelExported { exports, took } => {
                self.on_exports(exports, took);
                self.work_stopped();
            }
            Task::BackgroundFinished => {
                self.background_running = self.background_running.saturating_sub(1);
                self.work_stopped();
            }
            Task::Progress {
                token,
                create,
                progress,
            } => {
                if create {
                    self.send_request::<request::WorkDoneProgressCreate>(
                        WorkDoneProgressCreateParams {
                            token: lsp_types::NumberOrString::String(token.clone()),
                        },
                    );
                }
                self.progress_on(&token, progress);
            }
            Task::Agent { request, replier } => {
                if self.loaded {
                    self.answer_agent(request, replier);
                } else {
                    self.pending_agent_requests.push((request, replier));
                }
            }
            Task::Loaded { generation, loaded } => {
                if generation != self.load_generation {
                    Event::info("load-superseded")
                        .count("generation", generation)
                        .emit();
                    // Superseded by a later load, which reports for both.
                    self.progress_on(
                        &loading_token(generation),
                        WorkDoneProgress::End(WorkDoneProgressEnd {
                            message: Some("superseded".to_owned()),
                        }),
                    );
                    return;
                }
                self.on_loaded(loaded);
            }
            Task::JdkDownloaded { installed, took } => self.on_jdk_downloaded(installed, took),
            Task::CheckPlanned { request, plan } => self.on_check_planned(request, plan),
            Task::CheckBatch { request, reports } => {
                self.check_batches_running = self.check_batches_running.saturating_sub(1);
                self.on_check_batch(request, reports);
            }
            Task::Diagnostics {
                file,
                version,
                generation,
                diagnostics,
            } => {
                let current = self.open_documents.get(&file).copied();
                let latest = self.diagnostics_generations.get(&file).copied();
                if current != Some(version) || latest != Some(generation) {
                    Event::debug("diagnostics-stale")
                        .file("file", self.file_ref(file))
                        .count("generation", generation)
                        .emit();
                    return;
                }
                let Some(uri) = self.library_documents.uri_of(self.vfs.path(file)) else {
                    return;
                };
                self.notify::<notification::PublishDiagnostics>(
                    lsp_types::PublishDiagnosticsParams {
                        uri,
                        diagnostics,
                        version: Some(version),
                    },
                );
            }
        }
    }

    /// `workspace/diagnostic`: what to check is worked out in the
    /// background, then the files are checked in batches — between two,
    /// when nothing else is being answered, the database drops what is
    /// beyond each cache's limit (`evict_if_idle`), so one pass doesn't keep
    /// every file's analysis.
    fn start_workspace_check(&mut self, request: Request) {
        let id = request_number(&request.id);
        let method = known_method(&request.method);
        log_request(&request, id, method, None);
        let params: lsp_types::WorkspaceDiagnosticParams =
            match serde_json::from_value(request.params) {
                Ok(params) => params,
                Err(error) => {
                    self.respond(Response::new_err(
                        request.id,
                        lsp_server::ErrorCode::InvalidParams as i32,
                        error.to_string(),
                    ));
                    return;
                }
            };
        self.in_flight
            .insert(request.id.clone(), Arc::new(AtomicBool::new(false)));
        self.background_running += 1;
        let finished = BackgroundGuard(self.task_sender.clone());
        let snapshot = self.snapshot(None);
        let sender = self.task_sender.clone();
        let request_id = request.id;
        self.background_pool.spawn(move || {
            let _finished = finished;
            let planned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pull_diagnostics::plan(&snapshot, params)
            }));
            drop(snapshot);
            let task = match planned {
                Ok(plan) => Task::CheckPlanned {
                    request: request_id,
                    plan,
                },
                Err(_) => Task::Response(failed_request(request_id)),
            };
            let _ = sender.send(task);
        });
    }

    fn on_check_planned(
        &mut self,
        request: RequestId,
        plan: ide::Cancellable<pull_diagnostics::WorkspacePlan>,
    ) {
        let plan = match plan {
            Ok(plan) => plan,
            Err(_cancelled) => {
                self.answer_check(request, |id| {
                    handlers::CancelledAnswer::of(request::WorkspaceDiagnosticRequest::METHOD)
                        .to(id)
                });
                return;
            }
        };
        self.next_check += 1;
        let progress = progress::Progress::deferred(
            self.task_sender.clone(),
            format!("kotlin-analyzer/checking/{}", self.next_check),
            "Checking files",
            CHECK_PROGRESS_DELAY,
        );
        let total = plan.to_check.len();
        self.workspace_checks.insert(
            request.clone(),
            WorkspaceCheck {
                to_check: plan.to_check,
                reports: plan.unchanged,
                progress: Arc::new(progress),
                checked: Arc::default(),
                total,
            },
        );
        self.next_check_batch(request);
    }

    fn on_check_batch(
        &mut self,
        request: RequestId,
        reports: ide::Cancellable<Vec<lsp_types::WorkspaceDocumentDiagnosticReport>>,
    ) {
        match reports {
            Ok(reports) => {
                if let Some(check) = self.workspace_checks.get_mut(&request) {
                    check.reports.extend(reports);
                }
                self.evict_if_idle();
                self.next_check_batch(request);
            }
            Err(_cancelled) => {
                self.workspace_checks.remove(&request);
                self.answer_check(request, |id| {
                    handlers::CancelledAnswer::of(request::WorkspaceDiagnosticRequest::METHOD)
                        .to(id)
                });
            }
        }
    }

    /// Sends a workspace check's next batch to the background pool; with
    /// none left, answers it.
    fn next_check_batch(&mut self, request: RequestId) {
        // Cancelled by the client (answered then): nothing more to do.
        if !self.in_flight.contains_key(&request) {
            self.workspace_checks.remove(&request);
            return;
        }
        let Some(check) = self.workspace_checks.get_mut(&request) else {
            return;
        };
        if check.to_check.is_empty() {
            let Some(check) = self.workspace_checks.remove(&request) else {
                return;
            };
            check
                .progress
                .end(Some(format!("{} files checked", check.total)));
            let answer = pull_diagnostics::workspace_answer(check.reports);
            self.answer_check(request, |id| Response::new_ok(id, answer));
            return;
        }
        let size = CHECK_BATCH.min(check.to_check.len());
        let batch: Vec<pull_diagnostics::FileToCheck> = check.to_check.drain(..size).collect();
        let progress = check.progress.clone();
        let checked = check.checked.clone();
        let total = check.total;
        self.check_batches_running += 1;
        self.background_running += 1;
        let finished = BackgroundGuard(self.task_sender.clone());
        let snapshot = self.snapshot(None);
        let sender = self.task_sender.clone();
        self.background_pool.spawn(move || {
            let _finished = finished;
            let checked_batch = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pull_diagnostics::check_batch(&snapshot, batch, &progress, &checked, total)
            }));
            // Gone before the main loop hears: dropping what the caches
            // hold beyond their limit waits for every snapshot.
            drop(snapshot);
            let task = match checked_batch {
                Ok(reports) => Task::CheckBatch { request, reports },
                Err(_) => Task::Response(failed_request(request)),
            };
            let _ = sender.send(task);
        });
    }

    /// Answers a workspace check, unless the client cancelled it.
    fn answer_check(&mut self, request: RequestId, answer: impl FnOnce(RequestId) -> Response) {
        if self.in_flight.remove(&request).is_some() {
            let response = answer(request);
            log_response(
                &response,
                request_number(&response.id),
                known_method(request::WorkspaceDiagnosticRequest::METHOD),
                None,
                Timing::default(),
            );
            self.respond(response);
        }
    }

    /// Drops what the database holds beyond each cache's limit, when no
    /// batch is being checked and no other request is being answered —
    /// dropping cancels what runs, and a user's request mustn't be.
    fn evict_if_idle(&mut self) {
        let others_answered = self
            .in_flight
            .keys()
            .any(|id| !self.workspace_checks.contains_key(id));
        let idle = self.check_batches_running == 0 && !others_answered;
        if idle {
            self.host.trigger_lru_eviction();
        }
    }

    /// *Invalidate caches and restart*: deletes the project's caches, then
    /// exports the model again and loads the workspace from scratch — the
    /// analysis there is answers until that load replaces it.
    fn invalidate_caches(&mut self) {
        let exported_models: Vec<PathBuf> = self
            .model_files()
            .builds(&self.folders)
            .iter()
            .filter_map(|build| model_export::cached_model(build))
            .collect();
        let libraries: Vec<hir::LibrarySource> = self.host.library_stamps().into_keys().collect();
        let caches = cache_directory()
            .map(|cache| invalidate::project_caches(&cache, &exported_models, &libraries))
            .unwrap_or_default();
        let removed = invalidate::delete(&caches);
        Event::info("caches-invalidated")
            .count("caches", caches.len())
            .count("removed", removed)
            .emit();
        *self
            .report_basis
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            pull_diagnostics::ReportBasis::default();
        self.notify::<notification::ShowMessage>(lsp_types::ShowMessageParams {
            typ: lsp_types::MessageType::INFO,
            message: "kotlin-analyzer: caches invalidated; reading the project again from scratch."
                .to_owned(),
        });
        self.fresh_load = FreshLoad::Pending;
        // With an export to wait for, its end starts the load (`on_exports`).
        self.start_export();
        if !self.exporting {
            self.start_loading();
        }
    }

    /// Asks which JDK to download when there's none — once a session.
    fn offer_jdk_download_if_missing(&mut self) {
        if !self.jdk_missing {
            return;
        }
        Event::info("jdk-missing").emit();
        self.ask_about_jdk(jdk_download::JdkQuestion::Vendor {
            project_release: load::declared_jdk_release(&self.model),
        });
    }

    fn ask_about_jdk(&mut self, question: jdk_download::JdkQuestion) {
        let id = self.send_request::<request::ShowMessageRequest>(question.params());
        self.jdk_questions.insert(id, question);
    }

    /// The client's answer to a request the server sent: a question about
    /// downloading a JDK is followed up; other answers need nothing.
    fn on_response(&mut self, response: Response) {
        let Some(question) = self.jdk_questions.remove(&response.id) else {
            return;
        };
        let chosen = response
            .response_result
            .as_ref()
            .ok()
            .and_then(|result| result.get("title"))
            .and_then(serde_json::Value::as_str);
        match question.answer(chosen) {
            jdk_download::JdkAnswer::Vendor(vendor) => {
                let project_release = load::declared_jdk_release(&self.model);
                self.ask_about_jdk(jdk_download::JdkQuestion::release_of(
                    vendor,
                    project_release,
                ));
            }
            jdk_download::JdkAnswer::Release(vendor, release) => {
                self.start_jdk_download(vendor, release);
            }
            jdk_download::JdkAnswer::Declined => Event::info("jdk-download-declined").emit(),
        }
    }

    /// Downloads `release` of `vendor` into `~/.jdks` in the background,
    /// its progress in the status bar.
    fn start_jdk_download(&mut self, vendor: jdk_download::Vendor, release: u32) {
        if self.downloading_jdk {
            return;
        }
        let Some(jdks) = self.java.jdks_directory() else {
            self.notify::<notification::ShowMessage>(lsp_types::ShowMessageParams {
                typ: lsp_types::MessageType::ERROR,
                message: "kotlin-analyzer can't download a JDK: HOME isn't set".to_owned(),
            });
            return;
        };
        self.downloading_jdk = true;
        Event::info("jdk-download-started")
            .text("vendor", vendor.name())
            .count("release", release)
            .emit();
        self.send_request::<request::WorkDoneProgressCreate>(WorkDoneProgressCreateParams {
            token: lsp_types::NumberOrString::String(JDK_TOKEN.to_owned()),
        });
        self.progress_on(
            JDK_TOKEN,
            WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title: progress::title("Downloading a JDK"),
                cancellable: Some(false),
                message: Some(format!("{} {release}", vendor.name())),
                percentage: Some(0),
            }),
        );
        let sender = self.task_sender.clone();
        let progress = progress::Progress::begun(self.task_sender.clone(), JDK_TOKEN.to_owned());
        std::thread::Builder::new()
            .name("kotlin-analyzer-jdk-download".to_owned())
            .spawn(move || {
                let started = Instant::now();
                let installed = crate::log::within(Context::JdkDownload, || {
                    std::panic::catch_unwind(|| {
                        jdk_download::install(vendor, release, &jdks, &|message, percentage| {
                            progress.report(message, percentage);
                        })
                    })
                })
                .unwrap_or_else(|_| {
                    Err(jdk_download::Failure {
                        kind: jdk_download::FailureKind::Panicked,
                        detail: "kotlin-analyzer failed while downloading; its log says where"
                            .to_owned(),
                    })
                });
                let took = started.elapsed();
                let _ = sender.send(Task::JdkDownloaded { installed, took });
            })
            .expect("a thread can be spawned");
    }

    /// A JDK download ended: a JDK now there exports the model again and
    /// reloads; a failure is shown.
    fn on_jdk_downloaded(
        &mut self,
        installed: Result<jdk_download::InstalledJdk, jdk_download::Failure>,
        took: Duration,
    ) {
        self.downloading_jdk = false;
        let (summary, message) = match &installed {
            Ok(jdk) => {
                Event::info("jdk-download-finished")
                    .flag("already-there", jdk.already_there)
                    .duration("took", took)
                    .emit();
                let installed = if jdk.already_there {
                    format!("the JDK {} was already in", jdk.name)
                } else {
                    format!("installed the JDK {} in", jdk.name)
                };
                (
                    jdk.name.clone(),
                    lsp_types::ShowMessageParams {
                        typ: lsp_types::MessageType::INFO,
                        message: format!(
                            "kotlin-analyzer: {installed} {}; the workspace reloads with it.",
                            jdk.home.display()
                        ),
                    },
                )
            }
            Err(failure) => {
                Event::warn("jdk-download-failed")
                    .text("reason", failure.kind.name())
                    .duration("took", took)
                    .emit();
                (
                    "failed".to_owned(),
                    lsp_types::ShowMessageParams {
                        typ: lsp_types::MessageType::ERROR,
                        message: format!(
                            "kotlin-analyzer couldn't download a JDK: {}",
                            failure.detail
                        ),
                    },
                )
            }
        };
        self.progress_on(
            JDK_TOKEN,
            WorkDoneProgress::End(WorkDoneProgressEnd {
                message: Some(summary),
            }),
        );
        self.notify::<notification::ShowMessage>(message);
        if installed.is_ok() {
            self.jdk_missing = self.java.runtime().is_none();
            self.start_loading();
            self.start_export();
        }
    }

    /// Every build's export ended: one that exported a model reloads the
    /// workspace (once); each failure is shown.
    fn on_exports(&mut self, exports: Vec<model_export::Export>, took: Duration) {
        self.exporting = false;
        let any_exported = exports
            .iter()
            .any(|export| matches!(export, model_export::Export::Exported));
        for export in exports {
            self.on_export(export, took);
        }
        // A load from scratch waits for the export, whatever came of it.
        let fresh_load_waits = self.fresh_load == FreshLoad::Pending;
        if any_exported || fresh_load_waits {
            self.start_loading();
        }
    }

    fn on_export(&mut self, export: model_export::Export, took: Duration) {
        let message = export.outcome();
        match &export {
            model_export::Export::Failed(failure) => Event::warn("model-export-failed")
                .text("reason", failure.kind.name())
                .number("exit-code", failure.exit_code.map_or(-1, i64::from))
                .duration("took", took)
                .emit(),
            model_export::Export::UpToDate | model_export::Export::Exported => {
                Event::info("model-export-finished")
                    .text("outcome", message)
                    .duration("took", took)
                    .emit();
            }
        }
        match export {
            model_export::Export::UpToDate | model_export::Export::Exported => {}
            model_export::Export::Failed(failure) => {
                self.notify::<notification::ShowMessage>(lsp_types::ShowMessageParams {
                    typ: lsp_types::MessageType::WARNING,
                    message: format!(
                        "kotlin-analyzer couldn't export the build's model (libraries stay unknown):\n{}",
                        failure.detail
                    ),
                })
            }
        }
    }

    fn on_loaded(&mut self, loaded: Result<LoadedFiles, LoadFailure>) {
        let token = loading_token(self.load_generation);
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                Event::warn("load-failed")
                    .count("generation", self.load_generation)
                    .text("reason", error.kind())
                    .emit();
                self.loaded = true;
                self.progress_on(
                    &token,
                    WorkDoneProgress::End(WorkDoneProgressEnd {
                        message: Some(format!("loading failed: {error}")),
                    }),
                );
                self.notify::<notification::ShowMessage>(lsp_types::ShowMessageParams {
                    typ: lsp_types::MessageType::ERROR,
                    message: format!("kotlin-analyzer: {error}"),
                });
                return;
            }
        };
        let started = Instant::now();
        let files = loaded.files.len();
        let summary = LoadSummary::of(&loaded);
        // A load from scratch replaces the analysis whole: nothing of the
        // last one stays.
        if self.fresh_load
            == (FreshLoad::Loading {
                generation: self.load_generation,
            })
        {
            self.host = AnalysisHost::default();
            self.fresh_load = FreshLoad::None;
            Event::info("analysis-replaced").emit();
        }
        self.model = loaded.model.clone();
        let open: Vec<PathBuf> = self
            .open_documents
            .keys()
            .map(|file| self.vfs.path(*file).to_path_buf())
            .collect();
        load::apply_files(
            &mut self.host,
            &mut self.vfs,
            &loaded.model,
            loaded.files,
            |path| open.iter().any(|open_path| open_path == path),
        );
        load::apply_libraries(&mut self.host, loaded.libraries);
        self.loaded = true;
        self.revision += 1;
        self.refresh_paths();
        summary.emit(self.load_generation, started.elapsed());
        self.progress_on(
            &token,
            WorkDoneProgress::End(WorkDoneProgressEnd {
                message: Some(format!("{files} files")),
            }),
        );
        self.update_diagnostics(self.open_documents.keys().copied().collect());
        self.ask_for_refreshes();
        for (request, replier) in std::mem::take(&mut self.pending_agent_requests) {
            self.answer_agent(request, replier);
        }
        self.readiness.loaded_generation = self.load_generation;
        self.readiness.files = files;
        self.work_stopped();
    }

    /// Something the user may be waiting for has stopped: in a moment,
    /// unless more starts, the user is told everything is ready.
    fn work_stopped(&mut self) {
        let unannounced = self.readiness.announced < self.readiness.loaded_generation;
        if unannounced {
            self.readiness.settle = Some(crossbeam_channel::after(READY_SETTLE));
        }
    }

    /// Shows "All set" for a moment once the latest load has applied, the
    /// Gradle export is done and no workspace check runs — once per load.
    fn on_settled(&mut self) {
        let latest_load_applied = self.readiness.loaded_generation == self.load_generation;
        let idle = !self.exporting && self.background_running == 0;
        let unannounced = self.readiness.announced < self.readiness.loaded_generation;
        if !(latest_load_applied && idle && unannounced) {
            return;
        }
        self.readiness.announced = self.load_generation;
        let token = format!("kotlin-analyzer/ready/{}", self.load_generation);
        self.send_request::<request::WorkDoneProgressCreate>(WorkDoneProgressCreateParams {
            token: lsp_types::NumberOrString::String(token.clone()),
        });
        self.progress_on(
            &token,
            WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title: progress::title("All set"),
                cancellable: Some(false),
                message: Some(format!(
                    "{} files, nothing left to wait for",
                    self.readiness.files
                )),
                percentage: None,
            }),
        );
        Event::info("ready")
            .count("generation", self.load_generation)
            .emit();
        self.readiness.shown = Some((crossbeam_channel::after(READY_SHOWN), token));
    }

    /// Asks the client to report changes to sources, build files and the
    /// model file made outside the editor (a `git checkout`, a generator).
    fn register_file_watchers(&mut self) {
        let mut globs: Vec<String> = ["**/*.kt", "**/*.kts", "**/*.java"]
            .iter()
            .map(|glob| (*glob).to_owned())
            .collect();
        globs.extend(gradle_export::build_file_globs());
        globs.push("**/pom.xml".to_owned());
        globs.push("**/.mvn/**".to_owned());
        globs.extend(
            [
                "**/MODULE.bazel",
                "**/WORKSPACE",
                "**/WORKSPACE.bazel",
                "**/BUILD",
                "**/BUILD.bazel",
                "**/*.bzl",
                "**/maven_install.json",
                "**/.bazelrc",
                "**/build.xml",
                "**/ivy.xml",
                "**/build.properties",
                "**/project.yaml",
                "**/module.yaml",
                "**/*.module-template.yaml",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        globs.push("**/.kotlin-analyzer/project.json".to_owned());
        if let Some(model) = &self.project_json {
            globs.push(model.display().to_string().replace('\\', "/"));
        }
        let watchers: Vec<lsp_types::FileSystemWatcher> = globs
            .into_iter()
            .map(|glob| lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::String(glob),
                kind: None,
            })
            .collect();
        let options = lsp_types::DidChangeWatchedFilesRegistrationOptions { watchers };
        self.send_request::<request::RegisterCapability>(lsp_types::RegistrationParams {
            registrations: vec![lsp_types::Registration {
                id: "kotlin-analyzer/watched-files".to_owned(),
                method: notification::DidChangeWatchedFiles::METHOD.to_owned(),
                register_options: serde_json::to_value(options).ok(),
            }],
        });
    }

    /// Files changed on disk: sources not open in the editor are read
    /// again; a build file may change the model (exported again if so), the
    /// model file itself reloads the workspace, and so does a Maven POM —
    /// the modules and directories it gives — before Maven exports again.
    fn on_watched_files(&mut self, changes: Vec<lsp_types::FileEvent>) {
        let mut model_changed = false;
        let mut build_changed = false;
        let mut sources = 0usize;
        let mut open_skipped = 0usize;
        let reported = changes.len();
        for change in changes {
            let Some(path) = convert::path_of(&change.uri) else {
                continue;
            };
            let model_change = ModelChange::of(&path, self.is_model_file(&path));
            model_changed |= model_change.reload;
            if path.extension().is_some_and(|extension| extension == "kts") {
                let text = std::fs::read_to_string(&path).ok();
                model_changed |= self.model.is_changed_script(&path, text.as_deref());
            }
            build_changed |= model_change.export;
            // A precompiled script plugin, `buildSrc`'s code: a build file
            // that is also a source of the workspace.
            let is_source = self.model.source_root_of(&path).is_some();
            if model_change.touches_the_model() && !is_source {
                continue;
            }
            if syntax::Language::of_path(&path).is_none() {
                continue;
            }
            // semadex: the first of what a build writes to a folder.
            model_changed |= !is_source && is_generated(&path) && path.is_file();
            let is_open = self
                .vfs
                .file_id(&path)
                .is_some_and(|file| self.open_documents.contains_key(&file));
            if is_open {
                open_skipped += 1;
                continue;
            }
            sources += 1;
            let text = match change.typ {
                lsp_types::FileChangeType::DELETED => None,
                _ => std::fs::read_to_string(&path).ok().map(Arc::from),
            };
            self.vfs.set_contents(&path, text);
        }
        Event::debug("watched-files-changed")
            .count("reported", reported)
            .count("sources-read", sources)
            .count("open-skipped", open_skipped)
            .flag("build-files", build_changed)
            .flag("model-file", model_changed)
            .emit();
        self.apply_vfs_changes();
        self.update_diagnostics(self.open_documents.keys().copied().collect());
        if sources > 0 {
            self.ask_for_refreshes();
        }
        if model_changed {
            self.start_loading();
        }
        if build_changed {
            self.start_export();
        }
    }

    /// Workspace folders added or removed: the workspace is read again from
    /// the folders there are now (the first left is the primary one).
    fn on_folders_changed(&mut self, event: lsp_types::WorkspaceFoldersChangeEvent) {
        let removed: Vec<PathBuf> = event
            .removed
            .iter()
            .filter_map(|folder| convert::path_of(&folder.uri))
            .collect();
        self.folders.retain(|folder| !removed.contains(folder));
        for added in event
            .added
            .iter()
            .filter_map(|folder| convert::path_of(&folder.uri))
        {
            if !self.folders.contains(&added) {
                self.folders.push(added);
            }
        }
        match self.folders.first() {
            Some(first) => self.root = first.clone(),
            None => self.folders.push(self.root.clone()),
        }
        Event::info("workspace-folders-changed")
            .count("folders", self.folders.len())
            .emit();
        self.start_loading();
        self.start_export();
    }

    /// Files (or folders) renamed in the editor: what was at the old paths
    /// is gone, what's at the new ones read — sources open in the editor
    /// excepted, which it tells of itself.
    fn on_renamed_files(&mut self, renames: Vec<lsp_types::FileRename>) {
        let mut moved = 0usize;
        for rename in renames {
            let (Some(old), Some(new)) =
                (path_of_uri(&rename.old_uri), path_of_uri(&rename.new_uri))
            else {
                continue;
            };
            self.drop_sources_under(&old);
            for path in sources_under(&new) {
                let text = std::fs::read_to_string(&path).ok().map(Arc::from);
                self.vfs.set_contents(&path, text);
                moved += 1;
            }
        }
        Event::debug("files-renamed").count("sources", moved).emit();
        self.apply_vfs_changes();
        self.update_diagnostics(self.open_documents.keys().copied().collect());
    }

    /// `workspace/didCreateFiles`: the new sources (a folder's too) are
    /// read; a new Kotlin file with nothing in it gets the `package` line
    /// its directory implies, when the client applies edits.
    fn on_created_files(&mut self, created: Vec<lsp_types::FileCreate>) {
        let mut read = 0usize;
        let mut to_package: Vec<(PathBuf, String)> = Vec::new();
        for create in created {
            let Some(created) = path_of_uri(&create.uri) else {
                continue;
            };
            for path in sources_under(&created) {
                let open_text = self
                    .vfs
                    .file_id(&path)
                    .filter(|file| self.open_documents.contains_key(file))
                    .and_then(|file| self.vfs.contents(file).cloned());
                let is_open = open_text.is_some();
                let text = open_text.or_else(|| std::fs::read_to_string(&path).ok().map(Arc::from));
                let is_kotlin = syntax::Language::of_path(&path) == Some(syntax::Language::Kotlin);
                let empty = text.as_deref().is_some_and(|text| text.trim().is_empty());
                let package = self
                    .model
                    .directory_package(&path)
                    .filter(|package| !package.is_root());
                if let (true, true, Some(package)) = (is_kotlin, empty, package) {
                    to_package.push((path.clone(), package.to_string()));
                }
                if !is_open {
                    self.vfs.set_contents(&path, text);
                    read += 1;
                }
            }
        }
        Event::debug("files-created")
            .count("sources", read)
            .count("packaged", to_package.len())
            .emit();
        self.apply_vfs_changes();
        self.update_diagnostics(self.open_documents.keys().copied().collect());
        if self.applies_edits && !to_package.is_empty() {
            self.send_request::<request::ApplyWorkspaceEdit>(package_lines(&to_package));
        }
    }

    /// `workspace/didDeleteFiles`: the sources deleted (a folder's too)
    /// are dropped.
    fn on_deleted_files(&mut self, deleted: Vec<lsp_types::FileDelete>) {
        for delete in deleted {
            if let Some(path) = path_of_uri(&delete.uri) {
                self.drop_sources_under(&path);
            }
        }
        Event::debug("files-deleted").emit();
        self.apply_vfs_changes();
        self.update_diagnostics(self.open_documents.keys().copied().collect());
    }

    /// Drops the sources at `path` or under it, except those open in the
    /// editor (the editor's to report).
    fn drop_sources_under(&mut self, path: &std::path::Path) {
        let gone: Vec<PathBuf> = self
            .vfs
            .paths()
            .iter()
            .filter(|known| known.starts_with(path))
            .cloned()
            .collect();
        for known in gone {
            let open = self
                .vfs
                .file_id(&known)
                .is_some_and(|file| self.open_documents.contains_key(&file));
            if !open {
                self.vfs.set_contents(&known, None);
            }
        }
    }

    fn is_model_file(&self, path: &std::path::Path) -> bool {
        let a_folders_model = self
            .folders
            .iter()
            .any(|folder| path == project_model::project_json_in(folder));
        a_folders_model || self.project_json.as_deref() == Some(path)
    }

    /// The client is asked to request tokens, hints and lenses again: after
    /// a load (those asked for while loading were computed without the
    /// libraries) and after sources changed on disk (an open file's types
    /// and reference counts may come from them). Either may have cancelled
    /// a request, which a client asks again only on its own edits.
    fn ask_for_refreshes(&mut self) {
        if self.refreshes.semantic_tokens {
            self.send_request::<request::SemanticTokensRefresh>(());
        }
        if self.refreshes.inlay_hints {
            self.send_request::<request::InlayHintRefreshRequest>(());
        }
        self.refresh_code_lenses();
    }

    fn refresh_code_lenses(&mut self) {
        if self.refreshes.code_lenses {
            self.send_request::<request::CodeLensRefresh>(());
        }
    }

    fn on_request(&mut self, request: Request) {
        if self.shutdown_requested {
            self.respond(Response::new_err(
                request.id,
                lsp_server::ErrorCode::InvalidRequest as i32,
                "shutdown was requested".to_owned(),
            ));
            return;
        }
        self.requests_received += 1;
        // semadex: a client asks again after "cancelled", and has to get an answer then.
        self.host.recover();
        if [
            request::DocumentDiagnosticRequest::METHOD,
            request::WorkspaceDiagnosticRequest::METHOD,
        ]
        .contains(&request.method.as_str())
        {
            let asked = request.params.pointer("/textDocument/uri");
            let asked = asked
                .and_then(|uri| serde_json::from_value(uri.clone()).ok())
                .and_then(|uri| convert::path_of(&uri));
            self.say_what_is_not_checked(asked.as_deref());
        }
        if request.method == request::ExecuteCommand::METHOD {
            self.execute_command(request);
            return;
        }
        if request.method == request::WillRenameFiles::METHOD {
            // What moves is found here, where the files and the model are.
            let moves = self.file_moves(&request);
            self.answer_on_pool(request, move |snapshot, request| {
                handlers::will_rename_files(&snapshot, request.id, &moves)
            });
            return;
        }
        if formatting::METHODS.contains(&request.method.as_str()) {
            self.answer_on_pool(request, formatting::handle);
            return;
        }
        if request.method == request::WorkspaceDiagnosticRequest::METHOD {
            self.start_workspace_check(request);
            return;
        }
        self.answer_on_pool(request, handlers::handle);
    }

    /// semadex: `semadex/note` when libraries are missing. The Java engine
    /// says it in the same words, so a project with both is told once.
    fn say_what_is_not_checked(&self, asked: Option<&std::path::Path>) {
        let libraries = self.model.missing_libraries_note(asked);
        let sources = self.model.missing_sources_note();
        for message in libraries.into_iter().chain(sources) {
            let note = Notification::new(
                "semadex/note".to_owned(),
                serde_json::json!({ "message": message }),
            );
            let _ = self.sender.send(Message::Notification(note));
        }
    }

    /// Answers `request` with `handle` on a worker, against a snapshot: a
    /// panic answered as an error, a cancelled request skipped, the answer
    /// logged.
    fn answer_on_pool(
        &mut self,
        request: Request,
        handle: impl FnOnce(handlers::Snapshot, Request) -> Response + Send + 'static,
    ) {
        let request_file = self.request_file_of(&request);
        let method = known_method(&request.method);
        let id = request_number(&request.id);
        let file = request_file.map(|file| self.file_ref(file));
        log_request(&request, id, method, file);
        let snapshot = self.snapshot(request_file);
        let sender = self.task_sender.clone();
        let received = Instant::now();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.in_flight.insert(request.id.clone(), cancelled.clone());
        self.pool.spawn(move || {
            // Cancelled while it waited for a worker: nothing to compute.
            if cancelled.load(Ordering::SeqCst) {
                return;
            }
            let started = Instant::now();
            let request_id = request.id.clone();
            let context = Context::Request { id, method, file };
            let handled = crate::log::within(context, || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(snapshot, request)))
            });
            let response = handled.unwrap_or_else(|_| {
                Response::new_err(
                    request_id,
                    lsp_server::ErrorCode::InternalError as i32,
                    "kotlin-analyzer failed on this request; its log says where".to_owned(),
                )
            });
            let timing = Timing {
                waited: started - received,
                took: started.elapsed(),
            };
            log_response(&response, id, method, file, timing);
            let _ = sender.send(Task::Response(response));
        });
    }

    fn snapshot(&self, request_file: Option<FileId>) -> handlers::Snapshot {
        handlers::Snapshot {
            analysis: self.host.analysis(),
            paths: self.paths.clone(),
            loaded: self.loaded,
            request_file,
            diagnostics_config: self.diagnostics_config.clone(),
            formatting: self.formatting.clone(),
            code_lens_config: self.code_lens_config,
            code_actions: self.code_actions,
            resolves_symbol_ranges: self.resolves_symbol_ranges,
            library_documents: self.library_documents,
            jdk_missing: self.jdk_missing,
            sent_tokens: self.sent_tokens.clone(),
            encoding: self.encoding,
            revision: self.revision,
            report_basis: self.report_basis.clone(),
            root: self.root.clone(),
            sender: self.sender.clone(),
        }
    }

    /// Answers an agent's query on a worker, against a snapshot; a query
    /// an edit cancelled says to ask again.
    fn answer_agent(
        &mut self,
        request: crate::agent::protocol::AgentRequest,
        replier: agent::Replier,
    ) {
        let path = request.query.file().map(std::path::Path::to_path_buf);
        let file = path.as_deref().and_then(|path| {
            self.vfs
                .file_id(path)
                .or_else(|| convert::canonical(path).and_then(|path| self.vfs.file_id(&path)))
        });
        let root = path
            .as_deref()
            .and_then(|path| self.folders.iter().find(|folder| path.starts_with(folder)))
            .unwrap_or(&self.root)
            .clone();
        let snapshot = self.snapshot(file);
        let kind = request.query.kind();
        self.pool.spawn(move || {
            let started = Instant::now();
            let answered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                agent::answer(&snapshot, &root, &request.query)
            }));
            let reply = match answered {
                Ok(Ok(answer)) => answer,
                Ok(Err(_cancelled)) => {
                    Err("the project changed while answering; ask again".to_owned())
                }
                Err(_) => {
                    Err("kotlin-analyzer failed on this query; its log says where".to_owned())
                }
            };
            Event::debug("agent-query")
                .text("query", kind)
                .flag("file-known", file.is_some())
                .text(
                    "outcome",
                    if reply.is_ok() { "answered" } else { "refused" },
                )
                .duration("took", started.elapsed())
                .emit();
            replier.send(&crate::agent::protocol::AgentReply::of(request.id, reply));
        });
    }

    /// `$/cancelRequest`: a request not answered yet is answered
    /// "cancelled" now; its work is skipped if it hasn't started, and its
    /// answer dropped when it comes (a computation already running goes
    /// on until done or an edit cancels it).
    fn cancel_request(&mut self, id: lsp_types::NumberOrString) {
        let id = match id {
            lsp_types::NumberOrString::Number(number) => RequestId::from(number),
            lsp_types::NumberOrString::String(text) => RequestId::from(text),
        };
        let Some(cancelled) = self.in_flight.remove(&id) else {
            return;
        };
        cancelled.store(true, Ordering::SeqCst);
        Event::debug("request-cancelled")
            .number("id", request_number(&id))
            .emit();
        self.respond(Response::new_err(
            id,
            lsp_server::ErrorCode::RequestCanceled as i32,
            "cancelled".to_owned(),
        ));
    }

    /// The Kotlin files a `workspace/willRenameFiles` renames or moves —
    /// a folder's, all under it — with the package their new directory
    /// implies.
    fn file_moves(&self, request: &Request) -> Vec<ide::FileMove> {
        let Ok(params) =
            serde_json::from_value::<lsp_types::RenameFilesParams>(request.params.clone())
        else {
            return Vec::new();
        };
        let path_of = |uri: &str| {
            uri.parse::<lsp_types::Uri>()
                .ok()
                .and_then(|uri| convert::path_of(&uri))
        };
        let mut moves = Vec::new();
        for rename in params.files {
            let (Some(old), Some(new)) = (path_of(&rename.old_uri), path_of(&rename.new_uri))
            else {
                continue;
            };
            for path in self.vfs.paths() {
                let Ok(rest) = path.strip_prefix(&old) else {
                    continue;
                };
                // semadex: Java files too, for the Kotlin code that uses them.
                let is_source = syntax::Language::of_path(path).is_some();
                let Some(file) = self.vfs.file_id(path).filter(|_| is_source) else {
                    continue;
                };
                let new_path = if rest.as_os_str().is_empty() {
                    new.clone()
                } else {
                    new.join(rest)
                };
                let stem = |path: &std::path::Path| {
                    path.file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default()
                };
                moves.push(ide::FileMove {
                    file,
                    old_stem: stem(path),
                    new_stem: stem(&new_path),
                    new_directory_package: self.model.directory_package(&new_path),
                    new_source_set: self.model.source_set_of(&new_path),
                });
            }
        }
        moves
    }

    /// A file as the log names it: its path hashed relative to its folder.
    fn file_ref(&self, file: FileId) -> FileRef {
        let path = self.vfs.path(file);
        let folder = self
            .folders
            .iter()
            .find(|folder| path.starts_with(folder))
            .unwrap_or(&self.root);
        FileRef::new(file.index() as u32, path, folder)
    }

    /// `workspace/executeCommand`, on the main thread: the commands change
    /// the server's state.
    fn execute_command(&mut self, request: Request) {
        let params: Result<lsp_types::ExecuteCommandParams, _> =
            serde_json::from_value(request.params.clone());
        match params {
            Ok(params) if params.command == RELOAD_COMMAND => {
                Event::info("reload-requested").emit();
                self.respond(Response::new_ok(request.id, serde_json::Value::Null));
                self.start_loading();
                self.start_export();
            }
            Ok(params) if params.command == INVALIDATE_COMMAND => {
                self.respond(Response::new_ok(request.id, serde_json::Value::Null));
                self.invalidate_caches();
            }
            Ok(params) if params.command == DOWNLOAD_JDK_COMMAND => {
                self.respond(Response::new_ok(request.id, serde_json::Value::Null));
                match chosen_jdk(&params.arguments) {
                    Some((vendor, release)) => self.start_jdk_download(vendor, release),
                    None => self.ask_about_jdk(jdk_download::JdkQuestion::Vendor {
                        project_release: load::declared_jdk_release(&self.model),
                    }),
                }
            }
            _ => self.respond(Response::new_err(
                request.id,
                lsp_server::ErrorCode::InvalidParams as i32,
                format!("commands: {RELOAD_COMMAND}, {DOWNLOAD_JDK_COMMAND}, {INVALIDATE_COMMAND}"),
            )),
        }
    }

    /// The file a request is about, resolved on the main thread where the
    /// file system view lives.
    fn request_file_of(&self, request: &Request) -> Option<FileId> {
        // `completionItem/resolve` carries it in the item's `data`, a
        // hierarchy's expansion in its `item.data`.
        let document = request
            .params
            .get("textDocument")
            .or_else(|| {
                request
                    .params
                    .get("data")
                    .and_then(|data| data.get("textDocument"))
            })
            .or_else(|| {
                request
                    .params
                    .get("item")
                    .and_then(|item| item.get("data"))
                    .and_then(|data| data.get("textDocument"))
            });
        let uri: lsp_types::Uri = document
            .and_then(|document| document.get("uri"))
            .and_then(|uri| serde_json::from_value(uri.clone()).ok())?;
        let path = convert::path_of(&uri)?;
        self.vfs.file_id(&path)
    }

    fn on_notification(&mut self, notification: Notification) {
        let notification = match cast_notification::<notification::Cancel>(notification) {
            Ok(params) => {
                self.cancel_request(params.id);
                return;
            }
            Err(notification) => notification,
        };
        let notification =
            match cast_notification::<notification::DidOpenTextDocument>(notification) {
                Ok(params) => {
                    if let Some(path) = convert::path_of(&params.text_document.uri) {
                        let text = params.text_document.text;
                        let shape = TextShape::of(&text);
                        let file = self.vfs.set_contents(&path, Some(Arc::from(text)));
                        self.open_documents
                            .insert(file, params.text_document.version);
                        shape
                            .describe(Event::debug("document-opened"))
                            .file("file", self.file_ref(file))
                            .number("version", i64::from(params.text_document.version))
                            .emit();
                        self.apply_vfs_changes();
                        self.update_diagnostics(vec![file]);
                    }
                    return;
                }
                Err(notification) => notification,
            };
        let notification =
            match cast_notification::<notification::DidChangeTextDocument>(notification) {
                Ok(params) => {
                    let Some(path) = convert::path_of(&params.text_document.uri) else {
                        return;
                    };
                    // Incremental sync: each change edits the text as the
                    // ones before it left it.
                    let changes = params.content_changes.len();
                    let current = self
                        .vfs
                        .file_id(&path)
                        .and_then(|file| self.vfs.contents(file).cloned())
                        .unwrap_or_default();
                    let text =
                        convert::apply_changes(&current, params.content_changes, self.encoding);
                    let shape = TextShape::of(&text);
                    let file = self.vfs.set_contents(&path, Some(Arc::from(text)));
                    self.open_documents
                        .insert(file, params.text_document.version);
                    shape
                        .describe(Event::debug("document-changed"))
                        .file("file", self.file_ref(file))
                        .number("version", i64::from(params.text_document.version))
                        .count("changes", changes)
                        .emit();
                    self.apply_vfs_changes();
                    // An edit can change what other files' code means: all
                    // open files are checked again, the edited one first.
                    self.update_diagnostics(self.edited_first(file));
                    return;
                }
                Err(notification) => notification,
            };
        let notification =
            match cast_notification::<notification::DidChangeWorkspaceFolders>(notification) {
                Ok(params) => {
                    self.on_folders_changed(params.event);
                    return;
                }
                Err(notification) => notification,
            };
        let notification = match cast_notification::<notification::DidRenameFiles>(notification) {
            Ok(params) => {
                self.on_renamed_files(params.files);
                return;
            }
            Err(notification) => notification,
        };
        let notification = match cast_notification::<notification::DidCreateFiles>(notification) {
            Ok(params) => {
                self.on_created_files(params.files);
                return;
            }
            Err(notification) => notification,
        };
        let notification = match cast_notification::<notification::DidDeleteFiles>(notification) {
            Ok(params) => {
                self.on_deleted_files(params.files);
                return;
            }
            Err(notification) => notification,
        };
        let notification =
            match cast_notification::<notification::DidChangeWatchedFiles>(notification) {
                Ok(params) => {
                    self.on_watched_files(params.changes);
                    return;
                }
                Err(notification) => notification,
            };
        let notification =
            match cast_notification::<notification::DidChangeConfiguration>(notification) {
                Ok(params) => {
                    if let Some(level) = settings::changed_log_level(&params.settings) {
                        crate::log::set_level(level);
                    }
                    if let Some(config) = settings::changed_code_lens_config(&params.settings) {
                        Event::info("code-lens-changed")
                            .flag("references", config.references)
                            .flag("tests", config.tests)
                            .emit();
                        self.code_lens_config = config;
                        self.refresh_code_lenses();
                    }
                    if let Some(config) = settings::changed_formatting_config(&params.settings) {
                        Event::info("formatting-changed")
                            .text("formatter", config.formatter_name())
                            .emit();
                        self.formatting = Arc::new(config);
                    }
                    if let Some(config) = settings::changed_diagnostics_config(&params.settings) {
                        let disabled: Vec<&'static str> =
                            config.disabled.iter().map(|check| check.name()).collect();
                        Event::info("settings-changed")
                            .flag("experimental-checks", config.experimental)
                            .texts("disabled-checks", disabled)
                            .emit();
                        self.diagnostics_config = Arc::new(config);
                        self.revision += 1;
                        self.update_diagnostics(self.open_documents.keys().copied().collect());
                    }
                    return;
                }
                Err(notification) => notification,
            };
        if let Ok(params) = cast_notification::<notification::DidCloseTextDocument>(notification) {
            let Some(path) = convert::path_of(&params.text_document.uri) else {
                return;
            };
            if let Some(file) = self.vfs.file_id(&path) {
                Event::debug("document-closed")
                    .file("file", self.file_ref(file))
                    .emit();
                self.open_documents.remove(&file);
                self.diagnostics_generations.remove(&file);
                self.sent_tokens.forget(file);
            }
            // The disk's version is the file's text again.
            let on_disk = std::fs::read_to_string(&path).ok().map(Arc::from);
            self.vfs.set_contents(&path, on_disk);
            self.apply_vfs_changes();
            self.notify::<notification::PublishDiagnostics>(lsp_types::PublishDiagnosticsParams {
                uri: params.text_document.uri,
                diagnostics: Vec::new(),
                version: None,
            });
        }
    }

    fn apply_vfs_changes(&mut self) {
        let changes = load::file_changes(&mut self.vfs, &self.model);
        if !changes.is_empty() {
            // Which reports a change leaves current is the report basis's
            // to tell, file by file.
            self.host.apply_change(changes);
        }
        self.refresh_paths();
    }

    fn refresh_paths(&mut self) {
        if self.paths.len() == self.vfs.len() {
            return;
        }
        self.paths = Arc::new(self.vfs.paths().to_vec());
    }

    /// The open files, `edited` first.
    fn edited_first(&self, edited: FileId) -> Vec<FileId> {
        let mut files = vec![edited];
        files.extend(
            self.open_documents
                .keys()
                .copied()
                .filter(|file| *file != edited),
        );
        files
    }

    fn update_diagnostics(&mut self, files: Vec<FileId>) {
        // A client that pulls is told to ask again instead.
        if self.pull_diagnostics {
            if self.diagnostics_refresh {
                self.send_request::<request::WorkspaceDiagnosticRefresh>(());
            }
            return;
        }
        for file in files {
            let Some(version) = self.open_documents.get(&file).copied() else {
                continue;
            };
            self.next_diagnostics_generation += 1;
            let generation = self.next_diagnostics_generation;
            self.diagnostics_generations.insert(file, generation);
            let analysis = self.host.analysis();
            let sender = self.task_sender.clone();
            let file_ref = self.file_ref(file);
            let syntax_only = !self.loaded;
            let encoding = self.encoding;
            // Until the workspace is loaded only syntax is known for sure.
            let config = if self.loaded {
                self.diagnostics_config.clone()
            } else {
                Arc::new(ide::DiagnosticsConfig {
                    only: vec![ide::Check::Syntax],
                    ..ide::DiagnosticsConfig::default()
                })
            };
            let received = Instant::now();
            self.pool.spawn(move || {
                let started = Instant::now();
                let context = Context::Diagnostics {
                    file: file_ref,
                    version,
                };
                let computed = crate::log::within(context, || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        handlers::diagnostics(&analysis, file, &config, encoding)
                    }))
                });
                let timing = Timing {
                    waited: started - received,
                    took: started.elapsed(),
                };
                let outcome = match &computed {
                    Ok(Ok(_)) => "computed",
                    Ok(Err(_)) => "cancelled",
                    Err(_) => "panicked",
                };
                let slow = timing.total() > SLOW_DIAGNOSTICS;
                let event = if slow {
                    Event::warn("slow-diagnostics")
                } else {
                    Event::debug("diagnostics")
                };
                let count = match &computed {
                    Ok(Ok(diagnostics)) => diagnostics.len(),
                    _ => 0,
                };
                let event = event
                    .file("file", file_ref)
                    .number("version", i64::from(version))
                    .count("generation", generation)
                    .flag("syntax-only", syntax_only)
                    .text("outcome", outcome)
                    .count("found", count);
                timing.describe(event).emit();
                let Ok(Ok(diagnostics)) = computed else {
                    return;
                };
                let _ = sender.send(Task::Diagnostics {
                    file,
                    version,
                    generation,
                    diagnostics,
                });
            });
        }
    }

    fn respond(&self, response: Response) {
        let _ = self.sender.send(Message::Response(response));
    }

    fn notify<N: lsp_types::notification::Notification>(&self, params: N::Params) {
        let notification = Notification::new(N::METHOD.to_owned(), params);
        let _ = self.sender.send(Message::Notification(notification));
    }

    fn send_request<R: lsp_types::request::Request>(&mut self, params: R::Params) -> RequestId {
        self.next_request += 1;
        let id = RequestId::from(format!("kotlin-analyzer/{}", self.next_request));
        let request = Request::new(id.clone(), R::METHOD.to_owned(), params);
        let _ = self.sender.send(Message::Request(request));
        id
    }

    fn progress_on(&self, token: &str, progress: WorkDoneProgress) {
        self.notify::<notification::Progress>(lsp_types::ProgressParams {
            token: lsp_types::NumberOrString::String(token.to_owned()),
            value: lsp_types::ProgressParamsValue::WorkDone(progress),
        });
    }
}

/// The path of a `file:` URI as the client sends it in file operations.
fn path_of_uri(uri: &str) -> Option<PathBuf> {
    uri.parse::<lsp_types::Uri>()
        .ok()
        .and_then(|uri| convert::path_of(&uri))
}

/// The Kotlin and Java files at `path`: it, or those under it.
fn sources_under(path: &std::path::Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(path)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(walkdir::DirEntry::into_path)
        .filter(|path| syntax::Language::of_path(path).is_some())
        .collect()
}

/// The edit starting each file with its `package` line.
fn package_lines(files: &[(PathBuf, String)]) -> lsp_types::ApplyWorkspaceEditParams {
    let changes = files
        .iter()
        .filter_map(|(path, package)| {
            let uri = convert::uri_of(path)?;
            let start = lsp_types::Position::new(0, 0);
            let edit = lsp_types::TextEdit {
                range: lsp_types::Range::new(start, start),
                new_text: format!("package {}\n\n", syntax::names::escaped_path(package)),
            };
            Some(lsp_types::TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    uri,
                    version: None,
                },
                edits: vec![OneOf::Left(edit)],
            })
        })
        .collect();
    lsp_types::ApplyWorkspaceEditParams {
        label: Some("Add the package line".to_owned()),
        edit: lsp_types::WorkspaceEdit {
            document_changes: Some(lsp_types::DocumentChanges::Edits(changes)),
            ..lsp_types::WorkspaceEdit::default()
        },
    }
}

/// The `[vendor, release]` a download command names (`["temurin", 21]`).
fn chosen_jdk(arguments: &[serde_json::Value]) -> Option<(jdk_download::Vendor, u32)> {
    let [vendor, release] = arguments else {
        return None;
    };
    let vendor = jdk_download::Vendor::from_name(vendor.as_str()?)?;
    let release = u32::try_from(release.as_u64()?).ok()?;
    Some((vendor, release))
}

/// A workspace check (`workspace/diagnostic`) in progress.
struct WorkspaceCheck {
    /// The files left to check.
    to_check: Vec<pull_diagnostics::FileToCheck>,
    /// The reports so far, the unchanged ones first.
    reports: Vec<lsp_types::WorkspaceDocumentDiagnosticReport>,
    progress: Arc<progress::Progress>,
    checked: Arc<std::sync::atomic::AtomicUsize>,
    total: usize,
}

/// How many files a workspace check's batch holds: between two, the
/// database drops what is beyond its caches' limits. Tests check in
/// several batches with few files.
const CHECK_BATCH: usize = if cfg!(test) { 2 } else { 256 };

/// The answer to a request whose job panicked (the log has where).
fn failed_request(id: RequestId) -> Response {
    Response::new_err(
        id,
        lsp_server::ErrorCode::InternalError as i32,
        "kotlin-analyzer failed on this request; its log says where".to_owned(),
    )
}

/// Whether an error `code` answers a request an edit or a load cancelled.
fn is_cancellation(code: i32) -> bool {
    let content_modified = code == lsp_server::ErrorCode::ContentModified as i32;
    let server_cancelled = code == lsp_server::ErrorCode::ServerCancelled as i32;
    content_modified || server_cancelled
}

/// A load from scratch, after *Invalidate caches and restart*.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FreshLoad {
    None,
    /// The next load starts from scratch.
    Pending,
    /// This load started from scratch: its result replaces the analysis.
    Loading {
        generation: u64,
    },
}

/// When the user is told everything is ready: after a load, once the work
/// it set off has stopped.
#[derive(Default)]
struct Readiness {
    /// The load generation last applied, and its files.
    loaded_generation: u64,
    files: usize,
    /// The load generation announced last.
    announced: u64,
    /// Fires once work has stopped for `READY_SETTLE`.
    settle: Option<Receiver<Instant>>,
    /// Ends the shown "All set", with its progress token.
    shown: Option<(Receiver<Instant>, String)>,
}

/// How long nothing must start before "All set": a client asks for the
/// workspace's diagnostics just after a load ends.
#[cfg(not(test))]
const READY_SETTLE: Duration = Duration::from_millis(300);
#[cfg(test)]
const READY_SETTLE: Duration = Duration::from_millis(20);

/// How long "All set" stays in the status bar.
#[cfg(not(test))]
const READY_SHOWN: Duration = Duration::from_secs(3);
#[cfg(test)]
const READY_SHOWN: Duration = Duration::from_millis(50);

/// Tells the main loop a background request is done, however it ends.
struct BackgroundGuard(Sender<Task>);

impl Drop for BackgroundGuard {
    fn drop(&mut self) {
        let _ = self.0.send(Task::BackgroundFinished);
    }
}

/// A workspace check shows its progress only once it has run this long.
const CHECK_PROGRESS_DELAY: Duration = Duration::from_millis(500);

/// A request slower than this is logged with what led to it.
const SLOW_REQUEST: Duration = Duration::from_secs(1);
const SLOW_DIAGNOSTICS: Duration = Duration::from_secs(2);

/// The LSP methods the log names; any other is `other` (a method is the
/// client's text).
const KNOWN_METHODS: &[&str] = &[
    "textDocument/definition",
    "textDocument/declaration",
    "textDocument/typeDefinition",
    "textDocument/implementation",
    "textDocument/hover",
    "textDocument/completion",
    "completionItem/resolve",
    "textDocument/signatureHelp",
    "textDocument/references",
    "textDocument/documentHighlight",
    "textDocument/prepareRename",
    "textDocument/rename",
    "textDocument/documentSymbol",
    "textDocument/documentLink",
    "documentLink/resolve",
    "workspace/symbol",
    "workspaceSymbol/resolve",
    "workspace/textDocumentContent",
    "textDocument/foldingRange",
    "textDocument/selectionRange",
    "textDocument/codeLens",
    "codeLens/resolve",
    "textDocument/semanticTokens/full",
    "textDocument/semanticTokens/full/delta",
    "textDocument/semanticTokens/range",
    "textDocument/inlayHint",
    "inlayHint/resolve",
    "textDocument/inlineValue",
    "textDocument/codeAction",
    "codeAction/resolve",
    "textDocument/diagnostic",
    "workspace/diagnostic",
    java_stubs::METHOD,
    shape::METHOD,
    uses::METHOD,
    "workspace/executeCommand",
    "workspace/willRenameFiles",
    "textDocument/prepareTypeHierarchy",
    "typeHierarchy/supertypes",
    "typeHierarchy/subtypes",
    "textDocument/prepareCallHierarchy",
    "callHierarchy/incomingCalls",
    "callHierarchy/outgoingCalls",
    "textDocument/formatting",
    "textDocument/rangeFormatting",
    "textDocument/rangesFormatting",
    "textDocument/onTypeFormatting",
    "shutdown",
];

fn known_method(method: &str) -> &'static str {
    KNOWN_METHODS
        .iter()
        .find(|known| **known == method)
        .copied()
        .unwrap_or("other")
}

/// A request's id when it's a number (editors number them); `-1` else.
fn request_number(id: &RequestId) -> i64 {
    serde_json::to_value(id)
        .ok()
        .and_then(|value| value.as_i64())
        .unwrap_or(-1)
}

/// A request received: its method, file and position — never its text
/// (a symbol query, a new name).
fn log_request(request: &Request, id: i64, method: &'static str, file: Option<FileRef>) {
    let mut event = Event::debug("request")
        .number("id", id)
        .text("method", method);
    if let Some(file) = file {
        event = event.file("file", file);
    }
    let position = request.params.get("position");
    let coordinate = |key: &str| {
        position
            .and_then(|position| position.get(key))
            .and_then(serde_json::Value::as_i64)
    };
    if let (Some(line), Some(column)) = (coordinate("line"), coordinate("character")) {
        event = event.number("line", line).number("column", column);
    }
    event.emit();
}

/// A request answered: how, how long it took, how much it found. A slow
/// one is a warning, written with the recorder's recent events.
fn log_response(
    response: &Response,
    id: i64,
    method: &'static str,
    file: Option<FileRef>,
    timing: Timing,
) {
    let slow = timing.total() > SLOW_REQUEST;
    let mut event = if slow {
        Event::warn("slow-request")
    } else {
        Event::debug("response")
    };
    event = event.number("id", id).text("method", method);
    if let Some(file) = file {
        event = event.file("file", file);
    }
    event = match &response.response_result {
        Err(error) if is_cancellation(error.code) => event.text("outcome", "cancelled"),
        Err(error) => event
            .text("outcome", "error")
            .number("code", i64::from(error.code)),
        Ok(result) => event.text("outcome", "ok").count("items", items_in(result)),
    };
    timing.describe(event).emit();
}

/// How long work waited for a free worker, and how long it then took: the
/// user waits for both.
#[derive(Clone, Copy, Default)]
struct Timing {
    waited: Duration,
    took: Duration,
}

impl Timing {
    fn total(self) -> Duration {
        self.waited + self.took
    }

    fn describe(self, event: Event) -> Event {
        event
            .duration("waited", self.waited)
            .duration("took", self.took)
    }
}

/// How many things an answer holds: an array's elements, a list's items,
/// semantic tokens' tokens; one for anything else, none for `null`.
fn items_in(result: &serde_json::Value) -> usize {
    match result {
        serde_json::Value::Null => 0,
        serde_json::Value::Array(elements) => elements.len(),
        serde_json::Value::Object(object) => {
            if let Some(serde_json::Value::Array(items)) = object.get("items") {
                items.len()
            } else if let Some(serde_json::Value::Array(data)) = object.get("data") {
                data.len() / 5
            } else {
                1
            }
        }
        _ => 1,
    }
}

/// A document's size, never its text.
struct TextShape {
    bytes: usize,
    lines: usize,
}

impl TextShape {
    fn of(text: &str) -> TextShape {
        TextShape {
            bytes: text.len(),
            lines: text.lines().count(),
        }
    }

    fn describe(&self, event: Event) -> Event {
        event.count("bytes", self.bytes).count("lines", self.lines)
    }
}

/// What a workspace load found, for its log event.
struct LoadSummary {
    modules: usize,
    source_sets: usize,
    kotlin_files: usize,
    java_files: usize,
    libraries: usize,
    /// Libraries whose index the last load's was, their archives unchanged.
    libraries_kept: usize,
    library_failures: usize,
    model_time: Duration,
    read_time: Duration,
    library_time: Duration,
}

impl LoadSummary {
    fn of(loaded: &LoadedFiles) -> LoadSummary {
        let language_count = |extension: &str| {
            loaded
                .files
                .iter()
                .filter(|(path, _)| path.extension().is_some_and(|found| found == extension))
                .count()
        };
        LoadSummary {
            modules: loaded.model.modules.len(),
            source_sets: loaded.model.source_sets.len(),
            kotlin_files: language_count("kt") + language_count("kts"),
            java_files: language_count("java"),
            libraries: loaded.libraries.libraries.len(),
            libraries_kept: loaded
                .libraries
                .libraries
                .iter()
                .filter(|(_, index)| matches!(index, hir::LibraryIndex::Kept))
                .count(),
            library_failures: loaded.libraries.failures.len(),
            model_time: loaded.model_time,
            read_time: loaded.discovery_time + loaded.read_time,
            library_time: loaded.library_time,
        }
    }

    fn emit(&self, generation: u64, apply_time: Duration) {
        let resident_megabytes =
            memory_stats::memory_stats().map_or(0, |stats| stats.physical_mem / (1024 * 1024));
        Event::info("load-finished")
            .count("generation", generation)
            .count("modules", self.modules)
            .count("source-sets", self.source_sets)
            .count("kotlin-files", self.kotlin_files)
            .count("java-files", self.java_files)
            .count("libraries", self.libraries)
            .count("libraries-kept", self.libraries_kept)
            .count("library-failures", self.library_failures)
            .duration("model-time", self.model_time)
            .duration("read-time", self.read_time)
            .duration("library-time", self.library_time)
            .duration("apply-time", apply_time)
            .count("memory-mb", resident_megabytes)
            .emit();
    }
}

/// Why a workspace load ended without a workspace.
enum LoadFailure {
    Model(project_model::LoadError),
    /// The loader panicked (the log has where).
    Panicked,
}

impl LoadFailure {
    /// For the log.
    fn kind(&self) -> &'static str {
        match self {
            LoadFailure::Model(project_model::LoadError::Unreadable(_)) => "model-unreadable",
            LoadFailure::Model(project_model::LoadError::Malformed(_)) => "model-malformed",
            LoadFailure::Panicked => "panicked",
        }
    }
}

/// For the user.
impl std::fmt::Display for LoadFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadFailure::Model(error) => write!(formatter, "{error}"),
            LoadFailure::Panicked => {
                write!(
                    formatter,
                    "kotlin-analyzer failed while loading; its log says where"
                )
            }
        }
    }
}

fn loading_token(generation: u64) -> String {
    format!("{LOADING_TOKEN}/{generation}")
}

fn cast_notification<N>(notification: Notification) -> Result<N::Params, Notification>
where
    N: lsp_types::notification::Notification,
    N::Params: serde::de::DeserializeOwned,
{
    notification
        .extract(N::METHOD)
        .map_err(|error| match error {
            ExtractError::MethodMismatch(notification) => notification,
            ExtractError::JsonError { method, .. } => {
                Notification::new(method, serde_json::Value::Null)
            }
        })
}
