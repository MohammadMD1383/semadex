//! `js-engine debug`: a debug adapter for Node.js. It speaks the Debug Adapter Protocol on stdin
//! and stdout, and the Chrome DevTools Protocol to the inspector inside each Node process.
//!
//! `boot.cjs`, loaded through NODE_OPTIONS, opens the inspector in every process the command
//! starts and says where it listens. So test runners and scripts that start Node work too. In a
//! process that runs already, a signal opens it.

mod running;
mod source_map;
mod websocket;

use serde_json::{Value, json};
use source_map::SourceMap;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

const BOOT: &str = include_str!("boot.cjs");
/// What the debugger needs inside a process: a function that takes `require`.
const SETUP: &str = include_str!("setup.cjs");

/// What Node's inspector says on stderr about itself.
const NOISE: [&str; 5] = ["Debugger listening on ws://", "For help, see: https://nodejs.org/", "Debugger attached.", "Waiting for the debugger to disconnect...", "Debugger ending on ws://"];

/// A step that ends on the line it began on goes on, but not forever.
const MAX_STEPS: usize = 100;

enum Event {
    Core(Value),
    CoreGone,
    /// A Node process has started and waits.
    Process(Value),
    Node(usize, Value),
    NodeGone(usize),
    Output(&'static str, String),
    Exited(Option<i32>),
}

#[derive(Clone)]
struct Breakpoint {
    id: u64,
    file: PathBuf,
    /// From 0.
    line: u32,
    /// What V8 checks each time; logs and goes on where only a log is wanted.
    condition: String,
    /// The line it really is on, once known.
    bound: Option<u32>,
}

struct Script {
    url: String,
    path: Option<PathBuf>,
    map: Option<SourceMap>,
}

struct Frame {
    id: String,
    name: String,
    /// The path or URL, and the line and column from 0.
    source: String,
    line: u32,
    column: u32,
    scopes: Vec<Value>,
    this: Value,
}

/// One Node process.
struct Process {
    name: String,
    socket: Option<TcpStream>,
    next: i64,
    scripts: HashMap<String, Script>,
    /// V8's breakpoint ids, and ours.
    set: HashMap<String, u64>,
    /// The ones among them set in compiled files before those were loaded.
    early: HashSet<String>,
    /// While it is stopped.
    frames: Vec<Frame>,
    /// The line a step began on, how deep, and how often it went on since.
    step: Option<(&'static str, String, u32, usize, usize)>,
    /// Asked to pause, and not in the program's own code yet.
    pausing: bool,
}

struct Adapter {
    events: Receiver<Event>,
    sender: Sender<Event>,
    /// Came in while waiting for something else.
    later: VecDeque<Event>,
    seq: i64,
    launch: Value,
    child: Option<u32>,
    /// The process attached to, and whether its inspector was opened for us.
    guest: Option<(i32, bool)>,
    dir: PathBuf,
    breakpoints: Vec<Breakpoint>,
    next_breakpoint: u64,
    exceptions: &'static str,
    processes: Vec<Process>,
    done: bool,
}

pub fn serve() {
    let (sender, events) = channel();
    let core = sender.clone();
    std::thread::spawn(move || {
        let mut r = BufReader::new(std::io::stdin().lock());
        while let Some(m) = crate::read(&mut r) {
            let _ = core.send(Event::Core(m));
        }
        let _ = core.send(Event::CoreGone);
    });
    let mut a = Adapter {
        events,
        sender,
        later: VecDeque::new(),
        seq: 0,
        launch: Value::Null,
        child: None,
        guest: None,
        dir: PathBuf::new(),
        breakpoints: Vec::new(),
        next_breakpoint: 1,
        exceptions: "none",
        processes: Vec::new(),
        done: false,
    };
    while !a.done {
        let Some(e) = a.later.pop_front().or_else(|| a.events.recv().ok()) else { break };
        a.handle(e);
    }
    a.kill();
}

/// The file a script URL names.
fn path_of(url: &str) -> Option<PathBuf> {
    let p = url.strip_prefix("file://").map(|u| source_map::percent(u.split(['?', '#']).next().unwrap_or(u)));
    p.or_else(|| url.starts_with('/').then(|| url.to_owned())).map(PathBuf::from)
}

fn number(v: &Value) -> u32 {
    v.as_u64().and_then(|n| n.try_into().ok()).unwrap_or(0)
}

/// `n = {n}, sum = {a + b}` as code that gives that text.
fn message_code(message: &str) -> String {
    let mut parts = Vec::new();
    let mut rest = message;
    while let Some(open) = rest.find('{') {
        // The bracket that closes it, past objects and calls inside.
        let mut depth = 0;
        let close = rest[open..].char_indices().find(|(_, c)| {
            depth += match c {
                '{' => 1,
                '}' => -1,
                _ => 0,
            };
            depth == 0
        });
        let Some((n, _)) = close else { break };
        parts.push(json!(&rest[..open]).to_string());
        let code = &rest[open + 1..open + n];
        parts.push(format!("(()=>{{try{{return __semadex.show({code})}}catch(e){{return '('+e+')'}}}})()"));
        rest = &rest[open + n + 1..];
    }
    parts.push(json!(rest).to_string());
    parts.join("+")
}

impl Adapter {
    fn say(&mut self, mut m: Value) {
        self.seq += 1;
        m["seq"] = json!(self.seq);
        let _ = crate::write(&mut std::io::stdout().lock(), &m);
    }

