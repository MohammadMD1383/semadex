//! Debugs real programs the way the core does. `fetch.sh` gets debugpy, which comes with the plugin.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

struct Debugger {
    child: Child,
    to: ChildStdin,
    from: Receiver<Value>,
    root: PathBuf,
    seq: i64,
    /// What the program printed, and what breakpoints logged.
    output: String,
    logs: Vec<String>,
    answers: Vec<Value>,
    last: Value,
}

fn result(m: &Value) -> Result<Value, String> {
    if m["success"] == true { Ok(m["body"].clone()) } else { Err(m["message"].as_str().unwrap().to_owned()) }
}

impl Debugger {
    /// Starts a command in a new folder with these files, and breakpoints as `(file, line, more)`.
    fn new(name: &str, files: &[(&str, &str)], command: &[&str], breakpoints: &[(&str, u64, Value)]) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for (path, text) in files {
            std::fs::write(root.join(path), text).unwrap();
        }
        Self::start(root, command, breakpoints)
    }

    fn start(root: PathBuf, command: &[&str], breakpoints: &[(&str, u64, Value)]) -> Self {
        let env: serde_json::Map<String, Value> = std::env::vars().map(|(k, v)| (k, json!(v))).collect();
        let launch = json!({"command": command, "cwd": root, "env": env});
        Self::open(root).begin("launch", launch, breakpoints)
    }

    fn attach(root: PathBuf, pid: u32, breakpoints: &[(&str, u64, Value)]) -> Self {
        Self::open(root).begin("attach", json!({"processId": pid}), breakpoints)
    }

    fn open(root: PathBuf) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_semadex-python"))
            .arg("debug")
            .current_dir(&root)
            .env("SEMADEX_DEBUGPY_FOLDER", concat!(env!("CARGO_MANIFEST_DIR"), "/debugpy"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (to, mut r) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let (sender, from) = channel();
        std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap() == 0 {
                    return;
                }
                let length = line.strip_prefix("Content-Length: ").unwrap().trim().parse().unwrap();
                r.read_line(&mut line).unwrap();
                let mut body = vec![0; length];
                r.read_exact(&mut body).unwrap();
                let _ = sender.send(serde_json::from_slice(&body).unwrap());
            }
        });
        let mut d = Self { child, to, from, root, seq: 0, output: String::new(), logs: Vec::new(), answers: Vec::new(), last: Value::Null };
        d.ask("initialize", json!({}));
        d
    }

    /// The answer to `launch` or `attach` comes when the program runs.
    fn begin(mut self, how: &str, arguments: Value, breakpoints: &[(&str, u64, Value)]) -> Self {
        let start = self.send(how, arguments);
        for (file, line, more) in breakpoints {
            self.set(file, *line, more);
        }
        self.ask("setExceptionBreakpoints", json!({"filters": ["uncaught"]}));
        self.ask("configurationDone", json!({}));
        self.answer(start).unwrap();
        self
    }

    fn set(&mut self, file: &str, line: u64, more: &Value) {
        let mut b = more.clone();
        b["line"] = json!(line);
        let path = self.root.join(file);
        self.ask("setBreakpoints", json!({"source": {"path": path}, "breakpoints": [b]}));
    }

    fn next(&mut self) -> Value {
        let Ok(m) = self.from.recv_timeout(Duration::from_secs(90)) else { panic!("the debugger says nothing after {:#?}", self.last) };
        self.last = m.clone();
        if m["event"] == "output" {
            let text = m["body"]["output"].as_str().unwrap().replace("\r\n", "\n");
            if m["body"]["category"] == "console" {
                self.logs.push(text.trim_end().to_owned());
            } else {
                self.output.push_str(&text);
            }
        }
        m
    }

    fn send(&mut self, command: &str, arguments: Value) -> i64 {
        self.seq += 1;
        let text = json!({"type": "request", "seq": self.seq, "command": command, "arguments": arguments}).to_string();
        write!(self.to, "Content-Length: {}\r\n\r\n{text}", text.len()).unwrap();
        self.seq
    }

    fn answer(&mut self, seq: i64) -> Result<Value, String> {
        if let Some(i) = self.answers.iter().position(|m| m["request_seq"] == seq) {
            return result(&self.answers.remove(i));
        }
        loop {
            let m = self.next();
            if m["type"] == "response" && m["request_seq"] == seq {
                return result(&m);
            }
            if m["type"] == "response" {
                self.answers.push(m);
            }
        }
    }

    fn try_ask(&mut self, command: &str, arguments: Value) -> Result<Value, String> {
        let seq = self.send(command, arguments);
        self.answer(seq)
    }

    fn ask(&mut self, command: &str, arguments: Value) -> Value {
        self.try_ask(command, arguments).unwrap_or_else(|e| panic!("{command}: {e}"))
    }

    /// Waits for the next stop, and gives its thread and a line about it.
    fn stop(&mut self) -> (u64, String) {
        loop {
            let m = self.next();
            if m["event"] == "terminated" {
                return (0, "ended".into());
            }
            if m["event"] == "stopped" {
                let b = &m["body"];
                let thread = b["threadId"].as_u64().unwrap();
                let top = self.ask("stackTrace", json!({"threadId": thread}))["stackFrames"][0].clone();
                let text = b["text"].as_str().map(|t| format!(" {t}")).unwrap_or_default();
                return (thread, format!("{} {}:{}{text}", b["reason"].as_str().unwrap(), top["name"].as_str().unwrap(), top["line"]));
            }
        }
    }

    /// Goes on, and gives the next stop.
    fn go(&mut self, how: &str, thread: u64) -> String {
        self.ask(how, json!({"threadId": thread}));
        self.stop().1
    }

    fn eval(&mut self, thread: u64, frame: usize, code: &str) -> Result<String, String> {
        let frames = self.ask("stackTrace", json!({"threadId": thread}));
        let r = self.try_ask("evaluate", json!({"expression": code, "frameId": frames["stackFrames"][frame]["id"]}))?;
        Ok(r["result"].as_str().unwrap().to_owned())
    }

    fn locals(&mut self, thread: u64) -> Vec<String> {
        let frames = self.ask("stackTrace", json!({"threadId": thread}));
        let scopes = self.ask("scopes", json!({"frameId": frames["stackFrames"][0]["id"]}));
        let all = self.ask("variables", json!({"variablesReference": scopes["scopes"][0]["variablesReference"]}));
        all["variables"].as_array().unwrap().iter().map(|v| format!("{} = {}", v["name"].as_str().unwrap(), v["value"].as_str().unwrap())).collect()
    }
}

