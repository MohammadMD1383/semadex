//! Flow type support: `.flowconfig` discovery, Flow-to-TypeScript translation with exact
//! bidirectional position mapping, `.js.flow` declaration exposure, Flow suppression comments,
//! and `flow check --json` verification.

pub mod config;
pub mod translate;

use crate::text;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::SystemTime;
use translate::{Mode, SpanMap};
use tsrs_vfs::{Entries, FS, FileInfo};

/// Leading Flow pragma found in a file's initial comment header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowPragma {
    None,
    Flow,
    Weak,
    NoFlow,
}

/// How a file participates in Flow translation and checking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowKind {
    None,
    /// Flow-typed file that should be translated and type-checked.
    Checked,
    /// `@flow weak`: translated and checked leniently.
    Weak,
    /// `@noflow`, `[untyped]`, or unmarked Flow-syntax file in a Flow project: translated for
    /// parsing/navigation, without Flow type errors.
    NoFlow,
    /// Matched by `.flowconfig` `[ignore]`: skipped in diagnostics.
    Ignored,
}

/// Cached translation state for one Flow file.
#[derive(Debug, Clone)]
pub struct Entry {
    pub orig_path: PathBuf,
    pub orig_text: String,
    pub ts_text: String,
    pub map: SpanMap,
    pub kind: FlowKind,
}

static ROOT: LazyLock<RwLock<PathBuf>> = LazyLock::new(|| RwLock::new(PathBuf::from("/")));
/// Translated entries keyed by `ts_path` (the path `tsrs` knows).
static BY_TS: LazyLock<RwLock<HashMap<PathBuf, Arc<Entry>>>> = LazyLock::new(RwLock::default);
/// Virtual `.d.ts` path -> real `.js.flow` / `.flow` path.
static VIRTUAL_TO_ORIG: LazyLock<RwLock<HashMap<PathBuf, PathBuf>>> = LazyLock::new(RwLock::default);
/// Real `.js.flow` / `.flow` path -> virtual `.d.ts` path.
static ORIG_TO_VIRTUAL: LazyLock<RwLock<HashMap<PathBuf, PathBuf>>> = LazyLock::new(RwLock::default);

pub const VIRTUAL_LIB_NAME: &str = ".semadex.flow.d.ts";

pub fn set_root(root: &Path) {
    if let Ok(mut r) = ROOT.write() {
        *r = root.to_owned();
    }
}

pub fn root() -> PathBuf {
    ROOT.read().map_or_else(|_| PathBuf::from("/"), |r| r.clone())
}

pub fn clear_caches() {
    config::clear_cache();
    if let Ok(mut c) = BY_TS.write() {
        c.clear();
    }
    if let Ok(mut c) = VIRTUAL_TO_ORIG.write() {
        c.clear();
    }
    if let Ok(mut c) = ORIG_TO_VIRTUAL.write() {
        c.clear();
    }
}

pub fn forget_path(path: &Path) {
    if path.ends_with(".flowconfig") {
        clear_caches();
        return;
    }
    let ts_path = orig_to_ts_path(path);
    if let Ok(mut c) = BY_TS.write() {
        c.remove(&ts_path);
        c.remove(path);
    }
}

/// Whether `text` was produced by our Flow-to-TypeScript translator.
pub fn is_translated(text: &str) -> bool {
    text.ends_with(translate::MARKER)
}

/// Whether a path is a `.js.flow` or `.flow` Flow declaration file.
pub fn is_flow_decl_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("flow")
}

/// Whether a path has a JavaScript extension that may contain Flow types.
pub fn is_js_path(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("js" | "jsx" | "mjs" | "cjs"))
}

/// Whether `path` is our synthetic Flow globals `.d.ts` file.
pub fn is_virtual_lib(path: &str) -> bool {
    path.ends_with(VIRTUAL_LIB_NAME)
}

/// Reads the Flow pragma (`@flow`, `@flow strict`, `@flow weak`, `@noflow`) from leading comments.
pub fn pragma(text: &str) -> FlowPragma {
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();
    if rest.starts_with("#!") {
        rest = rest.split_once('\n').map_or("", |r| r.1).trim_start();
    }
    loop {
        let (comment, after) = if rest.starts_with("//") {
            rest.split_once('\n').unwrap_or((rest, ""))
        } else if rest.starts_with("/*") {
            rest.split_once("*/").unwrap_or((rest, ""))
        } else {
            return FlowPragma::None;
        };
        if let Some(p) = pragma_in_comment(comment) {
            return p;
        }
        rest = after.trim_start();
    }
}

fn pragma_in_comment(comment: &str) -> Option<FlowPragma> {
    if has_tag(comment, "@noflow").is_some() {
        return Some(FlowPragma::NoFlow);
    }
    if let Some(after) = has_tag(comment, "@flow") {
        let mode = after.trim_start().split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_').next().unwrap_or("");
        return Some(if mode == "weak" { FlowPragma::Weak } else { FlowPragma::Flow });
    }
    None
}

fn has_tag<'a>(comment: &'a str, tag: &str) -> Option<&'a str> {
    comment.split(tag).skip(1).find(|rest| rest.is_empty() || rest.starts_with(|c: char| !c.is_alphanumeric() && c != '_' && c != '-'))
}

/// Whether the project rooted at `root` uses Flow.
pub fn has_flow_project(root: &Path) -> bool {
    root.join(".flowconfig").is_file()
        || std::fs::read_to_string(root.join("package.json")).is_ok_and(|t| t.contains("\"flow-bin\"") || t.contains("\"hermes-parser\""))
}

