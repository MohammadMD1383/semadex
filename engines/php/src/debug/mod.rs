//! `semadex-php debug`: a debug adapter for PHP. It speaks the Debug Adapter Protocol on stdin and
//! stdout, and DBGp to the Xdebug inside each PHP process.
//!
//! A folder of settings, given through PHP_INI_SCAN_DIR, makes every PHP process the command starts
//! connect to a socket here. So PHPUnit, Composer scripts and `php -S` work too. `join` is for
//! programs that run already.

mod catch;
mod dbgp;
mod join;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(windows)]
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use crate::process::ChildGuard;
use catch::{Body, Tries};
use dbgp::Node;
use join::{Door, Joined, Stream};
use serde_json::{Value, json};

/// How long PHP may take to answer, which includes code it was asked to run.
const PATIENCE: Duration = Duration::from_secs(20);
/// A step that ends on the line it began on goes on, but not forever.
const MAX_STEPS: usize = 100;
/// Frame numbers are the process times this, plus the depth.
const FRAMES: usize = 1_000_000;
const CONTEXTS: [&str; 3] = ["Locals", "Superglobals", "User constants"];
const NO_PAUSE: &str = "PHP can be interrupted only on Linux, with Xdebug 3.5 or later; set a breakpoint instead";
/// Xdebug looks for these by the class or its parents, and for the last by the kind of error.
const THROWN: [&str; 3] = ["Exception", "Error", "Fatal error"];

fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b }
}

enum Event {
    Core(Value),
    CoreGone,
    /// A PHP process has connected and waits.
    Process(usize, Stream, Node),
    Php(usize, Node),
    PhpGone(usize),
    Output(&'static str, String),
    Exited(Option<i32>),
}

#[derive(Clone)]
struct Breakpoint {
    id: u64,
    /// As the core named it, and as PHP knows it.
    file: PathBuf,
    real: String,
    line: usize,
    /// The line it really is on, once known.
    bound: Option<usize>,
    condition: String,
    log: Option<String>,
}

impl Breakpoint {
    fn is_at(&self, f: &Frame) -> bool {
        same_path(&self.real, &f.source) && self.bound.unwrap_or(self.line) == f.line
    }
}

#[derive(Clone, Default)]
struct Frame {
    name: String,
    source: String,
    line: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Pause {
    No,
    Asked,
    /// Only to hand over breakpoints. Also what is left of a pause when something else came first.
    Silent,
}

/// One PHP process.
struct Process {
    name: String,
    pid: u32,
    /// The name of the socket that takes commands while it runs, if it has one.
    control: String,
    socket: Stream,
    next: i64,
    /// Our breakpoints and Xdebug's ids for them.
    set: HashMap<u64, String>,
    /// While it is stopped, and empty otherwise.
    frames: Vec<Frame>,
    /// The command, the place it began at, how deep, and how often it went on since.
    step: Option<(&'static str, Frame, usize, usize)>,
    pause: Pause,
    /// Breakpoints have changed while it ran.
    stale: bool,
    /// It has already stopped for the exception that ends it.
    told: bool,
}

struct Adapter {
    events: Receiver<Event>,
    sender: Sender<Event>,
    /// Came in while waiting for something else.
    later: VecDeque<Event>,
    seq: i64,
    launch: Value,
    child: Option<ChildGuard>,
    /// The program that ran before us.
    joined: Option<Joined>,
    /// Why that is not possible.
    refused: Option<String>,
    dir: PathBuf,
    breakpoints: Vec<Breakpoint>,
    next_breakpoint: u64,
    /// Whether to stop at exceptions, and also at those that are caught.
    uncaught: bool,
    all: bool,
    processes: BTreeMap<usize, Process>,
    tries: HashMap<String, Tries>,
    done: bool,
}

pub fn serve() {
    let (sender, events) = channel();
    let core = sender.clone();
    std::thread::spawn(move || {
        let mut r = BufReader::new(std::io::stdin());
        while let Some(m) = read(&mut r) {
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
        joined: None,
        refused: None,
        dir: PathBuf::new(),
        breakpoints: Vec::new(),
        next_breakpoint: 1,
        uncaught: false,
        all: false,
        processes: BTreeMap::new(),
        tries: HashMap::new(),
        done: false,
    };
    while !a.done {
        let Some(e) = a.later.pop_front().or_else(|| a.events.recv().ok()) else { break };
        a.handle(e);
    }
    a.kill();
}

/// The next message of the core.
fn read(r: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        match line.trim_end().split_once(':') {
            Some((k, v)) if k.eq_ignore_ascii_case("content-length") => length = v.trim().parse().ok(),
            None => break,
            _ => {}
        }
    }
    let mut body = vec![0; length?];
    r.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// Passes on what the program prints. Text cut inside a character waits for the rest.
fn forward(mut from: impl Read + Send + 'static, category: &'static str, to: Sender<Event>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (mut buffer, mut kept) = ([0; 8192], Vec::new());
        while let Ok(n @ 1..) = from.read(&mut buffer) {
            kept.extend_from_slice(&buffer[..n]);
            let whole = match std::str::from_utf8(&kept) {
                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                _ => kept.len(),
            };
            let text = String::from_utf8_lossy(&kept.drain(..whole).collect::<Vec<_>>()).into_owned();
            if to.send(Event::Output(category, text)).is_err() {
                return;
            }
        }
    })
}

/// Takes in PHP processes as they connect.
fn listen(door: &Door, to: &Sender<Event>) {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    while let Ok(socket) = door.next() {
        let (n, to) = (COUNT.fetch_add(1, Ordering::Relaxed), to.clone());
        std::thread::spawn(move || {
            let Ok(writer) = socket.try_clone() else { return };
            let mut r = BufReader::new(socket);
            let Some(init) = dbgp::read(&mut r) else { return };
            let _ = to.send(Event::Process(n + 1, writer, init));
            while let Some(m) = dbgp::read(&mut r) {
                if to.send(Event::Php(n + 1, m)).is_err() {
                    return;
                }
            }
            let _ = to.send(Event::PhpGone(n + 1));
        });
    }
}

/// The text and the `{code}` of a message. Brackets inside the code count.
fn parts(message: &str) -> Vec<(&str, Option<&str>)> {
    let mut out = Vec::new();
    let mut rest = message;
    while let Some(open) = rest.find('{') {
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
        out.push((&rest[..open], Some(&rest[open + 1..open + n])));
        rest = &rest[open + n + 1..];
    }
    out.push((rest, None));
    out
}

impl Adapter {
    fn say(&mut self, mut m: Value) {
        self.seq += 1;
        m["seq"] = json!(self.seq);
        let text = m.to_string();
        let mut out = std::io::stdout().lock();
        let _ = write!(out, "Content-Length: {}\r\n\r\n{text}", text.len()).and_then(|()| out.flush());
    }

