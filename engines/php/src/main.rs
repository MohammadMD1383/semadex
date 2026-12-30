//! The PHP engine: PHPantom's language server with a few answers changed.
//!
//! Requests PHPantom answers in a way semadex can't use are renamed on their way in and
//! handled here, mostly by asking PHPantom and working on its answer.

mod api;
mod api_diff;
mod bugs;
mod built_in;
mod certainty;
mod compare;
mod compile;
mod coverage;
mod debug;
mod embedded;
mod graph;
mod guess;
mod hover;
mod moves;
mod nearest;
mod overriding;
mod package_api;
mod patterns;
mod process;
mod profile;
mod project;
mod refused;
mod shape;
mod syntax;
mod testing;
mod text;

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use phpantom_lsp::Backend;
use tokio::sync::watch;
use tower_lsp_server::gen_lsp_types::*;
use tower_lsp_server::jsonrpc::{Error, ErrorCode, Request, Response, Result};
use tower_lsp_server::{ExitedError, LanguageServer, LspService, Server};
use tower_service::Service;

const RENAMED: [(&str, &str); 12] = [
    ("textDocument/diagnostic", "semadex/diagnostic"),
    ("workspace/diagnostic", "semadex/workspaceDiagnostic"),
    ("textDocument/hover", "semadex/hover"),
    ("codeAction/resolve", "semadex/resolveCodeAction"),
    ("workspace/willRenameFiles", "semadex/willRenameFiles"),
    ("workspace/symbol", "semadex/symbol"),
    ("textDocument/prepareTypeHierarchy", "semadex/typeHierarchy"),
    ("typeHierarchy/supertypes", "semadex/supertypes"),
    ("typeHierarchy/subtypes", "semadex/subtypes"),
    ("textDocument/definition", "semadex/definition"),
    ("textDocument/typeDefinition", "semadex/typeDefinition"),
    ("textDocument/codeAction", "semadex/codeAction"),
];

fn main() -> std::process::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("semadex-php {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    if std::env::args().nth(1).as_deref() == Some("debug") {
        debug::serve();
        return std::process::ExitCode::SUCCESS;
    }
    if std::env::args().nth(1).as_deref() == Some("syntax") {
        let rest: Vec<String> = std::env::args().skip(2).collect();
        return syntax::run(&rest);
    }
    phpantom_lsp::configure_allocator();
    std::thread::spawn(end_with_the_client);
    const STACK_SIZE: usize = if cfg!(windows) { 16 * 1024 * 1024 } else { phpantom_lsp::PARSE_WORKER_STACK_SIZE };
    let server = std::thread::Builder::new()
        .name("semadex-php-main".into())
        .stack_size(STACK_SIZE)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(STACK_SIZE)
                .build()
                .expect("threads can be started");
            runtime.block_on(async {
                let (service, socket) = LspService::build(Backend::new)
                    .custom_method(RENAMED[0].1, diagnostic)
                    .custom_method(RENAMED[1].1, project::diagnostic)
                    .custom_method(RENAMED[2].1, hover)
                    .custom_method(RENAMED[3].1, resolve_code_action)
                    .custom_method(RENAMED[4].1, moves::will_rename)
                    .custom_method(RENAMED[5].1, built_in::workspace_symbols)
                    .custom_method(RENAMED[6].1, built_in::type_hierarchy)
                    .custom_method(RENAMED[7].1, built_in::supertypes)
                    .custom_method(RENAMED[8].1, built_in::subtypes)
                    .custom_method(RENAMED[9].1, built_in::definition)
                    .custom_method(RENAMED[10].1, built_in::type_definition)
                    .custom_method(RENAMED[11].1, nearest::code_action)
                    .custom_method("semadex/builtIn", built_in::ask)
                    .custom_method("semadex/task", task)
                    .finish();
                Server::new(tokio::io::stdin(), tokio::io::stdout(), socket)
                    .concurrency_level(phpantom_lsp::LSP_CONCURRENCY)
                    .serve(Renaming { inner: service, changes: None })
                    .await;
            });
        })
        .expect("server thread can be started");
    let _ = server.join();
    // The thread that reads stdin would keep the process alive.
    std::process::exit(0)
}

