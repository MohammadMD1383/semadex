//! A debug adapter for the made-up language of `toy_engine`, as small as one can be. It shows what
//! semadex asks of one: `launch`, breakpoints, steps, the stack and its variables, over the Debug
//! Adapter Protocol. `toy a.toy` "runs" the lines of a file and prints each; at `sleep` it hangs.

use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};

fn send(m: Value) {
    let body = m.to_string();
    let mut out = std::io::stdout().lock();
    write!(out, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    out.flush().unwrap();
}

fn event(name: &str, body: Value) {
    send(json!({"type": "event", "event": name, "body": body}));
}

fn receive() -> Option<Value> {
    let mut input = std::io::stdin().lock();
    let mut len = 0;
    loop {
        let mut l = String::new();
        if input.read_line(&mut l).ok()? == 0 {
            return None;
        }
        match l.trim() {
            "" => break,
            l => len = l.strip_prefix("Content-Length: ").map_or(len, |n| n.parse().unwrap()),
        }
    }
    let mut body = vec![0; len];
    input.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

#[derive(Default)]
struct Program {
    path: String,
    lines: Vec<String>,
    /// The line to run next, from 0.
    at: usize,
    breakpoints: Vec<Value>,
}

impl Program {
    fn go(&mut self, step: bool) {
        let begin = self.at;
        while self.at < self.lines.len() {
            let line = json!(self.at + 1);
            let here = self.breakpoints.iter().position(|b| b["line"] == line);
            if let Some(i) = here.filter(|_| self.at > begin || begin == 0 && !step) {
                match self.breakpoints[i]["logMessage"].as_str() {
                    Some(m) => event("output", json!({"category": "console", "output": m.replace("{line}", &self.lines[self.at]), "source": {"path": self.path}, "line": line})),
                    None => return event("stopped", json!({"reason": "breakpoint", "threadId": 1, "hitBreakpointIds": [i + 1]})),
                }
            }
            if step && self.at > begin {
                return event("stopped", json!({"reason": "step", "threadId": 1}));
            }
            event("output", json!({"category": "stdout", "output": format!("ran {}\n", self.lines[self.at])}));
            self.at += 1;
            // Goes on by itself some day, but not soon.
            if self.lines[self.at - 1] == "sleep" {
                return;
            }
        }
        event("exited", json!({"exitCode": 0}));
        event("terminated", json!({}));
    }
}

fn main() {
    let mut p = Program::default();
    while let Some(m) = receive() {
        let (command, a) = (m["command"].as_str().unwrap(), &m["arguments"]);
        let body = match command {
            "initialize" => json!({"supportsConfigurationDoneRequest": true, "supportsLogPoints": true}),
            "launch" => {
                let path = std::path::Path::new(a["folder"].as_str().unwrap()).join(a["words"][0].as_str().unwrap());
                p.path = semadex::platform::canonical(&path).unwrap_or(path).to_string_lossy().into_owned();
                p.lines = std::fs::read_to_string(&p.path).unwrap().lines().map(str::to_owned).collect();
                Value::Null
            }
            "attach" if a["process"].to_string().contains("404") => {
                send(json!({"type": "response", "request_seq": m["seq"], "command": command, "success": false, "message": "no such toy"}));
                continue;
            }
            // A program that runs already: always c.toy.
            "attach" => {
                let path = std::path::Path::new(a["folder"].as_str().unwrap()).join("c.toy");
                p.path = semadex::platform::canonical(&path).unwrap_or(path).to_string_lossy().into_owned();
                p.lines = std::fs::read_to_string(&p.path).unwrap().lines().map(str::to_owned).collect();
                p.lines[0] = format!("one of {}", a["process"]);
                Value::Null
            }
            "setBreakpoints" => {
                let all = a["breakpoints"].as_array().unwrap();
                if let Some(src) = a["source"]["path"].as_str() {
                    let src = std::path::Path::new(src);
                    let norm = semadex::platform::canonical(src).unwrap_or_else(|_| src.to_owned());
                    if norm == std::path::Path::new(&p.path) {
                        p.breakpoints = all.clone();
                    }
                }
                json!({"breakpoints": all.iter().enumerate().map(|(i, b)| json!({"id": i + 1, "verified": true, "line": b["line"]})).collect::<Vec<_>>()})
            }
            "threads" => json!({"threads": [{"id": 1, "name": "main"}]}),
            "stackTrace" => json!({"stackFrames": [{"id": 1, "name": "main", "source": {"path": p.path}, "line": p.at + 1, "column": 1}]}),
            "scopes" => json!({"scopes": [{"name": "Locals", "variablesReference": 1, "expensive": false}]}),
            "variables" => json!({"variables": [{"name": "line", "value": p.lines[p.at], "variablesReference": 0}]}),
            "evaluate" => json!({"result": format!("{} at {}", a["expression"].as_str().unwrap(), p.at + 1), "variablesReference": 0}),
            _ => Value::Null,
        };
        send(json!({"type": "response", "request_seq": m["seq"], "command": command, "success": true, "body": body}));
        match command {
            "launch" | "attach" => event("initialized", json!({})),
            "configurationDone" | "continue" => p.go(false),
            "next" => p.go(true),
            "pause" => event("stopped", json!({"reason": "pause", "threadId": 1})),
            "disconnect" => {
                if a["terminateDebuggee"] == false {
                    std::fs::write(format!("{}.runs-on", p.path), "").unwrap();
                }
                return;
            }
            _ => {}
        }
    }
}
