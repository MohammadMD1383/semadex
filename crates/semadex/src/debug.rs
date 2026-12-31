//! Debugging: runs a command under the debug adapter of its language, and says at every stop what
//! an agent would look at next: where, why, the code, the variables and the calls.
//!
//! One program at a time in a project. It lives in the background process, so it stays stopped
//! between two commands.

use crate::dap::Client;
use crate::error::{Error, Result};
use crate::platform;
use crate::plugin::DebuggerSpec;
use crate::text;
use crate::workspace::Workspace;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a command waits for the next stop, in seconds.
const WAIT: u64 = 30;
/// How long an adapter may prepare a program, such as by building it.
const PREPARE: Duration = Duration::from_secs(30 * 60);
/// Lines of code shown before and after the one it stopped at.
const AROUND: usize = 3;
const MAX_FRAMES: usize = 12;
const MAX_VALUE: usize = 1000;
/// Lines of output kept between two reports, and values logged.
const MAX_LINES: usize = 200;

static CURRENT: Mutex<Option<Arc<Program>>> = Mutex::new(None);

#[derive(Clone)]
struct Breakpoint {
    file: PathBuf,
    /// From 1.
    line: u64,
    condition: Option<String>,
    log: Option<String>,
    /// The adapter's number for it, and where it really is.
    id: Option<u64>,
    bound: Option<u64>,
    why: Option<String>,
    reached: bool,
}

struct Stop {
    thread: u64,
    reason: String,
    text: String,
}

/// The newest lines, and how many older ones were let go.
#[derive(Default)]
struct Tail(VecDeque<Value>, usize);

impl Tail {
    fn push(&mut self, v: Value) {
        self.0.push_back(v);
        if self.0.len() > MAX_LINES {
            self.0.pop_front();
            self.1 += 1;
        }
    }
}

#[derive(Default)]
struct State {
    initialized: bool,
    /// Between `progressStart` and `progressEnd`.
    preparing: bool,
    stops: VecDeque<Stop>,
    code: Option<i64>,
    ended: bool,
    /// It runs, but does nothing until its user does, such as a page in a browser.
    idle: bool,
    output: Tail,
    /// Text without a line end yet.
    partial: String,
    logs: Tail,
    breakpoints: Vec<Breakpoint>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

struct Program {
    client: Client,
    shared: Arc<Shared>,
    command: String,
    /// It ran already, and goes on when debugging ends.
    attached: bool,
    /// Its adapter also runs code while the program runs.
    evaluates: bool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn event(&self, name: &str, p: &Value) {
        let mut s = self.state();
        match name {
            "semadex/waiting" => s.idle = true,
            "initialized" => s.initialized = true,
            "semadex/refused" => s.ended = true,
            "progressStart" => s.preparing = true,
            "progressEnd" => s.preparing = false,
            "stopped" => {
                let reason = p["reason"].as_str().unwrap_or("stop").to_owned();
                let text = p["text"].as_str().or(p["description"].as_str()).unwrap_or("").to_owned();
                for id in p["hitBreakpointIds"].as_array().into_iter().flatten().filter_map(Value::as_u64) {
                    s.breakpoints.iter_mut().filter(|b| b.id == Some(id)).for_each(|b| b.reached = true);
                }
                s.stops.push_back(Stop { thread: p["threadId"].as_u64().unwrap_or(1), reason, text });
            }
            "continued" => {
                let all = p["allThreadsContinued"] == json!(true);
                s.stops.retain(|x| !all && Some(x.thread) != p["threadId"].as_u64());
            }
            "thread" if p["reason"] == "exited" => s.stops.retain(|x| Some(x.thread) != p["threadId"].as_u64()),
            "breakpoint" => {
                let id = p["breakpoint"]["id"].as_u64();
                if let Some(b) = s.breakpoints.iter_mut().find(|b| b.id.is_some() && b.id == id) {
                    b.bound = p["breakpoint"]["verified"].as_bool().unwrap_or(false).then(|| p["breakpoint"]["line"].as_u64().unwrap_or(b.line));
                    // Such as a condition that can't be evaluated there. For one that isn't loaded yet it says no more than that.
                    if b.bound.is_some() {
                        b.why = p["breakpoint"]["message"].as_str().filter(|m| !m.is_empty()).map(str::to_owned);
                    }
                }
            }
            "output" if p["category"] != "telemetry" => {
                let said = p["output"].as_str().unwrap_or("");
                // What a breakpoint logs comes with its place.
                if let (Some(path), Some(line)) = (p["source"]["path"].as_str(), p["line"].as_u64())
                    && matches!(p["category"].as_str(), None | Some("console"))
                {
                    let hit = |b: &Breakpoint| b.log.is_some() && same_path(&b.file, Path::new(path)) && b.bound.unwrap_or(b.line) == line;
                    s.breakpoints.iter_mut().filter(|b| hit(b)).for_each(|b| b.reached = true);
                    s.logs.push(json!({"path": path, "line": line, "text": said.trim_end()}));
                } else {
                    s.partial.push_str(said);
                    while let Some(i) = s.partial.find('\n') {
                        let line: String = s.partial.drain(..=i).collect();
                        s.output.push(json!(line.trim_end()));
                    }
                }
            }
            "exited" => s.code = p["exitCode"].as_i64(),
            "terminated" => s.ended = true,
            _ => return,
        }
        drop(s);
        self.changed.notify_all();
    }