/// Whether `text` contains Flow-only syntax even without a leading `@flow` comment.
pub fn has_flow_syntax(text: &str) -> bool {
    text.contains("{|")
        || text.contains("/*::")
        || text.contains("opaque type ")
        || text.contains("import typeof ")
        || text.contains("declare export ")
        || text.contains("declare module.exports")
        || text.contains("%checks")
        || text.contains("$ReadOnly<")
        || text.contains("$Exact<")
        || text.contains("$Shape<")
        || text.contains("$FlowFixMe")
}

/// Classifies a file at `path` with original source `text`.
pub fn classify(path: &Path, text: &str, root: &Path) -> FlowKind {
    if is_flow_decl_path(path) {
        return FlowKind::Checked;
    }
    if !is_js_path(path) {
        return FlowKind::None;
    }
    let cfg = config::for_path(path, root);
    if let Some(c) = &cfg {
        if c.is_ignored(path) {
            return FlowKind::Ignored;
        }
        // Libdefs under `[libs]` are Flow declaration files!
        if c.libs.iter().any(|l| path == l || path.starts_with(l)) {
            return FlowKind::Checked;
        }
        if c.is_untyped(path) {
            return if pragma(text) != FlowPragma::None || has_flow_syntax(text) { FlowKind::NoFlow } else { FlowKind::None };
        }
    }
    match pragma(text) {
        FlowPragma::Flow => FlowKind::Checked,
        FlowPragma::Weak => FlowKind::Weak,
        FlowPragma::NoFlow => FlowKind::NoFlow,
        FlowPragma::None => {
            if cfg.as_ref().is_some_and(|c| c.all) {
                FlowKind::Checked
            } else if (cfg.is_some() || has_flow_project(root)) && has_flow_syntax(text) {
                FlowKind::NoFlow
            } else {
                FlowKind::None
            }
        }
    }
}

/// Maps a real `.js.flow` or `.flow` path to its virtual `.d.ts` path when no real `.d.ts` exists.
pub fn orig_to_ts_path(path: &Path) -> PathBuf {
    if let Ok(m) = ORIG_TO_VIRTUAL.read()
        && let Some(v) = m.get(path)
    {
        return v.clone();
    }
    if let Some(virt) = virtual_dts_for(path) {
        return virt;
    }
    path.to_owned()
}

/// Maps a virtual `.d.ts` path back to its real `.js.flow` / `.flow` path, if virtual.
pub fn ts_to_orig_path(path: &Path) -> PathBuf {
    if let Ok(m) = VIRTUAL_TO_ORIG.read()
        && let Some(o) = m.get(path)
    {
        return o.clone();
    }
    if let Some(orig) = flow_backing_for_dts(path) {
        return orig;
    }
    path.to_owned()
}

fn virtual_dts_for(path: &Path) -> Option<PathBuf> {
    let s = path.to_str()?;
    let virt = if let Some(stem) = s.strip_suffix(".js.flow") {
        PathBuf::from(format!("{stem}.d.ts"))
    } else if let Some(stem) = s.strip_suffix(".jsx.flow") {
        PathBuf::from(format!("{stem}.d.ts"))
    } else if let Some(stem) = s.strip_suffix(".mjs.flow") {
        PathBuf::from(format!("{stem}.d.mts"))
    } else if let Some(stem) = s.strip_suffix(".cjs.flow") {
        PathBuf::from(format!("{stem}.d.cts"))
    } else {
        let stem = s.strip_suffix(".flow")?;
        PathBuf::from(format!("{stem}.d.ts"))
    };
    (!virt.exists()).then_some(virt)
}

fn flow_backing_for_dts(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return None;
    }
    let s = path.to_str()?;
    let candidates: Vec<PathBuf> = if let Some(stem) = s.strip_suffix(".d.ts") {
        vec![PathBuf::from(format!("{stem}.js.flow")), PathBuf::from(format!("{stem}.jsx.flow")), PathBuf::from(format!("{stem}.flow"))]
    } else if let Some(stem) = s.strip_suffix(".d.mts") {
        vec![PathBuf::from(format!("{stem}.mjs.flow"))]
    } else {
        let stem = s.strip_suffix(".d.cts")?;
        vec![PathBuf::from(format!("{stem}.cjs.flow"))]
    };
    candidates.into_iter().find(|c| c.is_file())
}

/// Translates `orig_text` for `orig_path` if it is a Flow file, caching the result and `SpanMap`.
pub fn translate_file(orig_path: &Path, orig_text: &str, root: &Path) -> Option<Arc<Entry>> {
    let kind = classify(orig_path, orig_text, root);
    if kind == FlowKind::None {
        let ts_path = orig_to_ts_path(orig_path);
        if let Ok(mut c) = BY_TS.write() {
            c.remove(&ts_path);
            c.remove(orig_path);
        }
        return None;
    }
    let ts_path = orig_to_ts_path(orig_path);
    if let Ok(c) = BY_TS.read()
        && let Some(hit) = c.get(&ts_path)
        && hit.orig_text == orig_text
        && hit.kind == kind
    {
        return Some(hit.clone());
    }
    // Always include needed Flow prelude definitions on demand so standalone Flow files,
    // mixed TS+Flow projects, and `.flowconfig` projects all resolve Flow globals reliably.
    let tr = translate::translate(orig_text, Mode::Engine { include_prelude: true });
    let entry = Arc::new(Entry {
        orig_path: orig_path.to_owned(),
        orig_text: orig_text.to_owned(),
        ts_text: tr.text,
        map: tr.map,
        kind,
    });
    if ts_path != orig_path {
        if let Ok(mut m) = VIRTUAL_TO_ORIG.write() {
            m.insert(ts_path.clone(), orig_path.to_owned());
        }
        if let Ok(mut m) = ORIG_TO_VIRTUAL.write() {
            m.insert(orig_path.to_owned(), ts_path.clone());
        }
    }
    if let Ok(mut c) = BY_TS.write() {
        c.insert(ts_path, entry.clone());
    }
    Some(entry)
}

