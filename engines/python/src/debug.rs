//! `semadex-python debug`: a debug adapter for Python. It speaks the Debug Adapter Protocol on stdin
//! and stdout, and the same to debugpy inside each Python process.
//!
//! `sitecustomize.py` puts debugpy into every Python that the command starts, and makes it connect to
//! a socket here. So pytest, `manage.py`, scripts of a Makefile and worker processes work too. For the
//! core they are one program, with the threads of all processes.

use crate::{coverage, env, run};
use ruff_python_ast::visitor::{Visitor, walk_stmt};
use ruff_python_ast::{PySourceType, Stmt};
use ruff_source_file::LineIndex;
use ruff_text_size::Ranged;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// Numbers of threads, calls and values are those of debugpy times this, plus the process.
const PROCESSES: u64 = 4096;
/// How long a program that runs already may take to load debugpy.
const ATTACH: Duration = Duration::from_secs(60);
/// Stands before what a breakpoint logs, with the number of the breakpoint.
const LOG: &str = "\u{1}semadex:";
/// Before why the condition of a breakpoint fails.
const FAILED: &str = "\u{2}semadex:";

enum Event {
    Core(Value),
    CoreGone,
    Connected(TcpStream),
    Python(u64, Value),
    PythonGone(u64),
    Output(&'static str, String),
    Exited(Option<i64>),
    /// What debugpy said when it could not get into a program that runs already.
    NotAttached(String),
    /// What the system's debugger printed. Whether it worked shows when the program connects.
    AttachSaid(String),
}

struct Breakpoint {
    id: u64,
    line: u64,
    condition: Value,
    log: Option<String>,
    problem: Option<String>,
}

/// What an answer of a process is for.
enum Asked {
    /// Our question whether it is one of ours, and its number.
    Token,
    Number,
    /// Breakpoints of ours, in the order they were sent.
    Breakpoints(Vec<u64>),
    Core(Value),
    Nothing,
}

/// One Python process.
struct Process {
    socket: TcpStream,
    pid: Option<i32>,
    trusted: bool,
    next: u64,
    asked: HashMap<u64, Asked>,
    /// debugpy's numbers of our breakpoints.
    breakpoints: HashMap<u64, u64>,
    /// Threads that are stopped.
    stopped: HashSet<u64>,
    /// Variables of a module that is being run: its functions, classes and imports are among them.
    modules: HashSet<u64>,
}

struct Adapter {
    to: Sender<Event>,
    port: u16,
    token: String,
    launch: Value,
    /// The answer to `launch` or `attach` waits for the program.
    start: Option<Value>,
    attaching: bool,
    child: Option<i32>,
    breakpoints: BTreeMap<PathBuf, Vec<Breakpoint>>,
    next_breakpoint: u64,
    filters: Vec<Value>,
    processes: BTreeMap<u64, Process>,
    next_process: u64,
    seq: u64,
}

pub fn main() -> ExitCode {
    let (to, events) = channel();
    let core = to.clone();
    std::thread::spawn(move || {
        let mut from = std::io::stdin().lock();
        while let Some(m) = read(&mut from) {
            if core.send(Event::Core(m)).is_err() {
                return;
            }
        }
        let _ = core.send(Event::CoreGone);
    });
    let listener = match TcpListener::bind(("127.0.0.1", 0)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("semadex-python: {e}");
            return ExitCode::FAILURE;
        }
    };
    let port = listener.local_addr().map_or(0, |a| a.port());
    let connected = to.clone();
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            if connected.send(Event::Connected(s)).is_err() {
                return;
            }
        }
    });
    let mut adapter = Adapter {
        to,
        port,
        token: token(),
        launch: Value::Null,
        start: None,
        attaching: false,
        child: None,
        breakpoints: BTreeMap::new(),
        next_breakpoint: 1,
        filters: vec![],
        processes: BTreeMap::new(),
        next_process: 1,
        seq: 0,
    };
    adapter.serve(&events);
    adapter.end();
    ExitCode::SUCCESS
}

