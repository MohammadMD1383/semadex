//! `workspace/diagnostic`: the whole project in one answer.
//!
//! PHPantom's own answer holds only what a background pass has found so far.

use std::sync::Mutex;

use phpantom_lsp::Backend;
use tower_lsp_server::gen_lsp_types::*;
use tower_lsp_server::jsonrpc::Result;

/// `files` isn't in the protocol: the files that matter to who asks. Without it, all do.
pub async fn diagnostic(b: &Backend, asked: serde_json::Value) -> Result<WorkspaceDiagnosticReport> {
    let items = Mutex::new(Vec::new());
    if !b.project_ready().await {
        return Err(tower_lsp_server::jsonrpc::Error::request_cancelled());
    }
    let only = asked["files"].as_array().map(|f| f.iter().filter_map(|uri| uri.as_str()).map(crate::graph::path_of).collect());
    tokio::task::block_in_place(|| {
        b.check_whole_project(only.as_ref(), &|d| crate::certainty::may_be_certain(b, d), &|file| {
            let mut found = file.found;
            crate::finish(b, file.uri, file.text, &mut found, &file.native);
            let Ok(uri) = file.uri.parse() else { return };
            let report = WorkspaceFullDocumentDiagnosticReport {
                uri,
                version: None,
                full_document_diagnostic_report: FullDocumentDiagnosticReport { result_id: None, items: found },
            };
            items
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(WorkspaceDocumentDiagnosticReport::WorkspaceFullDocumentDiagnosticReport(report));
        });
    });
    Ok(WorkspaceDiagnosticReport { items: items.into_inner().unwrap_or_else(|e| e.into_inner()) })
}