impl Drop for Debugger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}


const CART: &str = "from dataclasses import dataclass


@dataclass
class Item:
    name: str
    price: int


class Cart:
    def __init__(self):
        self.items = []

    def add(self, item):
        self.items.append(item)

    def total(self):
        n = 0
        for i in self.items:
            n += i.price
        return n


cart = Cart()
cart.add(Item('pen', 2))
cart.add(Item('ink', 5))
print(cart.total())
";

#[test]
fn steps_and_shows_values() {
    let mut d = Debugger::new("steps", &[("cart.py", CART)], &[PYTHON, "cart.py"], &[("cart.py", 20, json!({}))]);
    let (t, at) = d.stop();
    assert_eq!(at, "breakpoint total:20");
    assert_eq!(d.locals(t), ["i = Item(name='pen', price=2)", "n = 0", "self = Cart(items=[Item(name='pen', price=2), Item(name='ink', price=5)])"]);
    assert_eq!(d.eval(t, 0, "n + i.price").unwrap(), "2");
    assert_eq!(d.eval(t, 1, "cart.items[1].name").unwrap(), "'ink'");
    assert_eq!(d.eval(t, 0, "nope").unwrap_err(), "NameError: name 'nope' is not defined");
    assert_eq!(d.go("next", t), "step total:19");
    assert_eq!(d.go("continue", t), "breakpoint total:20");
    assert_eq!(d.eval(t, 0, "print(n)").unwrap(), "None");
    assert_eq!(d.eval(t, 0, "n = 100").unwrap(), "");
    assert!(d.eval(t, 0, "n = nope").unwrap_err().starts_with("NameError: name 'nope' is not defined"));
    d.set("cart.py", 1, &json!({}));
    assert_eq!(d.go("stepOut", t), "step <module>:27");
    assert_eq!(d.go("continue", t), "ended");
    assert_eq!(d.output, "2\n105\n");
}

