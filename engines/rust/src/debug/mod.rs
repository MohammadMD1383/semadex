//! `rust-engine debug`: a debug adapter for Rust. The work is done by GDB, which reads Rust's expressions
//! and speaks the Debug Adapter Protocol. What it lacks is added here: cargo commands become the program
//! they run, values are written the way Rust writes them, and a panic stops the program.
//!
//! Where there is no GDB, as on macOS, LLDB does it. It takes Rust for C++, so `lldb_rust.py` inside of it
//! writes the values and follows paths; Rust's own formatters for LLDB 18 hang on a `Vec`.

mod expr;
pub mod target;
mod value;

use crate::cargo;
use crate::child::{read, write};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::fs::File;
use std::io::BufReader;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(60);
/// References from here on are ours: scopes put together from several.
const OURS: u64 = 1 << 40;
/// Keeps GDB from reading long lists to their end.
const PRINTERS: &str = include_str!("printers.py");
/// Calls in expressions, and what they need of each debugger.
const CALLS: &str = include_str!("calls.py");
const GDB_CALLS: &str = include_str!("calls_gdb.py");
const LLDB_CALLS: &str = include_str!("calls_lldb.py");
/// Two commands for LLDB: `semadex-locals` and `semadex-eval`.
const LLDB: &str = include_str!("lldb_rust.py");
/// So many entries of a list are gone through for one far behind.
const FAR: usize = 100_000;
/// What a panic runs through when nothing catches it before the program unwinds.
const PANIC: [&str; 2] = ["__rustc::rust_panic", "rust_panic"];

/// The program that does the work.
#[derive(Clone, Debug, PartialEq)]
enum Backend {
    Gdb(PathBuf),
    /// `lldb-dap`.
    Lldb(PathBuf),
}

struct Debugger {
    lldb: bool,
    /// Holds the script for LLDB.
    _files: Option<tempfile::TempDir>,
    /// LLDB answers `launch` only when the program runs.
    launched: Mutex<Option<std::sync::mpsc::Receiver<Value>>>,
    /// Thread and place in its stack, by the frame's number.
    frames: Mutex<HashMap<u64, (u64, u64)>>,
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    next: AtomicI64,
    pending: Mutex<HashMap<i64, Sender<Value>>>,
    /// How many parts a reference has. GDB fails when asked for more.
    counts: Mutex<HashMap<u64, u64>>,
    /// Programs that the debugged one starts are held too. LLDB can't, and has said so.
    follows: AtomicBool,
}

/// How long after the end of the program its output is waited for.
const LAST_WORDS: Duration = Duration::from_millis(150);

/// How long at a panic its message is waited for.
const PANIC_WORDS: Duration = Duration::from_millis(1500);

/// A breakpoint that is decided here and not by the debugger.
#[derive(Clone)]
struct Special {
    condition: Option<String>,
    log: Option<String>,
    path: Value,
    line: Value,
}

#[derive(Default)]
struct State {
    panics: HashSet<u64>,
    special: HashMap<u64, Special>,
    /// Which of them are in a file.
    of_file: HashMap<String, Vec<u64>>,
    scopes: HashMap<u64, Vec<u64>>,
    /// The end of what the program wrote to stderr.
    said: String,
    process: Option<u64>,
}