    fn event(&mut self, name: &str, body: Value) {
        self.say(json!({"type": "event", "event": name, "body": body}));
    }

    fn handle(&mut self, e: Event) {
        match e {
            Event::Core(m) => self.request(&m),
            Event::CoreGone => self.done = true,
            Event::Process(p) => self.attach(&p),
            Event::Node(i, m) => self.node_says(i, &m),
            Event::NodeGone(i) => self.node_gone(i),
            Event::Output(category, text) => self.event("output", json!({"category": category, "output": text})),
            Event::Exited(code) => {
                self.event("exited", json!({"exitCode": code}));
                self.event("terminated", json!({}));
            }
        }
    }

    // The core

    fn request(&mut self, m: &Value) {
        let command = m["command"].as_str().unwrap_or("");
        let result = self.answer(command, &m["arguments"]);
        let ok = result.is_ok();
        let mut r = json!({"type": "response", "request_seq": m["seq"], "command": command, "success": ok});
        match result {
            Ok(body) => r["body"] = body,
            Err(why) => r["message"] = json!(why),
        }
        self.say(r);
        match command {
            "initialize" => self.event("initialized", json!({})),
            "disconnect" | "terminate" => self.done = true,
            _ => {}
        }
    }

    fn answer(&mut self, command: &str, p: &Value) -> Result<Value, String> {
        let process = (p["threadId"].as_u64().unwrap_or(1) as usize).wrapping_sub(1);
        match command {
            "initialize" => Ok(json!({
                "supportsConfigurationDoneRequest": true, "supportsConditionalBreakpoints": true, "supportsLogPoints": true,
                "supportsTerminateRequest": true, "supportsEvaluateForHovers": true,
                "exceptionBreakpointFilters": [{"filter": "uncaught", "label": "Uncaught exceptions", "default": true}, {"filter": "all", "label": "All exceptions"}],
            })),
            "launch" => {
                if !p["command"].as_array().is_some_and(|c| !c.is_empty() && c.iter().all(Value::is_string)) {
                    return Err("`command` must be a list of words".into());
                }
                self.launch = p.clone();
                Ok(Value::Null)
            }
            "attach" => {
                let pid = p["processId"].as_i64().and_then(|n| i32::try_from(n).ok()).filter(|n| *n > 0);
                self.guest = Some((pid.ok_or("`processId` must be the number of a process")?, false));
                Ok(Value::Null)
            }
            "setBreakpoints" => Ok(self.set_breakpoints(p)),
            "setExceptionBreakpoints" => {
                let has = |f: &str| p["filters"].as_array().is_some_and(|a| a.iter().any(|x| x == f));
                self.exceptions = if has("all") { "all" } else if has("uncaught") { "uncaught" } else { "none" };
                for i in 0..self.processes.len() {
                    let _ = self.ask(i, "Debugger.setPauseOnExceptions", json!({"state": self.exceptions}));
                }
                Ok(Value::Null)
            }
            "configurationDone" if self.guest.is_some() => self.join().map(|()| Value::Null),
            "configurationDone" => self.start().map(|()| Value::Null).map_err(|e| format!("{}: {e}", self.launch["command"][0].as_str().unwrap_or(""))),
            "threads" => {
                let open = self.processes.iter().enumerate().filter(|(_, p)| p.socket.is_some());
                Ok(json!({"threads": open.map(|(i, p)| json!({"id": i + 1, "name": p.name})).collect::<Vec<_>>()}))
            }
            "stackTrace" => {
                let frames = &self.processes.get(process).ok_or("no such process")?.frames;
                let list: Vec<Value> = frames.iter().enumerate().map(|(i, f)| {
                    let mut o = json!({"id": process * 1000 + i + 1, "name": f.name, "line": f.line + 1, "column": f.column + 1});
                    if f.source.starts_with('/') {
                        o["source"] = json!({"path": f.source});
                    } else if !f.source.is_empty() {
                        o["source"] = json!({"name": f.source});
                    }
                    o
                }).collect();
                Ok(json!({"totalFrames": list.len(), "stackFrames": list}))
            }
            "scopes" => {
                let (i, n) = self.frame(&p["frameId"])?;
                let scopes = &self.processes[i].frames[n].scopes;
                let mut out = Vec::new();
                for (at, name) in SCOPES.iter().enumerate() {
                    if at == 0 || in_scope(scopes, at).next().is_some() {
                        out.push(json!({"name": name, "variablesReference": (i * 1000 + n) * 10 + at + 1, "expensive": at > 0}));
                    }
                }
                Ok(json!({"scopes": out}))
            }
            "variables" => self.variables(p["variablesReference"].as_u64().unwrap_or(0) as usize),
            "evaluate" => {
                let code = p["expression"].as_str().unwrap_or("");
                let (i, n) = self.frame(&p["frameId"])?;
                let frame = self.processes[i].frames[n].id.clone();
                let r = self.ask(i, "Debugger.evaluateOnCallFrame", json!({"callFrameId": frame, "expression": code, "objectGroup": "semadex"}))?;
                if let Some(e) = r["exceptionDetails"].as_object() {
                    let text = e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or("failed");
                    return Err(text.lines().next().unwrap_or("").to_owned());
                }
                Ok(json!({"result": self.shown(i, &r["result"]), "variablesReference": 0}))
            }
            "continue" => self.go(process, "Debugger.resume", false).map(|()| json!({"allThreadsContinued": false})),
            "next" => self.go(process, "Debugger.stepOver", true).map(|()| Value::Null),
            "stepIn" => self.go(process, "Debugger.stepInto", true).map(|()| Value::Null),
            "stepOut" => self.go(process, "Debugger.stepOut", true).map(|()| Value::Null),
            "pause" => {
                self.processes.get_mut(process).ok_or("no such process")?.pausing = true;
                self.ask(process, "Debugger.pause", json!({})).map(|_| Value::Null)
            }
            "disconnect" | "terminate" => Ok(Value::Null),
            _ => Err(format!("`{command}` is not supported")),
        }
    }