/// Looks up the cached translation entry for a TS-side path (loading from disk if needed).
pub fn entry_for_ts_path(ts_path: &Path) -> Option<Arc<Entry>> {
    if let Ok(c) = BY_TS.read()
        && let Some(hit) = c.get(ts_path)
    {
        return Some(hit.clone());
    }
    let orig_path = ts_to_orig_path(ts_path);
    let orig_text = std::fs::read_to_string(&orig_path).ok()?;
    translate_file(&orig_path, &orig_text, &root())
}

/// Looks up the cached translation entry for an original-side path (loading from disk if needed).
pub fn entry_for_orig_path(orig_path: &Path) -> Option<Arc<Entry>> {
    let ts_path = orig_to_ts_path(orig_path);
    if let Ok(c) = BY_TS.read()
        && let Some(hit) = c.get(&ts_path)
    {
        return Some(hit.clone());
    }
    let orig_text = std::fs::read_to_string(orig_path).ok()?;
    translate_file(orig_path, &orig_text, &root())
}

pub fn entry_for_ts_uri(uri: &str) -> Option<Arc<Entry>> {
    entry_for_ts_path(&text::path_of(uri)?)
}

pub fn entry_for_orig_uri(uri: &str) -> Option<Arc<Entry>> {
    entry_for_orig_path(&text::path_of(uri)?)
}

/// Maps an original URI (`file:///.../a.js.flow`) to the URI `tsrs` knows (`file:///.../a.d.ts`).
pub fn to_ts_uri(uri: &str) -> String {
    let Some(p) = text::path_of(uri) else { return uri.to_owned() };
    let ts = orig_to_ts_path(&p);
    if ts == p { uri.to_owned() } else { text::uri(&ts) }
}

/// Maps a TS-side URI (`file:///.../a.d.ts`) back to the real URI (`file:///.../a.js.flow`).
pub fn to_orig_uri(uri: &str) -> String {
    let Some(p) = text::path_of(uri) else { return uri.to_owned() };
    let orig = ts_to_orig_path(&p);
    if orig == p { uri.to_owned() } else { text::uri(&orig) }
}

// ---------------------------------------------------------------------------
// Virtual File System Layer (`WithFlow`)
// ---------------------------------------------------------------------------

/// `tsrs_vfs::FS` wrapper that transparently serves Flow files translated into TypeScript,
/// exposes `.js.flow` files as virtual `.d.ts` declarations, and serves `.semadex.flow.d.ts`.
pub struct WithFlow(pub Arc<dyn FS>);

impl FS for WithFlow {
    crate::compat::forward_changes!();

    fn stat(&self, path: &str) -> Option<FileInfo> {
        self.0.stat(path).or_else(|| {
            let backing = flow_backing_for_dts(Path::new(path))?;
            self.0.stat(&backing.to_string_lossy())
        })
    }

    fn realpath(&self, path: &str) -> String {
        self.0.realpath(path)
    }

    fn file_exists(&self, path: &str) -> bool {
        is_virtual_lib(path) || self.0.file_exists(path) || flow_backing_for_dts(Path::new(path)).is_some()
    }

    fn directory_exists(&self, path: &str) -> bool {
        self.0.directory_exists(path)
    }

    fn read_file(&self, path: &str) -> Option<String> {
        if is_virtual_lib(path) {
            return Some(translate::flow_lib_dts());
        }
        let p = Path::new(path);
        if let Some(orig) = self.0.read_file(path) {
            if (is_js_path(p) || is_flow_decl_path(p))
                && let Some(entry) = translate_file(p, &orig, &root())
            {
                return Some(entry.ts_text.clone());
            }
            return Some(orig);
        }
        // Virtual `.d.ts` backed by `.js.flow` or `.flow`
        let backing = flow_backing_for_dts(p)?;
        let orig = self.0.read_file(&backing.to_string_lossy())?;
        let entry = translate_file(&backing, &orig, &root())?;
        Some(entry.ts_text.clone())
    }

    fn get_accessible_entries(&self, path: &str) -> Entries {
        let mut entries = self.0.get_accessible_entries(path);
        let dir = Path::new(path);
        let mut extra = Vec::new();
        for f in &entries.files {
            let full = dir.join(f);
            if is_flow_decl_path(&full)
                && let Some(virt) = virtual_dts_for(&full)
                && let Some(name) = virt.file_name().and_then(|n| n.to_str())
                && !entries.files.iter().any(|existing| existing == name)
            {
                extra.push(name.to_owned());
            }
        }
        if !extra.is_empty() {
            entries.files.extend(extra);
            entries.files.sort();
        }
        entries
    }
}

// ---------------------------------------------------------------------------
// LSP Position, Range, and Message Remapping
// ---------------------------------------------------------------------------

