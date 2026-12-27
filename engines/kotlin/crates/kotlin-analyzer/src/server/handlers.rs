//! Requests answered on a worker thread, against a database snapshot.

use std::path::PathBuf;
use std::sync::Arc;

use crossbeam_channel::Sender;
use ide::{Analysis, Cancellable, NavigationFile, NavigationTarget, SymbolKind};
use lsp_server::{ErrorCode, Message, Request, Response};
use lsp_types::request::{
    CodeActionRequest, CodeActionResolveRequest, DocumentDiagnosticRequest, DocumentLinkRequest,
    DocumentLinkResolve, DocumentSymbolRequest, GotoDeclaration, GotoDefinition,
    GotoImplementation, GotoTypeDefinition, HoverRequest, InlayHintRequest,
    InlayHintResolveRequest, InlineValueRequest, Request as _, SelectionRangeRequest,
    WorkspaceDiagnosticRequest, WorkspaceSymbolRequest, WorkspaceSymbolResolve,
};
use lsp_types::{
    Diagnostic, DiagnosticSeverity, DocumentSymbolResponse, GotoDefinitionResponse, Location,
    WorkspaceSymbolResponse,
};
use vfs::{FileId, LineIndex};

use super::{convert, editing, library_sources};

/// What a request needs from the main thread.
pub(super) struct Snapshot {
    pub(super) analysis: Analysis,
    /// Paths by file id.
    pub(super) paths: Arc<Vec<PathBuf>>,
    /// Whether the workspace has finished loading.
    pub(super) loaded: bool,
    /// The file the request is about, when it names one the server knows.
    pub(super) request_file: Option<FileId>,
    pub(super) diagnostics_config: Arc<ide::DiagnosticsConfig>,
    pub(super) formatting: Arc<super::formatting::FormattingConfig>,
    pub(super) code_lens_config: super::code_lens::CodeLensConfig,
    pub(super) code_actions: super::code_actions::CodeActionSupport,
    /// The client asks for a workspace symbol's range when it's chosen.
    pub(super) resolves_symbol_ranges: bool,
    pub(super) library_documents: library_sources::LibraryDocuments,
    /// No JDK runs programs: code actions offer to download one.
    pub(super) jdk_missing: bool,
    /// What a position's column counts, as agreed with the client.
    pub(super) encoding: vfs::ColumnUnit,
    /// How many times the model or the settings changed: part of a pull
    /// diagnostics report's id.
    pub(super) revision: u64,
    /// What the pull diagnostics reports were made from, per file.
    pub(super) report_basis: Arc<std::sync::Mutex<super::pull_diagnostics::ReportBasis>>,
    /// The semantic tokens last sent per file, for deltas.
    pub(super) sent_tokens: Arc<super::semantic_tokens::SentTokens>,
    /// The folder of the project, and the way to the client for what isn't an answer.
    pub(super) root: PathBuf,
    pub(super) sender: Sender<Message>,
}

impl Snapshot {
    /// The URI the client knows `file` by: a library file's, as library
    /// documents reach it.
    pub(super) fn uri_of_file(&self, file: FileId) -> Option<lsp_types::Uri> {
        let path = self.paths.get(file.index())?;
        self.library_documents.uri_of(path)
    }