#[test]
fn logs_without_stopping() {
    let log = json!({"logMessage": "100 %, i.name = {i.name}, {'}': 1}.get('}') = {{'}': 1}.get('}')}, nope = {nope}", "condition": "i.price > 2"});
    let mut d = Debugger::new("logs", &[("cart.py", CART)], &[PYTHON, "cart.py"], &[("cart.py", 20, log)]);
    assert_eq!(d.stop().1, "ended");
    assert_eq!((d.logs.join("|").as_str(), d.output.as_str()), ("100 %, i.name = 'ink', {'}': 1}.get('}') = 1, nope = <NameError: name 'nope' is not defined>", "7\n"));
}

#[test]
fn tells_why_a_condition_fails() {
    let why = |condition: &str| {
        let at = [("cart.py", 20, json!({"condition": condition}))];
        let mut d = Debugger::new("conditions", &[("cart.py", CART)], &[PYTHON, "cart.py"], &at);
        let mut why = vec![];
        loop {
            let m = d.next();
            why.extend(m["body"]["breakpoint"]["message"].as_str().map(|m| m.rsplit_once("fulfilled: ").unwrap().1.to_owned()));
            if m["event"] == "stopped" || m["event"] == "terminated" {
                return (m["event"] == "stopped", why.join("|"));
            }
        }
    };
    assert_eq!(why("nope > 1"), (false, "NameError: name 'nope' is not defined".to_owned()));
    assert!(!why("i.price >").0);
    assert!(why("i.price >").1.starts_with("SyntaxError"));
    // A generator doesn't see the variables of the function by itself.
    assert_eq!(why("any(i.price > n for n in [2])"), (true, String::new()));

    // A condition that fails only sometimes (issue #308): `it` is `None` once, then has `.price`.
    let partial = "class Item:\n    def __init__(self, price):\n        self.price = price\nfor it in [None, Item(5)]:\n    x = it\n";
    let mut d = Debugger::new("partial", &[("p.py", partial)], &[PYTHON, "p.py"], &[("p.py", 5, json!({"condition": "it.price > 1"}))]);
    let mut msgs = vec![];
    let stopped = loop {
        let m = d.next();
        msgs.extend(m["body"]["breakpoint"]["message"].as_str().map(|m| m.rsplit_once("fulfilled: ").unwrap().1.to_owned()));
        if m["event"] == "stopped" || m["event"] == "terminated" {
            break m["event"] == "stopped";
        }
    };
    assert!(stopped);
    assert_eq!(msgs, ["AttributeError: 'NoneType' object has no attribute 'price'"]);
}

#[test]
fn stops_where_nothing_catches_it() {
    let code = "import sys\n\n\ndef load(x):\n    return int(x)\n\n\ntry:\n    load('a')\nexcept ValueError:\n    pass\nload('b')\n";
    let mut d = Debugger::new("throws", &[("a.py", code)], &[PYTHON, "a.py"], &[]);
    let (t, at) = d.stop();
    assert_eq!(at, "exception load:5 ValueError: invalid literal for int() with base 10: 'b'");
    assert_eq!(d.locals(t), ["x = 'b'"]);
    assert_eq!(d.go("continue", t), "ended");
    assert!(d.output.contains("Traceback"), "{}", d.output);
    let mut d = Debugger::start(d.root.clone(), &[PYTHON, "-m", "a"], &[]);
    assert_eq!(d.stop().1, "exception load:5 ValueError: invalid literal for int() with base 10: 'b'");
    let code = "import threading\ndef f():\n    return 1 / 0\nt = threading.Thread(target=f)\nt.start()\nt.join()\n";
    let mut d = Debugger::new("thread", &[("a.py", code)], &[PYTHON, "a.py"], &[]);
    let (t, at) = d.stop();
    assert_eq!(at, "exception f:3 ZeroDivisionError: division by zero");
    assert_eq!(d.go("continue", t), "ended");
    // An exit is none.
    let mut d = Debugger::new("exits", &[("a.py", "import sys\nsys.exit(3)\n")], &[PYTHON, "a.py"], &[]);
    assert_eq!(d.stop().1, "ended");
}