fn pos_to_ts(entry: &Entry, pos: &Value) -> Value {
    let orig_off = text::offset(&entry.orig_text, pos);
    let ts_off = entry.map.orig_to_ts(orig_off);
    text::position(&entry.ts_text, ts_off)
}

fn pos_to_orig_start(entry: &Entry, pos: &Value) -> Value {
    let ts_off = text::offset(&entry.ts_text, pos);
    let orig_off = entry.map.ts_to_orig_start(ts_off);
    text::position(&entry.orig_text, orig_off)
}

fn range_to_ts(entry: &Entry, range: &Value) -> Value {
    let s = entry.map.orig_to_ts(text::offset(&entry.orig_text, &range["start"]));
    let e = entry.map.orig_to_ts(text::offset(&entry.orig_text, &range["end"]));
    text::range(&entry.ts_text, s, e.max(s))
}

fn range_to_orig(entry: &Entry, range: &Value) -> Value {
    let ts_s = text::offset(&entry.ts_text, &range["start"]);
    let ts_e = text::offset(&entry.ts_text, &range["end"]);
    let orig_s = entry.map.ts_to_orig_start(ts_s);
    let orig_e = entry.map.ts_to_orig_end(ts_e).max(orig_s);
    text::range(&entry.orig_text, orig_s, orig_e)
}

/// Maps incoming LSP request params from original Flow coordinates/URIs to TS coordinates/URIs.
/// Returns the original request URI (if any) for use when mapping the response back.
pub fn map_request_to_ts(method: &str, params: &mut Value) -> Option<String> {
    if matches!(method, "workspace/willRenameFiles" | "textDocument/formatting" | "semadex/task" | "initialize" | "initialized") {
        return None;
    }
    if method == "workspace/diagnostic" {
        if let Some(files) = params["files"].as_array_mut() {
            for f in files.iter_mut() {
                if let Some(u) = f.as_str() {
                    let mapped = to_ts_uri(u);
                    if mapped != u {
                        *f = json!(mapped);
                    }
                }
            }
        }
        return None;
    }
    // Call / type hierarchy continuation requests carry `params.item`
    if let Some(item) = params.get_mut("item").filter(|v| v.is_object()) {
        let orig_uri = item["uri"].as_str().map(str::to_owned);
        if let Some(ref u) = orig_uri
            && let Some(entry) = entry_for_orig_uri(u)
        {
            if item.get("range").is_some() {
                item["range"] = range_to_ts(&entry, &item["range"]);
            }
            if item.get("selectionRange").is_some() {
                item["selectionRange"] = range_to_ts(&entry, &item["selectionRange"]);
            }
            let ts_uri = to_ts_uri(u);
            if ts_uri != *u {
                item["uri"] = json!(ts_uri);
            }
        }
        return orig_uri;
    }
    // Standard `textDocument` requests
    let orig_uri = params["textDocument"]["uri"].as_str().map(str::to_owned);
    if let Some(ref u) = orig_uri
        && let Some(entry) = entry_for_orig_uri(u)
    {
        if params.get("position").is_some() {
            params["position"] = pos_to_ts(&entry, &params["position"]);
        }
        if params.get("range").is_some() {
            params["range"] = range_to_ts(&entry, &params["range"]);
        }
        let ts_uri = to_ts_uri(u);
        if ts_uri != *u {
            params["textDocument"]["uri"] = json!(ts_uri);
        }
    }
    orig_uri
}