    /// The same snapshot for another thread.
    pub(super) fn with_analysis_clone(&self) -> Snapshot {
        Snapshot {
            analysis: self.analysis.clone(),
            paths: self.paths.clone(),
            loaded: self.loaded,
            request_file: self.request_file,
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
}

/// `workspace/textDocumentContent` (LSP 3.18), which `lsp_types` doesn't
/// have: the text of a document of a scheme the server named.
pub(super) const TEXT_DOCUMENT_CONTENT: &str = "workspace/textDocumentContent";

enum TextDocumentContentRequest {}

impl lsp_types::request::Request for TextDocumentContentRequest {
    type Params = TextDocumentContentParams;
    type Result = TextDocumentContentResult;
    const METHOD: &'static str = TEXT_DOCUMENT_CONTENT;
}

#[derive(serde::Deserialize, serde::Serialize)]
struct TextDocumentContentParams {
    uri: lsp_types::Uri,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct TextDocumentContentResult {
    text: String,
}

/// The text of a library document the server named — its file, written
/// again from its archive when it's gone from the cache; an error for any
/// other URI.
fn document_content(
    snapshot: &Snapshot,
    params: TextDocumentContentParams,
) -> Result<Cancellable<serde_json::Value>, String> {
    let not_one = || "no library document of this URI".to_owned();
    let path = convert::path_of(&params.uri)
        .filter(|path| library_sources::is_library_file(path))
        .ok_or_else(not_one)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => match rewritten_library_file(snapshot, &path) {
            Ok(Some(text)) => text,
            Ok(None) => return Err(not_one()),
            Err(cancelled) => return Ok(Err(cancelled)),
        },
    };
    let result = TextDocumentContentResult { text };
    Ok(Ok(serde_json::to_value(result).unwrap_or_default()))
}

/// The library file at `path`, gone from the cache, read from its archive
/// and written again.
fn rewritten_library_file(
    snapshot: &Snapshot,
    path: &std::path::Path,
) -> Cancellable<Option<String>> {
    let archives = snapshot.analysis.library_archives()?;
    let Some((archive, entry)) = library_sources::archive_entry_of(path, &archives) else {
        return Ok(None);
    };
    let Some(text) = snapshot.analysis.library_entry_text(&archive, &entry)? else {
        return Ok(None);
    };
    library_sources::materialize(&archive, &entry, &text);
    Ok(Some(text.to_string()))
}

/// How many results `workspace/symbol` returns at most.
const WORKSPACE_SYMBOL_LIMIT: usize = 128;

pub(super) fn handle(snapshot: Snapshot, request: Request) -> Response {
    #[cfg(test)]
    if request.method == "kotlin-analyzer/testPanic" {
        panic!("a test panic about `{}`", request.params["secret"]);
    }
    #[cfg(test)]
    if request.method == "kotlin-analyzer/testSlow" {
        std::thread::sleep(std::time::Duration::from_millis(300));
        return Response::new_ok(request.id, "slow");
    }
    let id = request.id.clone();
    let method = request.method.clone();
    let result =
        match request.method.as_str() {
            GotoDefinition::METHOD => {
                params::<GotoDefinition>(request).map(|params| definition(&snapshot, params))
            }
            GotoImplementation::METHOD => params::<GotoImplementation>(request)
                .map(|params| implementation(&snapshot, params)),
            GotoDeclaration::METHOD => {
                params::<GotoDeclaration>(request).map(|params| declaration(&snapshot, params))
            }
            GotoTypeDefinition::METHOD => params::<GotoTypeDefinition>(request)
                .map(|params| type_definition(&snapshot, params)),
            HoverRequest::METHOD => {
                params::<HoverRequest>(request).map(|params| hover(&snapshot, params))
            }
            CodeActionRequest::METHOD => params::<CodeActionRequest>(request)
                .map(|params| super::code_actions::code_actions(&snapshot, params)),
            CodeActionResolveRequest::METHOD => params::<CodeActionResolveRequest>(request)
                .map(|action| super::code_actions::resolve(&snapshot, action)),
            InlineValueRequest::METHOD => {
                params::<InlineValueRequest>(request).map(|params| inline_values(&snapshot, params))
            }
            InlayHintRequest::METHOD => {
                params::<InlayHintRequest>(request).map(|params| inlay_hints(&snapshot, params))
            }
            InlayHintResolveRequest::METHOD => params::<InlayHintResolveRequest>(request)
                .map(|hint| resolve_inlay_hint(&snapshot, hint)),
            DocumentLinkRequest::METHOD => {
                params::<DocumentLinkRequest>(request).map(|_| document_links(&snapshot))
            }
            DocumentLinkResolve::METHOD => params::<DocumentLinkResolve>(request)
                .map(|link| resolve_document_link(&snapshot, link)),
            DocumentSymbolRequest::METHOD => {
                params::<DocumentSymbolRequest>(request).map(|_| document_symbols(&snapshot))
            }
            WorkspaceSymbolRequest::METHOD => params::<WorkspaceSymbolRequest>(request)
                .map(|params| workspace_symbols(&snapshot, &params.query)),
            WorkspaceSymbolResolve::METHOD => params::<WorkspaceSymbolResolve>(request)
                .map(|symbol| resolve_workspace_symbol(&snapshot, symbol)),
            TEXT_DOCUMENT_CONTENT => params::<TextDocumentContentRequest>(request)
                .and_then(|params| document_content(&snapshot, params)),
            SelectionRangeRequest::METHOD => params::<SelectionRangeRequest>(request)
                .map(|params| selection_ranges(&snapshot, &params.positions)),
            method if editing::handles(method) => editing::handle(&snapshot, request),
            DocumentDiagnosticRequest::METHOD => params::<DocumentDiagnosticRequest>(request)
                .map(|params| super::pull_diagnostics::document(&snapshot, params)),
            super::java_stubs::METHOD => serde_json::from_value(request.params)
                .map_err(|error| error.to_string())
                .map(|params| super::java_stubs::handle(&snapshot, params)),
            super::uses::METHOD => serde_json::from_value(request.params)
                .map_err(|error| error.to_string())
                .map(|params| super::uses::handle(&snapshot, params)),
            super::shape::METHOD => serde_json::from_value(request.params)
                .map_err(|error| error.to_string())
                .map(|params| super::shape::handle(&snapshot, params)),
            method if super::code_lens::METHODS.contains(&method) => {
                Ok(super::code_lens::handle(&snapshot, method, &request.params))
            }
            method if super::hierarchy::METHODS.contains(&method) => {
                Ok(super::hierarchy::handle(&snapshot, method, &request.params))
            }
            method => {
                return Response::new_err(
                    id,
                    ErrorCode::MethodNotFound as i32,
                    format!("unknown request {method}"),
                );
            }
        };
    response(&method, id, result)
}

/// The response to a `method` request with `result`: its value, the
/// [`CancelledAnswer`] when an edit or a load cancelled it, or its
/// parameters' error.
fn response(
    method: &str,
    id: lsp_server::RequestId,
    result: Result<Cancellable<serde_json::Value>, String>,
) -> Response {
    match result {
        Ok(Ok(value)) => Response::new_ok(id, value),
        Ok(Err(_cancelled)) => CancelledAnswer::of(method).to(id),
        Err(error) => Response::new_err(id, ErrorCode::InvalidParams as i32, error),
    }
}

/// How a request an edit or a load cancelled is answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CancelledAnswer {
    /// "content modified": the client decides whether to ask again.
    ContentModified,
    /// "server cancelled, pull again", for a diagnostic pull: a client asks
    /// a cancelled pull again only on this (LSP 3.17). On "content
    /// modified" Neovim drops it, and the file shows no diagnostics until
    /// it's edited.
    PullAgain,
}

impl CancelledAnswer {
    pub(super) fn of(method: &str) -> CancelledAnswer {
        match method {
            DocumentDiagnosticRequest::METHOD | WorkspaceDiagnosticRequest::METHOD => {
                CancelledAnswer::PullAgain
            }
            _ => CancelledAnswer::ContentModified,
        }
    }

