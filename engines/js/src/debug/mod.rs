//! `js-engine debug`: a debug adapter for Node.js, Deno and browsers. It speaks the Debug Adapter
//! Protocol on stdin and stdout, and the Chrome DevTools Protocol to the inspector inside each
//! process, or to the browser.
//!
//! `boot.cjs`, loaded through NODE_OPTIONS, opens the inspector in every process the command
//! starts and says where it listens. So test runners and scripts that start Node work too. In a
//! process that runs already, a signal opens it. Deno opens its own.

mod browser;
mod exceptions;
mod running;
pub mod source_map;
mod websocket;

use serde_json::{Value, json};
use source_map::SourceMap;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

const BOOT: &str = include_str!("boot.cjs");
/// What the debugger needs inside a process: a function that takes `require`.
const SETUP: &str = include_str!("setup.cjs");
/// The same for a page.
const SHOW: &str = include_str!("show.js");

/// What Node's inspector says on stderr about itself.
const NOISE: [&str; 8] = [LISTENING, "Visit chrome://inspect to connect", "Deno is waiting for debugger", "Debugger session ", "For help, see: https://nodejs.org/", "Debugger attached.", "Waiting for the debugger to disconnect...", "Debugger ending on ws://"];

const LISTENING: &str = "Debugger listening on ";
/// The same of a browser.
const DEVTOOLS: &str = "DevTools listening on ";
/// When nothing has happened in a page for so long, it waits for its user.
const QUIET: Duration = Duration::from_millis(500);

const ENDED: &str = "the process has ended";

/// A step that ends on the line it began on goes on, but not forever.
const MAX_STEPS: usize = 100;

enum Event {
    Core(Value),
    CoreGone,
    /// A Node process has started and waits.
    Process(Value),
    /// From the connection with this number.
    Node(usize, Value),
    /// The connection with this number is closed.
    NodeGone(usize),
    Output(&'static str, String),
    /// There is more in the file that Bun's breakpoints log to.
    Logged,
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
    /// The last condition error reported for this breakpoint, if any.
    problem: Option<String>,
}

struct Script {
    url: String,
    path: Option<PathBuf>,
    map: Option<SourceMap>,
    /// Where the map is, for a page's script until it is about to run.
    map_url: String,
    /// The lines of its file that it takes up: a page has several in one.
    lines: (u32, u32),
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

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Node,
    /// The browser itself, which runs no code.
    Browser,
    Page,
    /// A frame, or a worker of a page.
    Part,
}

/// The number of messages that only carry one for a worker. Node takes no larger ones.
const WRAPPED: i32 = i32::MAX;

/// Node hands on what its workers say inside of messages of its own. A browser says it plainly.
fn from_worker(m: Value) -> Value {
    let said = |k: &str| m["params"][k].clone();
    match m["method"].as_str() {
        Some("NodeWorker.receivedMessageFromWorker") => {
            let mut own: Value = said("message").as_str().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
            own["sessionId"] = said("sessionId");
            own
        }
        Some("NodeWorker.detachedFromWorker") => json!({"method": "Target.detachedFromTarget", "params": {"sessionId": said("sessionId")}}),
        _ => m,
    }
}

/// One Node process, or a page in a browser.
struct Process {
    kind: Kind,
    name: String,
    /// The number of the connection, and which of those that share it this is.
    link: usize,
    session: Option<String>,
    socket: Option<TcpStream>,
    next: i64,
    scripts: HashMap<String, Script>,
    /// Selected Node internal scripts (`module_job`, `task_queues`) by scriptId.
    internal: HashMap<String, String>,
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
    /// It stops at its first line because it was started so.
    waits: bool,
    /// It is Deno.
    deno: bool,
    /// It is Bun, which tells of its scripts, but does not stop before they run.
    bun: bool,
    /// Where it stops all the same, at the first line of a file, so that breakpoints can be set.
    firsts: HashSet<String>,
    /// A page that has not come to its end yet.
    loading: bool,
    /// The browser's name for the page or frame.
    frame_id: Option<String>,
}

struct Adapter {
    events: Receiver<Event>,
    sender: Sender<Event>,
    /// Came in while waiting for something else.
    later: VecDeque<Event>,
    seq: i64,
    launch: Value,
    child: Option<u32>,
    job: Option<crate::platform::Job>,
    /// The process attached to, and whether its inspector was opened for us.
    guest: Option<(i32, bool)>,
    dir: PathBuf,
    /// How much of the file of logs is read.
    logs: usize,
    breakpoints: Vec<Breakpoint>,
    next_breakpoint: u64,
    exceptions: &'static str,
    processes: Vec<Process>,
    links: usize,
    /// The command is a browser, and what it shall open.
    browsing: bool,
    pages: Vec<String>,
    files: browser::Files,
    /// Something happened in a page since it was said to wait.
    active: bool,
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
        job: None,
        guest: None,
        dir: PathBuf::new(),
        logs: 0,
        breakpoints: Vec::new(),
        next_breakpoint: 1,
        exceptions: "none",
        processes: Vec::new(),
        links: 0,
        browsing: false,
        pages: Vec::new(),
        files: browser::Files::default(),
        active: false,
        done: false,
    };
    while !a.done {
        let e = match a.later.pop_front() {
            None if a.active => match a.events.recv_timeout(QUIET) {
                Err(RecvTimeoutError::Timeout) => {
                    a.rest();
                    continue;
                }
                e => e.ok(),
            },
            None => a.events.recv().ok(),
            e => e,
        };
        let Some(e) = e else { break };
        a.handle(e);
    }
    a.kill();
}