/// Only programs that we started know it, so nobody else on the machine can pose as one of them.
fn token() -> String {
    let mut b = [0u8; 24];
    let got = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
    got.expect("the system has random numbers");
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn read(from: &mut impl BufRead) -> Option<Value> {
    let mut length = 0;
    loop {
        let mut line = String::new();
        if from.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    from.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn write(to: &mut impl Write, m: &Value) -> std::io::Result<()> {
    let body = m.to_string();
    to.write_all(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes())?;
    to.flush()
}

fn outer(process: u64, inner: &Value) -> Value {
    json!(inner.as_u64().map_or(0, |n| n * PROCESSES + process))
}

impl Process {
    fn ask(&mut self, command: &str, arguments: Value, why: Asked) {
        self.next += 1;
        self.asked.insert(self.next, why);
        // If it is gone, its reader says so.
        let _ = write(&mut self.socket, &json!({"type": "request", "seq": self.next, "command": command, "arguments": arguments}));
    }
}

impl Adapter {
    fn send(&mut self, mut m: Value) {
        self.seq += 1;
        m["seq"] = json!(self.seq);
        let _ = write(&mut std::io::stdout().lock(), &m);
    }

    fn event(&mut self, name: &str, body: Value) {
        self.send(json!({"type": "event", "event": name, "body": body}));
    }

    fn answer(&mut self, request: &Value, result: Result<Value, String>) {
        let mut m = json!({"type": "response", "request_seq": request["seq"], "command": request["command"], "success": result.is_ok()});
        match result {
            Ok(body) => m["body"] = body,
            Err(why) => m["message"] = json!(why),
        }
        self.send(m);
    }

    fn serve(&mut self, events: &Receiver<Event>) {
        let mut attached_by = None;
        let mut said = String::new();
        loop {
            let e = match attached_by {
                Some(end) => events.recv_timeout(Instant::saturating_duration_since(&end, Instant::now())).unwrap_or_else(|_| {
                    let more = if said.is_empty() { String::new() } else { format!(". The debugger said:\n{said}") };
                    Event::NotAttached(format!("the program doesn't answer; it may be busy in code that isn't Python{more}"))
                }),
                None => match events.recv() {
                    Ok(e) => e,
                    Err(_) => return,
                },
            };
            match e {
                Event::Core(m) => {
                    if !self.core(m) {
                        return;
                    }
                    attached_by = (self.attaching && self.start.is_some()).then(|| attached_by.unwrap_or(Instant::now() + ATTACH));
                }
                Event::CoreGone => return,
                Event::Connected(s) => self.connected(s),
                Event::Python(i, m) => {
                    self.python(i, m);
                    if self.start.is_none() {
                        attached_by = None;
                    }
                }
                Event::PythonGone(i) => {
                    self.gone(i);
                    if self.attaching && self.processes.is_empty() && self.start.is_none() {
                        self.event("exited", json!({}));
                        self.event("terminated", json!({}));
                        return;
                    }
                }
                Event::Output(category, text) => self.event("output", json!({"category": category, "output": text})),
                Event::Exited(code) => {
                    self.child = self.child.take().inspect(|&p| end_group(p));
                    self.event("exited", json!({"exitCode": code}));
                    self.event("terminated", json!({}));
                    return;
                }
                Event::AttachSaid(text) => said = text,
                Event::NotAttached(why) => {
                    if let Some(request) = self.start.take() {
                        self.answer(&request, Err(why));
                    }
                    self.event("terminated", json!({}));
                    return;
                }
            }
        }
    }

    /// Ends what we started; lets go what ran before us.
    fn end(&mut self) {
        for p in self.processes.values_mut().filter(|p| p.trusted) {
            if self.attaching {
                p.ask("disconnect", json!({"terminateDebuggee": false}), Asked::Nothing);
                // It takes its breakpoints out before it hangs up.
                let _ = p.socket.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = p.socket.shutdown(Shutdown::Write);
                let _ = std::io::copy(&mut p.socket, &mut std::io::sink());
            } else if let Some(pid) = p.pid.filter(|p| *p > 1) {
                // Also one that has left the group.
                // SAFETY: a signal to a process that has just talked to us.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        if let Some(p) = self.child.take() {
            end_group(p);
        }
    }

    // The core

    /// Answers a request. False at the last one.
    fn core(&mut self, m: Value) -> bool {
        let p = &m["arguments"];
        match m["command"].as_str().unwrap_or("") {
            "initialize" => {
                let filter = |name: &str, label: &str, on: bool| json!({"filter": name, "label": label, "default": on});
                let filters = [filter("raised", "Every exception", false), filter("uncaught", "Exceptions nothing catches", true)];
                self.answer(&m, Ok(json!({"supportsConfigurationDoneRequest": true, "supportsConditionalBreakpoints": true, "supportsLogPoints": true, "exceptionBreakpointFilters": filters})));
            }
            kind @ ("launch" | "attach") => {
                self.attaching = kind == "attach";
                self.launch = p.clone();
                self.start = Some(m);
                self.event("initialized", json!({}));
            }
            "setBreakpoints" => {
                let r = self.set_breakpoints(p);
                self.answer(&m, Ok(r));
            }
            "setExceptionBreakpoints" => {
                self.filters = p["filters"].as_array().cloned().unwrap_or_default();
                self.answer(&m, Ok(json!({})));
            }
            "configurationDone" => {
                self.answer(&m, Ok(json!({})));
                let started = if self.attaching { self.inject() } else { self.run() };
                match started {
                    Ok(()) if self.attaching => {}
                    r => {
                        let failed = r.is_err();
                        if let Some(request) = self.start.take() {
                            self.answer(&request, r.map(|()| json!({})));
                        }
                        if failed {
                            self.event("terminated", json!({}));
                            return false;
                        }
                    }
                }
            }
            "threads" => {
                // Those of the newest process come last: it is the one that works.
                let all: Vec<Value> = self.processes.iter().filter(|(_, p)| p.trusted).map(|(i, p)| json!({"id": i, "name": format!("process {}", p.pid.unwrap_or(0))})).collect();
                self.answer(&m, Ok(json!({"threads": all})));
            }
            "pause" => {
                // A number of `threads` is only that of the process.
                let i = p["threadId"].as_u64().unwrap_or(0) % PROCESSES;
                match self.processes.get_mut(&i) {
                    Some(p) => p.ask("pause", json!({"threadId": "*"}), Asked::Core(m)),
                    None => self.answer(&m, Err("the process has ended".into())),
                }
            }
            "disconnect" | "terminate" => {
                self.end();
                self.answer(&m, Ok(json!({})));
                return false;
            }
            "stackTrace" | "scopes" | "variables" | "evaluate" | "continue" | "next" | "stepIn" | "stepOut" => self.pass(m),
            other => {
                let why = format!("`{other}` is not supported");
                self.answer(&m, Err(why));
            }
        }
        true
    }

    /// Hands a request to the process it is about.
    fn pass(&mut self, m: Value) {
        let command = m["command"].as_str().unwrap_or("").to_owned();
        let mut p = m["arguments"].clone();
        let mut process = None;
        for k in ["threadId", "frameId", "variablesReference"] {
            if let Some(n) = p[k].as_u64() {
                process = Some(n % PROCESSES);
                p[k] = json!(n / PROCESSES);
            }
        }
        let Some((i, to)) = process.and_then(|i| Some((i, self.processes.get_mut(&i)?))) else {
            return self.answer(&m, Err("the process has ended".into()));
        };
        let mut others = vec![];
        if matches!(command.as_str(), "continue" | "next" | "stepIn" | "stepOut") {
            // All of its threads go on.
            let thread = p["threadId"].as_u64();
            others = std::mem::take(&mut to.stopped).into_iter().filter(|t| Some(*t) != thread).collect();
            to.modules.clear();
        }
        if command == "evaluate" {
            // It says plainly why an expression fails. Statements are for `repl`.
            p["context"] = json!("watch");
        }
        to.ask(&command, p, Asked::Core(m));
        for t in others {
            self.event("continued", json!({"threadId": t * PROCESSES + i, "allThreadsContinued": false}));
        }
    }

    fn set_breakpoints(&mut self, p: &Value) -> Value {
        let file = PathBuf::from(p["source"]["path"].as_str().unwrap_or(""));
        let mut list = vec![];
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        for b in p["breakpoints"].as_array().into_iter().flatten() {
            let id = self.next_breakpoint;
            self.next_breakpoint += 1;
            list.push(Breakpoint { id, line: with_code(&source, b["line"].as_u64().unwrap_or(1)), condition: b["condition"].clone(), log: b["logMessage"].as_str().map(str::to_owned), problem: None });
        }
        // debugpy finds the line once the code is loaded.
        let shown: Vec<Value> = list.iter().map(|b| json!({"id": b.id, "verified": false, "line": b.line})).collect();
        let before = self.steps_into_libraries();
        self.breakpoints.insert(file.clone(), list);
        let settings = self.settings();
        let anew = before != self.steps_into_libraries();
        for p in self.processes.values_mut().filter(|p| p.trusted) {
            if anew {
                p.ask("attach", settings.clone(), Asked::Nothing);
                for (f, list) in &self.breakpoints {
                    place(p, f, list);
                }
            } else {
                place(p, &file, &self.breakpoints[&file]);
            }
        }
        json!({"breakpoints": shown})
    }

    /// debugpy leaves out the code of libraries, unless a breakpoint is there.
    fn steps_into_libraries(&self) -> bool {
        let root = std::env::current_dir().unwrap_or_default();
        let is_library = |f: &Path| !f.starts_with(&root) || f.components().any(|c| c.as_os_str() == "site-packages");
        self.breakpoints.iter().any(|(f, list)| !list.is_empty() && is_library(f))
    }

    fn settings(&self) -> Value {
        json!({
            "justMyCode": !self.steps_into_libraries(),
            "showReturnValue": true,
            "redirectOutput": false,
            // `sys.exit(1)` says enough by itself.
            "breakOnSystemExit": [],
            "variablePresentation": {"all": "inline", "special": "hide"},
            "resolveSymlinks": true,
        })
    }

    // Python processes

    /// Starts the command.
    fn run(&mut self) -> Result<(), String> {
        let words: Vec<&str> = self.launch["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let Some((program, args)) = words.split_first() else { return Err("there is no command".into()) };
        let root = std::env::current_dir().unwrap_or_default();
        let folder = self.launch["cwd"].as_str().map_or(root.clone(), PathBuf::from);
        let python = env::python(&root);
        let has_no = |env: &str| !std::env::split_paths(env).any(|d| d.join(program).exists());
        // One from outside the environment sees none of the project's packages.
        if *program == "pytest" && env::chosen(&root).is_some() && !python.with_file_name("pytest").exists() {
            return Err(format!("pytest is not installed for {}: try `semadex run install` or `semadex run add pytest`", python.display()));
        }
        let path = self.launch["env"]["PATH"].as_str().map(str::to_owned).or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
        let mut c = Command::new(if *program == "python" && has_no(&path) { python.as_os_str() } else { program.as_ref() });
        if let Some(env) = self.launch["env"].as_object() {
            c.env_clear().envs(env.iter().filter_map(|(k, v)| Some((k, v.as_str()?))));
        }
        // The project's own `pytest` and `python`, also where its environment is not activated.
        if let Some(bin) = python.parent().filter(|b| b.parent().is_some_and(|v| v.join("pyvenv.cfg").exists())) {
            let all = std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&path));
            c.env("PATH", std::env::join_paths(all).map_err(|e| e.to_string())?);
        }
        c.args(args).current_dir(folder).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        coverage::watch(&mut c)?;
        c.env("SEMADEX_DEBUG", self.port.to_string()).env("SEMADEX_DEBUG_TOKEN", &self.token).env("SEMADEX_DEBUGPY", debugpy()?).env("PYTHONUNBUFFERED", "1");
        // Its own group, so that all it started can be ended with it.
        let mut child = c.process_group(0).spawn().map_err(|e| format!("{program}: {e}"))?;
        self.child = Some(child.id() as i32);
        let readers = [self.reader("stdout", child.stdout.take()), self.reader("stderr", child.stderr.take())];
        let to = self.to.clone();
        std::thread::spawn(move || {
            let status = child.wait().ok();
            // Something it left behind may hold them open.
            let end = Instant::now() + Duration::from_millis(500);
            while Instant::now() < end && readers.iter().any(|r| !r.is_finished()) {
                std::thread::sleep(Duration::from_millis(2));
            }
            let code = status.and_then(|s| s.code().or_else(|| s.signal().map(|n| 128 + n)));
            let _ = to.send(Event::Exited(code.map(i64::from)));
        });
        Ok(())
    }

    fn reader(&self, category: &'static str, from: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<()> {
        let to = self.to.clone();
        std::thread::spawn(move || {
            let Some(from) = from else { return };
            let mut from = BufReader::new(from);
            let mut line = vec![];
            while from.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                if to.send(Event::Output(category, String::from_utf8_lossy(&line).into_owned())).is_err() {
                    return;
                }
                line.clear();
            }
        })
    }

    /// Puts debugpy into a program that runs already.
    fn inject(&mut self) -> Result<(), String> {
        let pid = self.launch["processId"].as_u64().ok_or("there is no process number")?;
        let python = interpreter(pid)?;
        let has = |c: &str| std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(c).exists()));
        let version = Command::new(&python).args(["-I", "-S", "-c", "import sys; print(sys.version_info >= (3, 14))"]).output();
        let version = version.map_err(|e| format!("{}: {e}", python.display()))?;
        match version.stdout.trim_ascii() {
            b"True" => {}
            b"False" if has("gdb") || has("lldb") => {}
            b"False" => return Err("a program that runs already can be debugged with Python 3.14 or later, or where GDB or LLDB is installed".into()),
            _ => return Err(format!("process {pid} is not a Python program")),
        }
        let mut c = Command::new(python);
        c.arg("-I").arg(run::scripts()?.join("semadex_attach.py")).arg(pid.to_string()).arg(debugpy()?).arg(self.port.to_string());
        let by = if has("gdb") && !cfg!(target_os = "macos") {
            "gdb"
        } else if has("lldb") {
            "lldb"
        } else {
            ""
        };
        let by = std::env::var("SEMADEX_ATTACH").unwrap_or_else(|_| by.to_string());
        c.env("SEMADEX_ATTACH", by).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let token = self.token.clone();
        let to = self.to.clone();
        std::thread::spawn(move || {
            let said = c.spawn().and_then(|mut child| {
                child.stdin.take().expect("it is piped").write_all(format!("{token}\n").as_bytes())?;
                child.wait_with_output()
            });
            let why = match said {
                Ok(o) if o.status.success() => {
                    let lines = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
                    let errors: Vec<&str> = lines.lines().filter(|l| l.contains("error:") || l.contains("Error")).collect();
                    let _ = to.send(Event::AttachSaid(errors.join("\n")));
                    return;
                }
                Ok(o) => {
                    let said = String::from_utf8_lossy(&o.stderr).into_owned() + &String::from_utf8_lossy(&o.stdout);
                    let refused = ["ptrace: Operation not permitted", "PermissionError", "Could not attach"].iter().any(|w| said.contains(w));
                    if refused { "the system doesn't let one program look into another; on Linux `sysctl kernel.yama.ptrace_scope=0` allows it, on macOS the same user must run both".into() } else { said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("debugpy doesn't start").to_owned() }
                }
                Err(e) => e.to_string(),
            };
            let _ = to.send(Event::NotAttached(why));
        });
        Ok(())
    }

    fn connected(&mut self, socket: TcpStream) {
        let i = self.next_process;
        self.next_process += 1;
        let Ok(from) = socket.try_clone() else { return };
        let _ = socket.set_nodelay(true);
        let to = self.to.clone();
        std::thread::spawn(move || {
            let mut from = BufReader::new(from);
            while let Some(m) = read(&mut from) {
                if to.send(Event::Python(i, m)).is_err() {
                    return;
                }
            }
            let _ = to.send(Event::PythonGone(i));
        });
        let mut p = Process { socket, pid: None, trusted: false, next: 0, asked: HashMap::new(), breakpoints: HashMap::new(), stopped: HashSet::new(), modules: HashSet::new() };
        p.ask("pydevdAuthorize", json!({"debugServerAccessToken": null}), Asked::Token);
        self.processes.insert(i, p);
    }

    /// Tells a new process what it has to know, and lets it begin.
    fn prepare(&mut self, i: u64) {
        let settings = self.settings();
        let filters = self.filters.clone();
        let Some(p) = self.processes.get_mut(&i) else { return };
        p.trusted = true;
        p.ask("pydevdSystemInfo", json!({}), Asked::Number);
        p.ask("initialize", json!({"clientID": "semadex", "adapterID": "debugpy", "linesStartAt1": true, "columnsStartAt1": true, "pathFormat": "path"}), Asked::Nothing);
        p.ask("attach", settings, Asked::Nothing);
        for (f, list) in &self.breakpoints {
            place(p, f, list);
        }
        p.ask("setExceptionBreakpoints", json!({"filters": filters}), Asked::Nothing);
        p.ask("configurationDone", json!({}), Asked::Nothing);
        if self.attaching
            && let Some(request) = self.start.take()
        {
            self.answer(&request, Ok(json!({})));
        }
    }

    fn gone(&mut self, i: u64) {
        let Some(p) = self.processes.remove(&i) else { return };
        for t in p.stopped {
            self.event("thread", json!({"reason": "exited", "threadId": t * PROCESSES + i}));
        }
        for asked in p.asked.into_values() {
            if let Asked::Core(request) = asked {
                // It can go on and end before it has answered.
                let goes_on = matches!(request["command"].as_str(), Some("continue" | "next" | "stepIn" | "stepOut"));
                self.answer(&request, if goes_on { Ok(json!({})) } else { Err("the process has ended".into()) });
            }
        }
    }

    /// What a process says.
    fn python(&mut self, i: u64, m: Value) {
        let body = &m["body"];
        if m["type"] == "response" {
            let asked = self.processes.get_mut(&i).and_then(|p| p.asked.remove(&m["request_seq"].as_u64()?));
            return match asked {
                Some(Asked::Token) if body["clientAccessToken"] == json!(self.token) => self.prepare(i),
                Some(Asked::Token) => {
                    if let Some(p) = self.processes.remove(&i) {
                        let _ = p.socket.shutdown(Shutdown::Both);
                    }
                }
                Some(Asked::Number) => {
                    if let Some(p) = self.processes.get_mut(&i) {
                        p.pid = body["process"]["pid"].as_i64().map(|n| n as i32);
                    }
                }
                Some(Asked::Breakpoints(ids)) => {
                    for (id, b) in ids.into_iter().zip(body["breakpoints"].as_array().into_iter().flatten()) {
                        if let (Some(p), Some(n)) = (self.processes.get_mut(&i), b["id"].as_u64()) {
                            p.breakpoints.insert(n, id);
                        }
                        self.found(id, b);
                    }
                }
                Some(Asked::Core(mut request)) => {
                    let why = m["message"].as_str().unwrap_or("debugpy refused").trim();
                    if request["command"] == "evaluate" && m["success"] == false && request["again"].is_null() && why.starts_with("SyntaxError") {
                        request["again"] = json!(true);
                        let p = json!({"expression": request["arguments"]["expression"], "frameId": request["arguments"]["frameId"].as_u64().unwrap_or(0) / PROCESSES, "context": "repl"});
                        if let Some(to) = self.processes.get_mut(&i) {
                            to.ask("evaluate", p, Asked::Core(request));
                        }
                        return;
                    }
                    let result = if m["success"] == true { Ok(self.translated(i, &request, body.clone())) } else { Err(why.lines().last().unwrap_or("").to_owned()) };
                    self.answer(&request, result);
                }
                Some(Asked::Nothing) | None => {}
            };
        }
        let Some(p) = self.processes.get_mut(&i) else { return };
        match m["event"].as_str().unwrap_or("") {
            "stopped" => {
                p.stopped.extend(body["threadId"].as_u64());
                let hit: Vec<u64> = body["hitBreakpointIds"].as_array().into_iter().flatten().filter_map(|n| p.breakpoints.get(&n.as_u64()?).copied()).collect();
                let text = [&body["text"], &body["description"]].map(|t| t.as_str().unwrap_or(""));
                // It adds where it is stopped really; the calls show where it was thrown.
                let text = text.map(|t| t.split("       (note: ").next().unwrap_or(""));
                let mut new = json!({"reason": body["reason"], "threadId": outer(i, &body["threadId"]), "allThreadsStopped": false, "hitBreakpointIds": hit});
                if body["reason"] == "exception" {
                    new["text"] = json!(if text[1].is_empty() { text[0].to_owned() } else { format!("{}: {}", text[0].rsplit('.').next().unwrap_or(""), text[1]) });
                }
                self.event("stopped", new);
            }
            "breakpoint" => {
                if let Some(id) = body["breakpoint"]["id"].as_u64().and_then(|n| p.breakpoints.get(&n).copied()) {
                    let b = body["breakpoint"].clone();
                    self.found(id, &b);
                }
            }
            // It waits for that before it ends.
            "terminated" => {
                let _ = p.socket.shutdown(Shutdown::Both);
            }
            "output" => {
                let said = body["output"].as_str().unwrap_or("");
                if let Some((id, why)) = said.trim_start().strip_prefix(FAILED).and_then(|l| l.split_once('\u{1}')) {
                    let id: u64 = id.parse().unwrap_or(0);
                    let why = why.trim_end();
                    let message = format!("the condition could not be evaluated at least once, which counts as not fulfilled: {why}");
                    if let Some(b) = self.breakpoints.values_mut().flatten().find(|b| b.id == id) {
                        b.problem = Some(message.clone());
                        let bp = json!({"id": id, "verified": true, "line": b.line, "message": message});
                        self.event("breakpoint", json!({"reason": "changed", "breakpoint": bp}));
                    }
                    return;
                }
                let Some((id, text)) = said.trim_start().strip_prefix(LOG).and_then(|l| l.split_once('\u{1}')) else {
                    // What code of `evaluate` printed. debugpy's own words are of no use to the reader.
                    if matches!(body["category"].as_str(), Some("stdout" | "stderr")) {
                        self.event("output", json!({"category": body["category"], "output": said}));
                    }
                    return;
                };
                let id: u64 = id.parse().unwrap_or(0);
                let place = self.breakpoints.iter().find_map(|(f, list)| Some((f.clone(), list.iter().find(|b| b.id == id)?.line)));
                if let Some((file, line)) = place {
                    self.event("output", json!({"category": "console", "output": text, "source": {"path": file}, "line": line}));
                }
            }
            _ => {}
        }
    }

    /// The code of a breakpoint is loaded, and debugpy knows its line.
    fn found(&mut self, id: u64, b: &Value) {
        if b["verified"] == true {
            let mut problem = None;
            for ours in self.breakpoints.values_mut().flatten().filter(|o| o.id == id) {
                ours.line = b["line"].as_u64().unwrap_or(ours.line);
                if ours.problem.is_some() {
                    problem = ours.problem.clone();
                }
            }
            let mut bp = json!({"id": id, "verified": true, "line": b["line"]});
            if let Some(message) = problem {
                bp["message"] = json!(message);
            }
            self.event("breakpoint", json!({"reason": "changed", "breakpoint": bp}));
        }
    }

    /// An answer of debugpy as the core wants it.
    fn translated(&mut self, i: u64, request: &Value, mut body: Value) -> Value {
        let Some(p) = self.processes.get_mut(&i) else { return body };
        match request["command"].as_str().unwrap_or("") {
            "stackTrace" => {
                for f in body["stackFrames"].as_array_mut().into_iter().flatten() {
                    if f["name"] == "<module>" {
                        p.modules.extend(f["id"].as_u64());
                    }
                    f["id"] = outer(i, &f["id"]);
                    // It marks the call that is stopped really, below those an exception came from.
                    if let Some(name) = f["name"].as_str().and_then(|n| n.strip_suffix(" (Current frame)")) {
                        f["name"] = json!(name);
                    }
                }
            }
            "scopes" => {
                let is_module = request["arguments"]["frameId"].as_u64().is_some_and(|n| p.modules.contains(&(n / PROCESSES)));
                let scopes = body["scopes"].as_array_mut();
                if let Some(all) = scopes {
                    // The two are the same there.
                    all.truncate(if is_module { 1 } else { 2 });
                    for s in all {
                        p.modules.extend(s["variablesReference"].as_u64().filter(|_| is_module || s["name"] == "Globals"));
                        s["expensive"] = json!(s["name"] == "Globals");
                        s["variablesReference"] = outer(i, &s["variablesReference"]);
                    }
                }
            }
            "variables" => {
                let is_module = request["arguments"]["variablesReference"].as_u64().is_some_and(|n| p.modules.contains(&(n / PROCESSES)));
                if let Some(all) = body["variables"].as_array_mut() {
                    // pytest keeps the parts of an `assert` in names that start with `@`.
                    all.retain(|v| !v["name"].as_str().is_some_and(|n| n.starts_with('@')) && !(is_module && matches!(v["type"].as_str(), Some("module" | "type" | "function" | "ABCMeta" | "EnumType" | "EnumMeta" | "builtin_function_or_method" | "_Feature"))));
                    for v in all {
                        v["variablesReference"] = json!(0);
                    }
                }
            }
            // The text says it all.
            "evaluate" => body["variablesReference"] = json!(0),
            _ => return Value::Object(Map::new()),
        }
        body
    }
}

