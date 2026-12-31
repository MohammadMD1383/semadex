//! The JavaScript and TypeScript engine: the tsrs language server, running inside this process,
//! with what it lacks added around it.
//!
//! Messages from the core pass through `Engine::core_says`. Most go on to tsrs unchanged; a few
//! are answered here, or held back until the projects they concern are loaded.

mod absent;
mod api;
mod api_diff;
mod calls;
mod checks;
mod commonjs;
mod components;
mod compat;
mod configs;
mod coverage;
mod debug;
mod deno;
mod dependencies;
mod docs;
mod flow;
mod format;
mod graph;
mod heritage;
mod implementations;
mod libraries;
mod manifests;
mod moves;
mod node_types;
mod outline;
mod packages;
mod overrides;
mod platform;
mod pnp;
mod profile;
mod projects;
mod properties;
mod refactor;
mod renamed;
mod search;
mod siblings;
mod sources;
mod syntax;
mod tasks;
mod testing;
mod text;
mod keyed;
mod through;
mod to_typescript;
mod tsd;
mod uncovered;
mod untyped;
mod v8;
mod verify;

use docs::Docs;
use projects::Projects;
use tsrs_ls::LanguageService;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, PipeWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[global_allocator]
static GLOBAL: mimalloc_safe::MiMalloc = mimalloc_safe::MiMalloc;

/// The most that check a whole project.
/// How many files without a config are looked at together.
const LOOSE: usize = 1500;
const ONLY_SYNTAX: &str = "only their syntax was checked";
const THREADS: usize = 4;
/// More than so many are not kept loaded after all files were checked.
const PROJECTS: usize = 8;

/// Deeply nested code recurses deeply, in tsrs and in our parser.
const STACK: usize = 512 << 20;

/// An LSP error object, or the reason for one.
type Answer = Result<Value, Value>;

pub fn failure(message: impl std::fmt::Display) -> Value {
    // RequestFailed: understood and refused.
    json!({"code": -32803, "message": message.to_string()})
}

