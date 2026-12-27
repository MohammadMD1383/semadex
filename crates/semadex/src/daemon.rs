//! One background process per project keeps the engines warm, so a query costs milliseconds.
//! The CLI and the MCP server start it when needed; it leaves by itself when idle.

use crate::error::{Error, Kind, Result};
use crate::plugin::{CoreTask, TaskSpec};
use crate::ops;
use crate::workspace::{Workspace, find_root};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ENGINE_IDLE: u64 = 300;
const DAEMON_IDLE: u64 = 900;

/// Where the sockets live: a folder only this user can enter.
fn runtime_dir() -> Result<PathBuf> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir()) {
        Some(d) => d.join("semadex"),
        None => std::env::temp_dir().join(format!("semadex-{uid}")),
    };
    if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(Error::io(dir.display(), e));
    }
    let m = std::fs::symlink_metadata(&dir).map_err(|e| Error::io(dir.display(), e))?;
    if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(Error::io(dir.display(), "is not a private folder of this user; remove it"));
    }
    Ok(dir)
}

/// Differs by project, by build of semadex, and by the plugins installed, so a daemon
/// never answers for a version or a plugin set other than the caller's.
fn socket(root: &Path) -> Result<PathBuf> {
    let mut h = DefaultHasher::new();
    root.hash(&mut h);
    env!("CARGO_PKG_VERSION").hash(&mut h);
    let mut stamp = |p: &Path| {
        if let Ok(m) = std::fs::metadata(p) {
            (p, m.mtime(), m.mtime_nsec(), m.len()).hash(&mut h);
        }
    };
    if let Ok(exe) = std::env::current_exe() {
        stamp(&exe);
    }
    for p in crate::plugin::discover().0 {
        stamp(&p.dir.join("plugin.toml"));
        p.engines.iter().for_each(|e| stamp(Path::new(&e.command[0])));
    }
    Ok(runtime_dir()?.join(format!("{:016x}.sock", h.finish())))
}

pub fn root_for(cwd: &Path) -> Result<PathBuf> {
    let cwd = cwd.canonicalize().map_err(|e| Error::io(cwd.display(), e))?;
    if !cwd.is_dir() {
        return Err(Error::usage(format!("{} is not a folder", cwd.display())));
    }
    Ok(find_root(&cwd, &crate::plugin::discover().0))
}

/// Runs an operation on a project.
pub fn call(root: &Path, op: &str, params: &Value) -> Result<Value> {
    // Tasks run here and not in the daemon, so they see the caller's environment.
    // What an engine does itself needs the engine.
    if matches!(op, "run" | "tasks") {
        let ws = Workspace::new(root.to_owned(), None);
        let here = |t: TaskSpec| t.core.map_or(t.engine.is_none(), CoreTask::is_of_caller);
        if op == "tasks" || here(ws.task(params["task"].as_str().unwrap_or(""), params["cwd"].as_str().map_or(&*ws.root, Path::new))?) {
            return ops::run(&ws, op, params);
        }
    }
    let mut params = params.clone();
    // The program to debug sees the caller's environment too.
    if op == "debug" && params["action"] == "start" {
        let known = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, json!(v.into_string().ok()?))));
        params["env"] = Value::Object(known.collect());
    }
    let within = params["within"].as_u64().map(|s| Duration::from_secs(s.max(1)));
    let begin = Instant::now();
    let sock = socket(root)?;
    let request = json!({"v": 1, "op": op, "params": params}).to_string() + "\n";
    // An agent that calls through MCP sets a limit and hears it then.
    let _waiting = within.is_none().then(|| tell_waiting(sock.clone()));
    // A second try covers a daemon that was just leaving.
    for _ in 0..2 {
        let stream = match UnixStream::connect(&sock) {
            Ok(s) => s,
            Err(_) if op == "stop" => return Ok(json!({"stopped": false})),
            Err(_) => start(root, &sock)?,
        };
        let mut answer = String::new();
        // The answer comes in one piece, so this limits the whole wait.
        let left = within.map(|w| w.saturating_sub(begin.elapsed()).max(Duration::from_millis(1)));
        stream.set_read_timeout(left).map_err(|e| Error::io(sock.display(), e))?;
        let sent = (&stream).write_all(request.as_bytes());
        match sent.and_then(|()| (&stream).read_to_string(&mut answer)) {
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let waited = begin.elapsed().as_secs();
                let changes = if params["apply"] == json!(true) { ", and its changes will be written" } else { "" };
                let loading = loading(&sock).map(|l| format!(" ({l})")).unwrap_or_default();
                return Err(Error::new(
                    Kind::Late,
                    format!("no answer in {waited}s; the work goes on{loading}{changes}, so ask again later"),
                ));
            }
            Ok(_) if !answer.is_empty() => {}
            _ => continue,
        }
        let v: Value = serde_json::from_str(&answer).map_err(|e| Error::internal(e.to_string()))?;
        return if v["ok"] == json!(true) { Ok(v["result"].clone()) } else { Err(Error::from_json(&v["error"])) };
    }
    Err(Error::internal(format!("the background process keeps stopping; see {}", sock.with_extension("log").display())))
}