fn place(p: &mut Process, file: &Path, list: &[Breakpoint]) {
    let all: Vec<Value> = list
        .iter()
        .map(|b| {
            let mut v = json!({"line": b.line});
            // In hexadecimal, because debugpy looks for brackets in what is logged.
            let ours = |function: &str, message: Value| {
                let hex: String = message.to_string().bytes().map(|b| format!("{b:02x}")).collect();
                format!("__import__('sys').modules['semadex_debug'].{function}('{hex}', globals(), locals())")
            };
            if let Some(c) = b.condition.as_str().filter(|c| !c.trim().is_empty()) {
                v["condition"] = json!(ours("holds", json!([b.id, c.trim()])));
            }
            if let Some(l) = &b.log {
                v["logMessage"] = json!(format!("{{{}}}", ours("said", json!([b.id, parts(l)]))));
            }
            v
        })
        .collect();
    let ids = list.iter().map(|b| b.id).collect();
    p.ask("setBreakpoints", json!({"source": {"path": file}, "breakpoints": all}), Asked::Breakpoints(ids));
}

/// The line itself, or the next one that has code. debugpy would take the one before, which may be
/// `def` for the first line of a function. Python runs `def` itself when it loads the file, and who
/// asks to stop there wants to stop in the function.
fn with_code(source: &str, line: u64) -> u64 {
    struct Next<'a> {
        lines: &'a LineIndex,
        source: &'a str,
        line: usize,
        found: Option<usize>,
    }
    impl<'a> Visitor<'a> for Next<'_> {
        fn visit_stmt(&mut self, s: &'a Stmt) {
            let at = |offset| self.lines.line_column(offset, self.source).line.get();
            let is_text = matches!(s, Stmt::Expr(e) if e.value.is_string_literal_expr());
            if let Stmt::FunctionDef(f) = s
                && self.found.is_none()
                && self.line <= at(f.name.start())
                && at(f.name.start()) < f.body.first().map_or(0, |s| at(s.start()))
                && f.decorator_list.last().is_none_or(|d| at(d.end()) < self.line)
            {
                self.line = at(f.name.start()) + 1;
                walk_stmt(self, s);
                // Nothing in it but text.
                self.found = self.found.or(Some(at(s.start())));
            }
            let last = match s {
                Stmt::FunctionDef(_) | Stmt::ClassDef(_) | Stmt::If(_) | Stmt::For(_) | Stmt::While(_) | Stmt::With(_) | Stmt::Try(_) | Stmt::Match(_) => at(s.start()),
                _ => at(s.end()),
            };
            if self.found.is_none() && !is_text && last >= self.line {
                self.found = Some(at(s.start()).max(self.line));
            }
            walk_stmt(self, s);
        }
    }
    let parsed = ruff_python_parser::parse_unchecked_source(source, PySourceType::Python);
    let lines = LineIndex::from_source_text(source);
    let mut next = Next { lines: &lines, source, line: line as usize, found: None };
    next.visit_body(&parsed.syntax().body);
    next.found.map_or(line, |n| n as u64)
}