/// The file a script URL names.
fn path_of(url: &str) -> Option<PathBuf> {
    crate::v8::file(url)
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
            Event::Node(link, m) => {
                if let Some(i) = self.of(link, &m) {
                    self.node_says(i, &m);
                }
            }
            Event::NodeGone(link) => {
                for i in 0..self.processes.len() {
                    if self.processes[i].link == link && self.processes[i].socket.is_some() {
                        self.node_gone(i);
                    }
                }
            }
            Event::Output(category, text) => self.event("output", json!({"category": category, "output": text})),
            Event::Logged => self.read_logs(),
            Event::Exited(code) => {
                self.read_logs();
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
                "supportsTerminateRequest": true, "supportsEvaluateForHovers": true, "semadexEvaluatesWhileRunning": true,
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
                    let state = self.exception_state(i);
                    let _ = self.ask(i, "Debugger.setPauseOnExceptions", json!({"state": state}));
                }
                Ok(Value::Null)
            }
            "configurationDone" if self.guest.is_some() => self.join().map(|()| Value::Null),
            "configurationDone" => self.start().map(|()| Value::Null).map_err(|e| format!("{}: {e}", self.launch["command"][0].as_str().unwrap_or(""))),
            "threads" => {
                let open = self.processes.iter().enumerate().filter(|(_, p)| p.socket.is_some() && p.kind != Kind::Browser);
                Ok(json!({"threads": open.map(|(i, p)| json!({"id": i + 1, "name": p.name})).collect::<Vec<_>>()}))
            }
            "stackTrace" => {
                let frames = &self.processes.get(process).ok_or("no such process")?.frames;
                let list: Vec<Value> = frames.iter().enumerate().map(|(i, f)| {
                    let mut o = json!({"id": process * 1000 + i + 1, "name": f.name, "line": f.line + 1, "column": f.column + 1});
                    if Path::new(&f.source).is_absolute() {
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
                let (i, r) = if p["frameId"].is_null() {
                    let Some(done) = self.evaluate(code)? else { return Ok(json!({"result": "", "variablesReference": 0})) };
                    done
                } else {
                    let (i, n) = self.frame(&p["frameId"])?;
                    let frame = self.processes[i].frames[n].id.clone();
                    (i, self.ask(i, "Debugger.evaluateOnCallFrame", json!({"callFrameId": frame, "expression": code, "objectGroup": "semadex"}))?)
                };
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
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&self.dir)?;
        #[cfg(not(unix))]
        std::fs::create_dir(&self.dir)?;
        let boot = self.dir.join("boot.cjs");
        std::fs::write(&boot, BOOT.replace("SETUP", SETUP.trim_end()))?;
        let words: Vec<&str> = self.launch["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let env = |n: &str| self.launch["env"][n].as_str().map(str::to_owned).or_else(|| std::env::var(n).ok());
        let folder = PathBuf::from(self.launch["cwd"].as_str().unwrap_or("."));
        self.browsing = browser::is_browser(words[0]);
        let mut c = if self.browsing {
            let b = browser::command(&words, &folder, env, &self.dir.join("profile")).map_err(std::io::Error::other)?;
            self.pages = b.pages;
            let mut c = Command::new(b.program);
            c.args(b.args);
            c
        } else {
            let mut c = crate::platform::command(words[0]);
            c.args(&words[1..]);
            c
        };
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(d) = self.launch["cwd"].as_str() {
            c.current_dir(d);
        }
        if let Some(env) = self.launch["env"].as_object() {
            c.env_clear();
            #[cfg(windows)]
            for key in [
                "SystemRoot", "WINDIR", "ComSpec", "TEMP", "TMP", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "ProgramFiles",
                "ProgramFiles(x86)", "CommonProgramFiles", "OS",
            ] {
                if !env.keys().any(|k| k.eq_ignore_ascii_case(key))
                    && let Some(val) = std::env::var_os(key)
                {
                    c.env(key, val);
                }
            }
            c.envs(env.iter().filter_map(|(k, v)| Some((k, v.as_str()?))));
        }
        let mut before = self.launch["env"]["NODE_OPTIONS"].as_str().unwrap_or("").to_owned();
        if !before.contains(".pnp.cjs") && let Some(o) = self.launch["cwd"].as_str().and_then(|d| crate::pnp::node_options(Path::new(d))) {
            before = format!("{o} {before}");
        }
        // Deno may not read our file, nor write where it listens. It knows Node's option, and says it.
        let deno = Path::new(words[0]).file_stem().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("deno"));
        let ours = if deno {
            "--inspect-brk=127.0.0.1:0".to_owned()
        } else {
            format!("--require \"{}\"", crate::platform::node_options_path(&boot))
        };
        c.env("NODE_OPTIONS", format!("{before} {ours}").trim());
        // Bun's own way to load something first.
        c.env("BUN_INSPECT_PRELOAD", &boot);
        c.env("SEMADEX_DEBUG", &self.dir);
        // Its own group, so that all it started can be ended with it.
        crate::platform::isolate(&mut c);
        let job = crate::platform::Job::new();
        let mut child = c.spawn()?;
        if let Some(j) = &job {
            j.assign(&child);
        }
        self.job = job;
        self.child = Some(child.id());
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let readers = [out.map(|o| forward(o, "stdout", None, self.sender.clone())), err.map(|e| forward(e, "stderr", if self.browsing { Some(DEVTOOLS) } else { deno.then_some(LISTENING) }, self.sender.clone()))];
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let status = child.wait().ok();
            // What it wrote last is still on its way, unless a child of it goes on writing.
            let end = Instant::now() + Duration::from_millis(500);
            while readers.iter().flatten().any(|r| !r.is_finished()) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = sender.send(Event::Exited(status.and_then(|s| s.code())));
        });
        let (dir, sender) = (self.dir.clone(), self.sender.clone());
        std::thread::spawn(move || {
            let mut logs = 0;
            while let Ok(entries) = std::fs::read_dir(&dir) {
                let now = dir.join("logs").metadata().map_or(0, |m| m.len());
                if now != logs {
                    logs = now;
                    let _ = sender.send(Event::Logged);
                }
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
        let words = running::started(pid).0;
        let argv: Vec<String> = words.split(|b| *b == 0).skip(1).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
        self.attach(&json!({"url": url, "browser": url.contains("/devtools/browser/"), "pid": pid, "argv": argv}));
        if self.processes.is_empty() { Err(format!("the inspector of process {pid} does not answer")) } else { Ok(()) }
    }

    /// Lets a process that was attached to go on as it was before.
    fn let_go(&mut self) {
        let Some((_, opened)) = self.guest else { return };
        // Workers first, because they are reached through their process.
        for i in (0..self.processes.len()).rev() {
            if self.processes[i].socket.is_some() && self.processes[i].kind != Kind::Browser {
                // Without its breakpoints first, or the cleaning up could stop at one.
                let _ = self.ask(i, "Debugger.disable", json!({}));
                let _ = self.ask(i, "Runtime.evaluate", json!({"expression": format!("globalThis.__semadex?.leave({})", opened && self.processes[i].session.is_none()), "silent": true}));
            }
        }
        for i in 0..self.processes.len() {
            self.leave(i);
        }
    }

    fn kill(&mut self) {
        self.let_go();
        if let Some(j) = self.job.take() {
            j.terminate();
        }
        #[cfg(unix)]
        if let Some(pid) = self.child.take() {
            // SAFETY: a signal to a process group we made; if it is gone, nothing happens.
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        }
        #[cfg(not(unix))]
        let _ = self.child.take();
        if !self.dir.as_os_str().is_empty() {
            // A browser that is just ending may still write to its profile.
            for _ in 0..20 {
                if std::fs::remove_dir_all(&self.dir).is_ok() || !self.dir.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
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
            let condition = b["condition"].as_str().unwrap_or("").trim();
            let log = b["logMessage"].as_str();
            let catch = format!("const __w=String(__e);if((globalThis.__semadexF??={{}})[{id}]!==__w){{globalThis.__semadexF[{id}]=__w;globalThis.__semadexLog(JSON.stringify([{id},null,__w]))}}");
            let code = match (condition, log) {
                ("", None) => String::new(),
                (c, None) => format!("try{{!!({c}\n)}}catch(__e){{{catch};false}}"),
                ("", Some(m)) => format!("globalThis.__semadexLog(JSON.stringify([{id},{}])),false", message_code(m)),
                (c, Some(m)) => format!("try{{if({c}\n)globalThis.__semadexLog(JSON.stringify([{id},{}]));false}}catch(__e){{{catch};false}}", message_code(m)),
            };
            let line = number(&b["line"]).saturating_sub(1);
            self.breakpoints.push(Breakpoint { id, file: file.clone(), line, condition: code, bound: None, problem: None });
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
        let (page, bun) = (self.processes[i].kind != Kind::Node, self.processes[i].bun);
        for (id, s) in &self.processes[i].scripts {
            if only.is_some_and(|o| o != id) {
                continue;
            }
            if page && s.map.is_none() && s.path.as_ref() == Some(&b.file) && (s.lines.0..=s.lines.1).contains(&b.line) {
                found.push((id.clone(), b.line, 0));
            }
            if let Some((line, column)) = s.map.as_ref().and_then(|m| m.generated(&b.file, b.line)) {
                found.push((id.clone(), line, column));
            }
        }
        if bun && only.is_none() && found.is_empty() {
            self.first(i, &url_regex(&b.file));
        }
        for (script, line, column) in found {
            let at = json!({"location": {"scriptId": script, "lineNumber": line, "columnNumber": column}, "condition": b.condition});
            if let Ok(r) = self.ask(i, "Debugger.setBreakpoint", at) {
                self.placed(i, b.id, &r["breakpointId"], &r["actualLocation"]);
            }
        }
        // Deno compiles in memory, under the name of the source: its lines are others.
        let compiled = self.processes[i].scripts.values().any(|s| s.map.is_some() && s.path.as_ref() == Some(&b.file));
        if only.is_none()
            && !compiled
            && !page
            && !bun
            && let Ok(r) = self.ask(i, "Debugger.setBreakpointByUrl", json!({"urlRegex": url_regex(&b.file), "lineNumber": b.line, "condition": b.condition}))
        {
            let id = r["breakpointId"].clone();
            self.processes[i].set.insert(id.as_str().unwrap_or("").to_owned(), b.id);
            for l in r["locations"].as_array().into_iter().flatten() {
                self.placed(i, b.id, &id, l);
            }
        }
    }

    fn first(&mut self, i: usize, url: &str) {
        let r = self.ask(i, "Debugger.setBreakpointByUrl", json!({"urlRegex": url, "lineNumber": 0, "columnNumber": 0, "condition": ""}));
        if let Some(id) = r.ok().and_then(|r| r["breakpointId"].as_str().map(str::to_owned)) {
            self.processes[i].firsts.insert(id);
        }
    }

    fn placed(&mut self, i: usize, ours: u64, theirs: &Value, location: &Value) {
        self.processes[i].set.insert(theirs.as_str().unwrap_or("").to_owned(), ours);
        let (_, line, _) = self.original(i, location);
        let Some(b) = self.breakpoints.iter_mut().find(|b| b.id == ours) else { return };
        if b.bound.is_none() {
            b.bound = Some(line);
            let mut bp = json!({"id": ours, "verified": true, "line": line + 1});
            if let Some(problem) = &b.problem {
                bp["message"] = json!(problem);
            }
            self.event("breakpoint", json!({"reason": "changed", "breakpoint": bp}));
        }
    }

    // The Node processes

    /// The one that a message on a connection comes from.
    fn of(&self, link: usize, m: &Value) -> Option<usize> {
        self.processes.iter().position(|p| p.link == link && p.session.as_deref() == m["sessionId"].as_str())
    }

    /// Connects to an inspector, and gives the number of the connection.
    fn connect(&mut self, url: &str) -> Option<(usize, TcpStream)> {
        let socket = websocket::connect(url).ok()?;
        let mut reader = socket.try_clone().ok()?;
        self.links += 1;
        let (link, sender) = (self.links, self.sender.clone());
        std::thread::spawn(move || {
            let mut r = BufReader::new(&mut reader);
            while let Some(m) = websocket::receive(&mut r) {
                if let Ok(m) = serde_json::from_str(&m) {
                    let _ = sender.send(Event::Node(link, from_worker(m)));
                }
            }
            let _ = sender.send(Event::NodeGone(link));
        });
        Some((link, socket))
    }

    fn add(&mut self, kind: Kind, name: String, link: usize, session: Option<String>, socket: TcpStream) -> usize {
        self.processes.push(Process {
            kind,
            name,
            link,
            session,
            socket: Some(socket),
            next: 1,
            scripts: HashMap::new(),
            internal: HashMap::new(),
            set: HashMap::new(),
            early: HashSet::new(),
            frames: Vec::new(),
            step: None,
            pausing: false,
            waits: false,
            deno: false,
            bun: false,
            firsts: HashSet::new(),
            loading: false,
            frame_id: None,
        });
        self.processes.len() - 1
    }

    /// What pause-on-exceptions mode to tell V8 for process `i`.
    /// Node evaluates ES modules inside `ModuleJob.run`'s `try/catch`, so V8 treats uncaught ESM
    /// throws as caught. Listening to `"all"` on Node (with `node:` and `/node_modules/` blackboxed)
    /// lets `paused` stop on uncaught ESM throws while resuming real user catches.
    fn exception_state(&self, i: usize) -> &'static str {
        let p = &self.processes[i];
        if self.exceptions == "uncaught" && p.kind == Kind::Node && !p.bun && !p.deno {
            "all"
        } else {
            self.exceptions
        }
    }

    fn attach(&mut self, p: &Value) {
        if let Some(profile) = p["profile"].as_str() {
            // A browser says there where it listens.
            let (port, ready, sender) = (Path::new(profile).join("DevToolsActivePort"), p["ready"].clone(), self.sender.clone());
            std::thread::spawn(move || {
                for _ in 0..1000 {
                    if let Some((port, path)) = std::fs::read_to_string(&port).ok().as_deref().and_then(|t| t.split_once('\n')).filter(|(_, p)| !p.is_empty()) {
                        let _ = sender.send(Event::Process(json!({"url": format!("ws://127.0.0.1:{port}{}", path.trim()), "browser": true, "ready": ready})));
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            return;
        }
        let Some((link, socket)) = self.connect(p["url"].as_str().unwrap_or("")) else { return };
        if p["browser"] == true {
            let root = self.launch["cwd"].as_str().map(PathBuf::from).or_else(|| std::env::current_dir().ok()).unwrap_or_default();
            self.files = browser::Files::new(&root);
            let i = self.add(Kind::Browser, "browser".into(), link, None, socket);
            // It tells of each page there is and will be, and new ones wait for us.
            let _ = self.ask(i, "Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}));
            if let Some(f) = p["ready"].as_str() {
                let _ = std::fs::write(f, "");
            }
            return;
        }
        let argv: Vec<&str> = p["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let worker = p["worker"].as_u64().filter(|n| *n > 0).map_or_else(String::new, |n| format!(", worker {n}"));
        let deno = p["pid"].is_null();
        let bun = p["bun"].is_string();
        let name = if deno { "deno".into() } else { format!("{} {} (process {}{worker})", if bun { "bun" } else { "node" }, argv.join(" "), p["pid"]) };
        let i = self.add(Kind::Node, name, link, None, socket);
        self.processes[i].waits = deno;
        self.processes[i].deno = deno;
        self.processes[i].bun = bun;
        self.begin(i);
        if self.guest.is_some() && !deno && !bun {
            // It tells of the workers there are and will be, and new ones wait for us.
            let _ = self.ask(i, "NodeWorker.enable", json!({"waitForDebuggerOnStart": true}));
        }
    }

    /// Readies a process or worker, and lets it run.
    fn begin(&mut self, i: usize) {
        let (deno, bun) = (self.processes[i].waits, self.processes[i].bun);
        self.event("thread", json!({"reason": "started", "threadId": i + 1}));
        let state = self.exception_state(i);
        let first = [
            ("Runtime.enable", json!({})),
            ("Runtime.addBinding", json!({"name": "__semadexLog"})),
            ("Debugger.enable", json!({})),
            ("Debugger.setAsyncCallStackDepth", json!({"maxDepth": 8})),
            ("Debugger.setPauseOnExceptions", json!({"state": state})),
            // Steps go over Node's own code and that of packages.
            ("Debugger.setBlackboxPatterns", json!({"patterns": ["^node:", "/node_modules/"]})),
            ("Debugger.setInstrumentationBreakpoint", json!({"instrumentation": "beforeScriptWithSourceMapExecution"})),
        ];
        for (method, params) in first {
            let _ = self.ask(i, method, params);
        }
        if self.guest.is_some() || deno {
            let code = format!("{}(globalThis.process.getBuiltinModule ?? require)\n//# sourceURL=/semadex/boot.cjs", SETUP.trim_end());
            let _ = self.ask(i, "Runtime.evaluate", json!({"expression": code, "includeCommandLineAPI": true, "silent": true}));
        }
        if bun && !self.breakpoints.is_empty() {
            // The first line of the program runs when all it imports is there.
            self.first(i, r"^(file:\/\/)?\/(?!.*\/node_modules\/).*$");
        }
        for b in self.breakpoints.clone() {
            self.place(i, &b, None);
        }
        let _ = self.ask(i, "Runtime.runIfWaitingForDebugger", json!({}));
    }

    /// Sends a request, and gives its number.
    fn send(&mut self, i: usize, method: &str, params: Value) -> Result<i64, String> {
        let gone = || ENDED.to_owned();
        let p = self.processes.get_mut(i).ok_or_else(gone)?;
        let mut m = json!({"id": p.next, "method": method, "params": params});
        if let Some(s) = &p.session {
            if p.kind == Kind::Node {
                // The answer to this one says nothing, and its number is no one's.
                m = json!({"id": WRAPPED, "method": "NodeWorker.sendMessageToWorker", "params": {"sessionId": s, "message": m.to_string()}});
            } else {
                m["sessionId"] = json!(s);
            }
        }
        p.next += 1;
        websocket::send(p.socket.as_mut().ok_or_else(gone)?, &m.to_string()).map_err(|_| gone())?;
        Ok(p.next - 1)
    }

    /// Asks the inspector and waits; what else happens meanwhile is dealt with afterwards.
    fn ask(&mut self, i: usize, method: &str, params: Value) -> Result<Value, String> {
        let gone = || ENDED.to_owned();
        let id = self.send(i, method, params)?;
        let (link, session) = (self.processes[i].link, self.processes[i].session.clone());
        loop {
            let e = self.events.recv_timeout(Duration::from_secs(30)).map_err(|_| format!("no answer to {method}"))?;
            match e {
                Event::Node(l, m) if l == link && m["id"] == id && m["sessionId"].as_str() == session.as_deref() => {
                    return match m["error"]["message"].as_str() {
                        Some(e) => Err(e.to_owned()),
                        None => Ok(m["result"].clone()),
                    };
                }
                // Known at once, because the answers can speak of it.
                Event::Node(l, m) if m["method"] == "Debugger.scriptParsed" => {
                    if let Some(j) = self.of(l, &m) {
                        self.parsed(j, &m["params"]);
                    }
                }
                // Another document. Handled later, it would forget the scripts that came after it.
                Event::Node(l, m) if m["method"] == "Runtime.executionContextsCleared" => {
                    self.later.retain(|e| !matches!(e, Event::Node(k, o) if *k == l && o["sessionId"] == m["sessionId"] && o["method"] == "Debugger.paused"));
                    if let Some(j) = self.of(l, &m) {
                        self.node_says(j, &m);
                    }
                }
                Event::NodeGone(l) if l == link => {
                    self.later.push_back(Event::NodeGone(l));
                    return Err(gone());
                }
                // A page stops before every script, also before the one we ask it to run.
                Event::Node(l, m) if m["method"] == "Debugger.paused" && m["params"]["reason"] == "instrumentation" && m["params"]["data"]["url"].as_str().is_none_or(str::is_empty) => {
                    if let Some(j) = self.of(l, &m) {
                        let _ = self.send(j, "Debugger.resume", json!({}));
                    }
                }
                // A page that is closed answers nothing more.
                Event::Node(l, m) if l == link && m["method"] == "Target.detachedFromTarget" && session.is_some() && m["params"]["sessionId"].as_str() == session.as_deref() => {
                    self.later.push_back(Event::Node(l, m));
                    return Err(gone());
                }
                e => self.later.push_back(e),
            }
        }
    }

    fn parsed(&mut self, i: usize, p: &Value) {
        let url = p["url"].as_str().unwrap_or("");
        if url == "node:internal/modules/esm/module_job" || url == "node:internal/process/task_queues" {
            let id = p["scriptId"].as_str().unwrap_or("").to_owned();
            self.processes[i].internal.insert(id, url.to_owned());
            return;
        }
        if url.is_empty() || url.starts_with("node:") || url.starts_with("bun:") {
            return;
        }
        let lines = (number(&p["startLine"]), number(&p["endLine"]));
        let id = p["scriptId"].as_str().unwrap_or("").to_owned();
        if self.processes[i].kind != Kind::Node {
            self.active = true;
            let package = url.contains("/node_modules/") || url.starts_with("chrome-extension:");
            let path = if package { None } else { self.files.find(&browser::path_in(url), None) };
            let map_url = if package { "" } else { p["sourceMapURL"].as_str().unwrap_or("") }.to_owned();
            self.processes[i].scripts.insert(id, Script { url: url.to_owned(), path, map: None, map_url, lines });
            return;
        }
        let path = path_of(url);
        let package = url.contains("/node_modules/");
        let map = p["sourceMapURL"].as_str().filter(|m| !m.is_empty() && !package).zip(path.as_ref()).and_then(|(m, p)| SourceMap::load(p, m));
        let map = map.map(|mut m| {
            // Bun names the file from its own root.
            if self.processes[i].bun && let ([source], Some(p)) = (&mut m.sources[..], &path) {
                source.clone_from(p);
            }
            m
        });
        self.processes[i].scripts.insert(id, Script { url: url.to_owned(), path, map, map_url: String::new(), lines });
    }

    fn node_says(&mut self, i: usize, m: &Value) {
        let p = &m["params"];
        match m["method"].as_str().unwrap_or("") {
            "Debugger.scriptParsed" => {
                self.parsed(i, p);
                if self.processes[i].bun && let Some(script) = p["scriptId"].as_str() {
                    for b in self.breakpoints.clone() {
                        self.place(i, &b, Some(script));
                    }
                }
            }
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
                self.logged(p["payload"].as_str().unwrap_or(""));
            }
            // A condition or a log that can't be worked out. It would be as if the breakpoint was never reached.
            "Runtime.exceptionThrown" if self.condition_exception(i, p) => {}
            "NodeWorker.attachedToWorker" => {
                let (info, id) = (&p["workerInfo"], p["sessionId"].as_str().map(str::to_owned));
                let Some(socket) = self.processes[i].socket.as_ref().and_then(|s| s.try_clone().ok()) else { return };
                let name = format!("node worker {} ({})", info["workerId"].as_str().unwrap_or(""), info["url"].as_str().unwrap_or(""));
                let j = self.add(Kind::Node, name, self.processes[i].link, id, socket);
                self.processes[j].waits = p["waitingForDebugger"] == true;
                self.begin(j);
            }
            "Target.detachedFromTarget" if self.processes[i].kind == Kind::Node => {
                let of = |x: &Process| x.session.is_some() && x.session.as_deref() == p["sessionId"].as_str() && x.socket.is_some();
                if let Some(j) = self.processes.iter().position(of) {
                    self.node_gone(j);
                }
            }
            // At its end a process waits for us to leave.
            "Runtime.executionContextDestroyed" | "NodeRuntime.waitingForDisconnect" if self.processes[i].kind == Kind::Node => self.leave(i),
            _ if self.processes[i].kind != Kind::Node => self.browser_says(i, m),
            _ => {}
        }
    }

    /// Handles a V8 exception thrown while compiling or evaluating a breakpoint condition.
    fn condition_exception(&mut self, i: usize, p: &Value) -> bool {
        let d = &p["exceptionDetails"];
        let Some(frames) = d["stackTrace"]["callFrames"].as_array() else { return false };
        let frame = if frames.first().is_some_and(|f| f["functionName"] == "eval" && f["url"] == "") {
            frames.get(1)
        } else if d["text"].as_str() == Some("") && d["scriptId"].as_str().is_some_and(|id| !self.processes[i].scripts.contains_key(id)) {
            frames.first()
        } else {
            None
        };
        let Some(frame) = frame else { return false };
        let (file, line, _) = self.original(i, frame);
        let ids: Vec<u64> = self
            .breakpoints
            .iter()
            .filter(|b| b.file.to_str() == Some(&file) && !b.condition.is_empty() && b.bound.unwrap_or(b.line) == line)
            .map(|b| b.id)
            .collect();
        if ids.is_empty() {
            return false;
        }
        let why = d["exception"]["description"].as_str().or(d["text"].as_str()).unwrap_or("").to_owned();
        for id in ids {
            self.report_condition_error(id, &why);
        }
        true
    }

    fn report_condition_error(&mut self, id: u64, why: &str) {
        let why = why.lines().next().unwrap_or("").trim();
        if why.is_empty() {
            return;
        }
        let hint = if why.starts_with("ReferenceError") { ". A function can only see the outer variables that it uses itself" } else { "" };
        let message = format!("the condition could not be evaluated at least once, which counts as not fulfilled: {why}{hint}");
        let Some(b) = self.breakpoints.iter_mut().find(|b| b.id == id) else { return };
        if b.problem.as_deref() == Some(&message) {
            return;
        }
        b.problem = Some(message.clone());
        let line = b.bound.unwrap_or(b.line) + 1;
        self.event("breakpoint", json!({"reason": "changed", "breakpoint": {"id": id, "verified": true, "line": line, "message": message}}));
    }

    /// What a breakpoint logs: its number, and the text (or a condition error in element 2).
    fn logged(&mut self, said: &str) {
        let said: Value = serde_json::from_str(said).unwrap_or_default();
        if let (Some(id), Some(why)) = (said[0].as_u64(), said[2].as_str()) {
            self.report_condition_error(id, why);
            return;
        }
        let b = said[0].as_u64().and_then(|id| self.breakpoints.iter().find(|b| b.id == id));
        let Some((file, line)) = b.map(|b| (b.file.clone(), b.bound.unwrap_or(b.line))) else { return };
        self.event("output", json!({"category": "console", "output": format!("{}\n", said[1].as_str().unwrap_or("")), "source": {"path": file}, "line": line + 1, "data": {"breakpoint": said[0]}}));
    }

    fn read_logs(&mut self) {
        let Ok(all) = std::fs::read(self.dir.join("logs")) else { return };
        let new = all.get(self.logs..).unwrap_or_default();
        let Some(end) = new.iter().rposition(|b| *b == b'\n') else { return };
        self.logs += end + 1;
        for l in String::from_utf8_lossy(&new[..end]).lines() {
            self.logged(l);
        }
    }

    fn leave(&mut self, i: usize) {
        if let Some(s) = self.processes[i].socket.take() {
            // Pages share theirs with the browser.
            if self.processes[i].session.is_none() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn node_gone(&mut self, i: usize) {
        self.leave(i);
        self.processes[i].frames.clear();
        self.event("thread", json!({"reason": "exited", "threadId": i + 1}));
        if self.guest.is_some() && self.processes.iter().all(|p| p.socket.is_none()) {
            self.event("terminated", json!({}));
        }
    }

    // Browsers

    /// Another page, frame or worker.
    fn page(&mut self, i: usize, p: &Value) {
        let (kind, url) = (p["targetInfo"]["type"].as_str().unwrap_or(""), p["targetInfo"]["url"].as_str().unwrap_or(""));
        let Some(socket) = self.processes[i].socket.as_ref().and_then(|s| s.try_clone().ok()) else { return };
        let session = p["sessionId"].as_str().map(str::to_owned);
        let link = self.processes[i].link;
        let ours = matches!(kind, "page" | "iframe" | "worker" | "shared_worker" | "service_worker") && !url.starts_with("chrome-extension:");
        let is = match (ours, kind) {
            (true, "page") => Kind::Page,
            (true, _) => Kind::Part,
            _ => Kind::Browser,
        };
        let j = self.add(is, format!("{kind} {url}"), link, session, socket);
        if !ours {
            let _ = self.ask(j, "Runtime.runIfWaitingForDebugger", json!({}));
            return;
        }
        if matches!(kind, "page" | "iframe") {
            self.processes[j].frame_id = p["targetInfo"]["targetId"].as_str().map(str::to_owned);
        }
        self.event("thread", json!({"reason": "started", "threadId": j + 1}));
        let first = [
            ("Runtime.enable", json!({})),
            ("Runtime.addBinding", json!({"name": "__semadexLog"})),
            ("Page.enable", json!({})),
            ("Page.addScriptToEvaluateOnNewDocument", json!({"source": SHOW})),
            ("Runtime.evaluate", json!({"expression": SHOW, "silent": true})),
            ("Debugger.enable", json!({})),
            ("Debugger.setAsyncCallStackDepth", json!({"maxDepth": 8})),
            ("Debugger.setPauseOnExceptions", json!({"state": self.exceptions})),
            ("Debugger.setBlackboxPatterns", json!({"patterns": ["/node_modules/", "/@vite/", "/@react-refresh", "^chrome-extension:"]})),
            ("Debugger.setInstrumentationBreakpoint", json!({"instrumentation": "beforeScriptExecution"})),
            ("Log.enable", json!({})),
            ("Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true})),
        ];
        for (method, params) in first {
            let _ = self.ask(j, method, params);
        }
        // What a page that was open before has loaded.
        let scripts: Vec<String> = self.processes[j].scripts.keys().cloned().collect();
        for s in scripts {
            self.load_map(j, &s);
        }
        for b in self.breakpoints.clone() {
            self.place(j, &b, None);
        }
        let _ = self.ask(j, "Runtime.runIfWaitingForDebugger", json!({}));
        self.active = true;
        if kind == "page" && self.browsing {
            let pages = std::mem::take(&mut self.pages);
            let mut pages = pages.iter();
            if let Some(url) = pages.next() {
                self.processes[j].loading = true;
                match self.ask(j, "Page.navigate", json!({"url": url})) {
                    Ok(r) if r["errorText"].is_string() => self.told(&format!("{url}: {}", r["errorText"].as_str().unwrap_or(""))),
                    Ok(_) => return self.others(i, pages),
                    Err(e) => self.told(&e),
                }
                self.processes[j].loading = false;
            }
        }
    }

    fn others<'a>(&mut self, browser: usize, pages: impl Iterator<Item = &'a String>) {
        for url in pages {
            let _ = self.ask(browser, "Target.createTarget", json!({"url": url}));
        }
    }

    fn told(&mut self, text: &str) {
        self.event("output", json!({"category": "stdout", "output": format!("{text}\n")}));
    }

    fn browser_says(&mut self, i: usize, m: &Value) {
        let p = &m["params"];
        match m["method"].as_str().unwrap_or("") {
            "Target.attachedToTarget" => self.page(i, p),
            "Target.detachedFromTarget" => {
                if let Some(j) = self.processes.iter().position(|x| x.session.is_some() && x.session.as_deref() == p["sessionId"].as_str() && x.socket.is_some()) {
                    self.node_gone(j);
                }
            }
            "Page.frameStartedNavigating" => self.processes[i].loading = true,
            "Page.loadEventFired" => {
                self.processes[i].loading = false;
                self.active = true;
            }
            // Another document. What it was stopped in is gone.
            "Runtime.executionContextsCleared" => {
                self.processes[i].scripts.clear();
                if !std::mem::take(&mut self.processes[i].frames).is_empty() {
                    self.event("continued", json!({"threadId": i + 1, "allThreadsContinued": false}));
                }
            }
            "Runtime.consoleAPICalled" => {
                self.active = true;
                let kind = p["type"].as_str().unwrap_or("log");
                let mut words = Vec::new();
                let mut args = p["args"].as_array().into_iter().flatten();
                while let Some(a) = args.next() {
                    match a["value"].as_str() {
                        // Styles say nothing here.
                        Some(t) if words.is_empty() && t.contains("%c") => {
                            args.by_ref().take(t.matches("%c").count()).for_each(drop);
                            words.push(t.replace("%c", ""));
                        }
                        Some(t) => words.push(t.to_owned()),
                        None => words.push(self.shown(i, a)),
                    }
                }
                if !matches!(kind, "debug" | "startGroup" | "startGroupCollapsed" | "endGroup" | "clear") {
                    let before = if kind == "log" { String::new() } else { format!("console.{kind}: ") };
                    self.told(&format!("{before}{}", words.join(" ")));
                }
            }
            "Runtime.exceptionThrown" => {
                let e = &p["exceptionDetails"];
                let text = e["exception"]["description"].as_str().map_or_else(|| self.shown(i, &e["exception"]), |d| d.lines().take_while(|l| !l.trim_start().starts_with("at ")).collect::<Vec<_>>().join("\n"));
                let frames = e["stackTrace"]["callFrames"].as_array().cloned().unwrap_or_default();
                let at = frames.iter().map(|f| self.original(i, f)).find(|(file, ..)| Path::new(file).is_absolute() && !file.replace('\\', "/").contains("/node_modules/"));
                let at = at.map_or_else(String::new, |(file, line, _)| format!(" at {file}:{}", line + 1));
                self.told(&format!("{} {text}{at}", e["text"].as_str().filter(|t| !t.is_empty()).unwrap_or("Uncaught")));
            }
            "Log.entryAdded" if p["entry"]["level"] == "error" => {
                let (text, url) = (p["entry"]["text"].as_str().unwrap_or(""), p["entry"]["url"].as_str().unwrap_or(""));
                // Browsers ask for it on their own.
                if !url.ends_with("/favicon.ico") {
                    self.told(&format!("{text} {url}"));
                }
            }
            _ => {}
        }
    }

    /// Nothing happens any more: whoever waits for a stop can do something with the page.
    fn rest(&mut self) {
        self.active = false;
        let pages = || self.processes.iter().filter(|p| p.kind == Kind::Page && p.socket.is_some());
        if self.browsing && pages().next().is_some() && pages().all(|p| !p.loading && p.frames.is_empty()) {
            self.event("semadex/waiting", json!({}));
        }
    }

    /// Reads the source map of a page's script, from the project if it is there, else as the page would.
    fn load_map(&mut self, i: usize, script: &str) {
        let Some(s) = self.processes[i].scripts.get_mut(script) else { return };
        let (url, map_url, path) = (s.url.clone(), std::mem::take(&mut s.map_url), s.path.clone());
        if map_url.is_empty() {
            return;
        }
        let (text, base) = if let Some((kind, data)) = map_url.strip_prefix("data:").and_then(|d| d.split_once(',')) {
            (source_map::inline(kind, data), url)
        } else {
            let base = if map_url.contains("://") {
                map_url
            } else {
                let origin = url.find("://").and_then(|n| url[n + 3..].find('/').map(|m| &url[..n + 3 + m])).unwrap_or("");
                format!("{origin}{}", browser::beside(&url, "", &map_url))
            };
            let near = path.and_then(|p| std::fs::read_to_string(p.with_file_name(Path::new(&browser::path_in(&base)).file_name()?)).ok());
            (near.or_else(|| self.fetch(i, &base)), base)
        };
        let Some(text) = text else { return };
        let files = std::cell::RefCell::new(&mut self.files);
        let map = SourceMap::parse(&text, |root, source, text| {
            let path = browser::beside(&base, root, source);
            files.borrow_mut().find(&path, text).unwrap_or_else(|| PathBuf::from(source))
        });
        if let Some(s) = self.processes[i].scripts.get_mut(script) {
            s.map = map;
        }
    }

    fn fetch(&mut self, i: usize, url: &str) -> Option<String> {
        let mut ask = json!({"url": url, "options": {"disableCache": false, "includeCredentials": true}});
        if let Some(f) = &self.processes[i].frame_id {
            ask["frameId"] = json!(f);
        }
        let r = self.ask(i, "Network.loadNetworkResource", ask).ok()?;
        let stream = r["resource"]["stream"].as_str().filter(|_| r["resource"]["success"] == true)?.to_owned();
        let mut out = Vec::new();
        loop {
            let part = self.ask(i, "IO.read", json!({"handle": stream, "size": 1 << 20})).ok()?;
            let data = part["data"].as_str().unwrap_or("");
            if part["base64Encoded"] == true { out.extend(source_map::base64(data)?) } else { out.extend(data.as_bytes()) }
            if part["eof"] == true || data.is_empty() {
                let _ = self.ask(i, "IO.close", json!({"handle": stream}));
                return String::from_utf8(out).ok();
            }
        }
    }

    /// Runs code while the program runs. `None` if that made it stop somewhere, before it was done.
    fn evaluate(&mut self, code: &str) -> Result<Option<(usize, Value)>, String> {
        let last = |k: Kind| self.processes.iter().rposition(|p| p.kind == k && p.socket.is_some() && (k == Kind::Page || p.session.is_none()));
        let i = last(Kind::Page).or_else(|| last(Kind::Node)).ok_or("nothing that could run it is there yet")?;
        self.active |= self.processes[i].kind == Kind::Page;
        let id = self.send(i, "Runtime.evaluate", json!({"expression": code, "objectGroup": "semadex", "awaitPromise": true, "replMode": code.contains("await "), "userGesture": true, "includeCommandLineAPI": true}))?;
        let (link, session) = (self.processes[i].link, self.processes[i].session.clone());
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let known = self.later.iter().position(|e| !matches!(e, Event::Core(_) | Event::CoreGone));
            let e = match known.and_then(|n| self.later.remove(n)) {
                Some(e) => e,
                None => self.events.recv_timeout(end.saturating_duration_since(Instant::now())).map_err(|_| "it takes longer than 20 seconds; it goes on".to_owned())?,
            };
            match e {
                Event::Node(l, m) if l == link && m["id"] == id && m["sessionId"].as_str() == session.as_deref() => {
                    return match m["error"]["message"].as_str() {
                        Some(e) => Err(e.to_owned()),
                        None => Ok(Some((i, m["result"].clone()))),
                    };
                }
                Event::CoreGone => {
                    self.done = true;
                    return Ok(None);
                }
                Event::Core(m) => self.later.push_back(Event::Core(m)),
                e => self.handle(e),
            }
            if !self.processes[i].frames.is_empty() {
                return Ok(None);
            }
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
            if self.processes[i].kind != Kind::Node {
                self.load_map(i, &script);
                for b in self.breakpoints.clone() {
                    self.place(i, &b, Some(&script));
                }
                self.active = true;
            } else if self.processes[i].scripts.get(&script).is_some_and(|s| s.map.is_some()) {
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
        let firsts: Vec<String> = p["hitBreakpoints"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|b| self.processes[i].firsts.contains(*b)).map(str::to_owned).collect();
        if !firsts.is_empty() {
            for f in firsts {
                self.processes[i].firsts.remove(&f);
                let _ = self.ask(i, "Debugger.removeBreakpoint", json!({"breakpointId": f}));
            }
            let _ = self.ask(i, "Debugger.resume", json!({}));
            return;
        }
        let hit: Vec<u64> = p["hitBreakpoints"].as_array().into_iter().flatten().filter_map(|b| self.processes[i].set.get(b.as_str()?).copied()).collect();
        if std::mem::take(&mut self.processes[i].waits) && hit.is_empty() {
            let _ = self.ask(i, "Debugger.resume", json!({}));
            return;
        }
        if matches!(reason, "exception" | "promiseRejection")
            && self.exceptions == "uncaught"
            && p["data"]["uncaught"] != true
            && !self.is_esm_uncaught(i, reason, p)
        {
            let _ = self.ask(i, "Debugger.resume", json!({}));
            return;
        }
        let mut frames = Vec::new();
        for f in p["callFrames"].as_array().into_iter().flatten() {
            let (source, line, column) = self.original(i, &f["location"]);
            let name = f["functionName"].as_str().filter(|n| !n.is_empty()).unwrap_or("(anonymous)");
            let mut scopes = f["scopeChain"].as_array().cloned().unwrap_or_default();
            if self.processes[i].bun {
                bun_scopes(&mut scopes, f["functionName"].as_str().unwrap_or(""));
            }
            frames.push(Frame {
                id: f["callFrameId"].as_str().unwrap_or("").to_owned(),
                name: name.to_owned(),
                source,
                line,
                column,
                scopes,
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
        if self.processes[i].bun {
            self.read_logs();
        }
        self.active = false;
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

    /// Whether an exception V8 marked as caught is actually uncaught in user code and only
    /// caught by Node's ES module loader (`ModuleJob.run`).
    fn is_esm_uncaught(&self, i: usize, reason: &str, p: &Value) -> bool {
        let proc = &self.processes[i];
        let script_of = |loc: &Value| proc.scripts.get(loc["scriptId"].as_str().unwrap_or(""));
        let internal_of = |loc: &Value| proc.internal.get(loc["scriptId"].as_str().unwrap_or("")).map(String::as_str);
        let is_user = |s: &Script| s.path.is_some() && !s.url.contains("/node_modules/") && !s.url.ends_with("/boot.cjs");

        let call_frames = p["callFrames"].as_array().map(Vec::as_slice).unwrap_or_default();
        let mut sync_user: Vec<(&Path, u32, u32)> = Vec::new();
        let mut next_after_user: Option<usize> = None;
        for (idx, f) in call_frames.iter().enumerate() {
            let loc = &f["location"];
            match script_of(loc) {
                Some(s) if is_user(s) => {
                    if let Some(path) = &s.path {
                        sync_user.push((path.as_path(), number(&loc["lineNumber"]), number(&loc["columnNumber"])));
                    }
                }
                _ if sync_user.is_empty() => continue,
                _ => {
                    next_after_user = Some(idx);
                    break;
                }
            }
        }
        if sync_user.is_empty() {
            return false;
        }
        let after_url = next_after_user.and_then(|idx| internal_of(&call_frames[idx]["location"]));
        let esm_direct = after_url == Some("node:internal/modules/esm/module_job");
        let esm_async = !esm_direct
            && call_frames[next_after_user.unwrap_or(call_frames.len())..]
                .iter()
                .all(|f| internal_of(&f["location"]) == Some("node:internal/process/task_queues"))
            && {
                let mut found_esm = false;
                let mut parent = &p["asyncStackTrace"];
                'walk: while parent.is_object() {
                    for f in parent["callFrames"].as_array().into_iter().flatten() {
                        if internal_of(f) == Some("node:internal/modules/esm/module_job") {
                            found_esm = true;
                            break 'walk;
                        }
                        if internal_of(f) == Some("node:internal/process/task_queues") || script_of(f).is_some_and(is_user) {
                            continue;
                        }
                        break 'walk;
                    }
                    parent = &parent["parent"];
                }
                found_esm
            };
        if !esm_direct && !esm_async {
            return false;
        }
        let check_promise = reason == "promiseRejection";
        for (path, line, col) in sync_user {
            if exceptions::is_caught(path, line, col, check_promise) {
                return false;
            }
        }
        let mut parent = &p["asyncStackTrace"];
        while parent.is_object() {
            for f in parent["callFrames"].as_array().into_iter().flatten() {
                if let Some(s) = script_of(f)
                    && is_user(s)
                    && let Some(path) = &s.path
                    && exceptions::is_caught(path, number(&f["lineNumber"]), number(&f["columnNumber"]), true)
                {
                    return false;
                }
            }
            parent = &parent["parent"];
        }
        true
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
        self.active |= self.processes[i].kind != Kind::Node;
        match self.ask(i, method, json!({})) {
            // It went on, to its end, faster than it could say so.
            Err(e) if self.processes[i].socket.is_some() && e == ENDED => Ok(()),
            r => r.map(|_| ()),
        }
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
        let plain = matches!(this["className"].as_str(), Some("Object" | "global" | "Window")) || this["type"] == "undefined" || this.is_null();
        if kind == 0 && !plain {
            let value = self.shown(i, &this);
            // For Bun a function of a module is called on it.
            if !value.starts_with("Module <") {
                out.insert(0, json!({"name": "this", "value": value, "variablesReference": 0}));
            }
        }
        Ok(json!({"variables": out}))
    }
}

/// How V8's scopes are shown.
const SCOPES: [&str; 3] = ["Locals", "Closure", "Module"];

/// Bun has several scopes for a function, all called closures. Their name tells whose they are.
fn bun_scopes(scopes: &mut [Value], function: &str) {
    let outer = scopes.iter().position(|s| s["type"] == "script").unwrap_or(scopes.len());
    let own = scopes.iter().take_while(|s| s["name"].as_str().unwrap_or("") == function && !function.is_empty()).count();
    for (i, s) in scopes.iter_mut().enumerate().filter(|(_, s)| s["type"] == "closure") {
        s["type"] = json!(if i < own { "local" } else if i + 1 == outer { "module" } else { "closure" });
    }
}

/// V8 lists the scopes from the inside out: blocks, the function, then what is around it.
fn in_scope(all: &[Value], kind: usize) -> impl Iterator<Item = &Value> {
    let is = |s: &Value, k: &[&str]| k.contains(&s["type"].as_str().unwrap_or(""));
    let own = all.iter().rposition(|s| is(s, &["local"])).map_or_else(|| all.iter().take_while(|s| is(s, &["block", "catch", "with", "eval"])).count(), |i| i + 1);
    all.iter().enumerate().filter(move |(i, s)| match kind {
        _ if is(s, &["global"]) => false,
        0 => *i < own,
        1 => *i >= own && !is(s, &["module", "script"]),
        2 => *i >= own && is(s, &["module", "script"]),
        _ => false,
    }).map(|(_, s)| s)
}

/// Passes on what the program writes. What follows `says` is where a process listens.
fn forward(r: impl std::io::Read + Send + 'static, category: &'static str, says: Option<&'static str>, sender: Sender<Event>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut r = BufReader::new(r);
        let mut line = Vec::new();
        while r.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let text = String::from_utf8_lossy(&line).into_owned();
            // `[1234:5678:1226/010135.05:ERROR:dbus/bus.cc:405] …`
            let of_chrome = says == Some(DEVTOOLS) && text.starts_with('[') && text[1..].starts_with(|c: char| c.is_ascii_digit());
            if let Some(url) = says.and_then(|s| text.strip_prefix(s)) {
                let _ = sender.send(Event::Process(json!({"url": url.trim(), "browser": says == Some(DEVTOOLS)})));
            } else if says == Some(DEVTOOLS) && text.trim().is_empty() {
                // Chrome begins with an empty line.
            } else if !(category == "stderr" && NOISE.iter().any(|n| text.starts_with(n)) || of_chrome) {
                let _ = sender.send(Event::Output(category, text));
            }
            line.clear();
        }
    })
}

/// `require` names files by their path, `import` by a URL with maybe a query.
fn url_regex(p: &Path) -> String {
    let clean = crate::platform::normalize_path(p.to_path_buf());
    let path = escaped(&clean.display().to_string());
    let uri = escaped(&crate::text::uri(&clean));
    if cfg!(windows) {
        let slash = escaped(&crate::platform::slash(&clean));
        // On Windows, V8 may report C:\..., C:/..., or file:///C:/... (with either drive case).
        format!("^(({path}|{slash}|file:\\/\\/\\/{slash})|{uri}(\\?.*)?)$")
    } else {
        // Node leaves some signs in a URL as they are that others write as `%5B`.
        format!("^((file:\\/\\/)?{path}|{uri}(\\?.*)?)$")
    }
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