    pub(super) fn to(self, id: lsp_server::RequestId) -> Response {
        match self {
            CancelledAnswer::ContentModified => Response::new_err(
                id,
                ErrorCode::ContentModified as i32,
                "content modified".to_owned(),
            ),
            CancelledAnswer::PullAgain => Response {
                id,
                response_result: Err(lsp_server::ResponseError {
                    code: ErrorCode::ServerCancelled as i32,
                    message: "cancelled by a change; pull again".to_owned(),
                    data: Some(serde_json::json!({ "retriggerRequest": true })),
                }),
            },
        }
    }
}

/// For each position, the ranges "expand selection" grows through, as LSP
/// nests them (the innermost first, each with the next as its parent); a
/// position in a file the server doesn't know gets just itself.
fn selection_ranges(
    snapshot: &Snapshot,
    positions: &[lsp_types::Position],
) -> Cancellable<serde_json::Value> {
    let empty_at = |position: lsp_types::Position| lsp_types::SelectionRange {
        range: lsp_types::Range::new(position, position),
        parent: None,
    };
    let text = match snapshot.request_file {
        Some(file) => snapshot.analysis.file_text(file)?,
        None => None,
    };
    let (Some(file), Some(text)) = (snapshot.request_file, text) else {
        let answer: Vec<_> = positions.iter().copied().map(empty_at).collect();
        return Ok(serde_json::to_value(answer).unwrap_or_default());
    };
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    let offsets: Vec<usize> = positions
        .iter()
        .map(|position| convert::offset(&text, *position, snapshot.encoding))
        .collect();
    let all_ranges = snapshot.analysis.selection_ranges(file, &offsets)?;
    let answer: Vec<lsp_types::SelectionRange> = positions
        .iter()
        .zip(all_ranges)
        .map(|(position, ranges)| {
            let outermost_first = ranges.iter().rev();
            outermost_first
                .fold(None, |parent, range| {
                    Some(lsp_types::SelectionRange {
                        range: convert::range(&index, &text, *range),
                        parent: parent.map(Box::new),
                    })
                })
                .unwrap_or_else(|| empty_at(*position))
        })
        .collect();
    Ok(serde_json::to_value(answer).unwrap_or_default())
}

fn params<R: lsp_types::request::Request>(request: Request) -> Result<R::Params, String> {
    serde_json::from_value(request.params).map_err(|error| error.to_string())
}

fn definition(
    snapshot: &Snapshot,
    params: lsp_types::GotoDefinitionParams,
) -> Cancellable<serde_json::Value> {
    navigation(
        snapshot,
        params.text_document_position_params.position,
        |file, offset| snapshot.analysis.goto_definition(file, offset),
    )
}

fn declaration(
    snapshot: &Snapshot,
    params: lsp_types::request::GotoDeclarationParams,
) -> Cancellable<serde_json::Value> {
    navigation(
        snapshot,
        params.text_document_position_params.position,
        |file, offset| snapshot.analysis.goto_declaration(file, offset),
    )
}

fn type_definition(
    snapshot: &Snapshot,
    params: lsp_types::request::GotoTypeDefinitionParams,
) -> Cancellable<serde_json::Value> {
    navigation(
        snapshot,
        params.text_document_position_params.position,
        |file, offset| snapshot.analysis.goto_type_definition(file, offset),
    )
}

fn implementation(
    snapshot: &Snapshot,
    params: lsp_types::request::GotoImplementationParams,
) -> Cancellable<serde_json::Value> {
    navigation(
        snapshot,
        params.text_document_position_params.position,
        |file, offset| snapshot.analysis.goto_implementation(file, offset),
    )
}

/// The locations `targets_at` gives for the request's file at `position`.
fn navigation(
    snapshot: &Snapshot,
    position: lsp_types::Position,
    targets_at: impl Fn(FileId, usize) -> Cancellable<Vec<ide::NavigationTarget>>,
) -> Cancellable<serde_json::Value> {
    let Some(file) = snapshot.request_file.filter(|_| snapshot.loaded) else {
        return Ok(serde_json::Value::Null);
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(serde_json::Value::Null);
    };
    let offset = convert::offset(&text, position, snapshot.encoding);
    let targets = targets_at(file, offset)?;
    let mut locations = Vec::new();
    for target in &targets {
        if let Some(location) = location_of(snapshot, target)? {
            locations.push(location);
        }
    }
    Ok(serde_json::to_value(GotoDefinitionResponse::Array(locations)).unwrap_or_default())
}

fn hover(snapshot: &Snapshot, params: lsp_types::HoverParams) -> Cancellable<serde_json::Value> {
    let Some(file) = snapshot.request_file.filter(|_| snapshot.loaded) else {
        return Ok(serde_json::Value::Null);
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(serde_json::Value::Null);
    };
    let offset = convert::offset(
        &text,
        params.text_document_position_params.position,
        snapshot.encoding,
    );
    let Some(result) = snapshot.analysis.hover(file, offset)? else {
        return Ok(serde_json::Value::Null);
    };
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    let hover = lsp_types::Hover {
        contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: result.markdown,
        }),
        range: Some(convert::range(&index, &text, result.range)),
    };
    Ok(serde_json::to_value(hover).unwrap_or_default())
}