/// Maps outgoing LSP response values from TS coordinates/URIs back to original Flow coordinates/URIs.
pub fn map_response_to_orig(method: &str, result: &mut Value, req_orig_uri: Option<&str>) {
    if result.is_null() {
        return;
    }
    match method {
        "textDocument/diagnostic" => {
            if let Some(u) = req_orig_uri
                && let Some(entry) = entry_for_orig_uri(u)
                && let Some(items) = result["items"].as_array_mut()
            {
                map_diagnostics(&entry, items);
            }
            if let Some(rel) = result.get_mut("relatedDocuments").and_then(Value::as_object_mut) {
                map_related_docs(rel);
            }
        }
        "workspace/diagnostic" => {
            if let Some(docs) = result["items"].as_array_mut() {
                docs.retain_mut(|doc| {
                    let Some(ts_uri) = doc["uri"].as_str().map(str::to_owned) else { return true };
                    if is_virtual_lib(&ts_uri) {
                        return false;
                    }
                    if let Some(entry) = entry_for_ts_uri(&ts_uri) {
                        if let Some(items) = doc["items"].as_array_mut() {
                            map_diagnostics(&entry, items);
                        }
                        let orig = to_orig_uri(&ts_uri);
                        if orig != ts_uri {
                            doc["uri"] = json!(orig);
                        }
                    }
                    true
                });
            }
            if let Some(rel) = result.get_mut("relatedDocuments").and_then(Value::as_object_mut) {
                map_related_docs(rel);
            }
        }
        "textDocument/definition" | "textDocument/references" | "textDocument/implementation" => {
            map_locations(result, req_orig_uri);
        }
        "textDocument/documentSymbol" => {
            let entry = req_orig_uri.and_then(entry_for_orig_uri);
            map_doc_symbols(result, entry.as_deref());
        }
        "workspace/symbol" => {
            if let Some(arr) = result.as_array_mut() {
                arr.retain_mut(|sym| {
                    if let Some(name) = sym["name"].as_str()
                        && (name.starts_with("__flow_") || name == "__key")
                    {
                        return false;
                    }
                    let Some(ts_uri) = sym["location"]["uri"].as_str().map(str::to_owned) else { return true };
                    if is_virtual_lib(&ts_uri) {
                        return false;
                    }
                    if let Some(entry) = entry_for_ts_uri(&ts_uri) {
                        if sym["location"].get("range").is_some() {
                            let ts_s = text::offset(&entry.ts_text, &sym["location"]["range"]["start"]);
                            if entry.map.is_after_code(ts_s) {
                                return false;
                            }
                            sym["location"]["range"] = range_to_orig(&entry, &sym["location"]["range"]);
                        }
                        let orig = to_orig_uri(&ts_uri);
                        if orig != ts_uri {
                            sym["location"]["uri"] = json!(orig);
                        }
                    }
                    true
                });
            }
        }
        "textDocument/hover" => {
            if let Some(u) = req_orig_uri
                && let Some(entry) = entry_for_orig_uri(u)
                && result.get("range").is_some_and(Value::is_object)
            {
                result["range"] = range_to_orig(&entry, &result["range"]);
            }
        }
        "textDocument/rename" => {
            map_workspace_edit(result, false);
        }
        "textDocument/codeAction" => {
            if let Some(arr) = result.as_array_mut() {
                arr.retain_mut(map_code_action);
            }
        }
        "codeAction/resolve" => {
            let _ = map_code_action(result);
        }
        "textDocument/prepareCallHierarchy" | "textDocument/prepareTypeHierarchy" | "typeHierarchy/supertypes" | "typeHierarchy/subtypes" => {
            if let Some(arr) = result.as_array_mut() {
                for item in arr {
                    map_hierarchy_item(item);
                }
            }
        }
        "callHierarchy/incomingCalls" => {
            if let Some(arr) = result.as_array_mut() {
                for call in arr {
                    let from_entry = call["from"]["uri"].as_str().and_then(entry_for_ts_uri);
                    map_hierarchy_item(&mut call["from"]);
                    if let Some(entry) = from_entry
                        && let Some(ranges) = call["fromRanges"].as_array_mut()
                    {
                        for r in ranges {
                            *r = range_to_orig(&entry, r);
                        }
                    }
                }
            }
        }
        "callHierarchy/outgoingCalls" => {
            let req_entry = req_orig_uri.and_then(entry_for_orig_uri);
            if let Some(arr) = result.as_array_mut() {
                for call in arr {
                    map_hierarchy_item(&mut call["to"]);
                    if let Some(ref entry) = req_entry
                        && let Some(ranges) = call["fromRanges"].as_array_mut()
                    {
                        for r in ranges {
                            *r = range_to_orig(entry, r);
                        }
                    }
                }
            }
        }
        "textDocument/completion" => {
            if let Some(u) = req_orig_uri
                && let Some(entry) = entry_for_orig_uri(u)
            {
                let items = if result.is_array() { result.as_array_mut() } else { result.get_mut("items").and_then(Value::as_array_mut) };
                if let Some(items) = items {
                    items.retain_mut(|item| {
                        if let Some(label) = item["label"].as_str()
                            && label.starts_with("__flow_")
                        {
                            return false;
                        }
                        if let Some(te) = item.get_mut("textEdit").filter(|v| v.is_object()) {
                            if te.get("range").is_some() {
                                te["range"] = range_to_orig(&entry, &te["range"]);
                            }
                            if te.get("insert").is_some() {
                                te["insert"] = range_to_orig(&entry, &te["insert"]);
                            }
                            if te.get("replace").is_some() {
                                te["replace"] = range_to_orig(&entry, &te["replace"]);
                            }
                        }
                        if let Some(edits) = item.get_mut("additionalTextEdits").and_then(Value::as_array_mut) {
                            for e in edits {
                                if e.get("range").is_some() {
                                    e["range"] = range_to_orig(&entry, &e["range"]);
                                }
                            }
                        }
                        true
                    });
                }
            }
        }
        _ => {}
    }
}

fn map_related_docs(rel: &mut serde_json::Map<String, Value>) {
    let keys: Vec<String> = rel.keys().cloned().collect();
    for ts_uri in keys {
        if is_virtual_lib(&ts_uri) {
            rel.remove(&ts_uri);
            continue;
        }
        if let Some(entry) = entry_for_ts_uri(&ts_uri)
            && let Some(mut doc) = rel.remove(&ts_uri)
        {
            if let Some(items) = doc["items"].as_array_mut() {
                map_diagnostics(&entry, items);
            }
            rel.insert(to_orig_uri(&ts_uri), doc);
        }
    }
}

fn map_locations(v: &mut Value, req_orig_uri: Option<&str>) {
    if let Some(arr) = v.as_array_mut() {
        arr.retain_mut(|loc| map_one_location(loc, req_orig_uri));
    } else if v.is_object() && !map_one_location(v, req_orig_uri) {
        *v = Value::Null;
    }
}