struct Session {
    out: Mutex<std::io::Stdout>,
    next: AtomicI64,
    debugger: OnceLock<Debugger>,
    state: Mutex<State>,
    /// It stopped because of a panic.
    panicked: AtomicBool,
    stepping: AtomicBool,
    /// Breakpoints for the step under way.
    armed: Mutex<HashSet<u64>>,
    is_armed: AtomicBool,
    /// The step under way, and the function and line where it began.
    step: Mutex<(String, Option<(String, u64)>)>,
    /// How often this step was led out of the standard library.
    outs: AtomicU64,
    scope: AtomicU64,
    ended: AtomicBool,
    /// The program ran before we came, and goes on after us.
    attached: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Debugger {
    fn begin(&self, command: &str, arguments: Value) -> std::sync::mpsc::Receiver<Value> {
        let seq = self.next.fetch_add(1, Ordering::SeqCst);
        let (to, from) = channel();
        lock(&self.pending).insert(seq, to);
        let m = json!({"seq": seq, "type": "request", "command": command, "arguments": arguments});
        if write(&mut *lock(&self.stdin), &m).is_err() {
            lock(&self.pending).remove(&seq);
        }
        from
    }

    fn finish(&self, answer: std::sync::mpsc::Receiver<Value>, limit: Duration) -> Result<Value, String> {
        let r = answer.recv_timeout(limit).map_err(|_| "the debugger does not answer".to_owned())?;
        if r["success"] == json!(true) {
            let b = &r["body"];
            let lists = [&b["variables"], &b["scopes"]].into_iter().filter_map(Value::as_array).flatten();
            for v in lists.chain([b]) {
                let count = v["indexedVariables"].as_u64().or(v["namedVariables"].as_u64());
                if let (Some(reference), Some(count)) = (v["variablesReference"].as_u64(), count) {
                    lock(&self.counts).insert(reference, count);
                }
            }
            return Ok(b.clone());
        }
        let long = r["body"]["error"]["format"].as_str();
        Err(long.or(r["message"].as_str()).unwrap_or("the debugger refused").to_owned())
    }

    fn request(&self, command: &str, arguments: Value) -> Result<Value, String> {
        let of = (command == "stackTrace").then(|| (arguments["threadId"].as_u64(), arguments["startFrame"].as_u64().unwrap_or(0)));
        let r = self.finish(self.begin(command, arguments), LIMIT);
        if let (Some((Some(thread), first)), Ok(r)) = (of, &r) {
            let ids = r["stackFrames"].as_array().into_iter().flatten().zip(first..);
            lock(&self.frames).extend(ids.filter_map(|(f, i)| Some((f["id"].as_u64()?, (thread, i)))));
        }
        r
    }

    fn parts(&self, reference: u64, most: usize) -> Vec<Value> {
        let mut p = json!({"variablesReference": reference});
        if let Some(count) = lock(&self.counts).get(&reference) {
            (p["start"], p["count"]) = (json!(0), json!((most as u64).min(*count)));
        }
        if p["count"] == json!(0) {
            return Vec::new();
        }
        let list = |r: Value| r["variables"].as_array().cloned().unwrap_or_default();
        let one = |i: u64| self.request("variables", json!({"variablesReference": reference, "start": i, "count": 1})).ok();
        let mut all = match self.request("variables", p.clone()) {
            Ok(r) => list(r),
            // One without a value yet can spoil the whole list.
            Err(_) => (0..p["count"].as_u64().unwrap_or(0)).filter_map(one).flat_map(list).collect(),
        };
        all.truncate(most);
        all
    }

    /// One of our commands inside LLDB.
    fn command(&self, name: &str, frame: &Value, more: &str) -> Result<Value, String> {
        // Some versions run it in the thread that was chosen last, so it is told which one is meant.
        let place = frame.as_u64().and_then(|f| lock(&self.frames).get(&f).copied());
        let (thread, index) = place.ok_or("the program has gone on since")?;
        let r = self
            .request("evaluate", json!({"expression": format!("`{name} {thread} {index} {more}"), "frameId": frame, "context": "repl"}))?;
        let text = r["result"].as_str().unwrap_or("");
        let json = text.lines().find(|l| l.starts_with('{')).and_then(|l| serde_json::from_str::<Value>(l).ok());
        let r =
            json.ok_or_else(|| if text.is_empty() { "LLDB has no Python, which this needs".to_owned() } else { text.trim().to_owned() })?;
        r["error"].as_str().map_or(Ok(r.clone()), |e| Err(e.to_owned()))
    }

    fn top(&self, thread: &Value, levels: usize) -> Vec<Value> {
        let r = self.request("stackTrace", json!({"threadId": thread, "startFrame": 0, "levels": levels})).unwrap_or_default();
        r["stackFrames"].as_array().cloned().unwrap_or_default()
    }

    /// Runs Python inside of GDB and gives what it prints.
    fn python(&self, code: &str) -> Result<String, String> {
        let r = self.request("evaluate", json!({"expression": format!("python {code}"), "context": "repl"}))?;
        Ok(r["result"].as_str().unwrap_or("").to_owned())
    }

    /// Runs one of our helpers for steps: `arm`, `out` or `disarm`. Gives the numbers of the breakpoints it made, and
    /// nothing if it can't.
    fn steps(&self, what: &str, thread: &Value) -> Option<HashSet<u64>> {
        if !self.lldb {
            let arguments = if what == "disarm" { String::new() } else { thread.to_string() };
            // Its own breakpoints have numbers below zero.
            let said = self.python(&format!("semadex_{what}({arguments})")).ok()?;
            let done = what != "out" || said.contains("armed");
            return done.then(HashSet::new);
        }
        // The command wants a frame.
        let r = self.command(&format!("semadex-{what}"), &self.top(thread, 1).first()?["id"], "").ok()?;
        let ids: HashSet<u64> = r["ids"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
        (what != "out" || !ids.is_empty()).then_some(ids)
    }

    fn evaluate(&self, code: &str, frame: &Value) -> Result<Value, String> {
        expr::evaluate(code.trim(), &Stopped { debugger: self, frame })
    }

    /// Without what only [`expr`] knows.
    fn ask(&self, code: &str, frame: &Value) -> Result<Value, String> {
        let mut v = self.asked(code, frame)?;
        // A call isn't made again when its result is needed again.
        if let (Value::Object(o), true) = (&mut v.0, code.contains('(')) {
            o.insert("path".into(), json!(v.1));
        }
        Ok(v.0)
    }

    fn asked(&self, code: &str, frame: &Value) -> Result<(Value, String), String> {
        if self.lldb {
            let code = self.with_calls(code, frame)?;
            if code == "()" {
                return Ok((json!({"value": "()", "type": "()", "variablesReference": 0}), code));
            }
            return Ok((value::evaluate(&code, &|c| self.command("semadex-eval", frame, &ascii(c)), None)?, code));
        }
        let ask = |c: &str| self.request("evaluate", json!({"expression": c, "frameId": frame, "context": "watch"}));
        let far = value::furthest(code).filter(|n| *n >= 200);
        let limit = |n: usize| {
            let set = json!({"expression": format!("python semadex_limit[0] = {n}"), "context": "repl"});
            let _ = self.request("evaluate", set);
        };
        if let Some(n) = far {
            if n >= FAR {
                return Err(format!("entries after {FAR} can't be shown"));
            }
            limit(n + 1);
        }
        let r = self.with_calls(code, frame).and_then(|code| Ok((value::evaluate(&code, &ask, Some(&|r, n| self.parts(r, n)))?, code)));
        if far.is_some() {
            limit(200);
        }
        r
    }

    /// The expression with its calls made and their results in the place of them.
    fn with_calls(&self, code: &str, frame: &Value) -> Result<String, String> {
        if !code.contains('(') {
            return Ok(code.to_owned());
        }
        if self.lldb {
            let said = self.command("semadex-say", frame, &ascii(code))?;
            return Ok(said["code"].as_str().unwrap_or(code).to_owned());
        }
        let run = format!("python semadex_say({})", ascii(code));
        let r = self.request("evaluate", json!({"expression": run, "frameId": frame, "context": "repl"})).unwrap_or_default();
        let said = r["result"].as_str().and_then(|t| t.lines().find_map(|l| l.strip_prefix("semadex:")));
        let said: Value = said.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
        match said["error"].as_str() {
            Some(why) => Err(why.to_owned()),
            // GDB has no script of ours when Rust's own are missing.
            None => Ok(said["code"].as_str().unwrap_or(code).to_owned()),
        }
    }

    fn render(&self, v: &Value) -> String {
        if self.lldb {
            return v["value"].as_str().unwrap_or("").to_owned();
        }
        value::render(v, &|r, n| self.parts(r, n))
    }
}

/// A frame of the program, for expressions.
struct Stopped<'a> {
    debugger: &'a Debugger,
    frame: &'a Value,
}

impl expr::Program for Stopped<'_> {
    fn ask(&self, code: &str) -> Result<Value, String> {
        self.debugger.ask(code, self.frame)
    }

    fn text(&self, v: &Value) -> String {
        self.debugger.render(v)
    }

    fn whole(&self, path: &str) -> Result<String, String> {
        let d = self.debugger;
        if d.lldb {
            let wide = json!([path, expr::MOST]).to_string();
            return Ok(d.render(&d.command("semadex-eval", self.frame, &wide)?));
        }
        let set = |entries: usize, letters: usize| {
            d.python(&format!("semadex_limit[0] = {entries}; gdb.execute('set print elements {letters}')"))
        };
        set(expr::MOST + 1, 1_000_000)?;
        let r = d.ask(path, self.frame).map(|v| value::render_all(&v, &|r, n| d.parts(r, n), expr::MOST));
        set(200, 1000)?;
        r
    }
}