/// The texts of a message, and the code after each. The core writes `n = {n}, {1: 2}[1] = {{1: 2}[1]}`,
/// so code comes after ` = `.
fn parts(message: &str) -> Vec<(&str, &str)> {
    let mut out = vec![];
    let mut rest = message;
    while let Some(at) = rest.find(" = {").map(|i| i + 4) {
        let (mut depth, mut quote, mut escaped) = (1, None, false);
        let end = rest[at..].char_indices().find(|&(_, c)| {
            match (quote, c) {
                (Some(_), '\\') if !escaped => {
                    escaped = true;
                    return false;
                }
                (Some(q), c) if q == c && !escaped => quote = None,
                (None, '"' | '\'') => quote = Some(c),
                (None, '{') => depth += 1,
                (None, '}') => depth -= 1,
                _ => {}
            }
            escaped = false;
            depth == 0
        });
        let Some((n, _)) = end else { break };
        out.push((&rest[..at - 1], &rest[at..at + n]));
        rest = &rest[at + n + 1..];
    }
    if !rest.is_empty() {
        out.push((rest, ""));
    }
    out
}

fn end_group(pid: i32) {
    // SAFETY: a signal to a process group we made; if it is gone, nothing happens.
    unsafe { libc::kill(-pid, libc::SIGKILL) };
}