fn map_one_location(loc: &mut Value, req_orig_uri: Option<&str>) -> bool {
    // LocationLink (`targetUri`, `targetRange`, `targetSelectionRange`, `originSelectionRange`)
    if let Some(ts_uri) = loc["targetUri"].as_str().map(str::to_owned) {
        if is_virtual_lib(&ts_uri) {
            return false;
        }
        if let Some(entry) = entry_for_ts_uri(&ts_uri) {
            if loc.get("targetRange").is_some() {
                let s = text::offset(&entry.ts_text, &loc["targetRange"]["start"]);
                if entry.map.is_after_code(s) {
                    return false;
                }
                loc["targetRange"] = range_to_orig(&entry, &loc["targetRange"]);
            }
            if loc.get("targetSelectionRange").is_some() {
                loc["targetSelectionRange"] = range_to_orig(&entry, &loc["targetSelectionRange"]);
            }
            let orig = to_orig_uri(&ts_uri);
            if orig != ts_uri {
                loc["targetUri"] = json!(orig);
            }
        }
        if let Some(u) = req_orig_uri
            && let Some(entry) = entry_for_orig_uri(u)
            && loc.get("originSelectionRange").is_some_and(Value::is_object)
        {
            loc["originSelectionRange"] = range_to_orig(&entry, &loc["originSelectionRange"]);
        }
        return true;
    }
    // Standard Location (`uri`, `range`)
    if let Some(ts_uri) = loc["uri"].as_str().map(str::to_owned) {
        if is_virtual_lib(&ts_uri) {
            return false;
        }
        if let Some(entry) = entry_for_ts_uri(&ts_uri) {
            if loc.get("range").is_some() {
                let s = text::offset(&entry.ts_text, &loc["range"]["start"]);
                if entry.map.is_after_code(s) {
                    return false;
                }
                loc["range"] = range_to_orig(&entry, &loc["range"]);
            }
            let orig = to_orig_uri(&ts_uri);
            if orig != ts_uri {
                loc["uri"] = json!(orig);
            }
        }
    }
    true
}

fn map_doc_symbols(v: &mut Value, entry: Option<&Entry>) {
    let Some(arr) = v.as_array_mut() else { return };
    arr.retain_mut(|sym| {
        if let Some(name) = sym["name"].as_str()
            && (name.starts_with("__flow_") || name == "__key")
        {
            return false;
        }
        if let Some(entry) = entry {
            if sym.get("range").is_some() {
                let s = text::offset(&entry.ts_text, &sym["range"]["start"]);
                if entry.map.is_after_code(s) {
                    return false;
                }
                sym["range"] = range_to_orig(entry, &sym["range"]);
            }
            if sym.get("selectionRange").is_some() {
                sym["selectionRange"] = range_to_orig(entry, &sym["selectionRange"]);
            }
            if sym["location"].is_object() && sym["location"].get("range").is_some() {
                let s = text::offset(&entry.ts_text, &sym["location"]["range"]["start"]);
                if entry.map.is_after_code(s) {
                    return false;
                }
                sym["location"]["range"] = range_to_orig(entry, &sym["location"]["range"]);
                if let Some(u) = sym["location"]["uri"].as_str().map(str::to_owned) {
                    let orig = to_orig_uri(&u);
                    if orig != u {
                        sym["location"]["uri"] = json!(orig);
                    }
                }
            }
        }
        if sym.get("children").is_some() {
            map_doc_symbols(&mut sym["children"], entry);
        }
        true
    });
}

fn map_hierarchy_item(item: &mut Value) {
    let Some(ts_uri) = item["uri"].as_str().map(str::to_owned) else { return };
    if let Some(entry) = entry_for_ts_uri(&ts_uri) {
        if item.get("range").is_some() {
            item["range"] = range_to_orig(&entry, &item["range"]);
        }
        if item.get("selectionRange").is_some() {
            item["selectionRange"] = range_to_orig(&entry, &item["selectionRange"]);
        }
        let orig = to_orig_uri(&ts_uri);
        if orig != ts_uri {
            item["uri"] = json!(orig);
        }
    }
}

/// Maps a `WorkspaceEdit` from TS coordinates back to original Flow coordinates/URIs.
pub fn map_workspace_edit_to_orig(edit: &mut Value) {
    let _ = map_workspace_edit(edit, false);
}

/// Maps a `WorkspaceEdit` back to original Flow coordinates/URIs.
/// If `reject_synthetic` is true, returns `false` if any edit overlaps a synthetic Flow rewrite.
fn map_workspace_edit(edit: &mut Value, reject_synthetic: bool) -> bool {
    if let Some(changes) = edit.get_mut("changes").and_then(Value::as_object_mut) {
        let keys: Vec<String> = changes.keys().cloned().collect();
        for ts_uri in keys {
            if let Some(entry) = entry_for_ts_uri(&ts_uri) {
                let Some(mut edits) = changes.remove(&ts_uri) else { continue };
                if let Some(arr) = edits.as_array_mut()
                    && !map_text_edits(&entry, arr, reject_synthetic)
                {
                    return false;
                }
                changes.insert(to_orig_uri(&ts_uri), edits);
            }
        }
    }
    if let Some(docs) = edit.get_mut("documentChanges").and_then(Value::as_array_mut) {
        for doc in docs {
            let Some(ts_uri) = doc["textDocument"]["uri"].as_str().map(str::to_owned) else { continue };
            if let Some(entry) = entry_for_ts_uri(&ts_uri) {
                if let Some(arr) = doc["edits"].as_array_mut()
                    && !map_text_edits(&entry, arr, reject_synthetic)
                {
                    return false;
                }
                let orig = to_orig_uri(&ts_uri);
                if orig != ts_uri {
                    doc["textDocument"]["uri"] = json!(orig);
                }
            }
        }
    }
    true
}