fn inlay_hints(
    snapshot: &Snapshot,
    params: lsp_types::InlayHintParams,
) -> Cancellable<serde_json::Value> {
    let Some(file) = snapshot.request_file.filter(|_| snapshot.loaded) else {
        return Ok(serde_json::Value::Null);
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(serde_json::Value::Null);
    };
    let range = syntax::TextRange::new(
        convert::offset(&text, params.range.start, snapshot.encoding),
        convert::offset(&text, params.range.end, snapshot.encoding),
    );
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    let uri = snapshot.uri_of_file(file);
    let mut hints: Vec<lsp_types::InlayHint> = Vec::new();
    for hint in snapshot.analysis.inlay_hints(file, Some(range))? {
        let mut parts = Vec::with_capacity(hint.label.len());
        for part in &hint.label {
            let location = match &part.target {
                Some(ide::HintTarget::Declaration(target)) => location_of(snapshot, target)?,
                Some(ide::HintTarget::LibraryDeclaration) | None => None,
            };
            parts.push(lsp_types::InlayHintLabelPart {
                value: part.text.clone(),
                location,
                ..lsp_types::InlayHintLabelPart::default()
            });
        }
        // A library class's place is found (its source read) only when the
        // editor asks: `inlayHint/resolve`, with what tells the hint again.
        let resolvable = hint
            .label
            .iter()
            .any(|part| part.target == Some(ide::HintTarget::LibraryDeclaration));
        let data = match (&uri, resolvable) {
            (Some(uri), true) => Some(serde_json::json!({
                "textDocument": { "uri": uri },
                "offset": hint.offset,
            })),
            _ => None,
        };
        hints.push(lsp_types::InlayHint {
            position: convert::position(&index, &text, hint.offset as usize),
            label: lsp_types::InlayHintLabel::LabelParts(parts),
            kind: Some(lsp_types::InlayHintKind::TYPE),
            text_edits: None,
            tooltip: None,
            padding_left: None,
            padding_right: None,
            data,
        });
    }
    Ok(serde_json::to_value(hints).unwrap_or_default())
}

