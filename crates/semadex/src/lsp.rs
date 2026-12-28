//! A Language Server Protocol client over a child process's stdin and stdout.

use crate::error::{Error, Result};
use crate::plugin::EngineSpec;
use crate::{platform, text, worktrees};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// An engine that is still reading files can say for seconds that its data moved.
const KEEP_ASKING: Duration = Duration::from_secs(15);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// An engine is ready once it has been quiet this long after its last progress report.
const SETTLE: Duration = Duration::from_millis(150);
const MAX_NOTICES: usize = 20;

#[derive(Default)]
struct Incoming {
    /// Progress tokens that have begun and not ended.
    busy: HashSet<String>,
    last_progress: Option<Instant>,
    /// What the engine is loading, by progress token: the title and how far it is.
    loading: BTreeMap<String, (String, String)>,
    /// Pushed diagnostics by URI, with a counter that goes up with each push.
    pushed: HashMap<String, (u64, Value)>,
    /// What the engine wanted to tell its user, such as a build file it could not read.
    notices: Vec<String>,
    /// What to know about the answer that comes next.
    notes: Vec<String>,
}

struct Shared {
    pending: Mutex<HashMap<i64, Sender<std::result::Result<Value, Value>>>>,
    incoming: Mutex<Incoming>,
    changed: Condvar,
    alive: AtomicBool,
    stdin: Mutex<ChildStdin>,
}

pub struct Client {
    child: Mutex<Child>,
    job: Option<platform::Job>,
    shared: Arc<Shared>,
    next: AtomicI64,
    pub capabilities: Value,
    name: String,
    root: PathBuf,
    load_timeout: Duration,
    started: Instant,
    /// Requests that took too long, and since when they are given up.
    late: Mutex<Vec<(i64, Instant)>>,
}