/// Ends this program soon after the other side of stdin is gone. While a request is worked on,
/// nothing else would notice, and a long one would go on for nobody.
#[cfg(unix)]
fn end_with_the_client() {
    let mut stdin = libc::pollfd { fd: 0, events: 0, revents: 0 };
    // SAFETY: one valid `pollfd`, which lives longer than the call.
    while unsafe { libc::poll(&mut stdin, 1, -1) } >= 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
        if stdin.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            // What was asked last may still be answered.
            std::thread::sleep(std::time::Duration::from_secs(2));
            std::process::exit(0);
        }
    }
}

/// Ends this program soon after the client closes the stdin pipe on Windows, without consuming bytes.
#[cfg(windows)]
fn end_with_the_client() {
    use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_INVALID_HANDLE, GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    // SAFETY: querying standard input handle and peeking pipe status without reading bytes.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return;
    }
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return;
    }
    loop {
        let mut avail = 0u32;
        let ok = unsafe { PeekNamedPipe(handle, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut()) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_BROKEN_PIPE || err == ERROR_INVALID_HANDLE {
                // What was asked last may still be answered.
                std::thread::sleep(std::time::Duration::from_secs(2));
                std::process::exit(0);
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Sends the requests of [`RENAMED`] to the methods here, and keeps a request that follows a change
/// from being answered before the change is known. PHPantom runs both at once.
struct Renaming {
    inner: LspService<Backend>,
    /// Closed when the last change so far has been taken in.
    changes: Option<watch::Receiver<()>>,
}

impl Service<Request> for Renaming {
    type Response = Option<Response>;
    type Error = ExitedError;
    type Future = Pin<Box<dyn Future<Output = std::result::Result<Option<Response>, ExitedError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), ExitedError>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let about = request.params().and_then(|p| p["textDocument"]["uri"].as_str().or_else(|| p["item"]["uri"].as_str().filter(|_| request.method().starts_with("callHierarchy/"))));
        let request = if about.is_some_and(built_in::is_one) {
            let (method, id, params) = request.into_parts();
            // PHPantom would take the file for the project's.
            let Some(id) = id else { return Box::pin(async { Ok(None) }) };
            Request::build("semadex/builtIn").id(id).params(serde_json::json!({"method": method, "params": params})).finish()
        } else {
            request
        };
        let request = match RENAMED.iter().find(|(from, _)| *from == request.method()) {
            Some(&(_, to)) => {
                let (_, id, params) = request.into_parts();
                let mut r = Request::build(to);
                if let Some(id) = id {
                    r = r.id(id);
                }
                if let Some(params) = params {
                    r = r.params(params);
                }
                r.finish()
            }
            None => request,
        };
        let before = self.changes.clone();
        let is_change = request.id().is_none() && request.method().contains("/did");
        let done = is_change.then(|| {
            let (done, seen) = watch::channel(());
            self.changes = Some(seen);
            done
        });
        let answer = self.inner.call(request);
        Box::pin(async move {
            if let Some(mut before) = before {
                // Nothing is ever sent, so this ends when the other side is dropped.
                let _ = before.changed().await;
            }
            let answer = answer.await;
            drop(done);
            answer
        })
    }
}

async fn diagnostic(b: &Backend, mut params: DocumentDiagnosticParams) -> Result<DocumentDiagnosticReport> {
    // "Unchanged" would hide a change in what is added here.
    params.previous_result_id = None;
    let uri = params.text_document.uri.to_string();
    let mut report = b.diagnostic(params).await?;
    if let DocumentDiagnosticReport::RelatedFullDocumentDiagnosticReport(r) = &mut report {
        let text = b.open_files().read().get(&uri).cloned();
        if let Some(text) = text {
            let found = &mut r.full_document_diagnostic_report.items;
            tokio::task::block_in_place(|| {
                let native = b.native_type_mismatches(&uri, &text, found, &|d| certainty::may_be_certain(b, d));
                finish(b, &uri, &text, found, &native);
            });
        }
        r.full_document_diagnostic_report.result_id = None;
    }
    Ok(report)
}

/// Turns PHPantom's findings on a file into the engine's.
fn finish(b: &Backend, uri: &str, text: &str, found: &mut Vec<Diagnostic>, native: &[Diagnostic]) {
    // A request that panics is never answered, so a mistake in a rule may cost no more than its findings.
    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compile::check(b, text)));
    let (compile, mut facts) = checked.unwrap_or_default();
    facts.see(text, found);
    for d in found.iter_mut() {
        certainty::adjust(b, &facts, text, native, d);
    }
    certainty::without_packages(b, &facts, uri, text, found);
    // One mistake, one error.
    let known: Vec<_> = found.iter().filter(|d| d.severity == Some(DiagnosticSeverity::Error)).map(|d| d.range).collect();
    found.extend(compile.into_iter().filter(|d| !known.iter().any(|k| overlap(k, &d.range))));
    nearest::tell(b, &facts, uri, text, found);
    found.sort_by_key(|d| (d.range.start.line, d.range.start.character));
    not_the_same_forever(found);
}

