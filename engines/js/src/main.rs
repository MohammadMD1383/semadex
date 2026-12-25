//! The JavaScript and TypeScript engine: the tsrs language server, running inside this process,
//! with what it lacks added around it.
//!
//! Messages from the core pass through `Engine::core_says`. Most go on to tsrs unchanged; a few
//! are answered here, or held back until the projects they concern are loaded.

mod calls;
mod commonjs;
mod debug;
mod docs;
mod format;
mod heritage;
mod libraries;
mod outline;
mod projects;
mod refactor;
mod siblings;
mod text;

use docs::Docs;
use projects::Projects;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, PipeWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[global_allocator]
static GLOBAL: mimalloc_safe::MiMalloc = mimalloc_safe::MiMalloc;

/// The most that check a whole project.
const THREADS: usize = 4;

/// Deeply nested code recurses deeply, in tsrs and in our parser.
const STACK: usize = 512 << 20;

/// An LSP error object, or the reason for one.
type Answer = Result<Value, Value>;

pub fn failure(message: impl std::fmt::Display) -> Value {
    // RequestFailed: understood and refused.
    json!({"code": -32803, "message": message.to_string()})
}

pub struct Engine {
    server: Mutex<PipeWriter>,
    core: Mutex<std::io::Stdout>,
    /// Our own requests to tsrs, by id.
    pending: Mutex<HashMap<String, Sender<Answer>>>,
    next: AtomicI64,
    /// The id of `initialize`, whose answer gets our capabilities added.
    initialize: OnceLock<Value>,
    root: OnceLock<PathBuf>,
    /// The server itself, for what it can't be asked in messages.
    tsrs: OnceLock<refactor::Tsrs>,
    docs: Mutex<Docs>,
    projects: Mutex<Projects>,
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

    pub fn root(&self) -> &Path {
        self.root.get().map_or(Path::new("/"), PathBuf::as_path)
    }

    /// What the engine sees in a file: the open document, else the disk.
    pub fn text(&self, uri: &str) -> Option<String> {
        if let Some(t) = self.docs.lock().unwrap().text(uri) {
            return Some(t.to_owned());
        }
        std::fs::read_to_string(text::path_of(uri)?).ok()
    }

    fn server_says(&self, mut m: Value) {
        if m.get("method").is_none() {
            if let Some(tx) = m["id"].as_str().and_then(|i| self.pending.lock().unwrap().remove(i)) {
                let _ = tx.send(match m.get("error") {
                    Some(e) => Err(e.clone()),
                    None => Ok(m["result"].take()),
                });
                return;
            }
            if self.initialize.get() == Some(&m["id"]) && m.get("result").is_some() {
                m["result"]["capabilities"]["typeHierarchyProvider"] = json!(true);
                m["result"]["capabilities"]["diagnosticProvider"]["workspaceDiagnostics"] = json!(true);
            }
        }
        self.to_core(&m);
    }