#[test]
fn follows_every_process_it_starts() {
    #[cfg(unix)]
    let (code, cmd, expected): (&str, [&str; 3], &[&str]) = (
        "import multiprocessing
import os
import subprocess
import sys


def work(n):
    return n + 1


if __name__ == '__main__':
    subprocess.run([sys.executable, 'kid.py'])
    if os.fork() == 0:
        work(10)
        os._exit(0)
    os.wait()
    for how in ('spawn', 'forkserver'):
        p = multiprocessing.get_context(how).Process(target=work, args=(20,))
        p.start()
        p.join()
    work(30)
",
        ["sh", "-c", "python3 a.py"],
        &[
            "breakpoint <module>:2 k = 1",
            "breakpoint work:8 n = 10",
            "breakpoint work:8 n = 20",
            "breakpoint work:8 n = 20",
            "breakpoint work:8 n = 30",
        ],
    );
    #[cfg(windows)]
    let (code, cmd, expected): (&str, [&str; 3], &[&str]) = (
        "import multiprocessing
import os
import subprocess
import sys


def work(n):
    return n + 1


if __name__ == '__main__':
    subprocess.run([sys.executable, 'kid.py'])
    p = multiprocessing.get_context('spawn').Process(target=work, args=(20,))
    p.start()
    p.join()
    work(30)
",
        ["cmd", "/C", "python a.py"],
        &["breakpoint <module>:2 k = 1", "breakpoint work:8 n = 20", "breakpoint work:8 n = 30"],
    );
    let mut d = Debugger::new("kids", &[("a.py", code), ("kid.py", "k = 1\nprint('kid', k)\n")], &cmd, &[("kid.py", 2, json!({})), ("a.py", 8, json!({}))]);
    let mut seen = vec![];
    loop {
        let (t, at) = d.stop();
        if at == "ended" {
            break;
        }
        seen.push(at + " " + &d.locals(t).join(", "));
        d.ask("continue", json!({"threadId": t}));
    }
    assert_eq!(seen, expected);
    assert_eq!(d.output, "kid 1\n");
}

#[test]
fn threads_and_tasks() {
    let code = "import asyncio
import threading


async def fetch(n):
    await asyncio.sleep(0.01)
    return n * 2


async def both():
    return await asyncio.gather(fetch(1), fetch(2))


def run(n):
    print('thread', n)


for n in range(2):
    t = threading.Thread(target=run, args=(n,))
    t.start()
    t.join()
print(asyncio.run(both()))
";
    let mut d = Debugger::new("threads", &[("a.py", code)], &[PYTHON, "a.py"], &[("a.py", 15, json!({})), ("a.py", 7, json!({"condition": "n == 2"}))]);
    d.set("a.py", 15, &json!({}));
    let (t, at) = d.stop();
    assert_eq!((at.as_str(), d.locals(t)), ("breakpoint run:15", vec!["n = 0".to_owned()]));
    d.ask("continue", json!({"threadId": t}));
    let (t, at) = d.stop();
    assert_eq!((at.as_str(), d.locals(t)), ("breakpoint run:15", vec!["n = 1".to_owned()]));
    d.set("a.py", 7, &json!({"condition": "n == 2"}));
    d.ask("continue", json!({"threadId": t}));
    let (t, at) = d.stop();
    assert_eq!((at.as_str(), d.locals(t)), ("breakpoint fetch:7", vec!["n = 2".to_owned()]));
    assert_eq!(d.go("continue", t), "ended");
    assert_eq!(d.output, "thread 0\nthread 1\n[2, 4]\n");
}