/// What the engines of a running daemon are loading, and how far they are.
fn loading(sock: &Path) -> Option<String> {
    let stream = UnixStream::connect(sock).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
    (&stream).write_all(b"{\"v\": 1, \"op\": \"loading\"}\n").ok()?;
    let mut answer = String::new();
    (&stream).read_to_string(&mut answer).ok()?;
    serde_json::from_str::<Value>(&answer).ok()?["result"].as_str().map(str::to_owned)
}

/// Says on stderr from time to time what a long wait is for, until the sender is dropped.
fn tell_waiting(sock: PathBuf) -> std::sync::mpsc::Sender<()> {
    let (done, wait) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut told = String::new();
        let mut pause = Duration::from_secs(5);
        while wait.recv_timeout(pause) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            if let Some(l) = loading(&sock).filter(|l| *l != told) {
                eprintln!("waiting: {l}");
                told = l;
            }
            pause = (pause * 2).min(Duration::from_secs(60));
        }
    });
    done
}

/// This program. After an upgrade its file is gone while an MCP server still runs it, and Linux
/// can start it again all the same.
fn this_program() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let running = Path::new("/proc/self/exe");
    Ok(if !exe.exists() && running.exists() { running.to_owned() } else { exe })
}

fn start(root: &Path, sock: &Path) -> Result<UnixStream> {
    let io = |e: std::io::Error| Error::io(sock.display(), e);
    let open = |p: PathBuf| {
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&p)
    };
    let lock = open(sock.with_extension("lock")).map_err(io)?;
    // SAFETY: the descriptor is open for the whole call; closing the file releases the lock.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io(std::io::Error::last_os_error()));
    }
    if let Ok(s) = UnixStream::connect(sock) {
        return Ok(s);
    }
    let _ = std::fs::remove_file(sock);
    let log = open(sock.with_extension("log")).map_err(io)?;
    log.set_len(0).map_err(io)?;
    let exe = this_program().map_err(io)?;
    let mut child = Command::new(exe)
        .arg("daemon")
        .arg(root)
        .arg(sock)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        // Its own group, so Ctrl-C in the terminal does not reach it.
        .process_group(0)
        .spawn()
        .map_err(io)?;
    let begin = Instant::now();
    while begin.elapsed() < Duration::from_secs(10) {
        if let Ok(s) = UnixStream::connect(sock) {
            return Ok(s);
        }
        if let Ok(Some(status)) = child.try_wait() {
            let why = std::fs::read_to_string(sock.with_extension("log")).unwrap_or_default();
            return Err(Error::internal(format!("the background process stopped ({status}): {}", why.trim())));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(Error::internal("the background process did not start in 10s"))
}

fn idle_secs(default: u64) -> Duration {
    Duration::from_secs(std::env::var("SEMADEX_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(default))
}

/// The daemon itself. Returns when it has been idle long enough.
pub fn serve(root: PathBuf, sock: &Path) -> Result<()> {
    hold_the_end();
    let listener = UnixListener::bind(sock).map_err(|e| Error::io(sock.display(), e))?;
    // Changes when semadex or a plugin is replaced. Nobody calls this daemon any more then.
    let name = socket(&root)?;
    let ws = Arc::new(Workspace::new(root.clone(), Some(sock.with_extension("log"))));
    let (busy, last) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Instant::now())));
    {
        let (ws, busy, last, sock) = (ws.clone(), busy.clone(), last.clone(), sock.to_owned());
        std::thread::spawn(move || {
            let (engine, daemon) = (idle_secs(ENGINE_IDLE), idle_secs(DAEMON_IDLE));
            let limit = crate::memory::limit();
            loop {
                std::thread::sleep((engine / 4).clamp(Duration::from_millis(200), Duration::from_secs(15)));
                ws.stop_idle(engine);
                ws.save_memory(limit, &sock.with_extension("use"));
                let outdated = || socket(&root).is_ok_and(|now| now != name);
                if busy.load(Ordering::SeqCst) == 0 && (last.lock().unwrap().elapsed() > daemon || outdated()) {
                    leave(&ws, &sock);
                }
            }
        });
    }
    {
        let (ws, sock) = (ws.clone(), sock.to_owned());
        std::thread::spawn(move || {
            wait_for_the_end();
            leave(&ws, &sock);
        });
    }
    let waiting = Arc::new(Waiting::default());
    for stream in listener.incoming().flatten() {
        let (ws, busy, last, sock, waiting) = (ws.clone(), busy.clone(), last.clone(), sock.to_owned(), waiting.clone());
        busy.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            answer(&ws, &sock, &stream, &waiting);
            *last.lock().unwrap() = Instant::now();
            busy.fetch_sub(1, Ordering::SeqCst);
        });
    }
    Ok(())
}