    /// Waits until something is so. False when it takes too long.
    fn wait(&self, limit: Duration, ready: impl Fn(&State) -> bool) -> bool {
        let begin = Instant::now();
        let mut s = self.state();
        while !ready(&s) {
            let left = limit.saturating_sub(begin.elapsed());
            if left.is_zero() {
                return false;
            }
            s = self.changed.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }
}

/// One debugging command.
pub fn run(ws: &Workspace, p: &Value) -> Result<Value> {
    let action = p["action"].as_str().unwrap_or("");
    let current = || CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if action == "start" {
        // The one before ends first, so that it frees its ports.
        close(current().take());
        let program = Arc::new(start(ws, p)?);
        *current() = Some(program.clone());
        return finish(ws, p, &program);
    }
    let Some(program) = current().clone() else {
        return Err(Error::not_found("nothing is being debugged; begin with `debug start`"));
    };
    match action {
        "continue" | "next" | "into" | "out" => {
            let thread = {
                let mut s = program.shared.state();
                s.idle = false;
                s.stops.pop_front().ok_or_else(|| Error::usage("the program is running; `debug wait` or `debug pause` first"))?.thread
            };
            let command = match action {
                "continue" => "continue",
                "next" => "next",
                "into" => "stepIn",
                _ => "stepOut",
            };
            program.client.request(command, json!({"threadId": thread}))?;
            finish(ws, p, &program)
        }
        "wait" => finish(ws, p, &program),
        "pause" => {
            if program.shared.state().stops.is_empty() {
                let threads = program.client.request("threads", json!({}))?;
                let id = threads["threads"].as_array().and_then(|t| t.last()).and_then(|t| t["id"].as_u64()).ok_or_else(|| Error::not_found("no thread is running"))?;
                program.client.request("pause", json!({"threadId": id}))?;
            }
            finish(ws, p, &program)
        }
        "show" => {
            let mut v = program.report(ws, p)?;
            v["breakpoints"] = program.shared.state().breakpoints.iter().map(|b| b.shown(ws)).collect();
            Ok(v)
        }
        "eval" => {
            let code = p["expr"].as_str().filter(|e| !e.is_empty()).ok_or_else(|| Error::usage("`expr` is missing"))?;
            let mut asked = json!({"expression": code, "context": "repl"});
            let running = program.evaluates && program.shared.state().stops.is_empty();
            if !running {
                let frames = program.frames()?;
                asked["frameId"] = frames[program.frame_number(ws, p, &frames)? - 1]["id"].clone();
            }
            let r = program.client.request("evaluate", asked)?;
            // A click, say, whose handler has a breakpoint.
            if running && !program.shared.state().stops.is_empty() {
                return program.report(ws, p);
            }
            let mut value = short(r["result"].as_str().unwrap_or(""));
            // Adapters that show only the outside of a value.
            if let Some(more) = r["variablesReference"].as_u64().filter(|n| *n > 0) {
                let parts = program.variables(more)?;
                if !parts.is_empty() {
                    value = format!("{value} {}", Value::Object(parts));
                }
            }
            let mut v = json!({"value": value, "type": r["type"]});
            if running {
                // What the code made the program write.
                let said = program.report(ws, p)?;
                for k in ["output", "logs"] {
                    if !said[k].is_null() {
                        v[k] = said[k].clone();
                    }
                }
            }
            Ok(v)
        }
        "break" | "clear" => {
            let given = breakpoints(ws, p)?;
            let all = given.is_empty() && action == "clear";
            if given.is_empty() && !all {
                return Err(Error::usage("`at` is missing"));
            }
            let mut files: Vec<PathBuf> = Vec::new();
            {
                let mut s = program.shared.state();
                if all {
                    files = s.breakpoints.drain(..).map(|b| b.file).collect();
                    files.dedup();
                }
                for b in given {
                    s.breakpoints.retain(|o| o.file != b.file || o.line != b.line);
                    if !files.contains(&b.file) {
                        files.push(b.file.clone());
                    }
                    if action == "break" {
                        s.breakpoints.push(b);
                    }
                }
            }
            for f in files {
                program.set(&f)?;
            }
            let s = program.shared.state();
            Ok(json!({"breakpoints": s.breakpoints.iter().map(|b| b.shown(ws)).collect::<Vec<_>>()}))
        }
        "stop" => {
            close(current().take());
            Ok(json!({"state": if program.attached { "let go; the program runs on" } else { "stopped by you" }, "command": program.command}))
        }
        _ => Err(Error::usage(format!("unknown action `{action}`"))),
    }
}

/// Ends the program, or lets it go, at once, also while another client waits for it.
fn close(program: Option<Arc<Program>>) {
    if let Some(p) = program {
        p.client.close();
    }
}

/// Waits for the next stop and reports it. A program that ended is forgotten.
fn finish(ws: &Workspace, p: &Value, program: &Arc<Program>) -> Result<Value> {
    let limit = Duration::from_secs(p["timeout"].as_u64().unwrap_or(WAIT));
    let waits = p["action"] == "wait";
    program.shared.wait(limit, |s| !s.stops.is_empty() || s.ended || s.idle && !waits);
    let v = program.report(ws, p);
    if program.shared.state().ended {
        let mut c = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if c.as_ref().is_some_and(|c| Arc::ptr_eq(c, program)) {
            c.take();
        }
    }
    v
}

/// `file:12`, `file:12 if n > 3`, `file:12 log n, total`, or both. A function in place of `file:12` stands for its first statement.
fn breakpoints(ws: &Workspace, p: &Value) -> Result<Vec<Breakpoint>> {
    let cwd = p["cwd"].as_str().map(Path::new).unwrap_or(&ws.root);
    let mut out = Vec::new();
    for given in p["at"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let (place, condition, log) = parts(given);
        let bad = || Error::usage(format!("`{given}` is no breakpoint; write file:12, a function, file:12 if n > 3, or file:12 log n, total"));
        let numbered = place.rsplit_once(':').and_then(|(file, line)| Some((file, line.parse::<u64>().ok()?)));
        let (file, line) = match numbered {
            Some((file, line)) => (ws.resolve_path(file, cwd)?, line),
            None if place.is_empty() || place.contains(' ') => return Err(bad()),
            None => {
                let body = crate::ops::run(ws, "body", &json!({"at": place, "cwd": cwd}))?;
                let (Some(file), Some(line), Some(code)) = (body["path"].as_str(), body["line"].as_u64(), body["code"].as_str()) else { return Err(bad()) };
                let file = ws.root.join(file);
                let inside = first_statement(code, file.extension().and_then(|e| e.to_str()).unwrap_or(""));
                (file, line + inside.map(|i| i.0).ok_or_else(|| Error::usage(format!("`{place}` is no function with a body; name a function, or write file:12")))? as u64)
            }
        };
        let content = crate::session::read(&file)?;
        if text::line(&content, (line as usize).wrapping_sub(1)).is_none() {
            return Err(Error::usage(format!("{} has no line {line}", ws.shown(&file))));
        }
        let owned = |s: Option<&str>| s.map(str::to_owned);
        out.push(Breakpoint { file, line, condition: owned(condition), log: owned(log), id: None, bound: None, why: None, reached: false });
    }
    Ok(out)
}

/// The line in the code of a function, from 0, that its first statement is on. If that is the line where the body
/// begins, also the byte in it where the statements can start.
pub fn first_statement(code: &str, extension: &str) -> Option<(usize, Option<usize>)> {
    let (python, rust) = (matches!(extension, "py" | "pyi"), extension == "rs");
    let lines: Vec<&str> = code.lines().map(str::trim).collect();
    // From a place in a line without its indentation to one in the line itself.
    let column = |i: usize, at: usize| code.lines().nth(i).map_or(0, |l| l.len() - l.trim_start().len()) + at;
    // Where the code at nesting 0 opens a block or, in Python, ends its head.
    let (mut depth, mut quote, mut head) = (0i32, None, None);
    let (mut arrow, mut equals) = (None, None);
    let mut started = !python;
    for (i, l) in lines.iter().enumerate() {
        started |= l.starts_with("def ") || l.starts_with("async def ");
        let mut chars = l.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            match (quote, c) {
                (Some(_), '\\') => drop(chars.next()),
                (Some(q), c) => quote = (q != c).then_some(q),
                (None, '#') if python => break,
                (None, '/') if !python && matches!(chars.peek(), Some((_, '/' | '*'))) => break,
                (None, '*') if !python && at == 0 => break,
                (None, '"' | '`') => quote = Some(c),
                // `'a` is a lifetime in Rust, and `'a'` a character.
                (None, '\'') if !rust || l[at + 1..].starts_with('\\') || l[at + 1..].chars().nth(1) == Some('\'') => quote = Some(c),
                (None, '{') if !python && depth == 0 => {
                    head = Some((i, at + 1));
                    depth += 1;
                }
                (None, ':') if python && started && depth == 0 => {
                    head = Some((i, at + 1));
                    break;
                }
                (None, '=') if depth == 0 && matches!(chars.peek(), Some((_, '>'))) => {
                    arrow = arrow.or(Some((i, at + 2)));
                }
                (None, '=') if depth == 0 && matches!(chars.peek(), None | Some((_, ' '))) => equals = equals.or(Some((i, at + 1))),
                (None, '(' | '[' | '{') => depth += 1,
                (None, ')' | ']' | '}') => depth -= 1,
                _ => {}
            }
        }
        if python && head.is_some() {
            break;
        }
        // A text in quotes ends on its line, except in backticks.
        quote = quote.filter(|q| *q == '`');
    }
    let (at, col) = match head {
        Some(h) => h,
        // `val size get() = n` and `(a) => a + 1`
        None => return arrow.or(equals).filter(|_| !python).map(|(i, at)| (i, Some(column(i, at)))),
    };
    let before = lines[..at].join(" ") + " " + &lines[at][..col];
    let is_type = |w: &str| matches!(w, "class" | "interface" | "struct" | "enum" | "trait" | "object" | "impl" | "module" | "namespace");
    if !python && before.split('(').next()?.split_whitespace().any(is_type) {
        return None;
    }
    let comment = |l: &str| l.is_empty() || l.starts_with("//") || l.starts_with("/*") || l.starts_with('*') && !python || l.starts_with('#');
    if !comment(lines[at][col..].trim()) {
        return Some((at, Some(column(at, col))));
    }
    let mut next = (at + 1..lines.len()).filter(|i| !comment(lines[*i]));
    let first = next.next()?;
    let text = lines[first].trim_start_matches(['r', 'R', 'u', 'U', 'f', 'b']);
    let Some(q) = ["\"\"\"", "\'\'\'", "\"", "\'"].into_iter().find(|q| python && text.starts_with(q)) else { return Some((first, None)) };
    // The documentation of a function is no statement.
    let last = if text[q.len()..].contains(q) { first } else { (first + 1..lines.len()).find(|i| lines[*i].contains(q))? };
    next.find(|i| *i > last).or(Some(first)).map(|i| (i, None))
}

fn parts(given: &str) -> (&str, Option<&str>, Option<&str>) {
    let (rest, log) = match given.split_once(" log ") {
        Some((r, l)) => (r, Some(l.trim())),
        None => (given, None),
    };
    match rest.split_once(" if ") {
        Some((place, c)) => (place.trim(), Some(c.trim()), log),
        None => (rest.trim(), None, log),
    }
}

/// `n, f(a, b)` as the message `n = {n}, f(a, b) = {f(a, b)}`. Text in quotes stays text.
fn message(log: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let (mut depth, mut from, mut quote) = (0i32, 0, None);
    let mut end = |part: &str| {
        let part = part.trim();
        let text = part.len() > 1 && part.starts_with('"') && part[1..].find('"') == Some(part.len() - 2);
        if !part.is_empty() {
            out.push(if text { part[1..part.len() - 1].to_owned() } else { format!("{part} = {{{part}}}") });
        }
    };
    for (i, c) in log.char_indices() {
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`') => quote = Some(c),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth -= 1,
            (None, ',') if depth == 0 => {
                end(&log[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    end(&log[from..]);
    out.join(", ")
}

impl Breakpoint {
    fn shown(&self, ws: &Workspace) -> Value {
        let mut v = json!({"path": ws.shown(&self.file), "line": self.bound.unwrap_or(self.line)});
        if self.bound.is_some_and(|b| b != self.line) {
            v["asked"] = json!(self.line);
        }
        for (k, x) in [("if", &self.condition), ("log", &self.log), ("problem", &self.why)] {
            if let Some(x) = x {
                v[k] = json!(x);
            }
        }
        v["state"] = json!(if self.reached { "reached" } else if self.bound.is_some() { "not reached" } else { "not loaded" });
        v
    }
}

fn short(value: &str) -> String {
    match value.char_indices().nth(MAX_VALUE) {
        Some((i, _)) => format!("{}…", &value[..i]),
        None => value.to_owned(),
    }
}

/// The adapter for a command: by the files of its breakpoints, or by its first word.
fn debugger<'a>(ws: &'a Workspace, command: &[String], breakpoints: &[Breakpoint]) -> Result<&'a DebuggerSpec> {
    let all = || ws.plugins.iter().flat_map(|p| &p.debuggers);
    let extension = |b: &Breakpoint| b.file.extension().and_then(|e| e.to_str()).map(str::to_owned);
    let program = platform::program_name(&command[0]);
    let by_file = breakpoints.iter().filter_map(extension).find_map(|e| all().find(|d| d.files.contains(&e)));
    by_file.or_else(|| all().find(|d| d.programs.iter().any(|p| platform::same_program(p, &program)))).ok_or_else(|| {
        let known: Vec<&str> = all().flat_map(|d| d.programs.iter().map(String::as_str)).collect();
        let known = if known.is_empty() { "no installed plugin has a debugger".into() } else { format!("programs known: {}", known.join(", ")) };
        Error::new(crate::error::Kind::NoEngine, format!("no debugger for `{program}`; {known}"))
    })
}

/// The adapter for a program that runs already: by the files of its breakpoints, its name, or the only one.
fn attacher<'a>(ws: &'a Workspace, breakpoints: &[Breakpoint], pid: u64) -> Result<&'a DebuggerSpec> {
    let mut all = ws.plugins.iter().flat_map(|p| &p.debuggers).filter(|d| d.attach.is_some());
    let has = |d: &DebuggerSpec, b: &Breakpoint| b.file.extension().and_then(|e| e.to_str()).is_some_and(|e| d.files.is_empty() || d.files.iter().any(|f| f == e));
    let none = |why: &str| Error::new(crate::error::Kind::NoEngine, why);
    if !breakpoints.is_empty() {
        return all.find(|d| breakpoints.iter().any(|b| has(d, b))).ok_or_else(|| none("programs of this language can't be debugged once they run; use `debug start`"));
    }
    let words = words_of(pid);
    let program = words.first().map(|w| platform::program_name(w));
    if let Some(d) = program.and_then(|p| all.clone().find(|d| d.programs.iter().any(|n| platform::same_program(n, &p)))) {
        return Ok(d);
    }
    match (all.next(), all.next()) {
        (Some(one), None) => Ok(one),
        (None, _) => Err(none("no installed plugin can debug a program that runs already")),
        _ => Err(Error::usage("give a breakpoint, so that the language is known: debug attach 1234 --at main.go:12")),
    }
}

/// What a process was started with, where the system tells.
fn words_of(pid: u64) -> Vec<String> {
    #[cfg(windows)]
    {
        platform::process_image_name(pid as u32).into_iter().collect()
    }
    #[cfg(not(windows))]
    {
        if let Ok(all) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            return all.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
        }
        // Systems without /proc.
        let ps = std::process::Command::new("ps").args(["-ww", "-o", "args=", "-p", &pid.to_string()]).output();
        let said = ps.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        said.split_whitespace().map(str::to_owned).collect()
    }
}

fn started_with(pid: u64) -> String {
    let words = words_of(pid).join(" ");
    if words.is_empty() { format!("process {pid}") } else { format!("process {pid}: {}", short(&words)) }
}

fn start(ws: &Workspace, p: &Value) -> Result<Program> {
    let pid = p["pid"].as_u64();
    let command: Vec<String> = p["command"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    if command.is_empty() && pid.is_none() {
        return Err(Error::usage("give the command to debug, for example: debug start --at src/a.ts:12 -- node src/a.ts"));
    }
    let breakpoints = breakpoints(ws, p)?;
    let cwd_buf = ws.root.to_string_lossy().into_owned();
    let cwd = p["cwd"].as_str().unwrap_or(&cwd_buf);
    let (spec, name) = match pid {
        Some(_) if !command.is_empty() => return Err(Error::usage("give either a command or the pid of a program that runs already")),
        Some(pid) => (attacher(ws, &breakpoints, pid)?, started_with(pid)),
        None => (debugger(ws, &command, &breakpoints)?, command.join(" ")),
    };
    let shared = Arc::new(Shared::default());
    let to = shared.clone();
    // Inherits the daemon's log.
    let client = Client::start(&spec.command, Path::new(cwd), pid.is_some(), Stdio::inherit(), move |name, body| to.event(name, body))?;
    let about = client.request("initialize", json!({"clientID": "semadex", "clientName": "semadex", "adapterID": spec.id, "locale": "en", "linesStartAt1": true, "columnsStartAt1": true, "pathFormat": "path", "supportsVariableType": true}))?;
    // Many adapters answer this only after `configurationDone`.
    let launched = match pid.and_then(|pid| spec.attach(pid, cwd)) {
        Some(arguments) => client.begin("attach", arguments),
        None => client.begin("launch", spec.launch(&command, cwd, &p["env"])),
    };
    let program = Program { client, shared, command: name, attached: pid.is_some(), evaluates: about["semadexEvaluatesWhileRunning"] == json!(true) };
    let mut ready = program.shared.wait(Duration::from_secs(WAIT), |s| s.initialized || s.ended);
    if !ready && program.shared.state().preparing {
        ready = program.shared.wait(PREPARE, |s| s.initialized || s.ended || !s.preparing)
            && program.shared.wait(Duration::from_secs(WAIT), |s| s.initialized || s.ended);
    }
    if !ready || program.shared.state().ended {
        program.client.finish(launched)?;
        return Err(Error::internal("the debugger did not get ready"));
    }
    program.shared.state().breakpoints = breakpoints.clone();
    let mut files: Vec<PathBuf> = breakpoints.into_iter().map(|b| b.file).collect();
    files.dedup();
    for (i, f) in files.iter().enumerate() {
        if !files[..i].contains(f) {
            program.set(f)?;
        }
    }
    let filters = about["exceptionBreakpointFilters"].as_array().into_iter().flatten();
    let every = p["throws"] == json!(true);
    let wanted: Vec<&Value> = filters.filter(|f| every || f["default"] == json!(true) || f["filter"].as_str().is_some_and(|f| f.contains("uncaught"))).map(|f| &f["filter"]).collect();
    program.client.request("setExceptionBreakpoints", json!({"filters": wanted}))?;
    if about["supportsConfigurationDoneRequest"] == json!(true) {
        program.client.request("configurationDone", json!({}))?;
    }
    program.client.finish(launched)?;
    Ok(program)
}

impl Program {
    /// Tells the adapter the breakpoints of a file, always all of them.
    fn set(&self, file: &Path) -> Result<()> {
        let mine = |b: &&mut Breakpoint| b.file == file;
        let list: Vec<Value> = self.shared.state().breakpoints.iter_mut().filter(mine).map(|b| {
            let mut v = json!({"line": b.line});
            if let Some(c) = &b.condition {
                v["condition"] = json!(c);
            }
            if let Some(l) = &b.log {
                v["logMessage"] = json!(message(l));
            }
            v
        }).collect();
        let r = self.client.request("setBreakpoints", json!({"source": {"path": file}, "breakpoints": list}))?;
        let mut s = self.shared.state();
        for (b, r) in s.breakpoints.iter_mut().filter(mine).zip(r["breakpoints"].as_array().into_iter().flatten()) {
            b.id = r["id"].as_u64();
            b.bound = b.bound.or_else(|| (r["verified"] == json!(true)).then(|| r["line"].as_u64().unwrap_or(b.line)));
            b.why = r["message"].as_str().map(str::to_owned);
        }
        Ok(())
    }

    fn frames(&self) -> Result<Vec<Value>> {
        let thread = self.shared.state().stops.front().map(|s| s.thread).ok_or_else(|| Error::usage("the program is running; `debug wait` or `debug pause` first"))?;
        let r = self.client.request("stackTrace", json!({"threadId": thread, "startFrame": 0, "levels": 200}))?;
        Ok(r["stackFrames"].as_array().cloned().unwrap_or_default())
    }

    /// The number of the call asked for. Otherwise it is the one it stopped in or, for an exception
    /// from inside a library, the project's code that called the library.
    fn frame_number(&self, ws: &Workspace, p: &Value, all: &[Value]) -> Result<usize> {
        let thrown = self.shared.state().stops.front().is_some_and(|s| s.reason == "exception");
        let own = thrown.then(|| all.iter().position(|f| own(ws, f))).flatten();
        let n = p["frame"].as_u64().map_or(own.unwrap_or(0) + 1, |n| n as usize);
        if n == 0 || n > all.len() {
            return Err(Error::usage(format!("there is no call {n}; the stack has {}", all.len())));
        }
        Ok(n)
    }

    fn variables(&self, reference: u64) -> Result<Map<String, Value>> {
        let r = self.client.request("variables", json!({"variablesReference": reference}))?;
        let all = r["variables"].as_array().into_iter().flatten();
        Ok(all.map(|v| (v["name"].as_str().unwrap_or("").to_owned(), json!(short(v["value"].as_str().unwrap_or(""))))).collect())
    }

    /// Where the program is and what it said since the last report.
    fn report(&self, ws: &Workspace, p: &Value) -> Result<Value> {
        let mut v = json!({"command": self.command});
        let stop = {
            let mut s = self.shared.state();
            if s.ended && !s.partial.is_empty() {
                let rest = std::mem::take(&mut s.partial);
                s.output.push(json!(rest));
            }
            let (output, logs) = (std::mem::take(&mut s.output), std::mem::take(&mut s.logs));
            for (name, Tail(lines, gone)) in [("output", output), ("logs", logs)] {
                if !lines.is_empty() {
                    v[name] = Vec::from(lines).into();
                }
                if gone > 0 {
                    v[format!("{name}Left")] = json!(gone);
                }
            }
            for l in v["logs"].as_array_mut().into_iter().flatten() {
                let raw = Path::new(l["path"].as_str().unwrap_or(""));
                let norm = platform::canonical(raw).unwrap_or_else(|_| platform::normalize_path(raw.to_owned()));
                l["path"] = json!(ws.shown(&norm));
            }
            if s.ended {
                v["state"] = json!("ended");
                v["exit"] = json!(s.code);
                let missed: Vec<Value> = s.breakpoints.iter().filter(|b| !b.reached).map(|b| b.shown(ws)).collect();
                if !missed.is_empty() {
                    v["missed"] = missed.into();
                }
                return Ok(v);
            }
            let Some(stop) = s.stops.front() else {
                v["state"] = json!("running");
                if self.evaluates {
                    v["evaluates"] = json!(true);
                }
                return Ok(v);
            };
            (stop.reason.clone(), stop.text.clone())
        };
        v["state"] = json!("stopped");
        v["reason"] = json!(stop.0);
        if !stop.1.is_empty() {
            v["text"] = json!(short(&stop.1));
        }
        let frames = self.frames()?;
        let n = self.frame_number(ws, p, &frames)?;
        let frame = &frames[n - 1];
        let path = |f: &Value| {
            f["source"]["path"].as_str().map(|p| {
                let raw = Path::new(p);
                platform::canonical(raw).unwrap_or_else(|_| platform::normalize_path(raw.to_owned()))
            })
        };
        if let Some(file) = path(frame) {
            let line = frame["line"].as_u64().unwrap_or(1);
            v["path"] = json!(ws.shown(&file));
            v["line"] = json!(line);
            v["code"] = code(&file, line as usize).into();
        } else {
            v["path"] = frame["source"]["name"].clone();
            v["line"] = frame["line"].clone();
        }
        v["function"] = frame["name"].clone();
        let scopes = self.client.request("scopes", json!({"frameId": frame["id"]}))?;
        let mut others = Vec::new();
        for (i, s) in scopes["scopes"].as_array().into_iter().flatten().enumerate() {
            let name = s["name"].as_str().unwrap_or("");
            if i > 0 && s["expensive"] == json!(true) && p["all"] != json!(true) {
                others.push(json!(name));
                continue;
            }
            let list = self.variables(s["variablesReference"].as_u64().unwrap_or(0))?;
            if !list.is_empty() || i == 0 {
                v["variables"][name] = Value::Object(list);
            }
        }
        if !others.is_empty() {
            v["more"] = others.into();
        }
        // The project's own calls; those of libraries are only counted.
        let mut stack: Vec<Value> = Vec::new();
        let mut hidden = 0;
        for (i, f) in frames.iter().enumerate() {
            if stack.len() >= MAX_FRAMES || (!own(ws, f) && i > 0 && p["all"] != json!(true)) {
                hidden += 1;
                continue;
            }
            stack.push(json!({"n": i + 1, "function": f["name"], "path": path(f).map_or(f["source"]["name"].clone(), |p| json!(ws.shown(&p))), "line": f["line"]}));
        }
        v["stack"] = stack.into();
        if hidden > 0 {
            v["hidden"] = json!(hidden);
        }
        Ok(v)
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let norm = |p: &Path| platform::canonical(p).unwrap_or_else(|_| platform::normalize_path(p.to_owned()));
    let (a, b) = (norm(a), norm(b));
    if cfg!(windows) {
        platform::slash(&a).eq_ignore_ascii_case(&platform::slash(&b))
    } else {
        a == b
    }
}

/// A call in the project's own code, not in a library that lies in its folder.
fn own(ws: &Workspace, frame: &Value) -> bool {
    let Some(raw) = frame["source"]["path"].as_str().map(Path::new) else { return false };
    let path = platform::canonical(raw).unwrap_or_else(|_| platform::normalize_path(raw.to_owned()));
    let library = |c: std::path::Component| matches!(c.as_os_str().to_str(), Some("node_modules" | "vendor" | "site-packages"));
    path.starts_with(&ws.root) && !path.components().any(library)
}

/// The lines around one, by number.
fn code(file: &Path, line: usize) -> Map<String, Value> {
    let Ok(content) = crate::session::read(file) else { return Map::new() };
    let from = line.saturating_sub(AROUND + 1);
    let lines: BTreeMap<usize, &str> = content.lines().enumerate().skip(from).take(line + AROUND - from).map(|(i, l)| (i + 1, l)).collect();
    lines.into_iter().map(|(n, l)| (n.to_string(), json!(l.trim_end()))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_stops_at_its_first_statement() {
        let brace = |c: &str| first_statement(c, if c.contains("fn ") { "rs" } else { "ts" }).map(|s| s.0);
        assert_eq!(brace("func (c *C) JSON(code int, obj interface{}) {\n\n\t// why\n\tc.Render(code)\n}"), Some(3));
        assert_eq!(brace("total(a: {x: number}): {y: number} {\n  return {y: a.x}\n}"), Some(1));
        assert_eq!(brace("fn len(&self) -> usize { self.n }"), Some(0));
        assert_eq!(brace("fn of<'a>(s: &'a str) -> &'a str\nwhere\n    T: X,\n{\n    if s.contains('{') {\n    }\n    s\n}"), Some(4));
        assert_eq!(brace("const f = (a) =>\n  a + 1"), Some(0));
        assert_eq!(brace("@Get({\"a\"})\npublic int size() {\n    return 1;\n}"), Some(2));
        assert_eq!(brace("class A {\n  int b;\n}"), None);
        assert_eq!(brace("int size();"), None);
        let python = |c: &str| first_statement(c, "py").map(|s| s.0);
        assert_eq!(python("@app.get(\"/a:b\")\ndef f(\n    a: int = 1,\n) -> dict[str, int]:\n    \"\"\"What\n\n    more\n    \"\"\"\n    return {}"), Some(8));
        assert_eq!(python("def f(a): return a"), Some(0));
        assert_eq!(python("def f(a):\n    'one'\n    # two\n    return a"), Some(3));
        // Where a statement could be put before the first.
        assert_eq!(first_statement("  int total() { return 1; }", "java"), Some((0, Some(15))));
        assert_eq!(first_statement("fun total(n: Int = 1) = items.sum()", "kt"), Some((0, Some(23))));
        assert_eq!(first_statement("const f = (a = 1) => a", "ts"), Some((0, Some(20))));
        assert_eq!(first_statement("def f(a): return a", "py"), Some((0, Some(9))));
        assert_eq!(python("class A:\n    b = 1"), None);
    }

    #[test]
    fn a_breakpoint_is_read() {
        assert_eq!(parts("a.ts:12"), ("a.ts:12", None, None));
        assert_eq!(parts("a.ts:12 if n > 3 log n"), ("a.ts:12", Some("n > 3"), Some("n")));
        assert_eq!(parts("a b.ts:12 log f(a, b), c"), ("a b.ts:12", None, Some("f(a, b), c")));
    }

    #[test]
    fn what_to_log_becomes_a_message() {
        assert_eq!(message("n, f(a, b)"), "n = {n}, f(a, b) = {f(a, b)}");
        assert_eq!(message("\"here, now\", {a: 1}.a"), "here, now, {a: 1}.a = {{a: 1}.a}");
    }
}
