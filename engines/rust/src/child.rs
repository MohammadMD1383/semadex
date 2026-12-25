//! A language server running as a child process, and the framing of LSP messages.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// An LSP result, or an LSP error object.
pub type Answer = Result<Value, Value>;

/// RequestFailed: understood and refused.
pub fn failure(message: impl std::fmt::Display) -> Value {
    json!({"code": -32803, "message": message.to_string()})
}

pub fn write(w: &mut impl Write, m: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(m)?;
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

pub fn read(r: &mut impl BufRead) -> Option<Value> {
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

#[derive(Default)]
struct State {
    /// Progress tokens that have begun and not ended.
    busy: HashSet<String>,
    /// `experimental/serverStatus`: nothing left to do.
    quiescent: bool,
    last_news: Option<Instant>,
}

struct Shared {
    name: &'static str,
    stdin: Mutex<ChildStdin>,
    pending: Mutex<HashMap<i64, Sender<Answer>>>,
    state: Mutex<State>,
    changed: Condvar,
    alive: AtomicBool,
}

pub struct Server {
    child: Mutex<Child>,
    shared: Arc<Shared>,
    next: AtomicI64,
}

impl Server {
    /// `hear` gets every notification.
    pub fn start(name: &'static str, mut command: Command, hear: impl Fn(&str, &Value) + Send + 'static) -> std::io::Result<Server> {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn()?;
        let shared = Arc::new(Shared {
            name,
            stdin: Mutex::new(child.stdin.take().expect("piped")),
            pending: Default::default(),
            state: Default::default(),
            changed: Condvar::new(),
            alive: AtomicBool::new(true),
        });
        let out = BufReader::new(child.stdout.take().expect("piped"));
        let s = shared.clone();
        std::thread::spawn(move || s.serve(out, hear));
        Ok(Server { child: Mutex::new(child), shared, next: AtomicI64::new(1) })
    }

    pub fn alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    pub fn pid(&self) -> u32 {
        self.child.lock().unwrap().id()
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = write(&mut *self.shared.stdin.lock().unwrap(), &json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub fn request(&self, method: &str, params: Value, limit: Duration) -> Answer {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        let m = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let gone = || json!({"code": -32603, "message": format!("{} stopped unexpectedly", self.shared.name)});
        if !self.alive() || write(&mut *self.shared.stdin.lock().unwrap(), &m).is_err() {
            return Err(gone());
        }
        match rx.recv_timeout(limit) {
            Ok(a) => a,
            Err(RecvTimeoutError::Disconnected) => Err(gone()),
            Err(RecvTimeoutError::Timeout) => {
                self.shared.pending.lock().unwrap().remove(&id);
                self.notify("$/cancelRequest", json!({"id": id}));
                Err(failure(format!("{} did not answer {method} in {} s", self.shared.name, limit.as_secs())))
            }
        }
    }

    /// Asks again while the server says that its data moved underneath.
    pub fn request_settled(&self, method: &str, params: Value, limit: Duration) -> Answer {
        for attempt in 0..8u64 {
            match self.request(method, params.clone(), limit) {
                Err(e) if matches!(e["code"].as_i64(), Some(-32802..=-32800)) => std::thread::sleep(Duration::from_millis(50 << attempt)),
                a => return a,
            }
        }
        Err(failure(format!("{} is still busy with changed files; ask again in a moment", self.shared.name)))
    }

    /// Waits until the server has loaded its project. `false` when it stopped or took too long.
    pub fn wait_quiescent(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let mut s = self.shared.state.lock().unwrap();
        loop {
            if !self.alive() || Instant::now() > end {
                return false;
            }
            if s.quiescent && s.busy.is_empty() && s.last_news.is_none_or(|t| t.elapsed() > Duration::from_millis(200)) {
                return true;
            }
            s = self.shared.changed.wait_timeout(s, Duration::from_millis(100)).unwrap().0;
        }
    }

    pub fn kill(&self) {
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }

    /// `shutdown` and `exit`, then by force.
    pub fn stop(&self) {
        if self.alive() {
            let _ = self.request("shutdown", Value::Null, Duration::from_secs(1));
            self.notify("exit", Value::Null);
            for _ in 0..20 {
                if matches!(self.child.lock().unwrap().try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        self.kill();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Shared {
    fn serve(&self, mut out: impl BufRead, hear: impl Fn(&str, &Value)) {
        while let Some(mut m) = read(&mut out) {
            let id = m.get("id").filter(|i| !i.is_null()).cloned();
            let Some(method) = m["method"].as_str().map(str::to_owned) else {
                if let Some(tx) = id.and_then(|i| i.as_i64()).and_then(|i| self.pending.lock().unwrap().remove(&i)) {
                    let _ = tx.send(match m.get_mut("error") {
                        Some(e) => Err(e.take()),
                        None => Ok(m["result"].take()),
                    });
                }
                continue;
            };
            if let Some(id) = id {
                // It asks us something. We have no settings and no user to ask.
                let result = match method.as_str() {
                    "workspace/configuration" => json!(vec![Value::Null; m["params"]["items"].as_array().map_or(0, Vec::len)]),
                    "workspace/applyEdit" => json!({"applied": false}),
                    _ => Value::Null,
                };
                if write(&mut *self.stdin.lock().unwrap(), &json!({"jsonrpc": "2.0", "id": id, "result": result})).is_err() {
                    break;
                }
                continue;
            }
            let p = &m["params"];
            if method == "$/progress" || method == "experimental/serverStatus" {
                let mut s = self.state.lock().unwrap();
                match p["value"]["kind"].as_str() {
                    Some("begin") => drop(s.busy.insert(p["token"].to_string())),
                    Some("end") => drop(s.busy.remove(&p["token"].to_string())),
                    _ => {}
                }
                if let Some(q) = p["quiescent"].as_bool() {
                    s.quiescent = q;
                }
                s.last_news = Some(Instant::now());
                drop(s);
                self.changed.notify_all();
            }
            hear(&method, p);
        }
        self.alive.store(false, Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
        self.changed.notify_all();
    }
}
