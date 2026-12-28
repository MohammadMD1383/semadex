//! A Debug Adapter Protocol client over a child process's stdin and stdout.

use crate::error::{Error, Result};
use crate::lsp::read;
use crate::platform;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

struct Shared {
    /// The next sequence number, and who waits for which answer. `None` when the adapter is gone.
    pending: Mutex<Option<HashMap<i64, Sender<Value>>>>,
    stdin: Mutex<(i64, ChildStdin)>,
}

pub struct Client {
    child: Mutex<Child>,
    job: Option<platform::Job>,
    shared: Arc<Shared>,
    /// The program ran before us, and goes on after us.
    attached: bool,
}

fn write(w: &mut impl Write, m: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(m)?;
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

impl Shared {
    fn send(&self, mut m: Value, answer: Option<Sender<Value>>) -> Option<()> {
        let mut w = self.stdin.lock().unwrap();
        w.0 += 1;
        m["seq"] = json!(w.0);
        if let Some(tx) = answer {
            self.pending.lock().unwrap().as_mut()?.insert(w.0, tx);
        }
        write(&mut w.1, &m).ok()
    }
}

impl Client {
    /// Starts an adapter. `event` gets every event, with its name, `semadex/refused` when the
    /// program can't be debugged, and `terminated` at the end.
    pub fn start(command: &[String], cwd: &std::path::Path, attached: bool, log: Stdio, event: impl Fn(&str, &Value) + Send + 'static) -> Result<Client> {
        let mut cmd = platform::command(&command[0], Some(cwd));
        cmd.args(&command[1..])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log);
        platform::hide_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| Error::io(&command[0], e))?;
        let job = (!attached).then(platform::Job::new).flatten();
        if let Some(ref job) = job {
            job.assign(&child);
        }
        let (stdin, stdout) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
        let shared = Arc::new(Shared { pending: Mutex::new(Some(HashMap::new())), stdin: Mutex::new((0, stdin)) });
        let s = shared.clone();
        std::thread::spawn(move || {
            let mut out = BufReader::new(stdout);
            while let Some(m) = read(&mut out) {
                match m["type"].as_str() {
                    Some("event") => event(m["event"].as_str().unwrap_or(""), &m["body"]),
                    Some("response") => {
                        let waits = m["request_seq"].as_i64().and_then(|n| s.pending.lock().unwrap().as_mut()?.remove(&n));
                        let refused = m["success"] == json!(false) && matches!(m["command"].as_str(), Some("launch" | "attach"));
                        if let Some(tx) = waits {
                            let _ = tx.send(m);
                        }
                        // After the answer, because this one ends the wait for `initialized`.
                        if refused {
                            event("semadex/refused", &Value::Null);
                        }
                    }
                    // `runInTerminal` and the like: we have no terminal to give.
                    Some("request") => {
                        s.send(json!({"type": "response", "request_seq": m["seq"], "command": m["command"], "success": false, "message": "not supported"}), None);
                    }
                    _ => {}
                }
            }
            // Dropping the senders ends every wait.
            s.pending.lock().unwrap().take();
            event("terminated", &Value::Null);
        });
        Ok(Client { child: Mutex::new(child), job, shared, attached })
    }

    /// Sends a request whose answer is fetched later with [`Client::finish`].
    pub fn begin(&self, command: &str, arguments: Value) -> Receiver<Value> {
        let (tx, rx) = channel();
        self.shared.send(json!({"type": "request", "command": command, "arguments": arguments}), Some(tx));
        rx
    }

    pub fn finish(&self, answer: Receiver<Value>) -> Result<Value> {
        let m = answer.recv_timeout(REQUEST_TIMEOUT).map_err(|e| match e {
            std::sync::mpsc::RecvTimeoutError::Timeout => Error::internal("the debugger does not answer"),
            _ => Error::internal("the debugger has stopped"),
        })?;
        if m["success"] == json!(true) {
            return Ok(m["body"].clone());
        }
        let why = m["message"].as_str().or(m["body"]["error"]["format"].as_str()).unwrap_or("the debugger refused");
        Err(Error::not_found(why))
    }

    pub fn request(&self, command: &str, arguments: Value) -> Result<Value> {
        self.finish(self.begin(command, arguments))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

impl Client {
    /// Has the adapter end the program, or leave it if it was attached to, and then itself.
    /// Requests still waiting fail.
    pub fn close(&self) {
        self.shared.send(json!({"type": "request", "command": "disconnect", "arguments": {"terminateDebuggee": !self.attached}}), None);
        let mut child = self.child.lock().unwrap();
        // An adapter killed too early leaves its breakpoints in the program, which dies of them.
        for _ in 0..if self.attached { 1500 } else { 100 } {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(ref job) = self.job {
            job.terminate();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}