thread_local! {
    static NOTES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

pub struct Engine {
    server: Mutex<PipeWriter>,
    core: Mutex<std::io::Stdout>,
    /// Our own requests to tsrs, by id.
    pending: Mutex<HashMap<String, Sender<Answer>>>,
    /// Core requests passed straight through to tsrs whose responses need Flow remapping.
    pass_through: Mutex<HashMap<String, (String, Option<String>)>>,
    next: AtomicI64,
    /// The id of `initialize`, whose answer gets our capabilities added.
    initialize: OnceLock<Value>,
    root: OnceLock<PathBuf>,
    /// The server itself, for what it can't be asked in messages.
    tsrs: OnceLock<refactor::Tsrs>,
    docs: Mutex<Docs>,
    projects: Mutex<Projects>,
    /// Whether `projects` knows what is on the disk.
    looked: AtomicBool,
    /// Forgotten when files change.
    words: Mutex<Option<Arc<refactor::Words>>>,
}

fn write(w: &mut impl Write, m: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(m)?;
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

fn read(r: &mut impl BufRead) -> Option<Value> {
    let mut len = None;
    loop {
        let mut l = String::new();
        if r.read_line(&mut l).ok()? == 0 {
            return None;
        }
        let l = l.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0; len?];
    r.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

impl Engine {
    fn to_server(&self, m: &Value) {
        // Fails only when tsrs has ended, and then so does this process.
        let _ = write(&mut *self.server.lock().unwrap(), m);
    }

    fn to_core(&self, m: &Value) {
        let _ = write(&mut *self.core.lock().unwrap(), m);
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.to_server(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Asks tsrs and waits for the answer.
    pub fn ask(&self, method: &str, params: Value) -> Answer {
        let id = format!("engine-{}", self.next.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        self.to_server(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        rx.recv_timeout(Duration::from_secs(600)).unwrap_or_else(|_| Err(failure(format!("no answer to {method}"))))
    }

    /// Must come before anything tsrs does with a file: which configs there are decides on it.
    fn look_at_projects(&self) {
        if pnp::is_outdated() {
            let packages = self.projects.lock().unwrap().forget();
            self.looked.store(false, Ordering::Release);
            pnp::load(self.root(), &[], &[]);
            // Any module can be another one now. From 1,000 changes on, tsrs looks at everything again.
            let others = (0..=1000).map(|n| self.root().join(format!(".yarn/unplugged/{n}.json")));
            let changes: Vec<Value> = packages.into_iter().chain(others).map(|p| json!({"uri": text::uri(&p), "type": 2})).collect();
            self.notify("workspace/didChangeWatchedFiles", json!({"changes": changes}));
        }
        if self.looked.load(Ordering::Acquire) {
            return;
        }
        let mut projects = self.projects.lock().unwrap();
        let changed: Vec<Value> = projects.look(self.root()).iter().map(|c| json!({"uri": text::uri(c), "type": 2})).collect();
        if !changed.is_empty() {
            self.notify("workspace/didChangeWatchedFiles", json!({"changes": changed}));
        }
        if pnp::lacks_deno() {
            self.note("`deno` could not be run, so nothing is known about the names that it brings along");
        }
        self.looked.store(true, Ordering::Release);
    }

    pub fn root(&self) -> &Path {
        self.root.get().map_or(Path::new("/"), PathBuf::as_path)
    }

    /// What tsrs sees in a file: the open document (translated if Flow), else the disk (translated if Flow).
    pub fn text(&self, uri: &str) -> Option<String> {
        if let Some(t) = self.docs.lock().unwrap().text(uri) {
            return Some(t.to_owned());
        }
        let path = text::path_of(uri)?;
        let orig_path = flow::ts_to_orig_path(&path);
        let orig = std::fs::read_to_string(&orig_path).ok()?;
        if let Some(entry) = flow::translate_file(&orig_path, &orig, self.root()) {
            return Some(entry.ts_text.clone());
        }
        Some(orig)
    }

    /// The original source text as opened by the core or stored on disk, without Flow translation.
    pub fn orig_text(&self, uri: &str) -> Option<String> {
        if let Some(t) = self.docs.lock().unwrap().orig_text(uri) {
            return Some(t.to_owned());
        }
        let path = flow::ts_to_orig_path(&text::path_of(uri)?);
        std::fs::read_to_string(path).ok()
    }

    fn server_says(&self, mut m: Value) {
        if cfg!(windows) {
            text::normalize_uris(&mut m);
        }
        if m.get("method").is_none() {
            if let Some(tx) = m["id"].as_str().and_then(|i| self.pending.lock().unwrap().remove(i)) {
                let _ = tx.send(match m.get("error") {
                    Some(e) => Err(e.clone()),
                    None => Ok(m["result"].take()),
                });
                return;
            }
            if let Some(id_key) = m.get("id").map(Value::to_string)
                && let Some((method, req_orig_uri)) = self.pass_through.lock().unwrap().remove(&id_key)
                && m.get("result").is_some()
            {
                flow::map_response_to_orig(&method, &mut m["result"], req_orig_uri.as_deref());
            }
            if self.initialize.get() == Some(&m["id"]) && m.get("result").is_some() {
                m["result"]["capabilities"]["typeHierarchyProvider"] = json!(true);
                m["result"]["capabilities"]["diagnosticProvider"]["workspaceDiagnostics"] = json!(true);
            }
        }
        self.to_core(&m);
    }

    fn core_says(self: &Arc<Self>, mut m: Value) {
        let method = m["method"].as_str().unwrap_or("").to_owned();
        match method.as_str() {
            "initialize" => {
                let _ = self.initialize.set(m["id"].clone());
                checks::client_can(&m["params"]["capabilities"]);
                if let Some(root) = m["params"]["rootUri"].as_str().and_then(text::path_of) {
                    flow::set_root(&root);
                    let _ = self.root.set(root);
                }
                self.to_server(&m);
            }
            "initialized" => {
                self.to_server(&m);
                // tsrs makes queries wait while it loads, and is always ready to be asked. Without
                // any progress report the core would wait for one before every query.
                for kind in ["begin", "end"] {
                    self.to_core(&json!({"jsonrpc": "2.0", "method": "$/progress",
                        "params": {"token": "js-engine/ready", "value": {"kind": kind, "title": "ready"}}}));
                }
            }
            "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didClose" => {
                self.look_at_projects();
                // Sent under the lock, so tsrs sees versions in order.
                let mut docs = self.docs.lock().unwrap();
                // tsrs would take it for a script.
                let ours = m["params"]["textDocument"]["uri"].as_str().and_then(text::path_of).is_some_and(|p| manifests::is_manifest(&p));
                if !ours {
                    for msg in docs.translate(m) {
                        self.to_server(&msg);
                    }
                }
            }
            "workspace/didChangeWatchedFiles" => {
                self.files_changed(m["params"]["changes"].as_array().map_or(&[][..], Vec::as_slice));
            }
            "workspace/symbol"
            | "textDocument/definition"
            | "textDocument/hover"
            | "textDocument/references"
            | "textDocument/rename"
            | "workspace/willRenameFiles"
            | "textDocument/implementation"
            | "textDocument/prepareCallHierarchy"
            | "callHierarchy/incomingCalls"
            | "callHierarchy/outgoingCalls"
            | "textDocument/prepareTypeHierarchy"
            | "typeHierarchy/supertypes"
            | "typeHierarchy/subtypes"
            | "textDocument/diagnostic"
            | "textDocument/codeAction"
            | "codeAction/resolve"
            | "textDocument/documentSymbol"
            | "workspace/diagnostic"
            | "semadex/task"
            | "textDocument/formatting" => {
                let e = self.clone();
                let run = move || {
                    e.look_at_projects();
                    let method = m["method"].as_str().unwrap_or("").to_owned();
                    let req_orig_uri = flow::map_request_to_ts(&method, &mut m["params"]);
                    // A bug must not leave the core waiting for an answer.
                    let answer = catch_unwind(AssertUnwindSafe(|| {
                        let mut answer = e.answer(&method, &m["params"]);
                        if let Some(Ok(v)) = &mut answer && matches!(method.as_str(), "textDocument/codeAction" | "codeAction/resolve" | "workspace/willRenameFiles") && pnp::has_deno() {
                            deno::name_endings(&m["params"], v);
                        }
                        if let Some(Ok(v)) = &mut answer {
                            if cfg!(windows) {
                                text::normalize_uris(v);
                            }
                            flow::map_response_to_orig(&method, v, req_orig_uri.as_deref());
                        }
                        answer
                    }));
                    let answer = answer.unwrap_or_else(|_| Some(Err(failure(format!("the engine failed on {method}; its log says where")))));
                    if let Some(answer) = answer {
                        let mut reply = json!({"jsonrpc": "2.0", "id": m["id"]});
                        match answer {
                            Ok(v) => reply["result"] = v,
                            Err(v) => reply["error"] = v,
                        }
                        e.to_core(&reply);
                    } else {
                        if let Some(id_key) = m.get("id").map(Value::to_string) {
                            e.pass_through.lock().unwrap().insert(id_key, (method, req_orig_uri));
                        }
                        e.to_server(&m);
                    }
                };
                std::thread::Builder::new().stack_size(STACK).spawn(run).expect("a thread can start");
            }
            _ => match m.get("id").and_then(|_| manifests::ask::answer(self, &method, &m["params"])) {
                Some(a) => self.to_core(&json!({"jsonrpc": "2.0", "id": m["id"], "result": a.unwrap_or(Value::Null)})),
                None => {
                    let req_orig_uri = flow::map_request_to_ts(&method, &mut m["params"]);
                    if let Some(id_key) = m.get("id").map(Value::to_string) {
                        self.pass_through.lock().unwrap().insert(id_key, (method, req_orig_uri));
                    }
                    self.to_server(&m);
                }
            },
        }
    }

    /// Prepares or answers a request. `None` leaves the answer to tsrs.
    fn answer(&self, method: &str, p: &Value) -> Option<Answer> {
        if let Some(a) = manifests::ask::answer(self, method, p) {
            return Some(a);
        }
        match method {
            "workspace/symbol" => {
                Some(search::answer(self, p))
            }
            "textDocument/definition" => Some(untyped::definition(self, p)),
            "textDocument/hover" => {
                let js = p["textDocument"]["uri"].as_str().is_some_and(commonjs::is_js);
                js.then(|| untyped::hover(self, p))
            }
            "textDocument/prepareCallHierarchy" => Some(calls::prepare(self, p)),
            "callHierarchy/outgoingCalls" => Some(if calls::is_ours(&p["item"]) { calls::callees(self, &p["item"]) } else { calls::known_callees(self, p) }),
            "callHierarchy/incomingCalls" => {
                self.load_projects_with(p["item"]["name"].as_str().unwrap_or(""), true);
                Some(self.callers(p))
            }
            "textDocument/implementation" => {
                self.load_projects_around(p);
                let same = overrides::of(self, p, false);
                if same.len() > 1 { Some(Ok(same.into())) } else { implementations::answer(self, p) }
            }
            "textDocument/references" => {
                let p = &self.on_name(p);
                self.load_projects_around(p);
                Some(self.usages(p))
            }
            "textDocument/rename" => {
                let p = &self.on_name(p);
                self.load_projects_around(p);
                Some(commonjs::rename(self, p))
            }
            "workspace/willRenameFiles" => Some(moves::rename_files(self, p)),
            "textDocument/prepareTypeHierarchy" => Some(heritage::prepare(self, p)),
            "typeHierarchy/supertypes" => Some(heritage::supertypes(self, &p["item"])),
            "typeHierarchy/subtypes" => Some(heritage::subtypes(self, &p["item"])),
            "textDocument/codeAction" => Some(refactor::offer(self, p)),
            "codeAction/resolve" => refactor::resolve(self, p),
            "textDocument/diagnostic" => Some(self.diagnostics(p, None).map(|mut r| {
                let mut configs = configs::Problems::default();
                if let Some(file) = p["textDocument"]["uri"].as_str().and_then(text::path_of) {
                    configs.of(self, &file);
                }
                r["relatedDocuments"] = configs.related(self);
                absent::tell(self);
                r
            })),
            "semadex/task" => Some(tasks::run(self, p)),
            "workspace/diagnostic" => Some(Ok(self.all_diagnostics(p))),
            "textDocument/documentSymbol" => Some(outline::symbols(self, p)),
            "textDocument/formatting" => format::with_project_tool(self, p["textDocument"]["uri"].as_str()?),
            _ => None,
        }
    }

    /// Whether there are files of frameworks that hold scripts.
    pub fn has_components(&self) -> bool {
        self.projects.lock().unwrap().has_components(self.root())
    }

    /// Every source file, those of frameworks included.
    /// Notes that some work on this thread gives, instead of telling them at once.
    pub fn collecting<R>(&self, work: impl FnOnce() -> R) -> (R, Vec<String>) {
        NOTES.set(Some(Vec::new()));
        let out = work();
        (out, NOTES.take().unwrap_or_default())
    }

    /// Takes note of files that are new, other or gone on the disk.
    pub fn files_changed(&self, changes: &[Value]) {
        let mut mapped = Vec::with_capacity(changes.len());
        for c in changes {
            if let Some(u) = c["uri"].as_str() {
                if let Some(p) = text::path_of(u) {
                    flow::forget_path(&p);
                }
                let ts_u = flow::to_ts_uri(u);
                if ts_u != u {
                    let mut copy = c.clone();
                    copy["uri"] = json!(ts_u);
                    mapped.push(copy);
                    continue;
                }
            }
            mapped.push(c.clone());
        }
        *self.words.lock().unwrap() = None;
        let mut docs = self.docs.lock().unwrap();
        for update in docs.refresh(&mapped) {
            self.to_server(&update);
        }
        drop(docs);
        let forgotten = self.projects.lock().unwrap().changed(&mapped);
        self.notify("workspace/didChangeWatchedFiles", json!({"changes": mapped}));
        if forgotten {
            self.looked.store(false, Ordering::Release);
        }
    }

    pub fn all_files(&self) -> Vec<PathBuf> {
        self.projects.lock().unwrap().all_files(self.root())
    }

    /// A file of every project below a folder.
    pub fn one_of_each(&self, dir: &Path) -> Vec<PathBuf> {
        self.projects.lock().unwrap().one_of_each(self.root(), dir)
    }

    /// Who uses what, over all projects, as the disk has them.
    pub fn graph(&self) -> graph::Graph {
        let files = self.projects.lock().unwrap().everything(self.root());
        graph::Graph::new(self.root(), &files)
    }

    /// From a word such as `class` or `export` to the name that is declared after it.
    fn on_name(&self, p: &Value) -> Value {
        const WORDS: [&str; 14] = ["abstract", "async", "class", "const", "declare", "default", "enum", "export", "function", "interface", "let", "namespace", "type", "var"];
        let mut p = p.clone();
        let Some(t) = p["textDocument"]["uri"].as_str().and_then(|u| self.text(u)) else { return p };
        let asked = text::offset(&t, &p["position"]);
        let line = t[..asked].rfind('\n').map_or(0, |i| i + 1);
        // Only from the start of a line: `type` and others are names too.
        if !t[line..asked].split_whitespace().all(|w| WORDS.contains(&w)) && !WORDS.iter().any(|w| w.starts_with(t[line..asked].trim())) {
            return p;
        }
        let (mut at, mut passed) = (line, false);
        while at < t.len() {
            at += t[at..].len() - t[at..].trim_start_matches([' ', '\t', '*']).len();
            let word = text::word_at(&t, at);
            if word.is_empty() || !t[at..].starts_with(word) {
                return p;
            }
            if !WORDS.contains(&word) {
                break;
            }
            (at, passed) = (at + word.len(), true);
        }
        if passed && asked < at {
            p["position"] = text::position(&t, at);
        }
        p
    }

    fn usages(&self, p: &Value) -> Answer {
        let left = untyped::canonical(self, p);
        let left = left.or_else(|| properties::declared(self, p));
        let p = left.as_ref().unwrap_or(p);
        let mut found = commonjs::references(self, p)?;
        if let Some(all) = found.as_array_mut() {
            siblings::retain(self, p, all, |l| (l["uri"].as_str().unwrap_or("").to_owned(), l["range"].clone()));
            outline::without_closing_tags(self, all);
            let mut more = properties::missing(self, p, all)?;
            more.iter_mut().filter_map(Value::as_object_mut).for_each(|l| {
                l.remove("short");
            });
            all.extend(more);
            untyped::usages(self, p, all)?;
            components::usages(self, p, all)?;
            let more = keyed::missing(self, p, all)?;
            all.extend(more);
        }
        Ok(found)
    }

    /// The calls of a function, without those of another class's method of the same name.
    fn callers(&self, p: &Value) -> Answer {
        if calls::is_ours(&p["item"]) {
            let at = json!({"textDocument": {"uri": p["item"]["uri"]}, "position": p["item"]["selectionRange"]["start"],
                "context": {"includeDeclaration": false}});
            return Ok(calls::callers(self, self.usages(&at)?.as_array().map_or(&[], Vec::as_slice)));
        }
        let mut found = self.ask("callHierarchy/incomingCalls", p.clone())?;
        let calls = found.as_array().into_iter().flatten();
        let mut all: Vec<(usize, String, Value)> = calls
            .enumerate()
            .flat_map(|(i, c)| {
                let uri = c["from"]["uri"].as_str().unwrap_or("").to_owned();
                c["fromRanges"].as_array().into_iter().flatten().map(move |r| (i, uri.clone(), r.clone())).collect::<Vec<_>>()
            })
            .collect();
        let asked = json!({"textDocument": {"uri": p["item"]["uri"]}, "position": p["item"]["selectionRange"]["start"]});
        let before = all.len();
        siblings::retain(self, &asked, &mut all, |(_, uri, range)| (uri.clone(), range.clone()));
        if all.len() < before && let Some(calls) = found.as_array_mut() {
            for (i, c) in calls.iter_mut().enumerate() {
                c["fromRanges"] = all.iter().filter(|a| a.0 == i).map(|a| a.2.clone()).collect();
            }
            calls.retain(|c| c["fromRanges"].as_array().is_some_and(|r| !r.is_empty()));
        }
        // `super(1)`, `new D()` where `D` has no constructor of its own, and calls of what `require`
        // or `await import()` gave.
        let at = calls::constructor(self, &p["item"]).unwrap_or_else(|| p["item"]["selectionRange"]["start"].clone());
        let at = json!({"textDocument": {"uri": p["item"]["uri"]}, "position": at, "context": {"includeDeclaration": false}});
        let mut usages = self.usages(&at)?.as_array().cloned().unwrap_or_default();
        usages.retain(|l| !all.iter().any(|(_, uri, range)| l["uri"] == *uri && l["range"]["start"] == range["start"]));
        calls::merge(&mut found, calls::callers(self, &usages));
        Ok(found)
    }

    pub fn files_mentioning(&self, word: &str) -> Vec<PathBuf> {
        self.projects.lock().unwrap().all_mentioning(self.root(), word)
    }

    /// Those of them that can have the name from another file.
    pub fn files_connected(&self, word: &str) -> Vec<PathBuf> {
        self.projects.lock().unwrap().connected(self.root(), word)
    }

    /// Loads the projects that mention the name at a position.
    pub fn load_projects_around(&self, p: &Value) {
        let Some(t) = p["textDocument"]["uri"].as_str().and_then(|u| self.text(u)) else { return };
        let word = text::word_at(&t, text::offset(&t, &p["position"]));
        // What a script declares is there for all other scripts.
        let is_script = !["import", "export", "require"].iter().any(|w| t.contains(w));
        if !word.is_empty() {
            self.load(|projects| projects.mentioning(self.root(), word, true, is_script));
        }
        // Another project may know it by another name only.
        self.load(|projects| projects.by_other_names(self.root(), word));
    }

    /// tsrs only searches projects that have an open file. Opens one file in each project that
    /// mentions `word`, and every such file that no project covers.
    pub fn load_projects_with(&self, word: &str, whole: bool) {
        if word.is_empty() {
            return;
        }
        self.load(|projects| projects.mentioning(self.root(), word, whole, true));
    }

    /// Loads a project if none is.
    pub fn load_any(&self) {
        self.load(|projects| projects.largest(self.root()).into_iter().collect());
    }

    /// Names in the files here that have these words in this order.
    pub fn names_like(&self, words: &[String]) -> Vec<String> {
        self.projects.lock().unwrap().names_like(self.root(), words)
    }

    /// Loads the projects of some files.
    fn load(&self, files: impl FnOnce(&mut Projects) -> Vec<PathBuf>) {
        // Held throughout: two queries must not load the same projects side by side.
        let mut projects = self.projects.lock().unwrap();
        for file in files(&mut projects) {
            if projects.is_loaded(&file) {
                continue;
            }
            let uri = text::uri(&file);
            {
                let mut docs = self.docs.lock().unwrap();
                let Some(open) = docs.keep_open(&uri, &file) else { continue };
                self.to_server(&open);
            }
            if projects.is_covered(&file)
                && let Ok(info) = self.ask("custom/projectInfo", json!({"textDocument": {"uri": uri}}))
            {
                projects.loaded(Path::new(info["configFilePath"].as_str().unwrap_or("")));
                projects.opened(&file);
            }
        }
    }

    /// Checks many files without opening each, which takes longer than the check.
    fn all_diagnostics(&self, p: &Value) -> Value {
        let mut projects = self.projects.lock().unwrap().everything(self.root());
        if let Some(wanted) = p["files"].as_array() {
            let wanted: HashSet<PathBuf> = wanted.iter().filter_map(|u| text::path_of(u.as_str()?)).collect();
            projects.values_mut().for_each(|files| files.retain(|f| wanted.contains(f)));
            projects.retain(|_, files| !files.is_empty());
        }
        // Some tests have packages of their own, which are in no project.
        let foreign = |f: &PathBuf| f.strip_prefix(self.root()).unwrap_or(f).components().any(|c| c.as_os_str() == "node_modules");
        let mut ignored: Vec<PathBuf> = p["files"].as_array().into_iter().flatten().filter_map(|u| text::path_of(u.as_str()?)).filter(foreign).collect();
        projects.retain(|_, files| !files.is_empty());
        let loose = projects.remove(self.root()).unwrap_or_default();
        let mut loose = loose;
        // The core asks for a whole folder here. A file that is named is asked for on its own.
        let dirs = manifests::Repository::new(self.root()).files().into_iter().filter_map(|f| f.parent().map(Path::to_owned));
        let left_out = refactor::rules::LeftOut::new(dirs.chain([self.root().to_owned()]));
        for files in projects.iter_mut().filter(|(c, _)| uncovered::is_guessed(c) || !c.exists()).map(|(_, f)| f).chain([&mut loose]) {
            let (out, kept) = std::mem::take(files).into_iter().partition(|f| left_out.has(f));
            *files = kept;
            ignored.extend::<Vec<PathBuf>>(out);
        }
        projects.retain(|_, files| !files.is_empty());
        let few = projects.len() <= PROJECTS;
        let mut items = self.manifests_checked(p["files"].as_array());
        let mut configs = configs::Problems::default();
        for (config, files) in &projects {
            // With a file open tsrs has the project of these files, and does not take them for a
            // part of another one that imports them.
            let first = text::uri(&files[0]);
            let opened = self.docs.lock().unwrap().keep_open(&first, &files[0]).map(|open| self.to_server(&open)).is_some();
            // Once several projects that have a file are loaded, tsrs takes any of them, unless the
            // file is open. All are opened before any is checked: each change makes tsrs start anew.
            let is_own = |uri: &str| self.ask("custom/projectInfo", json!({"textDocument": {"uri": uri}})).is_ok_and(|i| i["configFilePath"].as_str().is_some_and(|c| Path::new(c) == config));
            // Asked of the right project, none needs to be open. One that this has under another name does.
            // Another project can have the first file, too, because it imports that.
            let some = files.iter().step_by((files.len() / 32) | 1).map(|f| text::uri(f)).find(|uri| is_own(uri));
            let project = some.and_then(|uri| checks::service_of(self, &uri).ok());
            let has = |f: &Path| project.as_ref().is_some_and(|p| p.get_program().get_source_file(&f.to_string_lossy()).is_some());
            let foreign: Vec<(String, &PathBuf)> = files.iter().filter(|f| !has(f)).map(|f| (text::uri(f), f)).filter(|(uri, _)| !is_own(uri)).collect();
            let mut more = Vec::new();
            for (uri, f) in foreign {
                if let Some(open) = self.docs.lock().unwrap().keep_open(&uri, f) {
                    self.to_server(&open);
                    more.push(uri);
                }
            }
            items.extend(self.diagnostics_of(files, project.as_ref().filter(|_| more.is_empty()).map(|p| (p, config.as_path()))));
            configs.of(self, &files[0]);
            for uri in more {
                if let Some(close) = self.docs.lock().unwrap().release(&uri) {
                    self.to_server(&close);
                }
            }
            if opened && !few && let Some(close) = self.docs.lock().unwrap().release(&first) {
                self.to_server(&close);
            }
        }
        items.extend(self.loose_checked(loose));
        items.extend(ignored.iter().map(|f| json!({"uri": text::uri(f), "kind": "unchanged"})));
        let related = configs.related(self);
        absent::tell(self);
        json!({"items": items, "relatedDocuments": related})
    }

    /// Those that no config includes. tsrs takes each open one for a part of one project, and would
    /// start that anew for every file if they were opened one by one.
    fn loose_checked(&self, files: Vec<PathBuf>) -> Vec<Value> {
        let (left_out, own): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| projects::has_config_above(f, self.root()));
        let mut out = Vec::new();
        // Of these little more than the syntax is certain.
        if !left_out.is_empty() {
            let next = AtomicUsize::new(0);
            let work = || {
                let mut found = Vec::new();
                while let Some(f) = left_out.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let read = catch_unwind(AssertUnwindSafe(|| {
                        let text = self.text(&text::uri(f)).unwrap_or_default();
                        syntax::errors(f, &text)
                    }));
                    found.extend(read.ok().map(|items| report(f, items.into())));
                }
                found
            };
            out.extend(in_parallel(std::thread::available_parallelism().map_or(1, |n| n.get().min(THREADS)), work));
            self.say_what_was_checked(ONLY_SYNTAX);
        }
        for files in own.chunks(LOOSE) {
            let mut opened = Vec::new();
            for f in files {
                let uri = text::uri(f);
                if let Some(open) = self.docs.lock().unwrap().keep_open(&uri, f) {
                    self.to_server(&open);
                    opened.push(uri);
                }
            }
            out.extend(self.diagnostics_of(files, None));
            for uri in opened {
                if let Some(close) = self.docs.lock().unwrap().release(&uri) {
                    self.to_server(&close);
                }
            }
        }
        out
    }

    fn manifests_checked(&self, wanted: Option<&Vec<Value>>) -> Vec<Value> {
        let r = manifests::Repository::new(self.root());
        let files: Vec<PathBuf> = match wanted {
            Some(all) => all.iter().filter_map(|u| text::path_of(u.as_str()?)).filter(|f| manifests::is_manifest(f)).collect(),
            None => r.files(),
        };
        files.iter().filter_map(|f| Some(report(f, r.problems(f, &self.text(&text::uri(f))?).into()))).collect()
    }

    fn diagnostics_of(&self, files: &[PathBuf], project: Option<Known>) -> Vec<Value> {
        let (next, thread) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let work = || {
            let checks = checks::Checks::new(thread.fetch_add(1, Ordering::Relaxed));
            let mut found = Vec::new();
            while let Some(f) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                let uri = text::uri(f);
                // One that fails is missing from the answer, so it counts as not checked.
                let r = catch_unwind(AssertUnwindSafe(|| self.diagnostics(&json!({"textDocument": {"uri": uri}}), Some((&checks, project)))));
                if let Ok(Ok(mut r)) = r {
                    found.push(report(f, r["items"].take()));
                }
            }
            found
        };
        // Each has a type checker of its own, with its own memory.
        in_parallel(checks::threads(), work)
    }

    fn diagnostics(&self, p: &Value, checks: Option<(&checks::Checks, Option<Known>)>) -> Answer {
        let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
        let mut r = match checks {
            Some((c, project)) => c.check(self, uri, project.map(|(p, _)| p), |f| refactor::warnings(self, f))?,
            None => self.ask("textDocument/diagnostic", p.clone())?,
        };
        if checks.is_none() && let Some(items) = r["items"].as_array_mut() {
            items.extend(refactor::warnings_of(self, uri));
        }
        if commonjs::is_js(uri) && let Some(items) = r["items"].as_array_mut() {
            // "Could not find name 'global'. Did you mean 'globals'?" was told as an error where it is one.
            items.retain(|d| !matches!(d["code"].as_i64(), Some(2568 | 2570)));
            refactor::plain::leave_out_used(self, uri, items);
        }
        let serious = |d: &Value| d["severity"].as_i64().unwrap_or(1) <= 2;
        let Some(items) = r["items"].as_array_mut().filter(|a| a.iter().any(serious)) else { return Ok(r) };
        let file = text::path_of(uri).unwrap_or_default();
        items.retain_mut(|d| match d["code"].as_i64() {
            Some(2306) => match pnp::refused(d["message"].as_str().unwrap_or("")) {
                Some(package) => {
                    let source = self.text(uri).unwrap_or_default();
                    let at = |k: &str| text::offset(&source, &d["range"][k]);
                    let quoted = |c: char| matches!(c, '"' | '\'' | '`');
                    let name = source.get(at("start")..at("end")).and_then(|t| t.strip_prefix(quoted)?.strip_suffix(quoted));
                    // Without a name it is the compiler that wants a package, `tslib`.
                    let Some(name) = name else { return false };
                    let package = platform::slash(package.strip_prefix(self.root()).unwrap_or(&package));
                    (d["message"], d["code"]) = (json!(format!("Cannot find module '{name}': {package} does not list it")), json!(2307));
                    true
                }
                None => true,
            },
            Some(2307 | 2882) => {
                let message = d["message"].as_str().unwrap_or("");
                if message.split('\'').nth(1).is_some_and(|name| deno::is_fetched(&file, name)) {
                    let name = platform::slash(file.strip_prefix(self.root()).unwrap_or(&file));
                    d["message"] = json!(format!("{message} `deno cache {name}` fetches what is missing."));
                }
                true
            }
            // A script without `"use strict"`, for which TypeScript 7 has no option any more.
            Some(1100 | 1101 | 1102 | 1121 | 1487 | 1210..=1215) => {
                let is_strict = |t: &str| t.contains("use strict") || t.lines().any(|l| l.starts_with("import ") || l.starts_with("export "));
                !commonjs::is_js(uri) || uri.ends_with(".mjs") || self.text(uri).is_none_or(|t| is_strict(&t))
            }
            // A package without types. Deno lets it be.
            Some(7016) => !deno::runs(&file),
            // For Node these are modules, whatever the options say.
            Some(1309 | 1343 | 1378 | 1432) => !uri.ends_with(".mjs"),
            // `import a = require("a")` is for CommonJS, which nobody has said this file isn't.
            Some(1202 | 1203) => projects::has_config_above(&file, self.root()),
            // A type that a declaration file could not name. With Yarn every package can be named.
            Some(2883) => !pnp::is_used(),
            // Not said before TypeScript 7: about declarations for CommonJS files, and
            // `import("a")` as a type in a comment.
            Some(6424 | 1340) => !commonjs::is_js(uri) || compat::version(&file).is_none_or(|v| v >= 7),
            _ => true,
        });
        items.retain(|d| !compat::is_of_a_newer_library(d, &file));
        tsd::leave_out_expected(&file, self.text(uri), items);
        tsd::join_expected_calls(&file, self.text(uri), items);
        absent::forgive(self, &file, items);
        if !projects::has_config_above(&file, self.root()) {
            return Ok(r);
        }
        // A file that every config leaves out is checked with options that the project never asked
        // for, so only some errors are certain.
        let known = checks.and_then(|(_, project)| project).filter(|(p, _)| p.get_program().get_source_file(&platform::slash(&file)).is_some());
        let config = match known {
            Some((_, config)) => config.to_owned(),
            None => PathBuf::from(self.ask("custom/projectInfo", json!({"textDocument": p["textDocument"]}))?["configFilePath"].as_str().unwrap_or("")),
        };
        let guessed = uncovered::is_guessed(&config);
        if config.as_os_str().is_empty() || guessed {
            // Those of JavaScript with types in it start at 8000.
            let typed = |d: &Value| d["code"].as_i64().is_some_and(|c| (8000..9000).contains(&c));
            if guessed {
                uncovered::mark_guesses(self.root(), &file, items);
            } else {
                items.retain(|d| !serious(d) || typed(d));
            }
            items.extend(self.text(uri).map_or_else(Vec::new, |t| syntax::errors(&file, &t)));
            self.say_what_was_checked(if guessed { "they were checked with the options of the nearest one" } else { ONLY_SYNTAX });
        }
        Ok(r)
    }

    fn say_what_was_checked(&self, what: &str) {
        self.note(&format!("some files are in no tsconfig.json; {what}"));
    }

    /// Tells the reader of an answer what to know about it.
    pub fn note(&self, message: &str) {
        let kept = NOTES.with_borrow_mut(|n| n.as_mut().map(|n| n.push(message.to_owned())).is_some());
        if kept {
            return;
        }
        self.to_core(&json!({"jsonrpc": "2.0", "method": "semadex/note", "params": {"message": message}}));
    }
}

/// A project and its config.
type Known<'a> = (&'a Arc<LanguageService>, &'a Path);

fn in_parallel(threads: usize, work: impl Fn() -> Vec<Value> + Sync) -> Vec<Value> {
    std::thread::scope(|s| {
        let all: Vec<_> = (0..threads).map(|_| std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, &work).expect("a thread can start")).collect();
        all.into_iter().flat_map(|t| t.join().unwrap_or_default()).collect()
    })
}

/// The answer to `workspace/diagnostic` for one file.
fn report(file: &Path, items: Value) -> Value {
    json!({"uri": text::uri(file), "version": null, "kind": "full", "items": items})
}

fn main() {
    if std::env::args().any(|a| a == "--version") {
        println!("js-engine {} (tsrs 7.1.0, TypeScript 7.1.2)", env!("CARGO_PKG_VERSION"));
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("debug") {
        return debug::serve();
    }
    let (server_in, to_server) = std::io::pipe().expect("a pipe can be made");
    let (from_server, server_out) = std::io::pipe().expect("a pipe can be made");
    let engine = Arc::new(Engine {
        server: Mutex::new(to_server),
        core: Mutex::new(std::io::stdout()),
        pending: Default::default(),
        pass_through: Default::default(),
        next: AtomicI64::new(1),
        initialize: OnceLock::new(),
        root: OnceLock::new(),
        tsrs: OnceLock::new(),
        docs: Default::default(),
        projects: Default::default(),
        words: Default::default(),
        looked: Default::default(),
    });
    let (e, for_server) = (engine.clone(), engine.clone());
    std::thread::spawn(move || {
        let mut r = BufReader::new(from_server);
        while let Some(m) = read(&mut r) {
            e.server_says(m);
        }
    });
    std::thread::spawn(move || {
        let mut r = BufReader::new(std::io::stdin().lock());
        while let Some(m) = read(&mut r) {
            engine.core_says(m);
        }
        // The core is gone; nobody is left to answer.
        std::process::exit(0);
    });
    let server = tsrs_lsp::new_server(tsrs_lsp::ServerOptions {
        in_: tsrs_lsp::to_reader(server_in),
        out: tsrs_lsp::to_writer(server_out),
        err: Box::new(std::io::stderr()),
        cwd: std::env::current_dir().map_or("/".into(), |d| platform::slash(&d)),
        fs: Some(projects::file_system()),
        default_library_path: libraries::folder(),
        typings_location: String::new(),
        parse_cache: None,
        // Installing type packages and running content mappers would run the project's code.
        npm_install: None,
        spawn: None,
        progress_delay: Duration::from_millis(250),
        set_parent_process_id: None,
    });
    let _ = for_server.tsrs.set(server.clone());
    let run = move || server.run(&tsrs_core::context::Context::background()).err().map(|e| eprintln!("{e}"));
    let failed = std::thread::Builder::new().stack_size(STACK).spawn(run).expect("a thread can start").join();
    std::process::exit(if matches!(failed, Ok(None)) { 0 } else { 1 });
}
