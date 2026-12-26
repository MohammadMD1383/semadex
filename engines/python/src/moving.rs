//! What has to change in the code when files or folders get another name.

use crate::text;
use ruff_text_size::Ranged;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use ty_ide::FileRename;
use ty_project::ProjectDatabase;

/// `workspace/willRenameFiles`: every import and every use of the module.
pub fn files(projects: &[ProjectDatabase], params: &Value) -> Result<Value, String> {
    let mut renames = Vec::new();
    for f in params["files"].as_array().into_iter().flatten() {
        let path = |k: &str| f[k].as_str().and_then(text::path_of).ok_or_else(|| format!("{} is not a path", f[k]));
        let (old_path, new_path) = (path("oldUri")?, path("newUri")?);
        let is_python = |p: &ruff_db::system::SystemPath| matches!(p.extension(), Some("py" | "pyi"));
        let is_folder = old_path.as_std_path().is_dir();
        if !is_folder && !is_python(&old_path) {
            continue;
        }
        if old_path.parent() != new_path.parent() {
            return Err(format!("{old_path}: a module can only get a new name in its folder so far, not move to another folder"));
        }
        if !is_folder && (old_path.file_stem() == Some("__init__") || old_path.extension() != new_path.extension()) {
            return Err(format!("{old_path}: a module can't become a package, or the other way round, so far"));
        }
        renames.push(FileRename { old_path, new_path });
    }
    // Two projects can say the same about a file.
    let mut changes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for db in projects {
        for e in salsa::attach(db, || ty_ide::will_rename_files(db, &renames)) {
            let at = e.file_range();
            let Some(path) = text::disk_path(db, at.file()) else { continue };
            let edit = json!({"range": text::range(db, at.file(), at.range()), "newText": e.value});
            changes.entry(text::uri_of(path)).or_default().insert(edit.to_string());
        }
    }
    let edits = |all: BTreeSet<String>| all.iter().filter_map(|e| serde_json::from_str::<Value>(e).ok()).collect::<Value>();
    let changes: Map<String, Value> = changes.into_iter().map(|(uri, all)| (uri, edits(all))).collect();
    Ok(if changes.is_empty() { Value::Null } else { json!({"changes": changes}) })
}
