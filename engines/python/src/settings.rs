//! Mistakes in `pyproject.toml`, `ruff.toml` and `ty.toml`.

use crate::{lint, text};
use ruff_db::system::SystemPath;
use ruff_ranged_value::{ValueSource, ValueSourceGuard};
use serde_json::{Value, json};
use std::ops::Range;
use std::sync::Mutex;
use ty_project::{Db, ProjectDatabase};
use ty_server::extension::Context;

/// What was told last of settings that can't be read.
static TOLD: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Tells once that a project's settings can't be read, and once that this is over.
pub fn tell(context: &Context) {
    let mut now = Vec::new();
    for db in context.projects {
        let path = db.project().root(db).join("pyproject.toml");
        if let Ok(code) = std::fs::read_to_string(path.as_std_path())
            && let Some((at, message)) = unreadable(&path, &code).into_iter().next()
        {
            let line = code[..at.start].matches('\n').count() + 1;
            now.push(format!("{path}:{line}: {message}. Until that is right, the settings from before are used, or the defaults"));
        }
    }
    let mut told = TOLD.lock().unwrap();
    told.iter().filter(|m| !now.contains(m)).for_each(|m| context.notify("semadex/noticeOver", json!({"message": m})));
    now.iter().filter(|m| !told.contains(m)).for_each(|m| context.notify("window/showMessage", json!({"type": 1, "message": m})));
    *told = now;
}

/// Everything found in a file with settings, as LSP diagnostics.
pub fn check(projects: &[ProjectDatabase], uri: &str) -> Vec<Value> {
    let Some(path) = text::path_of(uri) else { return vec![] };
    let Ok(code) = std::fs::read_to_string(path.as_std_path()) else { return vec![] };
    let item = |at: Range<usize>, level: u8, rule: &str, source: &str, message: &str| {
        let range = json!({"start": position(&code, at.start), "end": position(&code, at.end)});
        json!({"range": range, "severity": level, "code": rule, "source": source, "message": message})
    };
    let broken = unreadable(&path, &code);
    if !broken.is_empty() {
        return broken.into_iter().map(|(at, message)| item(at, level(&message), "unreadable-settings", "python", &message)).collect();
    }
    let mut out = Vec::new();
    if path.file_name() == Some("pyproject.toml") {
        for d in lint::check_settings(path.as_std_path(), &code) {
            let at = d.range().unwrap_or_default();
            out.push(item(at.start().to_usize()..at.end().to_usize(), 2, "RUF200", "ruff", d.headline_message()));
        }
    }
    // What ty has to say of its own settings.
    if let Some(db) = text::project_of(projects, &path) {
        for d in salsa::attach(db, || db.project().check_settings(db)) {
            let Some(span) = d.primary_span() else { continue };
            let file = span.expect_ty_file();
            if text::disk_path(db, file) == Some(&path) {
                let at = d.range().unwrap_or_default();
                out.push(item(at.start().to_usize()..at.end().to_usize(), 2, d.id().as_str(), "ty", d.headline_message()));
            }
        }
    }
    out
}

/// A later Ruff may know the rule or the option.
fn level(message: &str) -> u8 {
    if message.starts_with("Unknown rule") || message.starts_with("unknown field") { 2 } else { 1 }
}

/// Why the programs that read this file can't.
fn unreadable(path: &SystemPath, code: &str) -> Vec<(Range<usize>, String)> {
    let _guard = ValueSourceGuard::new(ValueSource::File(std::sync::Arc::new(path.to_path_buf())), true);
    let of = |e: toml::de::Error| {
        let at = e.span().unwrap_or(0..0);
        (at.start.min(code.len())..at.end.min(code.len()), plain(e.message()))
    };
    if let Err(e) = toml::from_str::<toml::Table>(code) {
        return vec![of(e)];
    }
    let found = match path.file_name() {
        Some("pyproject.toml") => {
            let ruff = toml::from_str::<ruff_workspace::pyproject::Pyproject>(code).err();
            // Both read the head of the file.
            ruff.or_else(|| toml::from_str::<ty_project::metadata::pyproject::PyProject>(code).err())
        }
        Some("ruff.toml" | ".ruff.toml") => toml::from_str::<ruff_workspace::options::Options>(code).err(),
        Some("ty.toml") => toml::from_str::<ty_project::metadata::options::Options>(code).err(),
        _ => None,
    };
    if let Some(e) = found {
        return vec![of(e)];
    }
    // Rules that Ruff doesn't know, and the like: the message names them.
    let Some(message) = lint::refused(path.as_std_path()) else { return vec![] };
    let named = message.split('`').skip(1).step_by(2).find_map(|n| code.find(&format!("\"{n}\"")).or_else(|| code.find(&format!("'{n}'"))).map(|i| i..i + n.len() + 2));
    vec![(named.unwrap_or(0..0), plain(&message))]
}

/// In one line, without marks that stand under another.
fn plain(message: &str) -> String {
    let lines = message.lines().map(str::trim).filter(|l| !l.is_empty() && !l.chars().all(|c| c == '^'));
    lines.collect::<Vec<_>>().join(" ").trim_end_matches('.').to_string()
}

fn position(code: &str, at: usize) -> Value {
    let start = code[..at].rfind('\n').map_or(0, |i| i + 1);
    json!({"line": code[..start].matches('\n').count(), "character": code[start..at].encode_utf16().count()})
}
