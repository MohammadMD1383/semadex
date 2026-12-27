//! The documents open in tsrs. The core opens the files it asks about; the engine keeps further
//! ones open so that their projects stay loaded. Both can want the same file, so versions are
//! counted here and tsrs sees one consistent history. Flow files are translated into TypeScript
//! before being sent to tsrs while keeping their original text for mapping back.

use crate::{flow, text};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

struct Doc {
    version: i64,
    orig_text: String,
    ts_text: String,
    ts_uri: String,
    is_flow: bool,
    /// Kept open by the engine, whatever the core does.
    kept: bool,
    /// Open in the core, which then says what the text is.
    core: bool,
}

#[derive(Default)]
pub struct Docs(HashMap<String, Doc>);

fn language(p: &Path, is_flow: bool) -> &'static str {
    if is_flow {
        return if flow::is_flow_decl_path(p) { "typescript" } else { "typescriptreact" };
    }
    match p.extension().and_then(|e| e.to_str()) {
        Some("tsx") => "typescriptreact",
        Some("jsx") => "javascriptreact",
        Some("js" | "mjs" | "cjs") => "javascript",
        _ => "typescript",
    }
}

fn change(d: &Doc) -> Value {
    json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
        "textDocument": {"uri": d.ts_uri, "version": d.version}, "contentChanges": [{"text": d.ts_text}]}})
}

fn close(ts_uri: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "textDocument/didClose", "params": {"textDocument": {"uri": ts_uri}}})
}

fn open(ts_uri: &str, file: &Path, is_flow: bool, version: i64, ts_text: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
        "textDocument": {"uri": ts_uri, "languageId": language(file, is_flow), "version": version, "text": ts_text}}})
}

fn prepare(uri: &str, orig_path: Option<&Path>, orig_text: &str) -> (String, String, bool) {
    if let Some(path) = orig_path {
        let orig = flow::ts_to_orig_path(path);
        if let Some(entry) = flow::translate_file(&orig, orig_text, &flow::root()) {
            let ts_uri = if flow::is_flow_decl_path(&orig) { flow::to_ts_uri(uri) } else { uri.to_owned() };
            return (ts_uri, entry.ts_text.clone(), true);
        }
    }
    (uri.to_owned(), orig_text.to_owned(), false)
}

impl Docs {
    fn key(&self, uri: &str) -> Option<String> {
        if self.0.contains_key(uri) {
            return Some(uri.to_owned());
        }
        let ts = flow::to_ts_uri(uri);
        if ts != uri && self.0.contains_key(&ts) {
            return Some(ts);
        }
        let orig = flow::to_orig_uri(uri);
        if orig != uri && self.0.contains_key(&orig) {
            return Some(orig);
        }
        None
    }

    /// The text tsrs sees (translated TypeScript for Flow files).
    pub fn text(&self, uri: &str) -> Option<&str> {
        let k = self.key(uri)?;
        self.0.get(&k).map(|d| d.ts_text.as_str())
    }

    /// The original source text as opened by the core or read from disk.
    pub fn orig_text(&self, uri: &str) -> Option<&str> {
        let k = self.key(uri)?;
        self.0.get(&k).map(|d| d.orig_text.as_str())
    }

    /// What tsrs should hear for a document notification of the core.
    pub fn translate(&mut self, m: Value) -> Vec<Value> {
        let td = &m["params"]["textDocument"];
        let Some(orig_uri) = td["uri"].as_str().map(str::to_owned) else { return Vec::new() };
        let Some(method) = m["method"].as_str() else { return Vec::new() };
        let orig_path = text::path_of(&orig_uri).map(|p| flow::ts_to_orig_path(&p));
        match method {
            "textDocument/didOpen" => {
                let Some(orig_text) = td["text"].as_str().map(str::to_owned) else { return Vec::new() };
                let (ts_uri, ts_text, is_flow) = prepare(&orig_uri, orig_path.as_deref(), &orig_text);
                if let Some(d) = self.0.get_mut(&ts_uri) {
                    d.core = true;
                    if d.ts_text == ts_text && d.is_flow == is_flow {
                        d.orig_text = orig_text;
                        return Vec::new();
                    }
                    let flipped = d.is_flow != is_flow;
                    (d.orig_text, d.ts_text, d.is_flow, d.version) = (orig_text, ts_text, is_flow, d.version + 1);
                    if flipped && let Some(ref p) = orig_path {
                        return vec![close(&d.ts_uri), open(&d.ts_uri, p, d.is_flow, d.version, &d.ts_text)];
                    }
                    return vec![change(d)];
                }
                let version = td["version"].as_i64().unwrap_or(1);
                let msg = if is_flow || ts_uri != orig_uri {
                    let p = orig_path.as_deref().unwrap_or(Path::new(&orig_uri));
                    open(&ts_uri, p, is_flow, version, &ts_text)
                } else {
                    m
                };
                self.0.insert(ts_uri.clone(), Doc { version, orig_text, ts_text, ts_uri, is_flow, kept: false, core: true });
                vec![msg]
            }
            "textDocument/didChange" => {
                let Some(orig_text) = m["params"]["contentChanges"].as_array().and_then(|a| a.last()).and_then(|c| c["text"].as_str()).map(str::to_owned) else {
                    return Vec::new();
                };
                let (ts_uri, ts_text, is_flow) = prepare(&orig_uri, orig_path.as_deref(), &orig_text);
                let Some(k) = self.key(&orig_uri).or_else(|| self.key(&ts_uri)) else { return Vec::new() };
                let Some(d) = self.0.get_mut(&k) else { return Vec::new() };
                let flipped = d.is_flow != is_flow;
                (d.orig_text, d.ts_text, d.is_flow, d.version) = (orig_text, ts_text, is_flow, d.version + 1);
                if flipped && let Some(ref p) = orig_path {
                    return vec![close(&d.ts_uri), open(&d.ts_uri, p, d.is_flow, d.version, &d.ts_text)];
                }
                vec![change(d)]
            }
            _ => {
                let Some(k) = self.key(&orig_uri) else { return Vec::new() };
                let Some(d) = self.0.get_mut(&k) else { return Vec::new() };
                d.core = false;
                if d.kept {
                    return Vec::new();
                }
                let ts_uri = d.ts_uri.clone();
                self.0.remove(&k);
                vec![close(&ts_uri)]
            }
        }
    }