/// How often one line is told the same kind of mistake.
const SAME_IN_A_LINE: usize = 20;

/// One long line of nonsense, such as thousands of brackets, gets a mistake for each of its characters.
fn not_the_same_forever(found: &mut Vec<Diagnostic>) {
    let (mut line, mut told) = (u32::MAX, std::collections::HashMap::<Option<Code>, usize>::new());
    found.retain(|d| {
        if d.range.start.line != line {
            line = d.range.start.line;
            told.clear();
        }
        let count = told.entry(d.code.clone()).or_default();
        *count += 1;
        *count <= SAME_IN_A_LINE
    });
}

fn overlap(a: &Range, b: &Range) -> bool {
    let p = |p: &Position| (p.line, p.character);
    p(&a.start) < p(&b.end) && p(&b.start) < p(&a.end)
}

async fn hover(b: &Backend, params: HoverParams) -> Result<Option<Hover>> {
    let at = params.text_document_position_params.clone();
    match b.hover(params).await? {
        Some(h) => Ok(Some(h)),
        None => Ok(hover::declaration(b, &at.text_document.uri, at.position).await),
    }
}

/// Tells why a refactoring is refused. PHPantom shows that to the user and answers without an edit.
/// The tasks that the plugin's manifest leaves to the engine.
async fn task(b: &Backend, p: serde_json::Value) -> Result<serde_json::Value> {
    let args: Vec<String> = p["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str()).map(String::from).collect();
    let cwd = std::path::PathBuf::from(p["cwd"].as_str().unwrap_or("."));
    let told = match p["task"].as_str() {
        Some("coverage") => coverage::run(b, args, cwd).await,
        Some("profile") => tokio::task::spawn_blocking(move || profile::run(&args, &cwd)).await.unwrap_or_else(|e| Err(e.to_string())),
        Some("unused") => graph::run(b, true, args, cwd).await,
        Some("tainted") => graph::tainted::run(b, args, cwd).await,
        Some("affected-tests") => graph::run(b, false, args, cwd).await,
        Some("tests") => graph::run_tests(b, args, cwd).await,
        Some("find") => shape::run(b, false, args, cwd).await,
        Some("replace") => shape::run(b, true, args, cwd).await,
        Some("dependencies") => graph::dependencies(b, args, cwd).await,
        Some("package-api") => tokio::task::spawn_blocking(move || package_api::run(&args, &cwd)).await.unwrap_or_else(|e| Err(e.to_string())),
        Some("api-diff") => api_diff::run(b, args, cwd).await,
        other => Err(format!("no task `{}`", other.unwrap_or(""))),
    };
    told.map_err(|e| Error { code: ErrorCode::InvalidParams, message: e.into(), data: None })
}

async fn resolve_code_action(b: &Backend, mut action: CodeAction) -> Result<CodeAction> {
    if !b.project_ready().await {
        return Err(Error::request_cancelled());
    }
    match tokio::task::block_in_place(|| b.resolve_refactoring(&action)) {
        Some(Ok(edit)) => {
            action.edit = Some(edit);
            Ok(action)
        }
        Some(Err(why)) => Err(Error { code: ErrorCode::ServerError(-32803), message: why.into(), data: None }),
        None => b.code_action_resolve(action).await,
    }
}