/// The folder that has the package `debugpy`: beside this program, or where the tests say.
fn debugpy() -> Result<PathBuf, String> {
    let beside = || Some(std::env::current_exe().ok()?.canonicalize().ok()?.parent()?.join("debugpy"));
    let folder = std::env::var_os("SEMADEX_DEBUGPY_FOLDER").map(PathBuf::from).or_else(beside).unwrap_or_default();
    if folder.join("debugpy/__init__.py").exists() { Ok(folder) } else { Err(format!("debugpy is missing in {}; install the Python plugin again", folder.display())) }
}

/// The Python that a process runs.
fn interpreter(pid: u64) -> Result<PathBuf, String> {
    let gone = || format!("there is no process {pid}");
    if cfg!(target_os = "linux") {
        // The first word is the one in the environment of the project, whose packages it sees.
        let words = std::fs::read(format!("/proc/{pid}/cmdline")).map_err(|_| gone())?;
        let first = String::from_utf8_lossy(words.split(|b| *b == 0).next().unwrap_or_default()).into_owned();
        if first.starts_with('/') && first.contains("python") {
            return Ok(PathBuf::from(first));
        }
        return std::fs::read_link(format!("/proc/{pid}/exe")).map_err(|e| format!("process {pid}: {e}"));
    }
    let out = Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().map_err(|e| format!("ps: {e}"))?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if name.is_empty() { Err(gone()) } else { Ok(PathBuf::from(name)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_breakpoint_goes_to_the_next_code() {
        let source = "import a\n\n\ndef f(\n    x,\n):\n    \"\"\"Text\n    more\"\"\"\n    # why\n    if x:\n        return a(\n            x,\n        )\n    # end\n\nf(1)\n";
        let got: Vec<u64> = [1, 2, 4, 7, 8, 9, 10, 11, 12, 13, 14, 16, 17].iter().map(|l| with_code(source, *l)).collect();
        assert_eq!(got, [1, 10, 10, 10, 10, 10, 10, 11, 12, 13, 16, 16, 17]);
    }

    #[test]
    fn a_message_has_texts_and_code() {
        assert_eq!(parts("here, n = {n}, {'}': 1}['}'] = {{'}': 1}['}']}"), [("here, n = ", "n"), (", {'}': 1}['}'] = ", "{'}': 1}['}']")]);
        assert_eq!(parts("here"), [("here", "")]);
    }
}