fn send(stdin: &Mutex<ChildStdin>, mut m: Value) -> std::io::Result<()> {
    m["jsonrpc"] = json!("2.0");
    let body = serde_json::to_vec(&m)?;
    let mut w = stdin.lock().unwrap();
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

pub(crate) fn read(r: &mut impl BufRead) -> Option<Value> {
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

fn token(v: &Value) -> String {
    v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())
}

fn serve(shared: &Shared, mut out: impl BufRead, ignore: &[String], background: &[String]) {
    while let Some(m) = read(&mut out) {
        let id = m.get("id").filter(|i| !i.is_null());
        let Some(method) = m["method"].as_str() else {
            if let Some(tx) = id.and_then(Value::as_i64).and_then(|i| shared.pending.lock().unwrap().remove(&i)) {
                let _ = tx.send(match m.get("error") {
                    Some(e) => Err(e.clone()),
                    None => Ok(m["result"].clone()),
                });
            }
            continue;
        };
        if let Some(id) = id {
            // The engine asks us something. We have no settings and no user to ask.
            let result = match method {
                "workspace/configuration" => {
                    json!(vec![Value::Null; m["params"]["items"].as_array().map_or(0, Vec::len)])
                }
                "workspace/applyEdit" => json!({"applied": false, "failureReason": "semadex applies edits itself"}),
                _ => Value::Null,
            };
            if send(&shared.stdin, json!({"id": id, "result": result})).is_err() {
                break;
            }
            continue;
        }
        let p = &m["params"];
        let mut inc = shared.incoming.lock().unwrap();
        match method {
            "$/progress" => {
                let t = token(&p["token"]);
                if ignore.iter().any(|i| t.starts_with(i.as_str())) {
                    continue;
                }
                let v = &p["value"];
                let far = || match (v["message"].as_str().unwrap_or("").trim(), v["percentage"].as_u64()) {
                    ("", Some(n)) => format!("{n}%"),
                    (m, _) => m.to_owned(),
                };
                match v["kind"].as_str() {
                    Some("begin") => {
                        let title = v["title"].as_str().unwrap_or("loading").trim().to_owned();
                        inc.loading.insert(t.clone(), (title, far()));
                    }
                    Some("end") => drop(inc.loading.remove(&t)),
                    _ => {
                        if let Some(l) = inc.loading.get_mut(&t).filter(|_| !far().is_empty()) {
                            l.1 = far();
                        }
                    }
                }
                if background.iter().any(|i| t.starts_with(i.as_str())) {
                    continue;
                }
                match v["kind"].as_str() {
                    Some("begin") => drop(inc.busy.insert(t)),
                    Some("end") => drop(inc.busy.remove(&t)),
                    _ => {}
                }
                inc.last_progress = Some(Instant::now());
            }
            // Errors and warnings only; the rest is chatter.
            "window/showMessage" if p["type"].as_u64().is_some_and(|t| t <= 2) => {
                let m = p["message"].as_str().unwrap_or("").trim().to_owned();
                if !m.is_empty() && !inc.notices.contains(&m) && inc.notices.len() < MAX_NOTICES {
                    inc.notices.push(m);
                }
            }
            // What a warning spoke of has passed.
            "semadex/noticeOver" => inc.notices.retain(|n| Some(n.as_str()) != p["message"].as_str().map(str::trim)),
            "semadex/note" => {
                let m = p["message"].as_str().unwrap_or("").trim().to_owned();
                if !m.is_empty() && !inc.notes.contains(&m) && inc.notes.len() < MAX_NOTICES {
                    inc.notes.push(m);
                }
            }
            "textDocument/publishDiagnostics" => {
                let e = inc.pushed.entry(text::own_uri(p["uri"].as_str().unwrap_or(""))).or_default();
                *e = (e.0 + 1, p["diagnostics"].clone());
            }
            _ => continue,
        }
        drop(inc);
        shared.changed.notify_all();
    }
    shared.alive.store(false, Ordering::SeqCst);
    shared.pending.lock().unwrap().clear();
    // Taken so that a waiter between its check and its wait can't miss the news.
    drop(shared.incoming.lock().unwrap());
    shared.changed.notify_all();
}

impl Client {
    pub fn start(spec: &EngineSpec, root: &Path, log: Stdio) -> Result<Client> {
        let program = &spec.command[0];
        let mut cmd = platform::command(program, Some(root));
        cmd.args(&spec.command[1..])
            .envs(&spec.env)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log);
        platform::hide_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| {
            Error::new(crate::error::Kind::NoEngine, format!("could not start engine `{}` ({program}): {e}", spec.id))
        })?;
        let job = platform::Job::new();
        if let Some(ref job) = job {
            job.assign(&child);
        }
        let shared = Arc::new(Shared {
            pending: Default::default(),
            incoming: Default::default(),
            changed: Condvar::new(),
            alive: AtomicBool::new(true),
            stdin: Mutex::new(child.stdin.take().unwrap()),
        });
        let out = BufReader::new(child.stdout.take().unwrap());
        let (s, ignore, background) = (shared.clone(), spec.ignore_progress.clone(), spec.background_progress.clone());
        std::thread::spawn(move || serve(&s, out, &ignore, &background));
        let mut c = Client {
            child: Mutex::new(child),
            job,
            shared,
            next: AtomicI64::new(1),
            capabilities: Value::Null,
            name: spec.id.clone(),
            root: root.to_owned(),
            load_timeout: Duration::from_secs(spec.load_timeout),
            started: Instant::now(),
            late: Default::default(),
        };
        let uri = crate::text::uri(root);
        let mut params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "semadex", "version": env!("CARGO_PKG_VERSION")},
            "locale": "en",
            "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": root.file_name().map_or("root".into(), |n| n.to_string_lossy())}],
            "capabilities": client_capabilities(),
        });
        if let Some(o) = &spec.initialization_options {
            params["initializationOptions"] = serde_json::to_value(o).map_err(|e| Error::internal(e.to_string()))?;
        }
        c.capabilities = c.request("initialize", params)?["capabilities"].take();
        c.notify("initialized", json!({}))?;
        c.started = Instant::now();
        Ok(c)
    }

    pub fn alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    pub fn pid(&self) -> u32 {
        self.child.lock().unwrap().id()
    }

    pub fn supports(&self, provider: &str) -> bool {
        !matches!(self.capabilities.get(provider), None | Some(Value::Null | Value::Bool(false)))
    }

    /// Whether a provider says `true` about something more that it can do.
    pub fn supports_also(&self, provider: &str, what: &str) -> bool {
        self.capabilities.get(provider).is_some_and(|p| p[what] == true)
    }

    fn gone(&self) -> Error {
        Error::internal(format!("engine `{}` stopped unexpectedly; the next query starts it again", self.name))
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        send(&self.shared.stdin, json!({"method": method, "params": params})).map_err(|_| self.gone())
    }

    /// Sends a request and waits. Asks again when the engine says its data moved underneath.
    pub fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_within(method, params, REQUEST_TIMEOUT)
    }

    pub fn request_within(&self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let begin = Instant::now();
        for attempt in 0.. {
            match self.once(method, &params, limit)? {
                Ok(mut v) => {
                    worktrees::leave_out(&mut v, &worktrees::inside(&self.root), &params);
                    return Ok(v);
                }
                Err(e) if matches!(e["code"].as_i64(), Some(-32802..=-32800)) && begin.elapsed() < KEEP_ASKING => {
                    std::thread::sleep(Duration::from_millis(50 << attempt.min(4)));
                }
                Err(e) => {
                    let m = e["message"].as_str().unwrap_or("no message");
                    // The engine understood and refused, such as a rename to a taken name. Not all have a code for it.
                    let renames = ["textDocument/rename", "textDocument/prepareRename", "workspace/willRenameFiles"].contains(&method);
                    let refused = renames || matches!(e["code"].as_i64(), Some(-32602 | -32803));
                    return Err(if refused { Error::usage(m) } else { Error::internal(format!("{method}: {m}")) });
                }
            }
        }
        unreachable!("the last answer returns")
    }

    fn once(&self, method: &str, params: &Value, limit: Duration) -> Result<std::result::Result<Value, Value>> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        if !self.alive() || send(&self.shared.stdin, json!({"id": id, "method": method, "params": params})).is_err() {
            return Err(self.gone());
        }
        let begin = Instant::now();
        let answer = loop {
            match rx.recv_timeout(limit.min(Duration::from_secs(5))) {
                Err(RecvTimeoutError::Timeout) => {
                    // The answer may need what is still being loaded.
                    let limit = if self.loading().is_some() { limit.max(self.load_timeout) } else { limit };
                    if begin.elapsed() >= limit {
                        break Err(RecvTimeoutError::Timeout);
                    }
                }
                a => break a,
            }
        };
        answer.map_err(|e| {
            if e == RecvTimeoutError::Disconnected {
                self.shared.pending.lock().unwrap().remove(&id);
                return self.gone();
            }
            // It stays pending, so that an engine that never comes back to it is noticed.
            self.late.lock().unwrap().push((id, Instant::now()));
            let _ = self.notify("$/cancelRequest", json!({"id": id}));
            Error::internal(format!("engine `{}` did not answer {method} in {}s", self.name, limit.as_secs()))
        })
    }

    /// Whether the engine still works on something that nobody waits for, long after it was told to leave it.
    pub fn stuck(&self) -> bool {
        const GRACE: Duration = Duration::from_secs(60);
        let pending = self.shared.pending.lock().unwrap();
        let mut late = self.late.lock().unwrap();
        late.retain(|(id, _)| pending.contains_key(id));
        late.iter().any(|(_, since)| since.elapsed() > GRACE)
    }

    /// Lets the engine take in what it was told before. Answering a request it doesn't know is all it does then, and if
    /// it has to load the project again, it has said so by the time it answers.
    pub fn catch_up(&self) {
        let _ = self.once("semadex/caughtUp", &json!({}), Duration::from_secs(2));
    }

    /// Waits until the engine has loaded the project.
    pub fn wait_ready(&self, limit: Duration) -> Result<()> {
        let begin = Instant::now();
        let mut inc = self.shared.incoming.lock().unwrap();
        loop {
            if !self.alive() {
                return Err(self.gone());
            }
            let quiet = inc.last_progress.unwrap_or(self.started).elapsed();
            if inc.busy.is_empty() && quiet >= SETTLE {
                return Ok(());
            }
            if begin.elapsed() > limit {
                return Err(Error::internal(format!(
                    "engine `{}` is still loading the project after {}s; ask again later",
                    self.name,
                    limit.as_secs()
                )));
            }
            inc = self.shared.changed.wait_timeout(inc, SETTLE).unwrap().0;
        }
    }

    /// What the engine is loading and how far it is, in words.
    pub fn loading(&self) -> Option<String> {
        let inc = self.shared.incoming.lock().unwrap();
        let all: Vec<String> = inc
            .loading
            .values()
            .map(|(title, far)| if far.is_empty() { title.clone() } else { format!("{title}: {far}") })
            .collect();
        (!all.is_empty()).then(|| all.join(", "))
    }

    pub fn notices(&self) -> Vec<String> {
        self.shared.incoming.lock().unwrap().notices.clone()
    }

    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut self.shared.incoming.lock().unwrap().notes)
    }

    pub fn push_count(&self, uri: &str) -> u64 {
        self.shared.incoming.lock().unwrap().pushed.get(uri).map_or(0, |e| e.0)
    }

    /// Diagnostics pushed for a file after its counter passed `seen`.
    pub fn wait_pushed(&self, uri: &str, seen: u64, limit: Duration) -> Result<Value> {
        let begin = Instant::now();
        let mut inc = self.shared.incoming.lock().unwrap();
        loop {
            if let Some((n, d)) = inc.pushed.get(uri)
                && *n > seen
            {
                return Ok(d.clone());
            }
            if !self.alive() {
                return Err(self.gone());
            }
            let left = limit.saturating_sub(begin.elapsed());
            if left.is_zero() {
                return Err(Error::internal(format!("engine `{}` reported no diagnostics in {}s", self.name, limit.as_secs())));
            }
            inc = self.shared.changed.wait_timeout(inc, left).unwrap().0;
        }
    }
}