pub fn main() {
    let s = Arc::new(Session {
        out: Mutex::new(std::io::stdout()),
        next: AtomicI64::new(1),
        debugger: OnceLock::new(),
        state: Default::default(),
        panicked: AtomicBool::new(false),
        stepping: AtomicBool::new(false),
        armed: Default::default(),
        is_armed: AtomicBool::new(false),
        step: Default::default(),
        outs: AtomicU64::new(0),
        scope: AtomicU64::new(OURS),
        ended: AtomicBool::new(false),
        attached: AtomicBool::new(false),
    });
    let mut input = std::io::stdin().lock();
    while let Some(m) = read(&mut input) {
        let command = m["command"].as_str().unwrap_or("").to_owned();
        match command.as_str() {
            // Takes as long as cargo does. Meanwhile the user may give up.
            "launch" | "attach" => {
                let s = s.clone();
                std::thread::spawn(move || {
                    let r = if m["command"] == json!("attach") { s.attach(&m["arguments"]) } else { s.launch(&m["arguments"]) };
                    let failed = r.is_err();
                    s.answer(&m, r);
                    if failed {
                        s.event("terminated", json!({}));
                    }
                });
            }
            "disconnect" | "terminate" => {
                s.end();
                s.answer(&m, Ok(json!({})));
                return;
            }
            _ => {
                let r = s.handle(&command, &m["arguments"]);
                s.answer(&m, r);
            }
        }
    }
    s.end();
}

impl Session {
    fn say(&self, mut m: Value) {
        m["seq"] = json!(self.next.fetch_add(1, Ordering::SeqCst));
        let _ = write(&mut *lock(&self.out), &m);
    }

    fn event(&self, name: &str, body: Value) {
        self.say(json!({"type": "event", "event": name, "body": body}));
    }

    fn answer(&self, m: &Value, r: Result<Value, String>) {
        let mut a = json!({"type": "response", "request_seq": m["seq"], "command": m["command"], "success": r.is_ok()});
        match r {
            Ok(b) => a["body"] = b,
            Err(e) => a["message"] = json!(e),
        }
        self.say(a);
    }

    fn note(&self, text: &str) {
        self.event("output", json!({"category": "important", "output": format!("{text}\n")}));
    }

    fn debugger(&self) -> Result<&Debugger, String> {
        self.debugger.get().ok_or_else(|| "no program was started".to_owned())
    }

    fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
        let Some(d) = self.debugger.get() else { return };
        if self.attached.load(Ordering::SeqCst) {
            // A debugger that is killed leaves its breakpoints in the program, which would die of them.
            let _ = d.finish(d.begin("disconnect", json!({"terminateDebuggee": false})), Duration::from_secs(5));
            let mut c = lock(&d.child);
            let mut gone = false;
            for _ in 0..500 {
                gone = !matches!(c.try_wait(), Ok(None));
                if gone {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if !gone {
                let _ = c.kill();
                let _ = c.wait();
            }
            // LLDB can leave it stopped, as if by Ctrl-Z.
            if let Some(pid) = lock(&self.state).process {
                go_on(pid);
            }
            return;
        }
        let _ = d.finish(d.begin("disconnect", json!({"terminateDebuggee": true})), Duration::from_millis(400));
        if let Some(p) = lock(&self.state).process {
            #[cfg(unix)]
            // With what it started: both debuggers give it a group of its own.
            for who in [format!("-{p}"), p.to_string()] {
                let _ = Command::new("kill").args(["-9", "--", &who]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            }
            #[cfg(windows)]
            let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &p.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        let mut c = lock(&d.child);
        let _ = c.kill();
        let _ = c.wait();
    }

    fn launch(self: &Arc<Self>, p: &Value) -> Result<Value, String> {
        let command: Vec<String> = p["command"].as_array().into_iter().flatten().filter_map(|w| Some(w.as_str()?.to_owned())).collect();
        if command.is_empty() {
            return Err("`command` is missing".into());
        }
        let cwd = PathBuf::from(p["cwd"].as_str().unwrap_or("."));
        let mut env: Vec<(String, String)> =
            p["env"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect();
        if env.is_empty() {
            env = std::env::vars().collect();
        }
        let program = installed()?;
        self.event("progressStart", json!({"progressId": "build", "title": "Building"}));
        let t = target::find(&command, &cwd, &env, |l| self.event("progressUpdate", json!({"progressId": "build", "message": l})));
        let ready = t.and_then(|t| self.start(&program, &cwd, t, env, None));
        self.event("progressEnd", json!({"progressId": "build"}));
        ready?;
        self.event("initialized", json!({}));
        Ok(json!({}))
    }

    fn attach(self: &Arc<Self>, p: &Value) -> Result<Value, String> {
        let pid = p["pid"].as_u64().ok_or("`pid` is missing")?;
        let cwd = PathBuf::from(p["cwd"].as_str().unwrap_or("."));
        let program = target::running(pid).ok_or_else(|| format!("there is no process {pid}, or it belongs to another user"))?;
        self.attached.store(true, Ordering::SeqCst);
        lock(&self.state).process = Some(pid);
        let t = target::Target { program, cwd: cwd.clone(), ..Default::default() };
        self.start(&installed()?, &cwd, t, std::env::vars().collect(), Some(pid)).map_err(may_not)?;
        self.event("initialized", json!({}));
        Ok(json!({}))
    }

    /// Starts the debugger with the program loaded, so that breakpoints find their place. The program runs
    /// from `configurationDone` on.
    fn start(
        self: &Arc<Self>,
        backend: &Backend,
        cwd: &Path,
        t: target::Target,
        mut env: Vec<(String, String)>,
        pid: Option<u64>,
    ) -> Result<(), String> {
        if self.ended.load(Ordering::SeqCst) {
            return Err("ended".into());
        }
        let root = target::sysroot(cwd);
        let etc = root.as_ref().map(|r| r.join("lib/rustlib/etc")).filter(|e| e.is_dir());
        // The standard library names its files after the commit it was built from.
        let sources = root.as_ref().map(|r| r.join("lib/rustlib/src/rust")).filter(|s| s.is_dir());
        let mapped = sources.and_then(|s| Some((format!("/rustc/{}", commit(cwd)?), s.display().to_string())));
        let (Backend::Gdb(program) | Backend::Lldb(program)) = backend;
        let lldb = matches!(backend, Backend::Lldb(_));
        let mut c = Command::new(program);
        c.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        env.retain(|(k, _)| !t.env.iter().any(|(n, _)| if cfg!(windows) { n.eq_ignore_ascii_case(k) } else { n == k }));
        env.extend(t.env);
        let mut launch = json!({"program": t.program, "args": t.args, "cwd": t.cwd});
        let mut files = None;
        #[cfg(unix)]
        let mut pipes = Vec::new();
        if lldb {
            let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            let script = dir.path().join("lldb_rust.py");
            std::fs::write(&script, [LLDB, CALLS, LLDB_CALLS].concat()).map_err(|e| format!("{}: {e}", script.display()))?;
            let script_path = script.to_string_lossy().replace('\\', "/");
            launch["initCommands"] = json!([
                "settings set symbols.enable-external-lookup false",
                format!("command script import \"{script_path}\""),
                "settings set target.process.thread.step-avoid-regexp ^<?(core|alloc|std)::",
            ]);
            launch["sourceMap"] = mapped.iter().map(|(from, to)| json!([from, to])).collect();
            // Each version takes the list, only later ones an object.
            launch["env"] = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
            if let Some(pid) = pid {
                launch["pid"] = json!(pid);
                launch["stopOnEntry"] = json!(false);
            } else {
                // By itself LLDB gives the program a terminal on Unix, where it writes colors and mixes both kinds of output.
                let commands = launch["initCommands"].as_array_mut().expect("just made");
                #[cfg(unix)]
                {
                    commands.push(json!("settings set target.input-path /dev/null"));
                    for (category, setting) in [("stdout", "output"), ("stderr", "error")] {
                        let path = dir.path().join(category);
                        pipes.push((category, pipe(&path).map_err(|e| format!("{}: {e}", path.display()))?));
                        commands.push(json!(format!("settings set target.{setting}-path \"{}\"", path.display())));
                    }
                }
                #[cfg(windows)]
                {
                    commands.push(json!("settings set target.input-path NUL"));
                }
            }
            files = Some(dir);
        } else {
            c.args(["-q", "-nx", "-iex", "set debuginfod enabled off", "-iex", "set print elements 1000", "-iex", "set host-charset UTF-8"]);
            // Steps go through the user's code.
            for library in ["core", "alloc", "std"] {
                c.arg("-iex").arg(format!("skip -rfu ^<*{library}::"));
            }
            if let Some(e) = &etc {
                c.arg(format!("--directory={}", e.display()))
                    .arg("-iex")
                    .arg(format!("add-auto-load-safe-path {}", e.display()))
                    .env("PYTHONPATH", e);
                // A JSON string is one for Python too.
                for script in [PRINTERS, CALLS, GDB_CALLS] {
                    c.arg("-iex").arg(format!("python exec({}, globals())", json!(script)));
                }
            }
            if let Some((from, to)) = &mapped {
                c.arg("-iex").arg(format!("set substitute-path {from} {to}"));
            }
            if let Some(log) = std::env::var_os("SEMADEX_GDB_LOG") {
                c.arg("-iex").arg(format!("set debug dap-log-file {}", log.display()));
            }
            c.args(["-i", "dap"]).arg(&t.program);
            launch["env"] = env.into_iter().map(|(k, v)| (k, json!(v))).collect::<serde_json::Map<_, _>>().into();
            if let Some(pid) = pid {
                launch = json!({"pid": pid});
            }
        }
        let mut child = c.spawn().map_err(|e| format!("{}: {e}", program.display()))?;
        let (stdin, stdout) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
        let d = Debugger {
            lldb,
            _files: files,
            launched: Default::default(),
            frames: Default::default(),
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            next: AtomicI64::new(1),
            pending: Default::default(),
            counts: Default::default(),
            follows: AtomicBool::new(false),
        };
        let _ = self.debugger.set(d);
        let d = self.debugger()?;
        let (events, heard) = channel::<Value>();
        #[cfg(unix)]
        for (category, from) in pipes {
            let events = events.clone();
            std::thread::spawn(move || copy_output(from, category, &events));
        }
        let me = self.clone();
        std::thread::spawn(move || {
            let mut out = BufReader::new(stdout);
            let d = me.debugger.get().expect("just set");
            while let Some(m) = read(&mut out) {
                if m["type"] == json!("event") {
                    let _ = events.send(m);
                } else if let Some(to) = m["request_seq"].as_i64().and_then(|i| lock(&d.pending).remove(&i)) {
                    let _ = to.send(m);
                }
            }
            lock(&d.pending).clear();
            let _ = events.send(json!({"event": "terminated"}));
        });
        d.request(
            "initialize",
            json!({"clientID": "semadex", "adapterID": "rust", "linesStartAt1": true, "columnsStartAt1": true, "pathFormat": "path",
            "supportsVariableType": true, "supportsVariablePaging": true}),
        )?;
        let mut refused = None;
        if lldb {
            // It gets ready once it knows the program.
            refused = Some(d.begin(if pid.is_some() { "attach" } else { "launch" }, launch));
        } else {
            let _ = LAUNCH.set(launch);
        }
        let begin = Instant::now();
        while begin.elapsed() < LIMIT {
            if let Some(r) = refused.as_ref().and_then(|r| r.try_recv().ok()) {
                // Some versions say yes before they are ready.
                if r["success"] != json!(true) {
                    let why = r["body"]["error"]["format"].as_str().or(r["message"].as_str()).unwrap_or("LLDB can't start the program");
                    return Err(why.to_owned());
                }
                refused = None;
            }
            match heard.recv_timeout(Duration::from_millis(100)) {
                Ok(m) if m["event"] == json!("initialized") => {
                    if let Some(n) = &t.note {
                        self.note(n);
                    }
                    *lock(&d.launched) = refused;
                    let me = self.clone();
                    std::thread::spawn(move || {
                        let is = |m: &Value, name: &str| m["event"] == json!(name);
                        let mut later = std::collections::VecDeque::new();
                        while let Some(m) = later.pop_front().or_else(|| heard.recv().ok()) {
                            // The end may be told before the last words.
                            while (is(&m, "exited") || is(&m, "terminated"))
                                && let Ok(next) = heard.recv_timeout(LAST_WORDS)
                            {
                                if is(&next, "output") { me.heard(next) } else { later.push_back(next) }
                            }
                            // So may the stop at a panic, before the message of it.
                            let until = Instant::now() + PANIC_WORDS;
                            while is(&m, "stopped")
                                && let Some(most) = me.waits_for_message(&m["body"])
                                && let Ok(next) = heard.recv_timeout(until.saturating_duration_since(Instant::now()).min(most))
                            {
                                if is(&next, "output") { me.heard(next) } else { later.push_back(next) }
                            }
                            me.heard(m);
                        }
                    });
                    return Ok(());
                }
                Ok(m) if m["event"] == json!("terminated") => return Err(format!("{} ended at once", program.display())),
                _ => {}
            }
        }
        Err("the debugger does not get ready".into())
    }

    fn handle(&self, command: &str, p: &Value) -> Result<Value, String> {
        if command == "initialize" {
            return Ok(json!({"supportsConfigurationDoneRequest": true, "supportsConditionalBreakpoints": true, "supportsLogPoints": true,
                "exceptionBreakpointFilters": [{"filter": "panic", "label": "Panics", "default": true}]}));
        }
        let d = self.debugger()?;
        match command {
            "setBreakpoints" => self.set(d, p),
            "setExceptionBreakpoints" => {
                let on = p["filters"].as_array().is_some_and(|f| f.contains(&json!("panic")));
                let names: Vec<Value> = PANIC.iter().filter(|_| on).map(|n| json!({"name": n})).collect();
                let r = d.request("setFunctionBreakpoints", json!({"breakpoints": names}))?;
                lock(&self.state).panics = r["breakpoints"].as_array().into_iter().flatten().filter_map(|b| b["id"].as_u64()).collect();
                Ok(json!({}))
            }
            "configurationDone" => {
                if d.lldb {
                    d.request(command, json!({}))?;
                    if let Some(l) = lock(&d.launched).take() {
                        d.finish(l, LIMIT).map_err(may_not)?;
                    }
                    return Ok(json!({}));
                }
                if self.attached.load(Ordering::SeqCst) {
                    let there = d.begin("attach", LAUNCH.get().cloned().unwrap_or_default());
                    let _ = d.begin(command, json!({}));
                    d.finish(there, LIMIT).map_err(may_not)?;
                    // It stopped for that, and is to go on.
                    let threads = d.request("threads", json!({}))?;
                    d.request("continue", json!({"threadId": threads["threads"][0]["id"].as_u64().unwrap_or(1)}))?;
                    return Ok(json!({}));
                }
                // Some versions of GDB run the program on `launch`, and later ones here. Both have the breakpoints by now.
                let mut launch = LAUNCH.get().cloned().unwrap_or_default();
                if d.follows.load(Ordering::SeqCst) && launch["env"]["RUST_TEST_THREADS"].is_null() {
                    // GDB gets stuck when two threads start a program at the same time.
                    launch["env"]["RUST_TEST_THREADS"] = json!("1");
                    self.note(
                        "a breakpoint is in no file of this program, so programs that it starts are followed, and tests run one at a time",
                    );
                }
                let launched = d.begin("launch", launch);
                let _ = d.begin(command, json!({}));
                d.finish(launched, LIMIT)?;
                Ok(json!({}))
            }
            "continue" | "next" | "stepIn" | "stepOut" => {
                self.stepping.store(command != "continue", Ordering::SeqCst);
                self.panicked.store(false, Ordering::SeqCst);
                lock(&self.state).scopes.clear();
                lock(&d.counts).clear();
                self.outs.store(0, Ordering::SeqCst);
                if command != "continue" {
                    *lock(&self.step) = (command.to_owned(), d.top(&p["threadId"], 1).first().map(place_of));
                }
                if command == "stepIn" {
                    *lock(&self.armed) = d.steps("arm", &p["threadId"]).unwrap_or_default();
                    self.is_armed.store(true, Ordering::SeqCst);
                }
                if !d.lldb && d.follows.load(Ordering::SeqCst) {
                    let what = if command == "continue" { "forget()".to_owned() } else { format!("stepping({command:?})") };
                    let _ = d.python(&format!("semadex_{what}"));
                }
                lock(&d.frames).clear();
                d.request(command, p.clone())
            }
            "stackTrace" => {
                let mut r = d.request(command, p.clone())?;
                for f in r["stackFrames"].as_array_mut().into_iter().flatten() {
                    f["name"] = json!(value::without_generics(f["name"].as_str().unwrap_or("")));
                }
                if self.panicked.load(Ordering::SeqCst)
                    && let Some(all) = r["stackFrames"].as_array_mut()
                {
                    // The panic's own machinery is not where it happened.
                    let own = |f: &Value| f["source"]["path"].as_str().is_some_and(is_own);
                    all.drain(..all.iter().position(own).unwrap_or(0));
                }
                Ok(r)
            }
            // The one scope has the number of its frame.
            "scopes" if d.lldb => {
                let id = self.scope.fetch_add(1, Ordering::SeqCst);
                lock(&self.state).scopes.insert(id, vec![p["frameId"].as_u64().unwrap_or(0)]);
                Ok(json!({"scopes": [{"name": "Locals", "variablesReference": id, "expensive": false}]}))
            }
            "variables" if d.lldb => {
                let scope = p["variablesReference"].as_u64().unwrap_or(0);
                let frame = lock(&self.state).scopes.get(&scope).and_then(|f| f.first().copied());
                let mut r = d.command("semadex-locals", &json!(frame), "")?;
                for v in r["variables"].as_array_mut().into_iter().flatten() {
                    v["variablesReference"] = json!(0);
                }
                Ok(r)
            }
            "scopes" => {
                let r = d.request(command, p.clone())?;
                let all: Vec<u64> = r["scopes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|s| matches!(s["name"].as_str(), Some("Arguments" | "Locals")))
                    .filter_map(|s| s["variablesReference"].as_u64())
                    .collect();
                let id = self.scope.fetch_add(1, Ordering::SeqCst);
                lock(&self.state).scopes.insert(id, all);
                Ok(json!({"scopes": [{"name": "Locals", "variablesReference": id, "expensive": false}]}))
            }
            "variables" => {
                let id = p["variablesReference"].as_u64().unwrap_or(0);
                let from = lock(&self.state).scopes.get(&id).cloned().unwrap_or_else(|| vec![id]);
                let mut all: Vec<Value> = Vec::new();
                for v in from.into_iter().flat_map(|r| d.parts(r, 200)) {
                    // What `for`, `match` or `async` keep for themselves, and variables hidden by one of the same name.
                    if v["name"].as_str().is_some_and(|n| {
                        n.starts_with("__")
                            || n == "_task_context"
                            || n.contains(" #")
                            || n == "iter" && v["type"].as_str().is_some_and(|t| t.contains("::iter::"))
                    }) {
                        continue;
                    }
                    all.push(json!({"name": v["name"], "value": d.render(&v), "type": v["type"], "variablesReference": 0}));
                }
                Ok(json!({"variables": all}))
            }
            "evaluate" => {
                let v = d.evaluate(p["expression"].as_str().unwrap_or(""), &p["frameId"])?;
                Ok(json!({"result": d.render(&v), "type": v["type"], "variablesReference": 0}))
            }
            // GDB knows no threads while the program runs, and stops all of them at once.
            "threads" => d.request(command, p.clone()).or_else(|_| Ok(json!({"threads": [{"id": 1, "name": "main"}]}))),
            _ => d.request(command, p.clone()),
        }
    }

    fn set(&self, d: &Debugger, p: &Value) -> Result<Value, String> {
        let mut p = p.clone();
        let path = p["source"]["path"].clone();
        let mut ours: Vec<Option<Special>> = Vec::new();
        for b in p["breakpoints"].as_array_mut().into_iter().flatten() {
            let (condition, log) = (b["condition"].as_str().map(str::to_owned), b["logMessage"].as_str().map(str::to_owned));
            // Comparing numbers is quicker in the debugger. It can't call `len()` or look into a `Vec`.
            // LLDB takes no `.` after a reference either.
            let beyond = |c: char| matches!(c, '(' | '[' | '"' | '\'' | ':' | '{') || d.lldb && matches!(c, '.' | '*');
            let simple = condition.as_ref().is_none_or(|c| !c.contains(beyond) && !(d.lldb && c.contains(" as ")));
            if simple && log.is_none() {
                ours.push(None);
                continue;
            }
            if let Some(o) = b.as_object_mut() {
                o.remove("condition");
                o.remove("logMessage");
            }
            ours.push(Some(Special { condition, log, path: path.clone(), line: b["line"].clone() }));
        }
        let r = d.request("setBreakpoints", p)?;
        let missing = r["breakpoints"].as_array().into_iter().flatten().any(|b| b["verified"] == json!(false));
        if missing && d.lldb && !d.follows.swap(true, Ordering::SeqCst) {
            self.note(&format!(
                "{} is in no file of this program. LLDB doesn't follow programs that this one starts; start that program itself, or join it with `debug attach PID`",
                path.as_str().unwrap_or("a breakpoint")
            ));
        } else if missing && !d.follows.load(Ordering::SeqCst) {
            // It may be in a program that this one starts.
            let on = d.python("semadex_follow(); print(semadex_kids['on'])").is_ok_and(|t| t.contains("True"));
            d.follows.store(on, Ordering::SeqCst);
        }
        let mut s = lock(&self.state);
        for old in s.of_file.remove(path.as_str().unwrap_or("")).unwrap_or_default() {
            s.special.remove(&old);
        }
        let mut ids = Vec::new();
        for (b, o) in r["breakpoints"].as_array().into_iter().flatten().zip(ours) {
            if let (Some(id), Some(mut o)) = (b["id"].as_u64(), o) {
                if b["line"].is_u64() {
                    o.line = b["line"].clone();
                }
                s.special.insert(id, o);
                ids.push(id);
            }
        }
        s.of_file.insert(path.as_str().unwrap_or("").to_owned(), ids);
        Ok(r)
    }

    fn heard(&self, mut m: Value) {
        if m["event"] == json!("output")
            && let Some(t) = m["body"]["output"].as_str()
        {
            // LLDB runs the program in a terminal, which ends lines its own way.
            m["body"]["output"] = json!(t.replace("\r\n", "\n"));
        }
        let body = &m["body"];
        match m["event"].as_str().unwrap_or("") {
            "stopped" => return self.stopped(body.clone()),
            "process" => {
                let known = &mut lock(&self.state).process;
                *known = body["systemProcessId"].as_u64().or(*known);
            }
            "breakpoint" => {
                let b = &body["breakpoint"];
                if let (Some(id), true) = (b["id"].as_u64(), b["line"].is_u64())
                    && let Some(s) = lock(&self.state).special.get_mut(&id)
                {
                    s.line = b["line"].clone();
                }
            }
            "output" => {
                let text = body["output"].as_str().unwrap_or("");
                // What the debugger itself has to say is of no use to the user.
                if !matches!(body["category"].as_str(), Some("stdout" | "stderr")) || is_chatter(text) {
                    return;
                }
                let said = &mut lock(&self.state).said;
                said.push_str(text);
                if said.len() > 20_000 {
                    let cut = (said.len() - 10_000..).find(|i| said.is_char_boundary(*i)).unwrap_or(0);
                    said.drain(..cut);
                }
            }
            "module" | "loadedSource" | "initialized" | "capabilities" | "memory" | "invalidated" => return,
            _ => {}
        }
        self.say(json!({"type": "event", "event": m["event"], "body": body}));
    }

    fn stopped(&self, mut body: Value) {
        // LLDB's `breakpoint 1.1` says nothing that the rest doesn't.
        if let Some(b) = body.as_object_mut() {
            b.remove("description");
        }
        if body["reason"] == json!("attach") {
            return;
        }
        let mut hit: Vec<u64> = body["hitBreakpointIds"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
        if self.stepping.load(Ordering::SeqCst)
            && let Ok(d) = self.debugger()
        {
            let armed = std::mem::take(&mut *lock(&self.armed));
            let any = !hit.is_empty() || body["hitBreakpointIds"].as_array().is_some_and(|h| !h.is_empty());
            hit.retain(|h| !armed.contains(h));
            if self.is_armed.swap(false, Ordering::SeqCst) {
                d.steps("disarm", &body["threadId"]);
            }
            if hit.is_empty() && (any || body["reason"] == json!("step")) {
                body["reason"] = json!("step");
                if let Some(b) = body.as_object_mut() {
                    b.remove("hitBreakpointIds");
                }
                let stack = d.top(&body["threadId"], 100);
                let mut own = stack.iter().map(|f| f["source"]["path"].as_str().is_some_and(is_own));
                let outs = self.outs.load(Ordering::SeqCst);
                let (command, from) = lock(&self.step).clone();
                let thread = json!({"threadId": body["threadId"]});
                if own.next() == Some(false) && own.any(|o| o) {
                    // At the end of a closure or function that the library called, the step ends in the library.
                    if outs < 20
                        && let Some(armed) = d.steps("out", &body["threadId"])
                    {
                        *lock(&self.armed) = armed;
                        self.is_armed.store(true, Ordering::SeqCst);
                        self.outs.store(outs + 1, Ordering::SeqCst);
                        if d.request("continue", thread).is_ok() {
                            return;
                        }
                    }
                } else if (1..20).contains(&outs) && stack.first().map(place_of) == from {
                    // Back in the middle of the line where it began.
                    self.outs.store(outs + 1, Ordering::SeqCst);
                    if command == "stepIn" {
                        *lock(&self.armed) = d.steps("arm", &body["threadId"]).unwrap_or_default();
                        self.is_armed.store(true, Ordering::SeqCst);
                    }
                    if d.request(&command, thread).is_ok() {
                        return;
                    }
                }
            }
        }
        let (panic, special) = {
            let s = lock(&self.state);
            (hit.iter().any(|h| s.panics.contains(h)), hit.iter().map(|h| s.special.get(h).cloned()).collect::<Vec<_>>())
        };
        if panic {
            self.panicked.store(true, Ordering::SeqCst);
            body["reason"] = json!("exception");
            body["text"] = json!(if self.attached.load(Ordering::SeqCst) {
                "panic; its message is where the program writes its errors".to_owned()
            } else {
                self.panic_message()
            });
            return self.event("stopped", body);
        }
        self.panicked.store(false, Ordering::SeqCst);
        if special.is_empty() || special.iter().any(Option::is_none) {
            return self.event("stopped", body);
        }
        let Ok(d) = self.debugger() else { return };
        let top = d.request("stackTrace", json!({"threadId": body["threadId"], "startFrame": 0, "levels": 1}));
        let frame = top.map(|t| t["stackFrames"][0]["id"].clone()).unwrap_or_default();
        let mut stop = false;
        for s in special.into_iter().flatten() {
            if let Some(c) = &s.condition {
                match d.evaluate(c, &frame) {
                    Ok(v) if d.render(&v) == "true" => {}
                    Ok(v) if v["type"] == json!("bool") => continue,
                    // Better one stop too many than none.
                    other => {
                        let why = other.map_or_else(|e| e, |_| "it is neither true nor false".into());
                        self.note(&format!("condition `{c}`: {why}"));
                        stop = true;
                        continue;
                    }
                }
            }
            let Some(log) = &s.log else {
                stop = true;
                continue;
            };
            let text = filled(log, |code| d.evaluate(code, &frame).map_or_else(|e| format!("<{e}>"), |v| d.render(&v)));
            self.event("output", json!({"category": "console", "output": format!("{text}\n"), "source": {"path": s.path}, "line": s.line}));
        }
        if stop || self.stepping.load(Ordering::SeqCst) {
            return self.event("stopped", body);
        }
        if let Err(e) = d.request("continue", json!({"threadId": body["threadId"]})) {
            self.note(&e);
            self.event("stopped", body);
        }
    }

    /// `src/lib.rs:3:9: index out of bounds`. It is written to stderr before the program unwinds.
    fn panic_message(&self) -> String {
        let said = &mut lock(&self.state).said;
        let Some(m) = message(said) else { return "panic".into() };
        said.clear();
        m
    }

    /// How long to wait for more of the message, if a stop is at a panic. It can come in several pieces.
    fn waits_for_message(&self, stop: &Value) -> Option<Duration> {
        let s = lock(&self.state);
        let hit = |h: &Value| h.as_u64().is_some_and(|h| s.panics.contains(&h));
        let at_panic = stop["hitBreakpointIds"].as_array().is_some_and(|h| h.iter().any(hit)) && !self.attached.load(Ordering::SeqCst);
        if !at_panic || s.said.rsplit_once("panicked at ").is_some_and(|(_, m)| m.contains("\nnote: ")) {
            return None;
        }
        Some(if message(&s.said).is_none() { PANIC_WORDS } else { Duration::from_millis(80) })
    }
}

/// Lets a program go on if it is stopped.
fn go_on(pid: u64) {
    #[cfg(unix)]
    {
        let o = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output();
        if o.is_ok_and(|o| o.stdout.trim_ascii_start().starts_with(b"T")) {
            let _ = Command::new("kill").args(["-CONT", &pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Makes a named pipe that the program writes to. It is open for writing here too, so that neither side waits for
/// the other and it doesn't end between two writers.
#[cfg(unix)]
fn pipe(path: &Path) -> std::io::Result<File> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `name` is a string that ends in a zero byte.
    if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    File::options().read(true).write(true).open(path)
}

/// Passes on what the program writes, without cutting characters in two.
#[cfg(unix)]
fn copy_output(mut from: File, category: &str, events: &Sender<Value>) {
    let (mut buffer, mut text) = ([0; 8192], Vec::new());
    while let Ok(n @ 1..) = from.read(&mut buffer) {
        text.extend_from_slice(&buffer[..n]);
        let whole = match std::str::from_utf8(&text) {
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            _ => text.len(),
        };
        let rest = text.split_off(whole);
        let out = String::from_utf8_lossy(&std::mem::replace(&mut text, rest)).into_owned();
        if !out.is_empty() && events.send(json!({"event": "output", "body": {"category": category, "output": out}})).is_err() {
            return;
        }
    }
}

fn place_of(frame: &Value) -> (String, u64) {
    (frame["name"].as_str().unwrap_or("").to_owned(), frame["line"].as_u64().unwrap_or(0))
}

/// Whether a source file is no part of the standard library.
fn is_own(path: &str) -> bool {
    !path.replace('\\', "/").contains("/library/") && Path::new(path).is_file()
}

/// Adds how to allow it to the system's refusal to debug a process.
fn may_not(why: String) -> String {
    let refused = ["not permitted", "ermission denied", "not allowed", "attach failed"].iter().any(|w| why.contains(w));
    match () {
        _ if !refused => why,
        _ if cfg!(target_os = "macos") => format!("{why}; `sudo DevToolsSecurity -enable` allows debugging"),
        _ if cfg!(windows) => format!("{why}; make sure the process belongs to your user and is not protected"),
        _ => format!("{why}; Linux may allow this only to root, or to all after `sudo sysctl kernel.yama.ptrace_scope=0`"),
    }
}

/// The arguments of GDB's `launch`, which comes after the breakpoints.
static LAUNCH: OnceLock<Value> = OnceLock::new();

fn message(said: &str) -> Option<String> {
    let (_, m) = said.rsplit_once("panicked at ")?;
    let m = m.split("\nnote: ").next().unwrap_or(m).split("\nstack backtrace:").next()?;
    Some(m.replacen(":\n", ": ", 1).trim_end().to_owned())
}

/// Lines of GDB that it marks as output of the program.
fn is_chatter(text: &str) -> bool {
    let t = text.trim_start();
    [
        "[Thread debugging using",
        "Using host libthread_db",
        "[New Thread ",
        "[Thread ",
        "[Inferior ",
        "[Switching to ",
        "warning: Error disabling address space",
        "File(s) ",
        "Breakpoint ",
        "Function \"",
        "Function(s) ",
        "Make breakpoint pending",
        "[Detaching ",
        "[Attaching after ",
        "Catchpoint ",
        "No source file named ",
        "Reading symbols from ",
    ]
    .iter()
    .any(|c| t.starts_with(c))
        || t.contains("in read in CU, but not in symtab")
        || t.contains("in address map, but not in symtab")
        || t.starts_with("process ") && t.contains(" is executing new program: ")
}

/// Replaces each `{code}` in the message of a breakpoint.
fn filled(message: &str, eval: impl Fn(&str) -> String) -> String {
    let (mut out, mut rest) = (String::new(), message);
    while let Some(i) = rest.find('{') {
        let mut depth = 0;
        let end = rest[i..].char_indices().find_map(|(j, c)| {
            depth += (c == '{') as i32 - (c == '}') as i32;
            (depth == 0).then_some(i + j)
        });
        let Some(end) = end else { break };
        out.push_str(&rest[..i]);
        out.push_str(&eval(&rest[i + 1..end]));
        rest = &rest[end + 1..];
    }
    out + rest
}

fn commit(cwd: &Path) -> Option<String> {
    let o = cargo::command("rustc").arg("-vV").current_dir(cwd).output().ok()?;
    String::from_utf8(o.stdout).ok()?.lines().find_map(|l| l.strip_prefix("commit-hash: ")).map(str::to_owned)
}

/// A JSON string without letters that a command line could spoil.
fn ascii(code: &str) -> String {
    let mut out = String::new();
    for c in json!(code).to_string().chars() {
        match c {
            ' '..='~' => out.push(c),
            c => c.encode_utf16(&mut [0; 2]).iter().for_each(|u| out.push_str(&format!("\\u{u:04x}"))),
        }
    }
    out
}

/// The first line that a program says about its version.
fn version(program: &Path) -> Option<String> {
    let o = Command::new(program).arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    Some(String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").to_owned())
}

/// The debugger to use: one that is named, then GDB from version 14 on, which speaks the protocol well enough, then
/// LLDB. On macOS GDB can't be used; on Windows LLDB is preferred because it reads both PDB and DWARF.
fn installed() -> Result<Backend, String> {
    let named = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(p) = named("SEMADEX_LLDB") {
        return Ok(Backend::Lldb(p));
    }
    if cfg!(windows) && named("SEMADEX_GDB").is_none()
        && let Some(p) = lldb()
    {
        return Ok(Backend::Lldb(p));
    }
    let mut old = String::new();
    if !cfg!(target_os = "macos") {
        let gdb = named("SEMADEX_GDB").unwrap_or_else(|| format!("gdb{}", std::env::consts::EXE_SUFFIX).into());
        // "GNU gdb (Ubuntu 15.1-1ubuntu1~24.04.1) 15.1"
        if let Some(said) = version(&gdb) {
            let number = said.rsplit(' ').next().unwrap_or("");
            if number.split('.').next().and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v >= 14) {
                return Ok(Backend::Gdb(gdb));
            }
            old = format!(" The GDB here is {number}; SEMADEX_GDB can name another one.");
        }
    }
    if let Some(p) = lldb() {
        return Ok(Backend::Lldb(p));
    }
    Err(if cfg!(target_os = "macos") {
        "debugging Rust needs lldb-dap, which comes with Xcode 16 or its command line tools (xcode-select --install); SEMADEX_LLDB can name another one".into()
    } else if cfg!(windows) {
        format!("debugging Rust needs lldb-dap from LLVM 18 or newer (for example: winget install LLVM.LLVM), or GDB 14 or newer.{old}")
    } else {
        format!("debugging Rust needs GDB 14 or newer (for example: apt install gdb), or lldb-dap from LLVM 18 or newer.{old}")
    })
}

fn lldb() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        let o = Command::new("xcrun").args(["--find", "lldb-dap"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
        let found = o.ok().filter(|o| o.status.success()).map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
        if let Some(p) = found.filter(|p| p.is_file()) {
            return Some(p);
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut folders: Vec<PathBuf> = std::env::split_paths(&path).collect();
    if cfg!(windows) {
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            folders.push(PathBuf::from(pf).join("LLVM").join("bin"));
        }
        folders.extend([r"C:\Program Files\LLVM\bin", r"C:\msys64\ucrt64\bin", r"C:\msys64\mingw64\bin"].map(PathBuf::from));
    } else {
        folders.extend(["/opt/homebrew/opt/llvm/bin", "/usr/local/opt/llvm/bin"].map(PathBuf::from));
    }
    let exe = std::env::consts::EXE_SUFFIX;
    let names = || std::iter::once(format!("lldb-dap{exe}")).chain((18..40).rev().map(|v| format!("lldb-dap-{v}{exe}")));
    names().find_map(|n| folders.iter().map(|d| d.join(&n)).find(|p| p.is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_filled_in() {
        assert_eq!(filled("n = {n}, {A { b: 1 }}!", |c| format!("<{c}>")), "n = <n>, <A { b: 1 }>!");
        assert_eq!(filled("open {n", |_| String::new()), "open {n");
    }

    #[test]
    fn a_panic_tells_place_and_reason() {
        let said = "0 1\n\nthread 'main' (12) panicked at src/lib.rs:3:5:\nassertion failed\n  left: 1\nnote: run with\n";
        assert_eq!(message(said).unwrap(), "src/lib.rs:3:5: assertion failed\n  left: 1");
        assert!(message("fine").is_none());
    }
}