    /// Opens a file until `release`. Returns what to tell tsrs, `None` if nothing.
    pub fn keep_open(&mut self, uri: &str, file: &Path) -> Option<Value> {
        let orig_path = flow::ts_to_orig_path(file);
        let ts_uri = flow::to_ts_uri(uri);
        if let Some(d) = self.0.get_mut(&ts_uri) {
            d.kept = true;
            return None;
        }
        let orig_text = std::fs::read_to_string(&orig_path).ok()?;
        let (ts_uri, ts_text, is_flow) = prepare(uri, Some(&orig_path), &orig_text);
        if let Some(d) = self.0.get_mut(&ts_uri) {
            d.kept = true;
            return None;
        }
        let msg = open(&ts_uri, &orig_path, is_flow, 1, &ts_text);
        self.0.insert(ts_uri.clone(), Doc { version: 1, orig_text, ts_text, ts_uri, is_flow, kept: true, core: false });
        Some(msg)
    }

    /// Closes a file that the engine kept open, unless the core has it open too.
    pub fn release(&mut self, uri: &str) -> Option<Value> {
        let k = self.key(uri)?;
        let d = self.0.get_mut(&k)?;
        d.kept = false;
        if d.core {
            return None;
        }
        let ts_uri = d.ts_uri.clone();
        self.0.remove(&k);
        Some(close(&ts_uri))
    }

    /// Brings kept files up to date with the disk after `didChangeWatchedFiles`.
    pub fn refresh(&mut self, changes: &[Value]) -> Vec<Value> {
        let mut out = Vec::new();
        for uri in changes.iter().filter_map(|c| c["uri"].as_str()) {
            let Some(k) = self.key(uri) else { continue };
            let Some(d) = self.0.get_mut(&k).filter(|d| !d.core) else { continue };
            let orig_path = text::path_of(&d.ts_uri).map(|p| flow::ts_to_orig_path(&p));
            match orig_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
                Some(t) if t == d.orig_text => {}
                Some(t) => {
                    let (_, ts_text, is_flow) = prepare(&d.ts_uri, orig_path.as_deref(), &t);
                    let flipped = d.is_flow != is_flow;
                    (d.orig_text, d.ts_text, d.is_flow, d.version) = (t, ts_text, is_flow, d.version + 1);
                    if flipped && let Some(ref p) = orig_path {
                        out.push(close(&d.ts_uri));
                        out.push(open(&d.ts_uri, p, d.is_flow, d.version, &d.ts_text));
                    } else {
                        out.push(change(d));
                    }
                }
                None => {
                    let ts_uri = d.ts_uri.clone();
                    self.0.remove(&k);
                    out.push(close(&ts_uri));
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
        assert!(d.translate(note("didOpen", 1, "one")).is_empty(), "already open with this text");
        let c = d.translate(note("didChange", 2, "two")).remove(0);
        assert_eq!((c["params"]["textDocument"]["version"].as_i64(), d.text("file:///x.ts")), (Some(2), Some("two")));
        assert!(d.translate(note("didClose", 0, "")).is_empty(), "the engine still needs it");
        let c = d.translate(note("didOpen", 1, "three")).remove(0);
        assert_eq!((c["method"].as_str(), c["params"]["textDocument"]["version"].as_i64()), (Some("textDocument/didChange"), Some(3)));
    }
}