/// Who waits for an answer. Without one they would start another daemon and ask again.
#[derive(Default)]
struct Waiting(Mutex<HashMap<RawFd, Arc<Mutex<UnixStream>>>>);

impl Waiting {
    fn add(&self, stream: &UnixStream) {
        self.0.lock().unwrap().extend(stream.try_clone().map(|s| (stream.as_raw_fd(), Arc::new(Mutex::new(s)))));
    }

    /// Answers one of them. A slow reader holds up nobody else.
    fn reply(&self, mut stream: &UnixStream, reply: &str) {
        let own = self.0.lock().unwrap().get(&stream.as_raw_fd()).cloned();
        let _writing = own.as_ref().map(|o| o.lock().unwrap());
        self.0.lock().unwrap().remove(&stream.as_raw_fd());
        let _ = stream.write_all(reply.as_bytes());
    }

    /// Tells all of them that no answer will come. Nobody is answered while the result is held.
    fn stop(&self) -> std::sync::MutexGuard<'_, HashMap<RawFd, Arc<Mutex<UnixStream>>>> {
        let all = self.0.lock().unwrap();
        let reply = json!({"ok": false, "error": Error::internal("stopped by `semadex stop`").to_json()}).to_string();
        for s in all.values() {
            if let Ok(mut s) = s.try_lock() {
                let _ = s.write_all(reply.as_bytes());
            }
        }
        all
    }
}

fn signals_to_end() -> libc::sigset_t {
    // SAFETY: plain system calls on a set that lives here.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        set
    }
}

/// Keeps the signals that end a process for `wait_for_the_end`. Threads and not programs started from here inherit it.
fn hold_the_end() {
    // SAFETY: as above.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &signals_to_end(), std::ptr::null_mut()) };
}

/// An engine that is at work would go on alone, so it is ended first.
fn wait_for_the_end() {
    let mut which = 0;
    // SAFETY: as above.
    unsafe { libc::sigwait(&signals_to_end(), &mut which) };
}

fn leave(ws: &Workspace, sock: &Path) -> ! {
    let _ = std::fs::remove_file(sock);
    let _ = std::fs::remove_file(sock.with_extension("use"));
    ws.stop_all();
    std::process::exit(0)
}

/// Answers one request.
fn answer(ws: &Workspace, sock: &Path, stream: &UnixStream, waiting: &Waiting) {
    let mut line = String::new();
    if BufReader::new(stream).read_line(&mut line).is_err() || line.is_empty() {
        return;
    }
    let request: Value = serde_json::from_str(&line).unwrap_or_default();
    let op = request["op"].as_str().unwrap_or("");
    if op == "stop" {
        // Held to the end, so nothing is answered twice.
        let _all = waiting.stop();
        let _ = std::fs::remove_file(sock);
        let _ = std::fs::remove_file(sock.with_extension("use"));
        ws.stop_all();
        let mut out = stream;
        let _ = out.write_all(json!({"ok": true, "result": {"stopped": true}}).to_string().as_bytes());
        std::process::exit(0);
    }
    waiting.add(stream);
    let result = {
        // Debugging waits for the program, which must not hold up the engines.
        let run = || if op == "debug" { crate::debug::run(ws, &request["params"]) } else { ops::run(ws, op, &request["params"]) };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
            .unwrap_or_else(|_| Err(Error::internal(format!("`{op}` crashed; the log has the details"))))
    };
    let reply = match result {
        Ok(v) => json!({"ok": true, "result": v}),
        Err(e) => json!({"ok": false, "error": e.to_json()}),
    };
    waiting.reply(stream, &crate::text::legible(reply.to_string()));
}