fn map_text_edits(entry: &Entry, edits: &mut [Value], reject_synthetic: bool) -> bool {
    for e in edits.iter_mut() {
        if let Some(r) = e.get("range") {
            let s = text::offset(&entry.ts_text, &r["start"]);
            let end = text::offset(&entry.ts_text, &r["end"]);
            if reject_synthetic && entry.map.overlaps_synthetic(s, end) {
                return false;
            }
            e["range"] = range_to_orig(entry, r);
        }
    }
    true
}

fn map_code_action(action: &mut Value) -> bool {
    if let Some(edit) = action.get_mut("edit").filter(|v| v.is_object())
        && !map_workspace_edit(edit, true)
    {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Diagnostic Mapping & Flow Filtering
// ---------------------------------------------------------------------------

/// Maps diagnostics from TS positions back to Flow source positions and filters out
/// synthetic prelude errors, `@noflow` / `[ignore]` files, Flow suppression comments,
/// and TypeScript-only option/emit errors.
fn map_diagnostics(entry: &Entry, items: &mut Vec<Value>) {
    match entry.kind {
        FlowKind::Ignored | FlowKind::NoFlow => {
            items.clear();
            return;
        }
        FlowKind::None => return,
        FlowKind::Checked | FlowKind::Weak => {}
    }
    let root_path = root();
    let cfg = config::for_path(&entry.orig_path, &root_path);
    let orig_lines: Vec<&str> = entry.orig_text.lines().collect();

    items.retain_mut(|d| {
        let ts_start = text::offset(&entry.ts_text, &d["range"]["start"]);
        if entry.map.is_after_code(ts_start) {
            return false;
        }
        // Filter TS-only non-Flow errors
        if let Some(code) = d["code"].as_i64() {
            let ts_only = matches!(
                code,
                1205 | 1294 | 1295 | 1484 | 2564 | 2742 | 2883 | 4000..4130 | 5097 | 7005 | 7006 | 7016 | 7019 | 7022 | 7023 | 7024 | 7026 | 7031 | 7034 | 7053 | 8000..9000
            );
            if ts_only {
                return false;
            }
            // In `@flow weak`, omit implicit-unknown / strict-null noise on unannotated code.
            if entry.kind == FlowKind::Weak && matches!(code, 18047 | 18048 | 18049 | 2531 | 2532 | 2533) {
                return false;
            }
        }
        // Map range back to original Flow source
        d["range"] = range_to_orig(entry, &d["range"]);
        if let Some(related) = d.get_mut("relatedInformation").and_then(Value::as_array_mut) {
            for r in related {
                if let Some(ts_u) = r["location"]["uri"].as_str().map(str::to_owned)
                    && let Some(other) = entry_for_ts_uri(&ts_u)
                {
                    r["location"]["range"] = range_to_orig(&other, &r["location"]["range"]);
                    r["location"]["uri"] = json!(to_orig_uri(&ts_u));
                }
            }
        }
        // Check Flow suppression comments on this line or immediately preceding comment lines
        let line = d["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
        if is_suppressed(&orig_lines, line, cfg.as_deref()) {
            return false;
        }
        // Also normalize any internal helper names if they ever appear in a message
        if let Some(msg) = d["message"].as_str()
            && msg.contains("__flow_")
        {
            d["message"] = json!(msg.replace("__flow_typeof_", "").replace("__flow_inexact", "key"));
        }
        true
    });
}

fn is_suppressed(lines: &[&str], line: usize, cfg: Option<&config::FlowConfig>) -> bool {
    let matches_comment = |l: &str| {
        let has_default = ["$FlowFixMe", "$FlowExpectedError", "$FlowIgnore", "$FlowIssue"].iter().any(|tag| l.contains(tag));
        has_default || cfg.is_some_and(|c| c.is_custom_suppression(l))
    };
    if lines.get(line).is_some_and(|l| matches_comment(l)) {
        return true;
    }
    // Walk upwards through contiguous comment lines right above `line`
    let mut cur = line;
    while cur > 0 {
        cur -= 1;
        let trimmed = lines.get(cur).map_or("", |l| l.trim());
        if trimmed.is_empty() {
            continue;
        }
        if matches_comment(trimmed) {
            return true;
        }
        let is_comment = trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') || trimmed.ends_with("*/");
        if !is_comment {
            break;
        }
    }
    false
}

/// Helper for `syntax.rs`: returns Flow-translated text + SpanMap if `file` is a Flow file.
pub fn for_syntax(file: &Path, source: &str) -> Option<(String, SpanMap)> {
    let kind = classify(file, source, &root());
    if kind == FlowKind::None {
        return None;
    }
    let tr = translate::translate(source, Mode::Engine { include_prelude: false });
    Some((tr.text, tr.map))
}

/// Maps a single byte range from translated TS text back to original Flow source via `SpanMap`.
pub fn map_syntax_diag(orig: &str, ts: &str, map: &SpanMap, d: &mut Value) {
    let ts_s = text::offset(ts, &d["range"]["start"]);
    let ts_e = text::offset(ts, &d["range"]["end"]);
    let orig_s = map.ts_to_orig_start(ts_s);
    let orig_e = map.ts_to_orig_end(ts_e).max(orig_s);
    d["range"] = text::range(orig, orig_s, orig_e);
}

/// Convenience for `pos_to_orig_start` used by callers needing offset mapping.
#[allow(dead_code)]
pub fn map_pos_to_orig(entry: &Entry, pos: &Value) -> Value {
    pos_to_orig_start(entry, pos)
}

// ---------------------------------------------------------------------------
// `verify` via `flow check --json`
// ---------------------------------------------------------------------------

/// Runs `flow check --json` for every `.flowconfig` under `root`.
/// Returns `(problems, notes, checked_count)`.
pub fn verify_projects(root: &Path, all_files: &[PathBuf]) -> (Vec<Value>, Vec<String>, usize) {
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    if root.join(".flowconfig").is_file() {
        dirs.insert(root.to_owned());
    }
    for f in all_files {
        for d in f.ancestors().skip(1).take_while(|d| d.starts_with(root)) {
            if d.join(".flowconfig").is_file() {
                dirs.insert(d.to_owned());
                break;
            }
        }
    }
    let (mut problems, mut notes) = (Vec::new(), Vec::new());
    let mut lacking = Vec::new();
    let mut checked = 0usize;
    let shown = |p: &Path| p.strip_prefix(root).unwrap_or(p).display().to_string();

    for dir in &dirs {
        let Some(bin) = find_flow_bin(root, dir) else {
            lacking.push(shown(&dir.join(".flowconfig")));
            continue;
        };
        match run_flow_check(root, dir, &bin) {
            Ok(found) => {
                checked += 1;
                problems.extend(found);
            }
            Err(why) => notes.push(why),
        }
    }
    if let Some(first) = lacking.first() {
        let more = if lacking.len() > 1 { format!(" and {} more", lacking.len() - 1) } else { String::new() };
        notes.push(format!("not checked, because Flow is not installed: {first}{more}"));
    }
    (problems, notes, checked)
}

fn find_flow_bin(root: &Path, dir: &Path) -> Option<PathBuf> {
    if let Some(local) = dir.ancestors().take_while(|d| d.starts_with(root)).map(|d| d.join("node_modules/.bin/flow")).find(|p| p.is_file()) {
        return Some(local);
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).map(|d| d.join("flow")).find(|p| p.is_file())
    })
}

fn run_flow_check(root: &Path, dir: &Path, bin: &Path) -> Result<Vec<Value>, String> {
    let out = Command::new(bin)
        .args(["check", "--json"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("flow: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let shown = |p: &Path| p.strip_prefix(root).unwrap_or(p).display().to_string();
    let Ok(parsed) = serde_json::from_str::<Value>(&stdout) else {
        if out.status.success() {
            return Ok(Vec::new());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let why: Vec<&str> = stderr.lines().chain(stdout.lines()).filter(|l| !l.trim().is_empty()).take(4).collect();
        return Err(format!("{}: flow failed: {}", shown(dir), why.join(" ")));
    };
    let mut problems = Vec::new();
    for err in parsed["errors"].as_array().into_iter().flatten() {
        let severity = match err["level"].as_str() {
            Some("warning") => "warning",
            _ => "error",
        };
        let code = err["error_codes"].as_array().and_then(|a| a.first()).and_then(Value::as_str);
        let messages = err["message"].as_array().map_or(&[][..], Vec::as_slice);
        let (file, line, col) = primary_loc(messages).or_else(|| {
            err["extra"].as_array().into_iter().flatten().find_map(|ex| primary_loc(ex["message"].as_array().map_or(&[][..], Vec::as_slice)))
        }).unwrap_or_else(|| (dir.join(".flowconfig").to_string_lossy().into_owned(), 1, 1));
        let text: Vec<&str> = messages.iter().filter_map(|m| m["descr"].as_str()).filter(|s| !s.is_empty()).collect();
        let message = text.join(" ");
        let file_path = Path::new(&file);
        let file_shown = if file_path.is_absolute() { shown(file_path) } else { shown(&dir.join(file_path)) };
        let mut p = json!({
            "file": file_shown,
            "line": line,
            "col": col,
            "severity": severity,
            "message": message,
        });
        if let Some(c) = code {
            p["code"] = json!(c);
        }
        problems.push(p);
    }
    Ok(problems)
}

fn primary_loc(messages: &[Value]) -> Option<(String, u64, u64)> {
    for m in messages {
        let path = m["path"].as_str().filter(|s| !s.is_empty()).or_else(|| m["loc"]["source"].as_str().filter(|s| !s.is_empty()));
        let line = m["line"].as_u64().filter(|&l| l > 0).or_else(|| m["loc"]["line"].as_u64().filter(|&l| l > 0));
        let col = m["start"].as_u64().filter(|&c| c > 0).or_else(|| m["loc"]["column"].as_u64().filter(|&c| c > 0)).unwrap_or(1);
        if let (Some(p), Some(l)) = (path, line) {
            return Some((p.to_owned(), l, col));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_flow_pragmas_accurately() {
        assert_eq!(pragma("// @flow\nconst x = 1;"), FlowPragma::Flow);
        assert_eq!(pragma("/**\n * Copyright\n * @flow strict-local\n */\n"), FlowPragma::Flow);
        assert_eq!(pragma("#!/usr/bin/env node\n/* @flow weak */\n"), FlowPragma::Weak);
        assert_eq!(pragma("// @noflow\n"), FlowPragma::NoFlow);
        assert_eq!(pragma("// @flowchart\n"), FlowPragma::None);
        assert_eq!(pragma("const a = 1; // @flow\n"), FlowPragma::None);
    }

    #[test]
    fn suppression_comments_match_flow_tags() {
        let lines = vec!["// $FlowFixMe[prop-missing]", "const x = a.b;", "const y = 1;"];
        assert!(is_suppressed(&lines, 1, None));
        assert!(!is_suppressed(&lines, 2, None));
    }
}