/// `textDocument/inlineValue`: the names whose values the debugger shows
/// beside them, looked up in its stopped frame by their names.
fn inline_values(
    snapshot: &Snapshot,
    params: lsp_types::InlineValueParams,
) -> Cancellable<serde_json::Value> {
    let Some(file) = snapshot.request_file.filter(|_| snapshot.loaded) else {
        return Ok(serde_json::Value::Null);
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(serde_json::Value::Null);
    };
    let offset = |position| convert::offset(&text, position, snapshot.encoding);
    let visible = syntax::TextRange::new(offset(params.range.start), offset(params.range.end));
    let stopped_at = offset(params.context.stopped_location.start);
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    let values: Vec<lsp_types::InlineValue> = snapshot
        .analysis
        .inline_values(file, visible, stopped_at)?
        .into_iter()
        .map(|value| {
            lsp_types::InlineValue::VariableLookup(lsp_types::InlineValueVariableLookup {
                range: convert::range(&index, &text, value.range),
                variable_name: Some(value.name),
                case_sensitive_lookup: true,
            })
        })
        .collect();
    Ok(serde_json::to_value(values).unwrap_or_default())
}

/// `workspace/willRenameFiles`: the edits that keep the code right once
/// `moves` happen (made to the files as they are before).
pub(super) fn will_rename_files(
    snapshot: &Snapshot,
    id: lsp_server::RequestId,
    moves: &[ide::FileMove],
) -> Response {
    if !snapshot.loaded {
        return Response::new_ok(id, serde_json::Value::Null);
    }
    // semadex: an agent can still change its mind.
    if snapshot.resolves_symbol_ranges {
        match refusal(snapshot, moves) {
            Ok(None) => {}
            Ok(Some(why)) => {
                return Response::new_err(id, ErrorCode::RequestFailed as i32, why);
            }
            Err(_cancelled) => return CancelledAnswer::ContentModified.to(id),
        }
    }
    let edit = snapshot
        .analysis
        .will_rename_files(moves)
        .and_then(|change| {
            let nothing = change.edits.is_empty();
            let edit = super::editing::workspace_edit(snapshot, change)?;
            Ok((!nothing).then_some(edit))
        });
    match edit {
        Ok(edit) => Response::new_ok(id, edit),
        Err(_cancelled) => CancelledAnswer::ContentModified.to(id),
    }
}

/// semadex: the places that a move takes out of each other's sight, in the words of the engine
/// for Java.
fn refusal(snapshot: &Snapshot, moves: &[ide::FileMove]) -> Cancellable<Option<String>> {
    const SHOWN: usize = 20;
    let lost = snapshot.analysis.out_of_sight(moves)?;
    if lost.is_empty() {
        return Ok(None);
    }
    let mut text = "these could not be seen after the move, as main code doesn't see tests, and a module only those it depends on:".to_owned();
    for one in lost.iter().take(SHOWN) {
        let path = snapshot.paths.get(one.file.index()).cloned();
        let content = snapshot.analysis.file_text(one.file)?;
        let before = content
            .as_deref()
            .and_then(|it| it.get(..one.offset as usize));
        let line = before.map_or(0, |it| it.matches('\n').count()) + 1;
        let place = path.unwrap_or_default();
        text.push_str(&format!("\n{}:{line} uses `{}`", place.display(), one.name));
    }
    if lost.len() > SHOWN {
        text.push_str(&format!("\nand {} more", lost.len() - SHOWN));
    }
    Ok(Some(text))
}