    fn core_says(self: &Arc<Self>, m: Value) {
        let (method, p) = (m["method"].as_str().unwrap_or(""), &m["params"]);
        match method {
            "initialize" => {
                let _ = self.initialize.set(m["id"].clone());
                if let Some(root) = p["rootUri"].as_str().and_then(text::path_of) {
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
                // Sent under the lock, so tsrs sees versions in order.
                let mut docs = self.docs.lock().unwrap();
                if let Some(m) = docs.translate(m) {
                    self.to_server(&m);
                }
            }
            "workspace/didChangeWatchedFiles" => {
                let changes = p["changes"].as_array().map_or(&[][..], Vec::as_slice);
                let mut docs = self.docs.lock().unwrap();
                for update in docs.refresh(changes) {
                    self.to_server(&update);
                }
                drop(docs);
                self.projects.lock().unwrap().changed(changes);
                self.to_server(&m);
            }
            "workspace/symbol"
            | "textDocument/references"
            | "textDocument/rename"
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
            | "textDocument/formatting" => {
                let e = self.clone();
                let run = move || {
                    let method = m["method"].as_str().unwrap_or("");
                    // A bug must not leave the core waiting for an answer.
                    let answer = catch_unwind(AssertUnwindSafe(|| e.answer(method, &m["params"])));
                    let answer = answer.unwrap_or_else(|_| Some(Err(failure(format!("the engine failed on {method}; its log says where")))));
                    if let Some(answer) = answer {
                        let mut reply = json!({"jsonrpc": "2.0", "id": m["id"]});
                        match answer {
                            Ok(v) => reply["result"] = v,
                            Err(v) => reply["error"] = v,
                        }
                        e.to_core(&reply);
                    } else {
                        e.to_server(&m);
                    }
                };
                std::thread::Builder::new().stack_size(STACK).spawn(run).expect("a thread can start");
            }
            _ => self.to_server(&m),
        }
    }

    /// Prepares or answers a request. `None` leaves the answer to tsrs.
    fn answer(&self, method: &str, p: &Value) -> Option<Answer> {
        match method {
            "workspace/symbol" => {
                self.load_projects_with(p["query"].as_str().unwrap_or(""), false);
                Some(outline::search(self, p))
            }
            "textDocument/prepareCallHierarchy" => Some(calls::prepare(self, p)),
            "callHierarchy/outgoingCalls" => calls::is_ours(&p["item"]).then(|| calls::callees(self, &p["item"])),
            "callHierarchy/incomingCalls" => {
                self.load_projects_with(p["item"]["name"].as_str().unwrap_or(""), true);
                Some(self.callers(p))
            }
            "textDocument/implementation" => {
                self.load_projects_around(p);
                None
            }
            "textDocument/references" => {
                self.load_projects_around(p);
                Some(self.usages(p))
            }
            "textDocument/rename" => {
                self.load_projects_around(p);
                Some(commonjs::rename(self, p))
            }
            "textDocument/prepareTypeHierarchy" => Some(heritage::prepare(self, p)),
            "typeHierarchy/supertypes" => Some(heritage::supertypes(self, &p["item"])),
            "typeHierarchy/subtypes" => Some(heritage::subtypes(self, &p["item"])),
            "textDocument/codeAction" => Some(refactor::offer(self, p)),
            "codeAction/resolve" => refactor::resolve(self, p),
            "textDocument/diagnostic" => Some(self.diagnostics(p)),
            "workspace/diagnostic" => Some(Ok(self.all_diagnostics(p))),
            "textDocument/documentSymbol" => Some(outline::symbols(self, p)),
            "textDocument/formatting" => format::with_project_tool(self, p["textDocument"]["uri"].as_str()?),
            _ => None,
        }
    }

    fn usages(&self, p: &Value) -> Answer {
        let mut found = commonjs::references(self, p)?;
        if let Some(all) = found.as_array_mut() {
            siblings::retain(self, p, all, |l| (l["uri"].as_str().unwrap_or("").to_owned(), l["range"].clone()));
            outline::without_closing_tags(self, all);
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
        Ok(found)
    }

    pub fn files_mentioning(&self, word: &str) -> Vec<PathBuf> {
        self.projects.lock().unwrap().all_mentioning(self.root(), word)
    }

    /// Loads the projects that mention the name at a position.
    pub fn load_projects_around(&self, p: &Value) {
        let Some(t) = p["textDocument"]["uri"].as_str().and_then(|u| self.text(u)) else { return };
        let word = text::word_at(&t, text::offset(&t, &p["position"]));
        self.load_projects_with(word, true);
    }

    /// tsrs only searches projects that have an open file. Opens one file in each project that
    /// mentions `word`, and every such file that no project covers.
    pub fn load_projects_with(&self, word: &str, whole: bool) {
        if word.is_empty() {
            return;
        }
        // Held throughout: two queries must not load the same projects side by side.
        let mut projects = self.projects.lock().unwrap();
        for file in projects.mentioning(self.root(), word, whole) {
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
            }
        }
    }

    /// A file that a tsconfig.json leaves out is checked with default options, which the
    /// project never asked for. Only its syntax errors are certain.
    /// Checks many files without opening each, which takes longer than the check. Files outside of
    /// every project are left out: only an open one is looked at.
    fn all_diagnostics(&self, p: &Value) -> Value {
        let mut files = self.projects.lock().unwrap().covered(self.root());
        if let Some(wanted) = p["files"].as_array() {
            let wanted: HashSet<PathBuf> = wanted.iter().filter_map(|u| text::path_of(u.as_str()?)).collect();
            files.retain(|f| wanted.contains(f));
        }
        let next = AtomicUsize::new(0);
        let work = || {
            let mut found = Vec::new();
            while let Some(f) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                let uri = text::uri(f);
                // One that fails is missing from the answer, so it counts as not checked.
                let r = catch_unwind(AssertUnwindSafe(|| self.diagnostics(&json!({"textDocument": {"uri": uri}}))));
                if let Ok(Ok(mut r)) = r {
                    found.push(json!({"uri": uri, "version": null, "kind": "full", "items": r["items"].take()}));
                }
            }
            found
        };
        // Each has a type checker of its own, with its own memory.
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(THREADS));
        let items: Vec<Value> = std::thread::scope(|s| {
            let all: Vec<_> = (0..threads).map(|_| std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, work).expect("a thread can start")).collect();
            all.into_iter().flat_map(|t| t.join().unwrap_or_default()).collect()
        });
        json!({"items": items})
    }

    fn diagnostics(&self, p: &Value) -> Answer {
        let mut r = self.ask("textDocument/diagnostic", p.clone())?;
        if let Some(items) = r["items"].as_array_mut() {
            items.extend(refactor::warnings(self, p));
        }
        let semantic = |d: &Value| {
            let syntax = d["code"].as_i64().is_some_and(|c| (1000..2000).contains(&c) || (8000..9000).contains(&c));
            d["severity"].as_i64().unwrap_or(1) <= 2 && !syntax
        };
        let Some(items) = r["items"].as_array_mut().filter(|a| a.iter().any(semantic)) else { return Ok(r) };
        let file = p["textDocument"]["uri"].as_str().and_then(text::path_of).unwrap_or_default();
        if !projects::has_config_above(&file, self.root()) {
            return Ok(r);
        }
        let info = self.ask("custom/projectInfo", json!({"textDocument": p["textDocument"]}))?;
        if info["configFilePath"].as_str() == Some("") {
            items.retain(|d| !semantic(d));
            self.to_core(&json!({"jsonrpc": "2.0", "method": "window/showMessage", "params": {"type": 2,
                "message": "some files are in no tsconfig.json; only their syntax was checked"}}));
        }
        Ok(r)
    }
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
        next: AtomicI64::new(1),
        initialize: OnceLock::new(),
        root: OnceLock::new(),
        tsrs: OnceLock::new(),
        docs: Default::default(),
        projects: Default::default(),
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
        cwd: std::env::current_dir().map_or("/".into(), |d| d.to_string_lossy().into_owned()),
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
