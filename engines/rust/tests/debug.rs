//! `rust-engine debug` as the core uses it, with the real GDB and cargo.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const LIB: &str = "\
pub enum Kind {
    Plain,
    Named { tag: String },
}
pub struct Item {
    pub price: u32,
    pub kind: Kind,
}
pub fn total(items: &[Item], more: Vec<u64>) -> u32 {
    let mut sum = 0;
    for (i, item) in items.iter().enumerate() {
        sum += item.price;
        std::hint::black_box((i, &more));
    }
    sum
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sums() {
        let items = vec![Item { price: 2, kind: Kind::Plain }, Item { price: 3, kind: Kind::Named { tag: \"x\".into() } }];
        assert_eq!(total(&items, vec![7; 3_000_000]), 6);
    }
}
";

struct Adapter {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    events: Vec<Value>,
    seq: i64,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Adapter {
    fn new(lib: &str) -> Adapter {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2024\"\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), lib).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"{:?}\", std::env::args().nth(1));\n    std::process::exit(3);\n}\n",
        )
        .unwrap();
        let mut child =
            Command::new(env!("CARGO_BIN_EXE_rust-engine")).arg("debug").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        Adapter { child, stdin, stdout, events: Vec::new(), seq: 0, root, _dir: dir }
    }

    fn read(&mut self) -> Value {
        let mut len = 0;
        loop {
            let mut l = String::new();
            assert!(self.stdout.read_line(&mut l).unwrap() > 0, "the adapter ended");
            if l == "\r\n" {
                break;
            }
            len = l.trim_end().strip_prefix("Content-Length: ").unwrap().parse().unwrap();
        }
        let mut body = vec![0; len];
        self.stdout.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn send(&mut self, command: &str, arguments: Value) -> i64 {
        self.seq += 1;
        let b = json!({"seq": self.seq, "type": "request", "command": command, "arguments": arguments}).to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{b}", b.len()).unwrap();
        self.seq
    }

    fn answer(&mut self, seq: i64) -> Value {
        loop {
            let m = self.read();
            if m["type"] == json!("response") && m["request_seq"] == json!(seq) {
                return m;
            }
            self.events.push(m);
        }
    }

    fn ask(&mut self, command: &str, arguments: Value) -> Value {
        let seq = self.send(command, arguments);
        let m = self.answer(seq);
        assert_eq!(m["success"], json!(true), "{command}: {m}");
        m["body"].clone()
    }

    fn event(&mut self, name: &str) -> Value {
        if let Some(i) = self.events.iter().position(|e| e["event"] == json!(name)) {
            return self.events.remove(i)["body"].clone();
        }
        loop {
            let m = self.read();
            if m["event"] == json!(name) {
                return m["body"].clone();
            }
            self.events.push(m);
        }
    }

    fn start(&mut self, command: &[&str], breakpoints: Value) {
        self.ask("initialize", json!({}));
        let launch = json!({"command": command, "cwd": self.root, "env": {"PATH": std::env::var("PATH").unwrap(), "HOME": std::env::var("HOME").unwrap()}});
        let launched = self.send("launch", launch);
        self.event("initialized");
        let source = json!({"path": self.root.join("src/lib.rs")});
        self.ask("setBreakpoints", json!({"source": source, "breakpoints": breakpoints}));
        self.ask("setExceptionBreakpoints", json!({"filters": ["panic"]}));
        self.ask("configurationDone", json!({}));
        let _ = launched;
    }

    /// Function, line and variables of where it stopped.
    fn place(&mut self, thread: &Value) -> (String, u64, Value) {
        let f = self.ask("stackTrace", json!({"threadId": thread}))["stackFrames"][0].clone();
        let s = self.ask("scopes", json!({"frameId": f["id"]}));
        let v = self.ask("variables", json!({"variablesReference": s["scopes"][0]["variablesReference"]}));
        let all = v["variables"].as_array().unwrap().iter().map(|v| (v["name"].as_str().unwrap().to_owned(), v["value"].clone()));
        (f["name"].as_str().unwrap().to_owned(), f["line"].as_u64().unwrap(), Value::Object(all.collect()))
    }

    fn eval(&mut self, thread: &Value, code: &str) -> String {
        let f = self.ask("stackTrace", json!({"threadId": thread}))["stackFrames"][0]["id"].clone();
        self.ask("evaluate", json!({"expression": code, "frameId": f}))["result"].as_str().unwrap().to_owned()
    }

    fn output(&self, category: &str) -> String {
        let all = self.events.iter().filter(|e| e["event"] == json!("output") && e["body"]["category"] == json!(category));
        all.map(|e| e["body"]["output"].as_str().unwrap()).collect()
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.send("disconnect", json!({}));
        let _ = self.child.wait();
    }
}

#[test]
fn a_test_stops_where_asked_and_at_its_panic() {
    let mut a = Adapter::new(LIB);
    a.start(
        &["cargo", "test", "sums"],
        json!([{"line": 12, "condition": "items.len() == 2 && i == 1"}, {"line": 13, "logMessage": "sum = {sum}, {item.kind}"}]),
    );
    let s = a.event("stopped");
    let thread = &s["threadId"];
    let (function, line, v) = a.place(thread);
    assert_eq!((function.as_str(), line), ("shop::total", 12));
    assert_eq!(v["i"], json!("1"));
    assert_eq!(v["item"], json!("&Item { price: 3, kind: Named { tag: \"x\" } }"));
    // A long list is not read to its end.
    assert!(v["more"].as_str().unwrap().ends_with("7, … 2999980 more]"), "{v}");
    assert_eq!(a.eval(thread, "more[4000]"), "7");
    assert_eq!(a.eval(thread, "item.price * 2"), "6");
    assert_eq!(a.output("console"), "sum = 2, Plain\n");

    a.ask("continue", json!({"threadId": thread}));
    let s = a.event("stopped");
    assert_eq!(s["reason"], json!("exception"));
    assert!(s["text"].as_str().unwrap().starts_with("src/lib.rs:23:9: assertion `left == right` failed\n  left: 5\n right: 6"), "{s}");
    let (function, line, _) = a.place(&s["threadId"]);
    assert_eq!((function.as_str(), line), ("shop::tests::sums", 23));
}

#[test]
fn a_program_gets_its_arguments_and_gives_its_exit_code() {
    let mut a = Adapter::new(LIB);
    a.start(&["cargo", "run", "--", "one two"], json!([]));
    assert_eq!(a.event("exited")["exitCode"], json!(3));
    assert!(a.output("stdout").contains("Some(\"one two\")"));
}

#[test]
fn what_can_not_be_debugged_says_why() {
    let why = |lib: &str, command: &[&str]| {
        let mut a = Adapter::new(lib);
        a.ask("initialize", json!({}));
        let root = a.root.clone();
        let seq = a.send("launch", json!({"command": command, "cwd": root}));
        let m = a.answer(seq);
        assert_eq!(m["success"], json!(false));
        m["message"].as_str().unwrap().to_owned()
    };
    assert_eq!(why(LIB, &["cargo", "test", "nothing_like_it"]), "no test is called like `nothing_like_it`");
    assert!(why("fn broken( {", &["cargo", "run"]).starts_with("it does not build\nerror: "));
    assert!(why(LIB, &["cargo", "build"]).contains("starts no program"));
}