/// `inlayHint/resolve`: the hint with each library class name linked to
/// its declaration in the library's sources (when they're there).
fn resolve_inlay_hint(
    snapshot: &Snapshot,
    mut hint: lsp_types::InlayHint,
) -> Cancellable<serde_json::Value> {
    let offset = hint
        .data
        .as_ref()
        .and_then(|data| data.get("offset"))
        .and_then(serde_json::Value::as_u64);
    let file = snapshot.request_file.filter(|_| snapshot.loaded);
    let (Some(file), Some(offset), lsp_types::InlayHintLabel::LabelParts(parts)) =
        (file, offset, &mut hint.label)
    else {
        return Ok(serde_json::to_value(hint).unwrap_or_default());
    };
    let targets = snapshot.analysis.resolve_inlay_hint(file, offset as u32)?;
    // The hint is the one sent only if it still has as many parts.
    if targets.len() == parts.len() {
        for (part, target) in parts.iter_mut().zip(targets) {
            if part.location.is_some() {
                continue;
            }
            if let Some(target) = target {
                part.location = location_of(snapshot, &target)?;
            }
        }
    }
    Ok(serde_json::to_value(hint).unwrap_or_default())
}

/// The links in the request's file: web addresses, and the names its KDoc
/// links to — a workspace declaration's place at once, a library's (its
/// sources read) on `documentLink/resolve`.
fn document_links(snapshot: &Snapshot) -> Cancellable<serde_json::Value> {
    let Some(file) = snapshot.request_file.filter(|_| snapshot.loaded) else {
        return Ok(serde_json::Value::Null);
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(serde_json::Value::Null);
    };
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    let uri = snapshot.uri_of_file(file);
    let mut links = Vec::new();
    for link in snapshot.analysis.document_links(file)? {
        let (target, data) = match &link.target {
            ide::LinkTarget::Url(url) => (url.parse::<lsp_types::Uri>().ok(), None),
            ide::LinkTarget::Declaration(target) => (place_of(snapshot, target)?, None),
            ide::LinkTarget::LibraryDeclaration => {
                let data = uri.as_ref().map(|uri| {
                    serde_json::json!({
                        "textDocument": { "uri": uri },
                        "offset": link.range.start,
                    })
                });
                (None, data)
            }
        };
        let linked = target.is_some() || data.is_some();
        if !linked {
            continue;
        }
        links.push(lsp_types::DocumentLink {
            range: convert::range(&index, &text, link.range),
            target,
            tooltip: None,
            data,
        });
    }
    Ok(serde_json::to_value(links).unwrap_or_default())
}

/// `documentLink/resolve`: a library declaration's place.
fn resolve_document_link(
    snapshot: &Snapshot,
    mut link: lsp_types::DocumentLink,
) -> Cancellable<serde_json::Value> {
    let offset = link
        .data
        .as_ref()
        .and_then(|data| data.get("offset"))
        .and_then(serde_json::Value::as_u64);
    let file = snapshot.request_file.filter(|_| snapshot.loaded);
    if let (Some(file), Some(offset), None) = (file, offset, &link.target)
        && let Some(target) = snapshot
            .analysis
            .resolve_document_link(file, offset as usize)?
    {
        link.target = place_of(snapshot, &target)?;
    }
    Ok(serde_json::to_value(link).unwrap_or_default())
}

/// A declaration's file with its name's line and column, as editors open
/// a link to a place in a file: `file:///…/Money.kt#L3,7` (from 1).
fn place_of(snapshot: &Snapshot, target: &NavigationTarget) -> Cancellable<Option<lsp_types::Uri>> {
    let Some(ranges) = target_ranges(snapshot, target)? else {
        return Ok(None);
    };
    let start = ranges.focus.start;
    let place = format!(
        "{}#L{},{}",
        ranges.uri.as_str(),
        start.line + 1,
        start.character + 1
    );
    Ok(place.parse().ok())
}

fn location_of(snapshot: &Snapshot, target: &NavigationTarget) -> Cancellable<Option<Location>> {
    Ok(target_ranges(snapshot, target)?.map(|ranges| Location {
        uri: ranges.uri,
        range: ranges.focus,
    }))
}

/// Where a navigation target is, as LSP has it.
pub(super) struct TargetRanges {
    pub(super) uri: lsp_types::Uri,
    /// The whole declaration.
    pub(super) full: lsp_types::Range,
    /// Its name.
    pub(super) focus: lsp_types::Range,
}

