//! Quick fixes and refactorings.

use crate::{check, lint, text};
use ruff_db::files::File;
use serde_json::{Value, json};
use ty_project::{ProjectDatabase, SemanticDb as _};

/// `textDocument/codeAction`.
pub fn offered(db: &ProjectDatabase, file: File, params: &Value) -> Value {
    let only: Option<Vec<&str>> = params["context"]["only"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect());
    let wants = |kind: &str| only.as_ref().is_none_or(|o| o.iter().any(|k| kind == *k || kind.starts_with(&format!("{k}."))));
    let uri = params["textDocument"]["uri"].as_str().unwrap_or("");
    let mut out = Vec::new();
    if wants("quickfix") {
        for d in params["context"]["diagnostics"].as_array().into_iter().flatten() {
            quick_fixes(db, file, uri, d, &mut out);
        }
    }
    if only.is_none() {
        // Last, because the problem stays.
        for d in params["context"]["diagnostics"].as_array().into_iter().flatten() {
            ignores(db, file, uri, d, &mut out);
        }
    }
    // Asked for by name only: the core has a command for it.
    if only.is_some()
        && wants("source.organizeImports")
        && let Some(now) = lint::organize_imports(db, file)
    {
        out.push(json!({"title": "Organize imports", "kind": "source.organizeImports", "edit": edit(uri, text::replace_all(db, file, &now))}));
    }
    json!(out)
}

pub fn edit(uri: &str, edits: Value) -> Value {
    json!({"changes": {uri: edits}})
}

fn quick_fixes(db: &ProjectDatabase, file: File, uri: &str, d: &Value, out: &mut Vec<Value>) {
    let mut offer = |title: &str, edits: Value, preferred: bool| {
        out.push(json!({"title": title, "kind": "quickfix", "diagnostics": [d], "isPreferred": preferred, "edit": edit(uri, edits)}));
    };
    let fix = &d["data"]["fix"];
    if fix.is_object() {
        let title = fix["title"].as_str().unwrap_or("Fix");
        let safe = fix["safe"] == true;
        offer(&if safe { title.to_string() } else { format!("{title} (may change what the code does)") }, fix["edits"].clone(), safe);
    }
    let code = d["code"].as_str().unwrap_or("");
    let range = text::offsets(db, file, &d["range"]);
    if d["source"] == check::TY {
        let mut found = salsa::attach(db, || ty_ide::code_actions(db, db.program_file(file), range, code));
        found.sort_by_key(|a| !a.preferred);
        for a in found.into_iter().filter(|a| !is_ignore(&a.title)).take(12) {
            offer(&a.title, text::edits(db, file, &a.edits), a.preferred);
        }
    }
}

fn is_ignore(title: &str) -> bool {
    title.starts_with("Ignore '")
}

/// A comment that keeps a problem from being reported again.
fn ignores(db: &ProjectDatabase, file: File, uri: &str, d: &Value, out: &mut Vec<Value>) {
    let code = d["code"].as_str().unwrap_or("");
    let mut offer = |title: &str, edits: Value| out.push(json!({"title": title, "kind": "source.ignore", "edit": edit(uri, edits)}));
    if d["source"] == check::TY {
        let range = text::offsets(db, file, &d["range"]);
        let found = salsa::attach(db, || ty_ide::code_actions(db, db.program_file(file), range, code));
        for a in found.iter().filter(|a| is_ignore(&a.title)) {
            offer(&a.title, text::edits(db, file, &a.edits));
        }
    } else if d["source"] == check::RUFF {
        let line = d["range"]["end"]["line"].clone();
        offer(&format!("Ignore '{code}' for this line"), text::append_to_line(db, file, &line, &format!("  # noqa: {code}")));
    }
}