impl Client {
    /// Ends the engine at once, whatever it is doing.
    pub fn kill(&self) {
        if let Some(ref job) = self.job {
            job.terminate();
        }
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.alive() {
            let _ = send(&self.shared.stdin, json!({"id": 0, "method": "shutdown"}));
            let _ = send(&self.shared.stdin, json!({"method": "exit"}));
        }
        let mut child = self.child.lock().unwrap();
        for _ in 0..40 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if let Some(ref job) = self.job {
            job.terminate();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn client_capabilities() -> Value {
    json!({
        "general": {"positionEncodings": ["utf-16"]},
        "window": {"workDoneProgress": true},
        "workspace": {
            "configuration": true,
            "workspaceFolders": true,
            "didChangeWatchedFiles": {"dynamicRegistration": true},
            "diagnostics": {"refreshSupport": true},
            "symbol": {"dynamicRegistration": false, "resolveSupport": {"properties": ["location.range"]}},
            "workspaceEdit": {"documentChanges": true, "resourceOperations": ["create", "rename", "delete"], "failureHandling": "abort"},
            "fileOperations": {"willRename": true, "didRename": true}
        },
        "textDocument": {
            "synchronization": {"didSave": true},
            "diagnostic": {"relatedDocumentSupport": false},
            "publishDiagnostics": {"relatedInformation": true},
            "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
            "definition": {"linkSupport": false},
            "typeDefinition": {"linkSupport": false},
            "implementation": {"linkSupport": false},
            "hover": {"contentFormat": ["markdown", "plaintext"]},
            "signatureHelp": {"signatureInformation": {"documentationFormat": ["plaintext"], "parameterInformation": {"labelOffsetSupport": true}}},
            "completion": {"completionItem": {"snippetSupport": false, "labelDetailsSupport": true, "deprecatedSupport": true, "documentationFormat": ["plaintext"]}},
            "codeAction": {
                "codeActionLiteralSupport": {"codeActionKind": {"valueSet": ["quickfix", "refactor", "source", "source.organizeImports", "source.fixAll"]}},
                "resolveSupport": {"properties": ["edit"]},
                "disabledSupport": true,
                "dataSupport": true
            },
            "rename": {"prepareSupport": true},
            "callHierarchy": {},
            "typeHierarchy": {}
        },
        // An engine whose files another one reads as stubs says what a refactoring needs there.
        "experimental": {"changesJava": true}
    })
}