pub(super) fn target_ranges(
    snapshot: &Snapshot,
    target: &NavigationTarget,
) -> Cancellable<Option<TargetRanges>> {
    let (path, text) = match &target.file {
        NavigationFile::Workspace(file) => {
            let Some(text) = snapshot.analysis.file_text(*file)? else {
                return Ok(None);
            };
            let Some(path) = snapshot.paths.get(file.index()).cloned() else {
                return Ok(None);
            };
            (path, text)
        }
        NavigationFile::Library {
            archive,
            entry,
            text,
            ..
        } => {
            let Some(path) = library_sources::materialize(archive, entry, text) else {
                return Ok(None);
            };
            (path, text.clone())
        }
    };
    let Some(uri) = snapshot.library_documents.uri_of(&path) else {
        return Ok(None);
    };
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    Ok(Some(TargetRanges {
        uri,
        full: convert::range(&index, &text, target.full_range),
        focus: convert::range(&index, &text, target.focus_range),
    }))
}

fn document_symbols(snapshot: &Snapshot) -> Cancellable<serde_json::Value> {
    let Some(file) = snapshot.request_file else {
        return Ok(serde_json::Value::Null);
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(serde_json::Value::Null);
    };
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    let symbols = snapshot.analysis.document_symbols(file)?;
    #[allow(deprecated)]
    fn convert_symbol(
        index: &LineIndex,
        text: &str,
        symbol: ide::DocumentSymbol,
    ) -> lsp_types::DocumentSymbol {
        lsp_types::DocumentSymbol {
            name: symbol.name,
            detail: symbol.detail,
            kind: symbol_kind(symbol.kind),
            tags: symbol
                .deprecated
                .then(|| vec![lsp_types::SymbolTag::DEPRECATED]),
            deprecated: None,
            range: convert::range(index, text, symbol.range),
            selection_range: convert::range(index, text, symbol.selection_range),
            children: Some(
                symbol
                    .children
                    .into_iter()
                    .map(|child| convert_symbol(index, text, child))
                    .collect(),
            ),
        }
    }
    let symbols: Vec<lsp_types::DocumentSymbol> = symbols
        .into_iter()
        .map(|symbol| convert_symbol(&index, &text, symbol))
        .collect();
    Ok(serde_json::to_value(DocumentSymbolResponse::Nested(symbols)).unwrap_or_default())
}

/// The declarations matching `query`; to a client that resolves a
/// symbol's range, the library classes without reading them — their
/// archive's URI, and what finds them again on `workspaceSymbol/resolve`.
fn workspace_symbols(snapshot: &Snapshot, query: &str) -> Cancellable<serde_json::Value> {
    if !snapshot.loaded {
        return Ok(serde_json::Value::Null);
    }
    let reading = if snapshot.resolves_symbol_ranges {
        ide::LibraryReading::WhenChosen
    } else {
        ide::LibraryReading::Now
    };
    let found = snapshot
        .analysis
        .workspace_symbols(query, WORKSPACE_SYMBOL_LIMIT, reading)?;
    let mut symbols = Vec::new();
    for symbol in &found {
        let symbol = match symbol {
            ide::FoundSymbol::Located(target) => {
                let Some(location) = location_of(snapshot, target)? else {
                    continue;
                };
                lsp_types::WorkspaceSymbol {
                    name: target.name.clone(),
                    kind: symbol_kind(target.kind),
                    tags: None,
                    container_name: target.container.clone(),
                    location: lsp_types::OneOf::Left(location),
                    data: None,
                }
            }
            ide::FoundSymbol::Unread(unread) => {
                let Some(uri) = convert::uri_of(&unread.archive) else {
                    continue;
                };
                lsp_types::WorkspaceSymbol {
                    name: unread.name.clone(),
                    kind: symbol_kind(unread.kind),
                    tags: None,
                    container_name: Some(unread.package.clone()),
                    location: lsp_types::OneOf::Right(lsp_types::WorkspaceLocation { uri }),
                    data: Some(serde_json::json!({
                        "package": unread.package,
                        "name": unread.name,
                    })),
                }
            }
        };
        symbols.push(symbol);
    }
    Ok(serde_json::to_value(WorkspaceSymbolResponse::Nested(symbols)).unwrap_or_default())
}

