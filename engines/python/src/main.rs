//! Python for semadex: ty and Ruff in one process.
//!
//! ty's own server answers what it answers well: definitions, usages, types, completion, calls,
//! hierarchies, renames. This program adds what an agent needs besides, and decides which of ty's
//! findings are errors.

mod actions;
mod always;
mod annotate;
mod annotation;
mod api;
mod api_diff;
mod asks;
mod certain;
mod check;
mod coverage;
mod create;
mod cycles;
mod debug;
mod dependencies;
mod env;
mod docs;
mod examples;
mod extract;
mod flow;
mod git;
mod graph;
mod implement;
mod imports;
mod inline;
mod large;
mod lint;
mod meant;
mod members;
mod moving;
mod names;
mod package_api;
mod packages;
mod profile;
mod property;
mod regex;
mod relocate;
mod settings;
mod rename;
mod run;
mod scopes;
mod shape;
mod signature;
mod special;
mod sure;
mod symbols;
mod text;
mod turn;

use lsp_server::{ErrorCode, ResponseError};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use std::sync::Mutex;
use ty_project::{Db as _, ProjectDatabase, SemanticDb as _};
use ty_project::parallel::ParallelIteratorExt;
use ty_server::extension::{Context, Extension, install};

#[cfg(all(unix, not(target_os = "macos")))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Gives memory back soon, also while nobody asks anything. By itself it would keep some 200 MB after a check of Django.
#[cfg(all(unix, not(target_os = "macos")))]
// SAFETY: jemalloc reads a pointer to text that ends with a zero under this name, and nothing else has it.
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static ALLOCATOR_SETTINGS: &[u8] = b"background_thread:true,dirty_decay_ms:500,muzzy_decay_ms:0\0";

const HANDLED: &[&str] = &[
    "textDocument/diagnostic",
    "workspace/diagnostic",
    "workspace/symbol",
    "workspaceSymbol/resolve",
    "textDocument/documentSymbol",
    "textDocument/codeAction",
    "codeAction/resolve",
    "textDocument/formatting",
    "textDocument/references",
    "textDocument/rename",
    "textDocument/completion",
    "textDocument/hover",
    "textDocument/implementation",
    "typeHierarchy/supertypes",
    "typeHierarchy/subtypes",
    "workspace/willRenameFiles",
    "semadex/task",
];