    fn event(&mut self, name: &str, body: Value) {
        self.say(json!({"type": "event", "event": name, "body": body}));
    }

    fn handle(&mut self, e: Event) {
        match e {
            Event::Core(m) => self.request(&m),
            Event::CoreGone => self.done = true,
            Event::Process(i, socket, init) => self.attach(i, socket, &init),
            Event::Php(i, m) => self.php_says(i, &m),
            Event::PhpGone(i) => {
                let Some(p) = self.processes.remove(&i) else { return };
                if let Some(mut c) = self.joined.as_ref().and_then(|j| j.connected.lock().ok()) {
                    c.remove(&p.pid);
                }
                self.event("thread", json!({"reason": "exited", "threadId": i}));
            }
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
        let mut r = json!({"type": "response", "request_seq": m["seq"], "command": command, "success": result.is_ok()});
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
        let process = p["threadId"].as_u64().unwrap_or(1) as usize;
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
                let pid = p["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).ok_or("`pid` must be a number")?;
                self.joined = Some(Joined::new(pid).inspect_err(|why| self.refused = Some(why.clone()))?);
                Ok(Value::Null)
            }
            "setBreakpoints" => Ok(self.set_breakpoints(p)),
            "setExceptionBreakpoints" => {
                let has = |f: &str| p["filters"].as_array().is_some_and(|a| a.iter().any(|x| x == f));
                self.all = has("all");
                self.uncaught = self.all || has("uncaught");
                Ok(Value::Null)
            }
            "configurationDone" => self.start().map(|()| Value::Null),
            "threads" => {
                let all = self.processes.iter().map(|(i, p)| json!({"id": i, "name": p.name}));
                Ok(json!({"threads": all.collect::<Vec<_>>()}))
            }
            "stackTrace" => {
                let frames = &self.processes.get(&process).ok_or("no such process")?.frames;
                let list = frames.iter().enumerate().map(|(n, f)| {
                    let mut o = json!({"id": process * FRAMES + n + 1, "name": f.name, "line": f.line, "column": 1});
                    if Path::new(&f.source).is_absolute() {
                        o["source"] = json!({"path": self.shown_path(&f.source)});
                    } else {
                        o["source"] = json!({"name": f.source});
                    }
                    o
                });
                Ok(json!({"totalFrames": frames.len(), "stackFrames": list.collect::<Vec<_>>()}))
            }
            "scopes" => {
                let (i, n) = self.frame(&p["frameId"])?;
                let all = CONTEXTS.iter().enumerate().map(|(c, name)| json!({"name": name, "variablesReference": (i * FRAMES + n) * 10 + c + 1, "expensive": c > 0}));
                Ok(json!({"scopes": all.collect::<Vec<_>>()}))
            }
            "variables" => {
                let reference = p["variablesReference"].as_u64().unwrap_or(0) as usize;
                let (frame, context) = (reference / 10, (reference % 10).saturating_sub(1));
                let r = self.ask(frame / FRAMES, &format!("context_get -d {} -c {context}", frame % FRAMES), None)?;
                let all = r.children.iter().filter_map(dbgp::variable).map(|(name, value)| json!({"name": name, "value": value, "variablesReference": 0}));
                Ok(json!({"variables": all.collect::<Vec<_>>()}))
            }
            "evaluate" => {
                let code = p["expression"].as_str().unwrap_or("").trim().trim_end_matches(';');
                let (i, n) = self.frame(&p["frameId"])?;
                // PHP would take a variable that is not there for null.
                let plain = code.strip_prefix('$').is_some_and(|v| v != "GLOBALS" && v.chars().all(|c| c.is_alphanumeric() || c == '_'));
                let value = if n == 0 && !plain { self.evaluate(i, code)? } else { self.property(i, n, code)? };
                Ok(json!({"result": value, "variablesReference": 0}))
            }
            "continue" => self.go(process, "run").map(|()| json!({"allThreadsContinued": false})),
            "next" => self.go(process, "step_over").map(|()| Value::Null),
            "stepIn" => self.go(process, "step_into").map(|()| Value::Null),
            "stepOut" => self.go(process, "step_out").map(|()| Value::Null),
            "pause" => {
                self.pause(process, Pause::Asked)?;
                Ok(Value::Null)
            }
            "disconnect" | "terminate" => Ok(Value::Null),
            _ => Err(format!("`{command}` is not supported")),
        }
    }