    /// Starts the command.
    fn start(&mut self) -> std::io::Result<()> {
        // The name is not known to others before the folder is there, and closed to them.
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        self.dir = std::env::temp_dir().join(format!("semadex-debug-{}-{time:x}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&self.dir)?;
        let boot = self.dir.join("boot.cjs");
        std::fs::write(&boot, BOOT.replace("SETUP", SETUP.trim_end()))?;
        let words: Vec<&str> = self.launch["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let mut c = Command::new(words[0]);
        c.args(&words[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(d) = self.launch["cwd"].as_str() {
            c.current_dir(d);
        }
        if let Some(env) = self.launch["env"].as_object() {
            c.env_clear().envs(env.iter().filter_map(|(k, v)| Some((k, v.as_str()?))));
        }
        let mut before = self.launch["env"]["NODE_OPTIONS"].as_str().unwrap_or("").to_owned();
        if !before.contains(".pnp.cjs") && let Some(o) = self.launch["cwd"].as_str().and_then(|d| crate::pnp::node_options(Path::new(d))) {
            before = format!("{o} {before}");
        }
        c.env("NODE_OPTIONS", format!("{before} --require \"{}\"", boot.display()).trim());
        c.env("SEMADEX_DEBUG", &self.dir);
        // Its own group, so that all it started can be ended with it.
        let mut child = c.process_group(0).spawn()?;
        self.child = Some(child.id());
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let readers = [out.map(|o| forward(o, "stdout", self.sender.clone())), err.map(|e| forward(e, "stderr", self.sender.clone()))];
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let status = child.wait().ok();
            // What it wrote last is still on its way, unless a child of it goes on writing.
            let end = std::time::Instant::now() + Duration::from_millis(500);
            while readers.iter().flatten().any(|r| !r.is_finished()) && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = sender.send(Event::Exited(status.and_then(|s| s.code())));
        });
        let (dir, sender) = (self.dir.clone(), self.sender.clone());
        std::thread::spawn(move || {
            while let Ok(entries) = std::fs::read_dir(&dir) {
                for f in entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")) {
                    let said = std::fs::read_to_string(&f).ok().and_then(|t| serde_json::from_str(&t).ok());
                    let _ = std::fs::remove_file(&f);
                    if said.is_none_or(|v| sender.send(Event::Process(v)).is_err()) {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        });
        Ok(())
    }

    /// Attaches to a process that runs already.
    fn join(&mut self) -> Result<(), String> {
        let pid = self.guest.expect("asked before").0;
        let (url, opened) = running::inspector(pid)?;
        self.guest = Some((pid, opened));
        let words = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let argv: Vec<String> = words.split(|b| *b == 0).skip(1).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
        self.attach(&json!({"url": url, "pid": pid, "argv": argv}));
        if self.processes.is_empty() { Err(format!("the inspector of process {pid} does not answer")) } else { Ok(()) }
    }

    /// Lets a process that was attached to go on as it was before.
    fn let_go(&mut self) {
        if let Some((_, opened)) = self.guest
            && self.processes.first().is_some_and(|p| p.socket.is_some())
        {
            // Without its breakpoints first, or the cleaning up could stop at one.
            let _ = self.ask(0, "Debugger.disable", json!({}));
            let _ = self.ask(0, "Runtime.evaluate", json!({"expression": format!("globalThis.__semadex?.leave({opened})"), "silent": true}));
            self.leave(0);
        }
    }

    fn kill(&mut self) {
        self.let_go();
        if let Some(pid) = self.child.take() {
            // SAFETY: a signal to a process group we made; if it is gone, nothing happens.
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        }
        if !self.dir.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    // Breakpoints

    fn set_breakpoints(&mut self, p: &Value) -> Value {
        let file = PathBuf::from(p["source"]["path"].as_str().unwrap_or(""));
        let old: Vec<u64> = self.breakpoints.iter().filter(|b| b.file == file).map(|b| b.id).collect();
        self.breakpoints.retain(|b| b.file != file);
        for i in 0..self.processes.len() {
            let gone: Vec<String> = self.processes[i].set.iter().filter(|(_, id)| old.contains(id)).map(|(k, _)| k.clone()).collect();
            for g in gone {
                self.processes[i].set.remove(&g);
                let _ = self.ask(i, "Debugger.removeBreakpoint", json!({"breakpointId": g}));
            }
        }
        let mut out = Vec::new();
        for b in p["breakpoints"].as_array().into_iter().flatten() {
            let id = self.next_breakpoint;
            self.next_breakpoint += 1;
            let condition = b["condition"].as_str().unwrap_or("");
            let log = b["logMessage"].as_str();
            let code = match (condition, log) {
                (c, None) => c.to_owned(),
                ("", Some(m)) => format!("__semadexLog(JSON.stringify([{id},{}])),false", message_code(m)),
                (c, Some(m)) => format!("({c})&&__semadexLog(JSON.stringify([{id},{}])),false", message_code(m)),
            };
            let line = number(&b["line"]).saturating_sub(1);
            self.breakpoints.push(Breakpoint { id, file: file.clone(), line, condition: code, bound: None });
            let b = self.breakpoints.last().expect("just added").clone();
            for i in 0..self.processes.len() {
                self.place(i, &b, None);
            }
            let bound = self.breakpoints.last().and_then(|b| b.bound);
            out.push(json!({"id": id, "verified": bound.is_some(), "line": bound.unwrap_or(line) + 1}));
        }
        json!({"breakpoints": out})
    }

    /// Sets a breakpoint in a process: in the file itself, and in all scripts made from it, or in
    /// one of them.
    fn place(&mut self, i: usize, b: &Breakpoint, only: Option<&str>) {
        let mut found: Vec<(String, u32, u32)> = Vec::new();
        for (id, s) in &self.processes[i].scripts {
            if only.is_some_and(|o| o != id) {
                continue;
            }
            if let Some((line, column)) = s.map.as_ref().and_then(|m| m.generated(&b.file, b.line)) {
                found.push((id.clone(), line, column));
            }
        }
        for (script, line, column) in found {
            let at = json!({"location": {"scriptId": script, "lineNumber": line, "columnNumber": column}, "condition": b.condition});
            if let Ok(r) = self.ask(i, "Debugger.setBreakpoint", at) {
                self.placed(i, b.id, &r["breakpointId"], &r["actualLocation"]);
            }
        }
        if only.is_none()
            && let Ok(r) = self.ask(i, "Debugger.setBreakpointByUrl", json!({"urlRegex": url_regex(&b.file), "lineNumber": b.line, "condition": b.condition}))
        {
            let id = r["breakpointId"].clone();
            self.processes[i].set.insert(id.as_str().unwrap_or("").to_owned(), b.id);
            for l in r["locations"].as_array().into_iter().flatten() {
                self.placed(i, b.id, &id, l);
            }
        }
    }

    fn placed(&mut self, i: usize, ours: u64, theirs: &Value, location: &Value) {
        self.processes[i].set.insert(theirs.as_str().unwrap_or("").to_owned(), ours);
        let (_, line, _) = self.original(i, location);
        let Some(b) = self.breakpoints.iter_mut().find(|b| b.id == ours) else { return };
        if b.bound.is_none() {
            b.bound = Some(line);
            self.event("breakpoint", json!({"reason": "changed", "breakpoint": {"id": ours, "verified": true, "line": line + 1}}));
        }
    }

    // The Node processes

    fn attach(&mut self, p: &Value) {
        let Ok(socket) = websocket::connect(p["url"].as_str().unwrap_or("")) else { return };
        let Ok(mut reader) = socket.try_clone() else { return };
        let i = self.processes.len();
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let mut r = BufReader::new(&mut reader);
            while let Some(m) = websocket::receive(&mut r) {
                if let Ok(m) = serde_json::from_str(&m) {
                    let _ = sender.send(Event::Node(i, m));
                }
            }
            let _ = sender.send(Event::NodeGone(i));
        });
        let argv: Vec<&str> = p["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let worker = p["worker"].as_u64().filter(|n| *n > 0).map_or_else(String::new, |n| format!(", worker {n}"));
        let name = format!("node {} (process {}{worker})", argv.join(" "), p["pid"]);
        self.processes.push(Process { name, socket: Some(socket), next: 1, scripts: HashMap::new(), set: HashMap::new(), early: HashSet::new(), frames: Vec::new(), step: None, pausing: false });
        self.event("thread", json!({"reason": "started", "threadId": i + 1}));
        let first = [
            ("Runtime.enable", json!({})),
            ("Runtime.addBinding", json!({"name": "__semadexLog"})),
            ("Debugger.enable", json!({})),
            ("Debugger.setAsyncCallStackDepth", json!({"maxDepth": 8})),
            ("Debugger.setPauseOnExceptions", json!({"state": self.exceptions})),
            // Steps go over Node's own code and that of packages.
            ("Debugger.setBlackboxPatterns", json!({"patterns": ["^node:", "/node_modules/"]})),
            ("Debugger.setInstrumentationBreakpoint", json!({"instrumentation": "beforeScriptWithSourceMapExecution"})),
        ];
        for (method, params) in first {
            let _ = self.ask(i, method, params);
        }
        if self.guest.is_some() {
            let code = format!("{}(require)\n//# sourceURL=/semadex/boot.cjs", SETUP.trim_end());
            let _ = self.ask(i, "Runtime.evaluate", json!({"expression": code, "includeCommandLineAPI": true, "silent": true}));
        }
        for b in self.breakpoints.clone() {
            self.place(i, &b, None);
        }
        let _ = self.ask(i, "Runtime.runIfWaitingForDebugger", json!({}));
    }

    /// Asks the inspector and waits; what else happens meanwhile is dealt with afterwards.
    fn ask(&mut self, i: usize, method: &str, params: Value) -> Result<Value, String> {
        let gone = || "the process has ended".to_owned();
        let p = self.processes.get_mut(i).ok_or_else(gone)?;
        let id = p.next;
        p.next += 1;
        let text = json!({"id": id, "method": method, "params": params}).to_string();
        websocket::send(p.socket.as_mut().ok_or_else(gone)?, &text).map_err(|_| gone())?;
        loop {
            let e = self.events.recv_timeout(Duration::from_secs(30)).map_err(|_| format!("Node does not answer {method}"))?;
            match e {
                Event::Node(j, m) if j == i && m["id"] == id => {
                    return match m["error"]["message"].as_str() {
                        Some(e) => Err(e.to_owned()),
                        None => Ok(m["result"].clone()),
                    };
                }
                // Known at once, because the answers can speak of it.
                Event::Node(j, m) if m["method"] == "Debugger.scriptParsed" => self.parsed(j, &m["params"]),
                Event::NodeGone(j) if j == i => {
                    self.later.push_back(Event::NodeGone(j));
                    self.processes[i].socket = None;
                    return Err(gone());
                }
                e => self.later.push_back(e),
            }
        }
    }

    fn parsed(&mut self, i: usize, p: &Value) {
        let url = p["url"].as_str().unwrap_or("");
        if url.is_empty() || url.starts_with("node:") {
            return;
        }
        let path = path_of(url);
        let package = url.contains("/node_modules/");
        let map = p["sourceMapURL"].as_str().filter(|m| !m.is_empty() && !package).zip(path.as_ref()).and_then(|(m, p)| SourceMap::load(p, m));
        self.processes[i].scripts.insert(p["scriptId"].as_str().unwrap_or("").to_owned(), Script { url: url.to_owned(), path, map });
    }

    fn node_says(&mut self, i: usize, m: &Value) {
        let p = &m["params"];
        match m["method"].as_str().unwrap_or("") {
            "Debugger.scriptParsed" => self.parsed(i, p),
            "Debugger.breakpointResolved" => {
                let id = p["breakpointId"].as_str().and_then(|b| self.processes[i].set.get(b)).copied();
                let own = self.processes[i].scripts.get(p["location"]["scriptId"].as_str().unwrap_or("")).is_none_or(|s| s.map.is_none());
                let early = p["breakpointId"].as_str().is_some_and(|b| self.processes[i].early.contains(b));
                if let Some(id) = id.filter(|_| own || early) {
                    self.placed(i, id, &p["breakpointId"], &p["location"]);
                }
            }
            "Debugger.paused" => self.paused(i, p),
            "Runtime.bindingCalled" if p["name"] == "__semadexLog" => {
                let said: Value = p["payload"].as_str().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
                let b = said[0].as_u64().and_then(|id| self.breakpoints.iter().find(|b| b.id == id));
                let Some((file, line)) = b.map(|b| (b.file.clone(), b.bound.unwrap_or(b.line))) else { return };
                self.event("output", json!({"category": "console", "output": format!("{}\n", said[1].as_str().unwrap_or("")), "source": {"path": file}, "line": line + 1, "data": {"breakpoint": said[0]}}));
            }
            // At its end a process waits for us to leave.
            "Runtime.executionContextDestroyed" | "NodeRuntime.waitingForDisconnect" => self.leave(i),
            _ => {}
        }
    }

    fn leave(&mut self, i: usize) {
        if let Some(s) = self.processes[i].socket.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn node_gone(&mut self, i: usize) {
        self.leave(i);
        self.processes[i].frames.clear();
        self.event("thread", json!({"reason": "exited", "threadId": i + 1}));
        if self.guest.is_some() {
            self.event("terminated", json!({}));
        }
    }

    /// The source of a place in a script, and the line and column there.
    fn original(&self, i: usize, location: &Value) -> (String, u32, u32) {
        let (line, column) = (number(&location["lineNumber"]), number(&location["columnNumber"]));
        let Some(s) = self.processes[i].scripts.get(location["scriptId"].as_str().unwrap_or("")) else { return (String::new(), line, column) };
        if let Some((file, line, column)) = s.map.as_ref().and_then(|m| m.original(line, column)) {
            return (file.display().to_string(), line, column);
        }
        (s.path.as_ref().map_or_else(|| s.url.clone(), |p| p.display().to_string()), line, column)
    }

    fn paused(&mut self, i: usize, p: &Value) {
        let reason = p["reason"].as_str().unwrap_or("");
        if reason == "instrumentation" {
            let script = p["data"]["scriptId"].as_str().unwrap_or("").to_owned();
            if self.processes[i].scripts.get(&script).is_some_and(|s| s.map.is_some()) {
                let own = self.processes[i].scripts[&script].path.clone();
                for b in self.breakpoints.clone() {
                    // Compiled in memory, under the name of its source: the lines are others.
                    if Some(&b.file) == own.as_ref() {
                        let raw: Vec<String> = self.processes[i].set.iter().filter(|(_, id)| **id == b.id).map(|(k, _)| k.clone()).collect();
                        for r in raw {
                            self.processes[i].set.remove(&r);
                            let _ = self.ask(i, "Debugger.removeBreakpoint", json!({"breakpointId": r}));
                        }
                    }
                    self.place(i, &b, Some(&script));
                }
            }
            let _ = self.ask(i, "Debugger.resume", json!({}));
            return;
        }
        let top = &p["callFrames"][0];
        if top["functionName"] == "semadexLoads" {
            self.loads(i, &top["callFrameId"]);
            let _ = self.ask(i, "Debugger.resume", json!({}));
            return;
        }
        let hit: Vec<u64> = p["hitBreakpoints"].as_array().into_iter().flatten().filter_map(|b| self.processes[i].set.get(b.as_str()?).copied()).collect();
        let mut frames = Vec::new();
        for f in p["callFrames"].as_array().into_iter().flatten() {
            let (source, line, column) = self.original(i, &f["location"]);
            let name = f["functionName"].as_str().filter(|n| !n.is_empty()).unwrap_or("(anonymous)");
            frames.push(Frame {
                id: f["callFrameId"].as_str().unwrap_or("").to_owned(),
                name: name.to_owned(),
                source,
                line,
                column,
                scopes: f["scopeChain"].as_array().cloned().unwrap_or_default(),
                this: f["this"].clone(),
            });
        }
        // A breakpoint at a line of the generated file, when the line of the source was meant.
        let top = frames.first().map(|f| (f.source.clone(), f.line)).unwrap_or_default();
        let wrong = !hit.is_empty() && hit.iter().all(|id| self.breakpoints.iter().any(|b| b.id == *id && (b.file != Path::new(&top.0) || b.bound.is_some_and(|l| l != top.1))));
        if wrong {
            let _ = self.ask(i, "Debugger.resume", json!({}));
            return;
        }
        let depth = frames.len();
        if let Some((method, source, line, from, n)) = self.processes[i].step.take()
            && hit.is_empty()
            && !matches!(reason, "exception" | "promiseRejection")
        {
            // Several places on one line are one step. So are the ones without a source.
            let same = method != "Debugger.stepOut" && top == (source.clone(), line) && depth == from;
            if (same || top.0.is_empty() || top.0.ends_with("/boot.cjs")) && n < MAX_STEPS {
                self.processes[i].step = Some((method, source, line, from, n + 1));
                let _ = self.ask(i, method, json!({}));
                return;
            }
        }
        // Node's own part of the stack says nothing about the program.
        frames.retain(|f| !f.source.is_empty() && !f.source.ends_with("/boot.cjs"));
        if frames.is_empty() {
            // An error of Node's own, which it is about to print. Or a pause in Node's code that is
            // about to call the program's.
            let on = if self.processes[i].pausing { "Debugger.stepInto" } else { "Debugger.resume" };
            let _ = self.ask(i, on, json!({}));
            return;
        }
        let mut parent = &p["asyncStackTrace"];
        while parent.is_object() {
            for f in parent["callFrames"].as_array().into_iter().flatten() {
                let (source, line, column) = self.original(i, f);
                let name = format!("async {}", f["functionName"].as_str().filter(|n| !n.is_empty()).unwrap_or("(anonymous)"));
                if source.is_empty() {
                    continue;
                }
                frames.push(Frame { id: String::new(), name, source, line, column, scopes: Vec::new(), this: Value::Null });
            }
            parent = &parent["parent"];
        }
        let asked = std::mem::take(&mut self.processes[i].pausing);
        self.processes[i].frames = frames;
        let mut body = json!({"reason": if asked { "pause" } else { "step" }, "threadId": i + 1, "allThreadsStopped": false});
        if matches!(reason, "exception" | "promiseRejection") {
            body["reason"] = json!("exception");
            body["text"] = json!(match p["data"]["description"].as_str() {
                Some(d) => d.lines().take_while(|l| !l.trim_start().starts_with("at ")).collect::<Vec<_>>().join("\n"),
                None => self.shown(i, &p["data"]),
            });
        } else if !hit.is_empty() {
            body["reason"] = json!("breakpoint");
            body["hitBreakpointIds"] = json!(hit);
        }
        self.event("stopped", body);
    }

    /// A CommonJS module with a source map is about to run.
    fn loads(&mut self, i: usize, frame: &Value) {
        let r = self.ask(i, "Debugger.evaluateOnCallFrame", json!({"callFrameId": frame, "expression": "[filename, map]", "returnByValue": true}));
        let Ok(r) = r else { return };
        let (Some(file), Some(url)) = (r["result"]["value"][0].as_str(), r["result"]["value"][1].as_str()) else { return };
        let Some(map) = SourceMap::load(Path::new(file), url) else { return };
        for b in self.breakpoints.clone() {
            let Some((line, column)) = map.generated(&b.file, b.line) else { continue };
            let at = json!({"urlRegex": url_regex(Path::new(file)), "lineNumber": line, "columnNumber": column, "condition": b.condition});
            if let Ok(r) = self.ask(i, "Debugger.setBreakpointByUrl", at)
                && let Some(id) = r["breakpointId"].as_str()
            {
                self.processes[i].set.insert(id.to_owned(), b.id);
                self.processes[i].early.insert(id.to_owned());
            }
        }
    }

    fn go(&mut self, i: usize, method: &'static str, step: bool) -> Result<(), String> {
        let p = self.processes.get_mut(i).ok_or("no such process")?;
        let Some(top) = p.frames.first() else { return Err("the program is not stopped".into()) };
        p.step = step.then(|| (method, top.source.clone(), top.line, usize::MAX, 0));
        let depth = self.depth(i);
        if let Some(s) = &mut self.processes[i].step {
            s.3 = depth;
        }
        self.processes[i].frames.clear();
        self.ask(i, method, json!({})).map(|_| ())
    }

    fn depth(&self, i: usize) -> usize {
        self.processes[i].frames.iter().filter(|f| !f.id.is_empty()).count()
    }

    // Values

    fn frame(&self, id: &Value) -> Result<(usize, usize), String> {
        let id = id.as_u64().unwrap_or(1).saturating_sub(1) as usize;
        let (i, n) = (id / 1000, id % 1000);
        let frame = self.processes.get(i).and_then(|p| p.frames.get(n)).ok_or("the program is not stopped there")?;
        if frame.id.is_empty() { Err("this call has already returned".into()) } else { Ok((i, n)) }
    }

    /// A value as Node's own `util.inspect` shows it.
    fn shown(&mut self, i: usize, v: &Value) -> String {
        if v["objectId"].is_string() {
            let call = json!({"functionDeclaration": "function(v){return __semadex.show(v)}", "objectId": v["objectId"], "arguments": [{"objectId": v["objectId"]}], "returnByValue": true, "silent": true});
            if let Ok(r) = self.ask(i, "Runtime.callFunctionOn", call)
                && let Some(t) = r["result"]["value"].as_str()
            {
                return t.to_owned();
            }
        }
        match (&v["value"], v["unserializableValue"].as_str()) {
            (Value::String(s), _) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'").replace('\n', "\\n")),
            (_, Some(u)) => u.to_owned(),
            (Value::Null, _) => v["description"].as_str().or(v["type"].as_str().filter(|t| *t == "undefined")).unwrap_or("null").to_owned(),
            (value, _) => value.to_string(),
        }
    }

    fn variables(&mut self, reference: usize) -> Result<Value, String> {
        let reference = reference.checked_sub(1).ok_or("no such scope")?;
        let (at, kind) = (reference / 10, reference % 10);
        let (i, n) = self.frame(&json!(at + 1))?;
        let frame = &self.processes[i].frames[n];
        let scopes: Vec<Value> = in_scope(&frame.scopes, kind).cloned().collect();
        let this = frame.this.clone();
        let mut out: Vec<Value> = Vec::new();
        for s in scopes {
            let call = json!({
                "functionDeclaration": "function(){return JSON.stringify(Object.getOwnPropertyNames(this).map(k=>{try{return[k,__semadex.show(this[k])]}catch(e){return[k,'(not set yet)']}}))}",
                "objectId": s["object"]["objectId"], "returnByValue": true, "silent": true,
            });
            let r = self.ask(i, "Runtime.callFunctionOn", call)?;
            let list: Value = r["result"]["value"].as_str().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
            for v in list.as_array().into_iter().flatten() {
                // An inner block hides outer names. `arguments` repeats the parameters.
                if v[0] != "arguments" && v[0] != "this" && !out.iter().any(|o| o["name"] == v[0]) {
                    out.push(json!({"name": v[0], "value": v[1], "variablesReference": 0}));
                }
            }
        }
        let plain = matches!(this["className"].as_str(), Some("Object" | "global")) || this["type"] == "undefined" || this.is_null();
        if kind == 0 && !plain {
            let value = self.shown(i, &this);
            out.insert(0, json!({"name": "this", "value": value, "variablesReference": 0}));
        }
        Ok(json!({"variables": out}))
    }
}

/// How V8's scopes are shown.
const SCOPES: [&str; 3] = ["Locals", "Closure", "Module"];

/// V8 lists the scopes from the inside out: blocks, the function, then what is around it.
fn in_scope(all: &[Value], kind: usize) -> impl Iterator<Item = &Value> {
    let is = |s: &Value, k: &[&str]| k.contains(&s["type"].as_str().unwrap_or(""));
    let own = all.iter().position(|s| is(s, &["local"])).map_or_else(|| all.iter().take_while(|s| is(s, &["block", "catch", "with", "eval"])).count(), |i| i + 1);
    all.iter().enumerate().filter(move |(i, s)| match kind {
        _ if is(s, &["global"]) => false,
        0 => *i < own,
        1 => *i >= own && !is(s, &["module", "script"]),
        2 => *i >= own && is(s, &["module", "script"]),
        _ => false,
    }).map(|(_, s)| s)
}

fn forward(r: impl std::io::Read + Send + 'static, category: &'static str, sender: Sender<Event>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut r = BufReader::new(r);
        let mut line = Vec::new();
        while r.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let text = String::from_utf8_lossy(&line).into_owned();
            if !(category == "stderr" && NOISE.iter().any(|n| text.starts_with(n))) {
                let _ = sender.send(Event::Output(category, text));
            }
            line.clear();
        }
    })
}

/// `require` names files by their path, `import` by a URL with maybe a query.
fn url_regex(p: &Path) -> String {
    format!("^({}|{}(\\?.*)?)$", escaped(&p.display().to_string()), escaped(&crate::text::uri(p)))
}

fn escaped(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if "\\^$.|?*+()[]{}/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_message_is_code() {
        assert_eq!(message_code("done"), r#""done""#);
        let code = message_code("n = {n}, o = {({a: 1}).a}!");
        assert!(code.starts_with(r#""n = "+(()=>{try{return __semadex.show(n)}"#), "{code}");
        assert!(code.contains("show(({a: 1}).a)") && code.ends_with(r#"+"!""#), "{code}");
    }
}
