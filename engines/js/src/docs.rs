//! The documents open in tsrs. The core opens the files it asks about; the engine keeps further
//! ones open so that their projects stay loaded. Both can want the same file, so versions are
//! counted here and tsrs sees one consistent history.

use crate::text;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

struct Doc {
    version: i64,
    text: String,
    /// Kept open by the engine, whatever the core does.
    kept: bool,
    /// Open in the core, which then says what the text is.
    core: bool,
}

#[derive(Default)]
pub struct Docs(HashMap<String, Doc>);

fn language(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()) {
        Some("tsx") => "typescriptreact",
        Some("jsx") => "javascriptreact",
        Some("js" | "mjs" | "cjs") => "javascript",
        _ => "typescript",
    }
}

fn change(uri: &str, d: &Doc) -> Value {
    json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
        "textDocument": {"uri": uri, "version": d.version}, "contentChanges": [{"text": d.text}]}})
}

impl Docs {
    pub fn text(&self, uri: &str) -> Option<&str> {
        self.0.get(uri).map(|d| d.text.as_str())
    }

    /// What tsrs should hear for a document notification of the core.
    pub fn translate(&mut self, m: Value) -> Option<Value> {
        let td = &m["params"]["textDocument"];
        let uri = td["uri"].as_str()?.to_owned();
        match m["method"].as_str()? {
            "textDocument/didOpen" => {
                let text = td["text"].as_str()?.to_owned();
                if let Some(d) = self.0.get_mut(&uri) {
                    d.core = true;
                    return (d.text != text).then(|| {
                        (d.text, d.version) = (text, d.version + 1);
                        change(&uri, d)
                    });
                }
                self.0.insert(uri, Doc { version: td["version"].as_i64().unwrap_or(1), text, kept: false, core: true });
                Some(m)
            }
            "textDocument/didChange" => {
                let text = m["params"]["contentChanges"].as_array()?.last()?["text"].as_str()?.to_owned();
                let d = self.0.get_mut(&uri)?;
                (d.text, d.version) = (text, d.version + 1);
                Some(change(&uri, d))
            }
            _ => {
                let d = self.0.get_mut(&uri)?;
                d.core = false;
                if d.kept {
                    return None;
                }
                self.0.remove(&uri);
                Some(m)
            }
        }
    }

    /// Opens a file until `release`. Returns what to tell tsrs, `None` if nothing.
    pub fn keep_open(&mut self, uri: &str, file: &Path) -> Option<Value> {
        if let Some(d) = self.0.get_mut(uri) {
            d.kept = true;
            return None;
        }
        let text = std::fs::read_to_string(file).ok()?;
        let open = json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": uri, "languageId": language(file), "version": 1, "text": text}}});
        self.0.insert(uri.to_owned(), Doc { version: 1, text, kept: true, core: false });
        Some(open)
    }

    /// Closes a file that the engine kept open, unless the core has it open too.
    pub fn release(&mut self, uri: &str) -> Option<Value> {
        let d = self.0.get_mut(uri)?;
        d.kept = false;
        if d.core {
            return None;
        }
        self.0.remove(uri);
        Some(json!({"jsonrpc": "2.0", "method": "textDocument/didClose", "params": {"textDocument": {"uri": uri}}}))
    }

    /// Brings kept files up to date with the disk after `didChangeWatchedFiles`.
    pub fn refresh(&mut self, changes: &[Value]) -> Vec<Value> {
        let mut out = Vec::new();
        for uri in changes.iter().filter_map(|c| c["uri"].as_str()) {
            let Some(d) = self.0.get_mut(uri).filter(|d| !d.core) else { continue };
            match text::path_of(uri).and_then(|p| std::fs::read_to_string(p).ok()) {
                Some(t) if t == d.text => {}
                Some(t) => {
                    (d.text, d.version) = (t, d.version + 1);
                    out.push(change(uri, d));
                }
                None => {
                    self.0.remove(uri);
                    out.push(json!({"jsonrpc": "2.0", "method": "textDocument/didClose", "params": {"textDocument": {"uri": uri}}}));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(method: &str, version: i64, text: &str) -> Value {
        json!({"method": format!("textDocument/{method}"), "params": {
            "textDocument": {"uri": "file:///x.ts", "version": version, "text": text}, "contentChanges": [{"text": text}]}})
    }

    #[test]
    fn a_file_wanted_twice_is_opened_once_and_versions_only_grow() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.ts");
        std::fs::write(&file, "one").unwrap();
        let mut d = Docs::default();
        assert_eq!(d.keep_open("file:///x.ts", &file).unwrap()["method"], "textDocument/didOpen");
        assert!(d.translate(note("didOpen", 1, "one")).is_none(), "already open with this text");
        let c = d.translate(note("didChange", 2, "two")).unwrap();
        assert_eq!((c["params"]["textDocument"]["version"].as_i64(), d.text("file:///x.ts")), (Some(2), Some("two")));
        assert!(d.translate(note("didClose", 0, "")).is_none(), "the engine still needs it");
        let c = d.translate(note("didOpen", 1, "three")).unwrap();
        assert_eq!((c["method"].as_str(), c["params"]["textDocument"]["version"].as_i64()), (Some("textDocument/didChange"), Some(3)));
    }
}