    /// A command that runs in the folder and environment of the program.
    fn command(&self, program: &str) -> Command {
        let mut c = crate::process::command(program);
        if let Some(d) = self.launch["cwd"].as_str() {
            c.current_dir(d);
        }
        if let Some(env) = self.launch["env"].as_object() {
            c.env_clear().envs(env.iter().filter_map(|(k, v)| Some((k, v.as_str()?))));
        }
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    /// The setting that loads Xdebug, empty if PHP loads it anyway.
    fn xdebug(&self, php: &str) -> Result<&'static str, String> {
        const ASK: &str = r#"echo "\n@", json_encode([PHP_VERSION, phpversion("xdebug"), ini_get("extension_dir"), PHP_BINARY]);"#;
        let out = self.command(php).env("XDEBUG_MODE", "off").args(["-r", ASK]).output().map_err(|e| format!("{php}: {e}"))?;
        let said = String::from_utf8_lossy(&out.stdout);
        let v: Value = said.rsplit("\n@").next().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let word = |n: usize| v[n].as_str().unwrap_or("");
        if word(0).is_empty() {
            return Err(format!("{php} does not run: {}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("")));
        }
        match word(1) {
            "" => crate::process::xdebug_directive(word(2)).ok_or_else(|| {
                format!("debugging needs the PHP extension Xdebug 3, and {} (PHP {}) has none; `pecl install xdebug` or the package php-xdebug adds it", word(3), word(0))
            }),
            old if old.starts_with("2.") => Err(format!("debugging needs Xdebug 3, and {} has {old}", word(3))),
            _ => Ok(""),
        }
    }

    /// Starts the command.
    fn start(&mut self) -> Result<(), String> {
        if let Some(why) = self.refused.take() {
            return Err(why);
        }
        if let Some(j) = &mut self.joined {
            for door in std::mem::take(&mut j.doors) {
                let to = self.sender.clone();
                std::thread::spawn(move || listen(&door, &to));
            }
            j.watch(self.sender.clone());
            return Ok(());
        }
        let words: Vec<String> = self.launch["command"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        let name = Path::new(&words[0]).file_name().and_then(|n| n.to_str()).unwrap_or("");
        let lower = name.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        let is_php = stem.strip_prefix("php").is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'));
        let load = self.xdebug(if is_php { &words[0] } else { "php" })?;
        let failed = |e: std::io::Error| format!("{}: {e}", words[0]);

        // The name is not known to others before the folder is there, and closed to them on Unix.
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        self.dir = crate::process::strip_verbatim(std::env::temp_dir()).join(format!("semadex-php-{}-{time:x}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        #[cfg(not(unix))]
        let _ = &mut builder;
        builder.create(&self.dir).map_err(failed)?;

        // PHP turns its JIT off under Xdebug, but not without a warning.
        #[cfg(unix)]
        let (door, settings) = {
            let socket = self.dir.join("socket");
            let listener = UnixListener::bind(&socket).map_err(failed)?;
            let settings = format!(
                "{load}xdebug.mode=debug\nxdebug.start_with_request=yes\nxdebug.client_host=\"unix://{}\"\nxdebug.discover_client_host=0\nxdebug.log_level=0\nopcache.jit=disable\n",
                socket.display()
            );
            (Door::Unix(listener), settings)
        };
        #[cfg(windows)]
        let (door, settings) = {
            let listener = TcpListener::bind("127.0.0.1:0").map_err(failed)?;
            let port = listener.local_addr().map_err(failed)?.port();
            let settings = format!(
                "{load}xdebug.mode=debug\nxdebug.start_with_request=yes\nxdebug.client_host=127.0.0.1\nxdebug.client_port={port}\nxdebug.discover_client_host=0\nxdebug.log_level=0\nopcache.jit=disable\n"
            );
            (Door::Tcp(listener), settings)
        };
        std::fs::write(self.dir.join("semadex.ini"), settings).map_err(failed)?;

        let mut c = self.command(&words[0]);
        // An empty part stands for the folder PHP was built with.
        let before = self.launch["env"]["PHP_INI_SCAN_DIR"].as_str().unwrap_or("");
        c.args(&words[1..]).env("PHP_INI_SCAN_DIR", crate::process::ini_scan_dir(before, &self.dir));
        // They win over settings. Composer would start itself again without Xdebug.
        c.env("XDEBUG_MODE", "debug").env_remove("XDEBUG_CONFIG").env("COMPOSER_ALLOW_XDEBUG", "1");
        // Its own group/job, so that all it started can be ended with it.
        let (mut child, guard) = ChildGuard::spawn(&mut c).map_err(failed)?;
        self.child = Some(guard);
        let to = self.sender.clone();
        std::thread::spawn(move || listen(&door, &to));
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let readers = [out.map(|o| forward(o, "stdout", self.sender.clone())), err.map(|e| forward(e, "stderr", self.sender.clone()))];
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
        Ok(())
    }

    /// Lets go of a program that ran before us.
    fn leave(&mut self) {
        let all: Vec<usize> = self.processes.keys().copied().collect();
        let runs = |a: &Self| a.processes.iter().filter(|(_, p)| p.frames.is_empty()).map(|(i, _)| *i).collect::<Vec<_>>();
        // PHP listens only where it has stopped. Otherwise it finds out at its next breakpoint.
        for i in runs(self) {
            let _ = self.pause(i, Pause::Asked);
        }
        let end = Instant::now() + Duration::from_millis(500);
        while !runs(self).is_empty() {
            match self.events.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(Event::Php(i, m)) if m.get("status") == "break" => {
                    if let Some(p) = self.processes.get_mut(&i) {
                        p.frames.push(Frame::default());
                    }
                }
                Ok(Event::PhpGone(i)) => {
                    self.processes.remove(&i);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        for i in all {
            let _ = self.send(i, "detach", None);
            if let Some(p) = self.processes.get(&i) {
                p.socket.close();
            }
        }
        if let Some(p) = self.joined.as_ref().and_then(|j| j.path.as_ref()) {
            let _ = std::fs::remove_file(p);
        }
    }

    fn kill(&mut self) {
        if self.joined.is_some() {
            self.leave();
        }
        if let Some(mut child) = self.child.take() {
            child.kill_tree();
        }
        if !self.dir.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    // Breakpoints

    fn set_breakpoints(&mut self, p: &Value) -> Value {
        let file = PathBuf::from(p["source"]["path"].as_str().unwrap_or(""));
        let real = crate::process::canonical(&file).to_string_lossy().into_owned();
        self.breakpoints.retain(|b| b.file != file);
        let mut new = Vec::new();
        for b in p["breakpoints"].as_array().into_iter().flatten() {
            let id = self.next_breakpoint;
            self.next_breakpoint += 1;
            new.push(id);
            self.breakpoints.push(Breakpoint {
                id,
                file: file.clone(),
                real: real.clone(),
                line: b["line"].as_u64().unwrap_or(1) as usize,
                bound: None,
                condition: b["condition"].as_str().unwrap_or("").to_owned(),
                log: b["logMessage"].as_str().map(str::to_owned),
            });
        }
        let all: Vec<usize> = self.processes.keys().copied().collect();
        for i in all {
            if self.processes[&i].frames.is_empty() {
                // It listens again at its next stop. Without a way to ask for one, that has to do.
                self.processes.get_mut(&i).expect("just listed").stale = true;
                let _ = self.pause(i, Pause::Silent);
            } else {
                self.place(i);
            }
        }
        let shown = self.breakpoints.iter().filter(|b| new.contains(&b.id)).map(|b| json!({"id": b.id, "verified": b.bound.is_some(), "line": b.bound.unwrap_or(b.line)}));
        json!({"breakpoints": shown.collect::<Vec<_>>()})
    }

    /// Makes the breakpoints in a stopped process the ones we have.
    fn place(&mut self, i: usize) {
        let Some(p) = self.processes.get_mut(&i) else { return };
        p.stale = false;
        let gone: Vec<u64> = p.set.keys().filter(|id| !self.breakpoints.iter().any(|b| b.id == **id)).copied().collect();
        let gone: Vec<String> = gone.iter().filter_map(|id| p.set.remove(id)).collect();
        let new: Vec<Breakpoint> = self.breakpoints.iter().filter(|b| !p.set.contains_key(&b.id)).cloned().collect();
        for id in gone {
            let _ = self.ask(i, &format!("breakpoint_remove -d {id}"), None);
        }
        for b in new {
            let kind = if b.condition.is_empty() { "line" } else { "conditional" };
            // Xdebug wants exactly `true`.
            let condition = (!b.condition.is_empty()).then(|| format!("(bool) ({})", b.condition));
            let r = self.ask(i, &format!("breakpoint_set -t {kind} -f {} -n {}", dbgp::url(&b.real), b.line), condition.as_deref());
            if let Ok(r) = r {
                if let Some(p) = self.processes.get_mut(&i) {
                    p.set.insert(b.id, r.get("id").to_owned());
                }
                self.resolved(i, &r);
            }
        }
    }

    /// Xdebug has found the line a breakpoint is on.
    fn resolved(&mut self, i: usize, said: &Node) {
        let (line, id) = (said.number("lineno"), said.get("id"));
        let Some(ours) = self.processes.get(&i).and_then(|p| p.set.iter().find(|(_, v)| *v == id)).map(|(k, _)| *k) else { return };
        if said.get("resolved") == "resolved"
            && line > 0
            && let Some(b) = self.breakpoints.iter_mut().find(|b| b.id == ours && b.bound.is_none())
        {
            b.bound = Some(line);
            self.event("breakpoint", json!({"reason": "changed", "breakpoint": {"id": ours, "verified": true, "line": line}}));
        }
    }

    // PHP

    fn send(&mut self, i: usize, command: &str, data: Option<&str>) -> Result<String, String> {
        let p = self.processes.get_mut(&i).ok_or("the process has ended")?;
        p.next += 1;
        // One space too many is an error.
        let data = data.map(|d| format!(" -- {}", dbgp::encoded(d))).unwrap_or_default();
        let line = format!("{command} -i {}{data}\0", p.next);
        p.socket.write_all(line.as_bytes()).map_err(|_| "the process has ended")?;
        Ok(p.next.to_string())
    }

    /// Asks a stopped process, and waits for the answer.
    fn ask(&mut self, i: usize, command: &str, data: Option<&str>) -> Result<Node, String> {
        let id = self.send(i, command, data)?;
        let end = Instant::now() + PATIENCE;
        loop {
            let e = self.events.recv_timeout(end.saturating_duration_since(Instant::now())).map_err(|_| "PHP does not answer")?;
            match e {
                Event::Php(j, r) if i == j && r.name == "response" && r.get("transaction_id") == id => {
                    let Some(e) = r.child("error") else { return Ok(r) };
                    let why = e.child("message").map(Node::text).unwrap_or_default();
                    return Err(match why.strip_prefix("error evaluating code") {
                        // Before Xdebug 3.3 that is all it says.
                        Some("") => "the code failed; Xdebug tells why from version 3.3 on".into(),
                        Some(more) => more.trim_start_matches(": ").to_owned(),
                        None => why.to_owned(),
                    });
                }
                Event::PhpGone(j) if i == j => {
                    self.later.push_back(e);
                    return Err("the process has ended".into());
                }
                e => {
                    // The end does not wait for code that may never return.
                    let over = match &e {
                        Event::Core(m) => matches!(m["command"].as_str(), Some("disconnect" | "terminate")),
                        Event::CoreGone => true,
                        _ => false,
                    };
                    self.later.push_back(e);
                    if over {
                        self.done = true;
                        return Err("the program is being ended".into());
                    }
                }
            }
        }
    }

    fn attach(&mut self, i: usize, mut socket: Stream, init: &Node) {
        let (file, pid) = (init.get("fileuri"), init.get("appid").parse().unwrap_or(0));
        if let Some(j) = &self.joined {
            if !join::belongs(pid, j.pid) {
                // Another program with the same settings.
                let _ = socket.write_all(b"detach -i 1\0");
                return;
            }
            if let Ok(mut c) = j.connected.lock() {
                c.insert(pid);
            }
        }
        let file = dbgp::path(file).unwrap_or_else(|| file.to_owned());
        self.processes.insert(i, Process {
            name: format!("{} ({pid})", file.rsplit(['/', '\\']).next().unwrap_or("")),
            pid,
            control: init.get("ctrl_socket").to_owned(),
            socket,
            next: 0,
            set: HashMap::new(),
            frames: Vec::new(),
            step: None,
            pause: Pause::No,
            stale: false,
            told: false,
        });
        let limits = dbgp::LIMITS.map(|(k, v)| (k, v.to_string()));
        let wanted = ["extended_properties", "resolved_breakpoints", "notify_ok", "breakpoint_details", "show_hidden"].map(|k| (k, "1".to_owned()));
        for (k, v) in limits.into_iter().chain(wanted) {
            // Older versions of Xdebug don't know all of them.
            let _ = self.ask(i, &format!("feature_set -n {k} -v {v}"), None);
        }
        if self.uncaught {
            for name in THROWN {
                let _ = self.ask(i, &format!("breakpoint_set -t exception -x \"{name}\""), None);
            }
        }
        self.place(i);
        let _ = self.send(i, "run", None);
    }

    fn php_says(&mut self, i: usize, m: &Node) {
        if m.name == "notify" {
            if m.get("name") == "breakpoint_resolved"
                && let Some(b) = m.child("breakpoint")
            {
                self.resolved(i, b);
            }
            return;
        }
        match m.get("status") {
            "break" => self.stopped(i, m),
            // The script is over. Its process ends only after this.
            "stopping" => {
                let _ = self.send(i, "run", None);
            }
            _ => {}
        }
    }

    fn stopped(&mut self, i: usize, m: &Node) {
        let frames = self.ask(i, "stack_get", None).map(|r| {
            let all = r.children.iter().filter(|c| c.name == "stack").map(|c| {
                let file = c.get("filename");
                Frame { name: c.get("where").to_owned(), source: dbgp::path(file).unwrap_or_else(|| file.to_owned()), line: c.number("lineno") }
            });
            all.collect::<Vec<_>>()
        });
        let frames = frames.unwrap_or_default();
        if self.processes.get(&i).is_some_and(|p| p.stale) {
            self.place(i);
        }
        let Some(p) = self.processes.get_mut(&i) else { return };
        let Some(top) = frames.first().cloned() else {
            let _ = self.send(i, "run", None);
            return;
        };
        let step = p.step.take();
        let depth = frames.len();
        p.frames = frames;

        let mut body = json!({"reason": "step", "threadId": i, "allThreadsStopped": false});
        let message = m.child("message");
        let thrown = message.map_or("", |m| m.get("exception"));
        if !thrown.is_empty() {
            let text = message.map(Node::text).unwrap_or_default();
            if !self.matters(i, thrown, &text) {
                // The step it interrupted is still to be done.
                self.resume(i, step);
                return;
            }
            body["reason"] = json!("exception");
            body["text"] = json!(format!("{thrown}: {text}"));
            self.event("stopped", body);
            return;
        }

        let named = m.child("breakpoint").map_or("", |b| b.get("id"));
        if let Some((command, from, deep, n)) = &step
            && *command != "step_out"
            && named.is_empty()
            && (&top.source, top.line, depth) == (&from.source, from.line, *deep)
            && *n < MAX_STEPS
        {
            // Several statements on one line are one step.
            self.resume(i, Some((command, top, depth, n + 1)));
            return;
        }
        let hit = self.hit(i, &top, named);
        let logs: Vec<Breakpoint> = hit.iter().filter(|b| b.log.is_some()).cloned().collect();
        for b in &logs {
            self.log(i, b);
        }
        let hit: Vec<u64> = hit.iter().filter(|b| b.log.is_none()).map(|b| b.id).collect();
        let Some(p) = self.processes.get_mut(&i) else { return };
        if !hit.is_empty() {
            if p.pause == Pause::Asked {
                p.pause = Pause::Silent;
            }
            body["reason"] = json!("breakpoint");
            body["hitBreakpointIds"] = json!(hit);
        } else if !named.is_empty() || (step.is_none() && std::mem::replace(&mut p.pause, Pause::No) != Pause::Asked) {
            // Only something to log, or only breakpoints to hand over.
            self.resume(i, step);
            return;
        } else if step.is_none() {
            body["reason"] = json!("pause");
        }
        self.event("stopped", body);
    }

    /// The breakpoints a process has stopped at. Xdebug names one, and none at the end of a step.
    fn hit(&mut self, i: usize, top: &Frame, named: &str) -> Vec<Breakpoint> {
        let set = &self.processes[&i].set;
        let named = set.iter().find(|(_, id)| *id == named).map(|(ours, _)| *ours);
        let mut here: Vec<Breakpoint> = self.breakpoints.iter().filter(|b| Some(b.id) == named || b.is_at(top)).cloned().collect();
        here.retain(|b| Some(b.id) == named || b.condition.is_empty() || self.evaluate(i, &format!("(bool) ({})", b.condition)).is_ok_and(|v| v == "true"));
        here
    }

    fn log(&mut self, i: usize, b: &Breakpoint) {
        let mut text = String::new();
        for (words, code) in parts(b.log.as_deref().unwrap_or("")) {
            text.push_str(words);
            if let Some(code) = code {
                text.push_str(&self.evaluate(i, code).unwrap_or_else(|e| format!("({e})")));
            }
        }
        self.event("output", json!({"category": "console", "output": text + "\n", "source": {"path": b.file}, "line": b.bound.unwrap_or(b.line)}));
    }

    /// Whether to stop for an exception, or for the error that ends the program.
    fn matters(&mut self, i: usize, class: &str, text: &str) -> bool {
        if class == "Fatal error" {
            // Mostly the end of an exception already shown.
            return !(self.processes[&i].told && text.starts_with("Uncaught"));
        }
        let caught = !self.all && self.is_caught(i, class);
        if let Some(p) = self.processes.get_mut(&i) {
            p.told = !caught;
        }
        !caught
    }

    fn is_caught(&mut self, i: usize, class: &str) -> bool {
        let mut classes: Vec<String> = Vec::new();
        for f in self.processes[&i].frames.clone() {
            if !self.tries.contains_key(&f.source) {
                let source = std::fs::read(&f.source).map(|s| String::from_utf8_lossy(&s).into_owned());
                let source = source.ok().or_else(|| self.packed(i, &f.source));
                self.tries.insert(f.source.clone(), source.map(|s| Tries::of(&s)).unwrap_or_default());
            }
            let tries = &self.tries[&f.source];
            let body = match f.name.as_str() {
                "{main}" | "include" | "include_once" | "require" | "require_once" => Body::File,
                n if n.contains("{closure") => Body::Closure,
                _ => Body::Function,
            };
            for name in tries.around(f.line, body) {
                if name.eq_ignore_ascii_case("Throwable") || name.eq_ignore_ascii_case(class) {
                    return true;
                }
                if !classes.iter().any(|c| c == name) {
                    classes.push(name.to_owned());
                }
            }
        }
        if classes.is_empty() {
            return false;
        }
        let any: Vec<String> = classes.iter().map(|c| format!("\\is_a({}, {}, true)", literal(class), literal(c))).collect();
        self.evaluate(i, &any.join(" || ")).is_ok_and(|v| v == "true")
    }

    /// A file only PHP can read, because it is in an archive such as composer.phar. Xdebug's own
    /// command for that can't.
    fn packed(&mut self, i: usize, file: &str) -> Option<String> {
        if !file.starts_with("phar://") {
            return None;
        }
        let [_, _, (limit, usual)] = dbgp::LIMITS;
        self.ask(i, &format!("feature_set -n {limit} -v {}", 1 << 24), None).ok()?;
        let r = self.ask(i, "eval", Some(&format!("\\file_get_contents({})", literal(file))));
        let _ = self.ask(i, &format!("feature_set -n {limit} -v {usual}"), None);
        r.ok()?.child("property").map(Node::text)
    }

    fn go(&mut self, i: usize, command: &'static str) -> Result<(), String> {
        let p = self.processes.get(&i).ok_or("no such process")?;
        let top = p.frames.first().ok_or("the program is not stopped")?.clone();
        let depth = p.frames.len();
        self.resume(i, (command != "run").then_some((command, top, depth, 0)));
        Ok(())
    }

    fn resume(&mut self, i: usize, step: Option<(&'static str, Frame, usize, usize)>) {
        let command = step.as_ref().map_or("run", |s| s.0);
        if let Some(p) = self.processes.get_mut(&i) {
            p.frames.clear();
            p.step = step;
        }
        let _ = self.send(i, command, None);
    }

    /// Asks a running process to stop at the next line it comes to.
    fn pause(&mut self, i: usize, how: Pause) -> Result<(), String> {
        let p = self.processes.get_mut(&i).ok_or("no such process")?;
        if !p.frames.is_empty() {
            return Ok(());
        }
        if p.pause == Pause::No {
            let name = p.control.clone();
            if name.is_empty() {
                return Err(NO_PAUSE.into());
            }
            // It answers when it gets there.
            std::thread::spawn(move || control(&name, "pause"));
        }
        if how == Pause::Asked || p.pause == Pause::No {
            p.pause = how;
        }
        Ok(())
    }

    // Values

    fn frame(&self, id: &Value) -> Result<(usize, usize), String> {
        let id = id.as_u64().unwrap_or(1).saturating_sub(1) as usize;
        let (i, n) = (id / FRAMES, id % FRAMES);
        self.processes.get(&i).filter(|p| n < p.frames.len()).map(|_| (i, n)).ok_or_else(|| "the program is not stopped there".into())
    }

    /// The path as the core gave it, where a link leads to the file.
    fn shown_path(&self, real: &str) -> PathBuf {
        self.breakpoints.iter().find(|b| same_path(&b.real, real)).map_or_else(|| PathBuf::from(real), |b| b.file.clone())
    }

    fn evaluate(&mut self, i: usize, code: &str) -> Result<String, String> {
        let r = self.ask(i, "eval", Some(code))?;
        Ok(r.child("property").map_or_else(|| "null".to_owned(), dbgp::value))
    }

    /// A variable of an outer call, or something in it.
    fn property(&mut self, i: usize, n: usize, name: &str) -> Result<String, String> {
        let name = name.replace("?->", "->");
        if !name.starts_with('$') || name.contains(['(', ' ', '"', '\0']) {
            return Err("PHP runs code only in the call it has stopped in; in the others, ask for a variable such as $order->items[0]".into());
        }
        let r = self.ask(i, &format!("property_get -d {n} -n \"{name}\""), None).map_err(|_| format!("there is no {name} here"))?;
        Ok(r.child("property").map_or_else(|| "null".to_owned(), dbgp::value))
    }
}

/// A text as PHP code.
fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Sends a command to the socket Xdebug has on Linux for a process that is running, and gives the answer.
#[cfg(target_os = "linux")]
fn control(name: &str, command: &str) -> std::io::Result<String> {
    use std::os::linux::net::SocketAddrExt;
    let mut s = UnixStream::connect_addr(&std::os::unix::net::SocketAddr::from_abstract_name(name)?)?;
    s.write_all(format!("{command}\0").as_bytes())?;
    let mut said = Vec::new();
    // Closed without an answer where the program has ended.
    let _ = s.read_to_end(&mut said);
    Ok(String::from_utf8_lossy(&said).into_owned())
}

#[cfg(not(target_os = "linux"))]
fn control(_: &str, _: &str) -> std::io::Result<String> {
    Err(std::io::ErrorKind::Unsupported.into())
}
