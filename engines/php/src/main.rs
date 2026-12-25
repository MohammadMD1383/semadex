//! The PHP engine: PHPantom's language server with a few answers changed.
//!
//! Requests PHPantom answers in a way semadex can't use are renamed on their way in and
//! handled here, mostly by asking PHPantom and working on its answer.

mod certainty;
mod compile;
mod hover;
mod project;
mod text;

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use phpantom_lsp::Backend;
use tower_lsp_server::gen_lsp_types::*;
use tower_lsp_server::jsonrpc::{Request, Response, Result};
use tower_lsp_server::{ExitedError, LanguageServer, LspService, Server};
use tower_service::Service;

const RENAMED: [(&str, &str); 3] = [
    ("textDocument/diagnostic", "semadex/diagnostic"),
    ("workspace/diagnostic", "semadex/workspaceDiagnostic"),
    ("textDocument/hover", "semadex/hover"),
];

fn main() -> std::process::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("semadex-php {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    phpantom_lsp::configure_allocator();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(phpantom_lsp::PARSE_WORKER_STACK_SIZE)
        .build()
        .expect("threads can be started");
    runtime.block_on(async {
        let (service, socket) = LspService::build(Backend::new)
            .custom_method(RENAMED[0].1, diagnostic)
            .custom_method(RENAMED[1].1, project::diagnostic)
            .custom_method(RENAMED[2].1, hover)
            .finish();
        Server::new(tokio::io::stdin(), tokio::io::stdout(), socket)
            .concurrency_level(phpantom_lsp::LSP_CONCURRENCY)
            .serve(Renaming(service))
            .await;
    });
    // The thread that reads stdin would keep the process alive.
    std::process::exit(0)
}

/// Sends the requests of [`RENAMED`] to the methods here.
struct Renaming(LspService<Backend>);

impl Service<Request> for Renaming {
    type Response = Option<Response>;
    type Error = ExitedError;
    type Future = Pin<Box<dyn Future<Output = std::result::Result<Option<Response>, ExitedError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), ExitedError>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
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
        Box::pin(self.0.call(request))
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
                let native = b.native_type_mismatches(&uri, &text, found);
                finish(b, &text, found, &native);
            });
        }
        r.full_document_diagnostic_report.result_id = None;
    }
    Ok(report)
}

/// Turns PHPantom's findings on a file into the engine's.
fn finish(b: &Backend, text: &str, found: &mut Vec<Diagnostic>, native: &[Diagnostic]) {
    let (compile, mut facts) = compile::check(b, text);
    facts.see(text, found);
    for d in found.iter_mut() {
        certainty::adjust(b, &facts, text, native, d);
    }
    // One mistake, one error.
    let known: Vec<_> = found.iter().filter(|d| d.severity == Some(DiagnosticSeverity::Error)).map(|d| d.range).collect();
    found.extend(compile.into_iter().filter(|d| !known.iter().any(|k| overlap(k, &d.range))));
    found.sort_by_key(|d| (d.range.start.line, d.range.start.character));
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