fn main() -> std::process::ExitCode {
    let root = std::env::current_dir().unwrap_or_default();
    env::choose(&root);
    let args: Vec<String> = std::env::args().skip(1).collect();
    env::tell_source_roots(&root);
    if args.first().is_some_and(|a| a == "run") {
        return run::main(&root, &args[1..]);
    }
    if args.first().is_some_and(|a| a == "debug") {
        return debug::main();
    }
    packages::find(&root);
    install(Extension { handles: |m| HANDLED.contains(&m), handle, capabilities, may_call: special::may_call, overridden: special::overridden, field_at: rename::field_at, is_full: large::is_full });
    match ty_server::run_server() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("semadex-python: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn capabilities(c: &mut Value) {
    c["diagnosticProvider"] = json!({"interFileDependencies": true, "workspaceDiagnostics": true});
    c["workspaceSymbolProvider"] = json!({"resolveProvider": true});
    c["documentFormattingProvider"] = json!(true);
    c["codeActionProvider"] = json!({"codeActionKinds": ["quickfix", "refactor", "source.organizeImports"], "resolveProvider": true});
}

fn handle(context: &Context, method: &str, params: Value) -> Result<Value, ResponseError> {
    let projects = context.projects;
    lint::refresh();
    match method {
        "workspace/diagnostic" => {
            settings::tell(context);
            return Ok(everything(projects, &params));
        }
        "workspace/symbol" => return Ok(symbols::search(projects, params["query"].as_str().unwrap_or(""))),
        "workspace/willRenameFiles" => return moving::files(projects, &params).map_err(refuse),
        "semadex/task" => return graph::task(projects, &params).map_err(refuse),
        "codeAction/resolve" => return actions::resolved(context, params).map_err(refuse),
        "workspaceSymbol/resolve" => return Ok(symbols::resolve(projects, params)),
        _ => {}
    }
    let uri = params["textDocument"]["uri"].as_str().or(params["item"]["uri"].as_str()).unwrap_or("");
    if method == "textDocument/diagnostic" {
        settings::tell(context);
        if uri.ends_with(".toml") {
            return Ok(json!({"kind": "full", "items": settings::check(projects, uri)}));
        }
    }
    let (db, file) = text::find(projects, uri).ok_or_else(|| refuse(format!("{uri} can't be read")))?;
    let at = || text::offset(db, file, &params["position"]);
    Ok(match method {
        "textDocument/diagnostic" => json!({"kind": "full", "items": check::file(db, file)}),
        "textDocument/documentSymbol" => symbols::outline(db, file),
        "textDocument/codeAction" => actions::offered(db, file, &params),
        "textDocument/completion" => asks::members(db, file, at()),
        "textDocument/hover" => asks::about(db, file, at()),
        "textDocument/implementation" => asks::implementations(db, file, at()),
        "typeHierarchy/supertypes" => asks::supertypes(db, file, text::offset(db, file, &params["item"]["selectionRange"]["start"])),
        "typeHierarchy/subtypes" => asks::subtypes(db, file, text::offset(db, file, &params["item"]["selectionRange"]["start"])),
        "textDocument/references" => {
            let (all, note) = special::references(db, text::vendored(db, file), at(), params["context"]["includeDeclaration"] == true);
            if let Some(note) = note {
                context.notify("semadex/note", json!({"message": note}));
            }
            let place = |(file, r): (ruff_db::files::File, _)| Some(json!({"uri": text::uri_of(text::disk_path(db, file)?), "range": text::range(db, file, r)}));
            json!(all.into_iter().filter_map(place).collect::<Vec<_>>())
        }
        "textDocument/rename" => {
            let (change, note) = salsa::attach(db, || rename::done(db, file, at(), params["newName"].as_str().unwrap_or(""))).map_err(refuse)?;
            if let Some(note) = note {
                context.notify("semadex/note", json!({"message": note}));
            }
            change.into_edit(db)
        }
        "textDocument/formatting" => lint::format(db, file).map_err(refuse)?,
        _ => return Err(refuse(format!("{method} is not known"))),
    })
}

fn refuse(message: String) -> ResponseError {
    ResponseError { code: ErrorCode::RequestFailed as i32, message, data: None }
}

/// `workspace/diagnostic`: every file asked for, clean ones too.
fn everything(projects: &[ProjectDatabase], params: &Value) -> Value {
    let known = |p: &Value| Some((p["uri"].as_str()?.to_string(), p["value"].as_str()?.to_string()));
    let previous: FxHashMap<String, String> = params["previousResultIds"].as_array().into_iter().flatten().filter_map(known).collect();
    let uris: Vec<&str> = params["files"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut by_project: Vec<(&ProjectDatabase, Vec<(&str, ruff_db::files::File)>)> = projects.iter().map(|p| (p, vec![])).collect();
    let mut settings = Vec::new();
    for uri in uris {
        if uri.ends_with(".toml") {
            settings.push(json!({"kind": "full", "uri": uri, "version": null, "items": settings::check(projects, uri)}));
        } else if let Some((db, file)) = text::find(projects, uri)
            && let Some(p) = by_project.iter_mut().find(|(p, _)| std::ptr::eq(*p, db))
        {
            p.1.push((uri, file));
        }
    }
    let out = Mutex::new(settings);
    for (db, mut files) in by_project {
        let is_large = large::is_large(db.project().files(db).iter().count());
        if is_large {
            files = large::pending(db, files, &previous, &out);
            if large::is_large(files.len()) {
                large::check(db, files, &previous, &out);
                continue;
            }
        }
        // Trees of files that nobody works on take half of the memory, and are read again when needed. So all
        // that needs the tree of a file comes first, before others ask what it defines.
        let forget = |db: &ProjectDatabase, file| ruff_db::parsed::parsed_module(db, db.program_file(file).python_file(db)).clear_if_closed(db);
        files.par_iter().for_each_with_project_db(db, |db, (_, file)| {
            check::prepare(db, *file);
            forget(db, *file);
        });
        files.into_par_iter().for_each_with_project_db(db, |db, (uri, file)| {
            let stamp = if is_large { large::stamp(db, file) } else { 0 };
            let (id, report) = large::report(uri, &check::file(db, file), previous.get(uri));
            if is_large {
                large::keep(db, uri, stamp, id);
            }
            out.lock().unwrap().push(report);
            forget(db, file);
        });
    }
    json!({"items": out.into_inner().unwrap()})
}