fn is_alive(pid: &str) -> bool {
    #[cfg(unix)]
    {
        let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
        let state = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        !state.is_empty() && !state.starts_with('Z')
    }
    #[cfg(windows)]
    {
        let out = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
}

#[test]
fn ends_the_program_with_the_debugger() {
    #[cfg(unix)]
    let code = "import os\nimport subprocess\nimport sys\nk = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'], start_new_session=True)\nopen('pid', 'w').write(f'{os.getpid()} {k.pid}')\nx = 1\n";
    #[cfg(windows)]
    let code = "import os\nimport subprocess\nimport sys\nk = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'], creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)\nopen('pid', 'w').write(f'{os.getpid()} {k.pid}')\nx = 1\n";
    let mut d = Debugger::new("ends", &[("a.py", code)], &[PYTHON, "a.py"], &[("a.py", 6, json!({}))]);
    assert_eq!(d.stop().1, "breakpoint <module>:6");
    let pids = std::fs::read_to_string(d.root.join("pid")).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    d.ask("disconnect", json!({}));
    std::thread::sleep(Duration::from_millis(300));
    for p in pids.split(' ') {
        assert!(!is_alive(p), "{p} goes on without its debugger");
    }
}

#[test]
fn stops_at_the_failure_of_a_test() {
    let has = Command::new(PYTHON).args(["-c", "import pytest"]).output().unwrap().status.success();
    let code = "import unittest


def half(n):
    if n % 2:
        raise ValueError(n)
    return n // 2


class Halves(unittest.TestCase):
    def test_raises(self):
        with self.assertRaises(ValueError):
            half(3)

    def test_wrong(self):
        self.assertEqual(half(4), 3)


def test_plain():
    x = half(8)
    assert x == 5
";
    let mut d = Debugger::new("unit", &[("test_a.py", code)], &[PYTHON, "-m", "unittest", "test_a.py"], &[]);
    let (t, at) = d.stop();
    let frames = d.ask("stackTrace", json!({"threadId": t}));
    let own = frames["stackFrames"].as_array().unwrap().iter().find(|f| f["name"] == "test_wrong").unwrap_or_else(|| panic!("{at}"));
    assert_eq!((own["line"].as_u64(), at.ends_with("AssertionError: 2 != 3")), (Some(16), true), "{at}");
    assert_eq!(d.go("continue", t), "ended");

    assert!(has || std::env::var_os("CI").is_none(), "pytest is missing");
    if has {
        let mut d = Debugger::new("pytest", &[("test_a.py", code)], &[PYTHON, "-m", "pytest", "-q", "-p", "no:cacheprovider", "-k", "plain"], &[]);
        let (t, at) = d.stop();
        assert_eq!(at, "exception test_plain:21 AssertionError: assert 4 == 5");
        assert_eq!(d.locals(t), ["x = 4"]);
        assert_eq!(d.go("continue", t), "ended");
        assert!(d.output.contains("1 failed"), "{}", d.output);
    }
}

#[test]
fn debugs_a_program_that_runs_already() {
    let code = "import time


class Cart:
    pass


def tick(n):
    c = Cart()
    c.n = n
    time.sleep(0.02)


n = 0
while n < 3000:
    n += 1
    tick(n)
";
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("attach");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.py"), code).unwrap();
    let mut program = Command::new(PYTHON).arg("a.py").current_dir(&root).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..2 {
        let mut d = Debugger::attach(root.clone(), program.id(), &[("a.py", 11, json!({}))]);
        let (t, at) = d.stop();
        assert_eq!(at, "breakpoint tick:11");
        let all = d.locals(t);
        assert!(all[0].starts_with("c = Cart(n="), "{all:?}");
        // It has left the function; to which line depends on Python.
        let at = d.go("next", t);
        assert!(at.starts_with("step <module>:1"), "{at}");
        d.set("a.py", 11, &json!({"logMessage": "n = {n}"}));
        d.ask("continue", json!({"threadId": t}));
        while d.logs.is_empty() {
            d.next();
        }
        d.ask("disconnect", json!({"terminateDebuggee": false}));
        d.child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(program.try_wait().unwrap().is_none(), "it ends with the debugger");
    }
    kill_tree(&mut program);
    let said = program.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&said.stderr);
    assert!(!said.contains("Traceback"), "{said}");
}

#[test]
fn joins_a_program_whose_main_thread_waits() {
    let code = "import threading, time


def work():
    n = 0
    while n < 3000:
        n += 1
        time.sleep(0.02)


threading.Thread(target=work, daemon=True).start()
threading.Event().wait()
";
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("waits");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.py"), code).unwrap();
    // From 3.14 Python joins in another way.
    let pythons: &[&str] = if cfg!(windows) { &[PYTHON] } else { &["python3", "python3.14"] };
    for python in pythons {
        let Ok(mut program) = Command::new(python).arg("a.py").current_dir(&root).spawn() else { continue };
        std::thread::sleep(Duration::from_millis(500));
        let mut d = Debugger::attach(root.clone(), program.id(), &[("a.py", 8, json!({}))]);
        assert_eq!(d.stop().1, "breakpoint work:8", "{python}");
        d.ask("disconnect", json!({"terminateDebuggee": false}));
        d.child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(program.try_wait().unwrap().is_none(), "it ends with the debugger");
        kill_tree(&mut program);
        let _ = program.wait();
    }
}

fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &child.id().to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    let _ = child.kill();
}