/// `workspaceSymbol/resolve`: an unread library class, read — its source,
/// or its class files rendered — with where it is.
fn resolve_workspace_symbol(
    snapshot: &Snapshot,
    mut symbol: lsp_types::WorkspaceSymbol,
) -> Cancellable<serde_json::Value> {
    let field = |key: &str| {
        symbol
            .data
            .as_ref()
            .and_then(|data| data.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    if let (Some(package), Some(name), true) = (field("package"), field("name"), snapshot.loaded)
        && let Some(target) = snapshot
            .analysis
            .resolve_workspace_symbol(&package, &name)?
        && let Some(location) = location_of(snapshot, &target)?
    {
        symbol.location = lsp_types::OneOf::Left(location);
    }
    Ok(serde_json::to_value(symbol).unwrap_or_default())
}

/// A file's diagnostics, as LSP has them.
pub(super) fn diagnostics(
    analysis: &Analysis,
    file: FileId,
    config: &ide::DiagnosticsConfig,
    unit: vfs::ColumnUnit,
) -> Cancellable<Vec<Diagnostic>> {
    let Some(text) = analysis.file_text(file)? else {
        return Ok(Vec::new());
    };
    let index = LineIndex::with_unit(&text, unit);
    Ok(analysis
        .diagnostics(file, config)?
        .into_iter()
        .map(|diagnostic| to_lsp(&index, &text, &diagnostic))
        .collect())
}

pub(super) fn to_lsp(index: &LineIndex, text: &str, diagnostic: &ide::Diagnostic) -> Diagnostic {
    let (severity, tags) = match diagnostic.severity {
        ide::Severity::Error => (DiagnosticSeverity::ERROR, None),
        ide::Severity::Warning | ide::Severity::Lint => (DiagnosticSeverity::WARNING, None),
        ide::Severity::Unnecessary => (
            DiagnosticSeverity::HINT,
            Some(vec![lsp_types::DiagnosticTag::UNNECESSARY]),
        ),
    };
    Diagnostic {
        range: convert::range(index, text, diagnostic.range),
        severity: Some(severity),
        code: Some(lsp_types::NumberOrString::String(
            diagnostic.check.name().to_owned(),
        )),
        source: Some("kotlin-analyzer".to_owned()),
        message: diagnostic.message.clone(),
        tags,
        ..Diagnostic::default()
    }
}

pub(super) fn symbol_kind(kind: SymbolKind) -> lsp_types::SymbolKind {
    match kind {
        SymbolKind::Class => lsp_types::SymbolKind::CLASS,
        SymbolKind::Interface | SymbolKind::Annotation => lsp_types::SymbolKind::INTERFACE,
        SymbolKind::Enum => lsp_types::SymbolKind::ENUM,
        SymbolKind::Object => lsp_types::SymbolKind::OBJECT,
        SymbolKind::Function => lsp_types::SymbolKind::FUNCTION,
        SymbolKind::Method => lsp_types::SymbolKind::METHOD,
        SymbolKind::Property => lsp_types::SymbolKind::PROPERTY,
        SymbolKind::Field => lsp_types::SymbolKind::FIELD,
        SymbolKind::Constructor => lsp_types::SymbolKind::CONSTRUCTOR,
        SymbolKind::EnumMember => lsp_types::SymbolKind::ENUM_MEMBER,
        SymbolKind::Variable => lsp_types::SymbolKind::VARIABLE,
        SymbolKind::TypeAlias => lsp_types::SymbolKind::TYPE_PARAMETER,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_document_diagnostic_pull_is_asked_again() {
        let cancelled = Ok(Err(ide::Cancelled::PendingWrite));
        let pull = response(
            DocumentDiagnosticRequest::METHOD,
            lsp_server::RequestId::from(1),
            cancelled,
        );
        let error = pull.response_result.unwrap_err();
        assert_eq!(error.code, ErrorCode::ServerCancelled as i32);
        assert_eq!(error.data.unwrap()["retriggerRequest"], true);

        let answered = response(
            DocumentDiagnosticRequest::METHOD,
            lsp_server::RequestId::from(2),
            Ok(Ok(serde_json::json!({ "kind": "full", "items": [] }))),
        );
        assert_eq!(answered.response_result.unwrap()["kind"], "full");
    }

    #[test]
    fn another_cancelled_request_is_content_modified() {
        let cancelled = Ok(Err(ide::Cancelled::PendingWrite));
        let hover = response(
            HoverRequest::METHOD,
            lsp_server::RequestId::from(1),
            cancelled,
        );
        assert_eq!(
            hover.response_result.unwrap_err().code,
            ErrorCode::ContentModified as i32
        );
    }
}
