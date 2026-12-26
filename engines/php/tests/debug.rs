//! Debugs real programs the way the core does. Needs PHP with Xdebug 3; without it, only CI fails.

mod runner;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::{Value, json};

fn has_xdebug() -> bool {
    let out = Command::new("php").env("XDEBUG_MODE", "off").args(["-r", "echo phpversion('xdebug');"]).output();
    let has = out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with('3'));
    assert!(has || std::env::var_os("CI").is_none(), "PHP with Xdebug 3 is missing");
    has
}

/// What a call of `nope()` gives: only Xdebug 3.3 and later tell why code fails.
fn no_nope() -> &'static str {
    let out = Command::new("php").env("XDEBUG_MODE", "off").args(["-r", "echo version_compare(phpversion('xdebug'), '3.3.0', '<') ? 'old' : '';"]).output().unwrap();
    if out.stdout == b"old" { "the code failed; Xdebug tells why from version 3.3 on" } else { "Call to undefined function nope()" }
}

struct Debugger {
    child: Child,
    to: ChildStdin,
    from: Receiver<Value>,
    root: PathBuf,
    seq: i64,
    /// What the program printed, and what breakpoints logged.
    output: String,
    logs: Vec<String>,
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
        let mut child = Command::new(env!("CARGO_BIN_EXE_semadex-php")).arg("debug").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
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
        let mut d = Self { child, to, from, root, seq: 0, output: String::new(), logs: Vec::new() };
        d.ask("initialize", json!({}));
        let env: serde_json::Map<String, Value> = std::env::vars().map(|(k, v)| (k, json!(v))).collect();
        d.ask("launch", json!({"command": command, "cwd": d.root, "env": env}));
        for (file, line, more) in breakpoints {
            d.set(file, *line, more);
        }
        d.ask("setExceptionBreakpoints", json!({"filters": ["uncaught"]}));
        d.ask("configurationDone", json!({}));
        d
    }

    fn set(&mut self, file: &str, line: u64, more: &Value) {
        let mut b = more.clone();
        b["line"] = json!(line);
        let path = self.root.join(file);
        self.ask("setBreakpoints", json!({"source": {"path": path}, "breakpoints": [b]}));
    }

    fn next(&mut self) -> Value {
        let m = self.from.recv_timeout(Duration::from_secs(20)).expect("the debugger says something");
        if m["event"] == "output" {
            let text = m["body"]["output"].as_str().unwrap();
            if m["body"]["category"] == "console" {
                self.logs.push(text.trim_end().to_owned());
            } else {
                self.output.push_str(text);
            }
        }
        m
    }

    fn try_ask(&mut self, command: &str, arguments: Value) -> Result<Value, String> {
        self.seq += 1;
        let text = json!({"type": "request", "seq": self.seq, "command": command, "arguments": arguments}).to_string();
        write!(self.to, "Content-Length: {}\r\n\r\n{text}", text.len()).unwrap();
        loop {
            let m = self.next();
            if m["type"] == "response" && m["request_seq"] == self.seq {
                return if m["success"] == true { Ok(m["body"].clone()) } else { Err(m["message"].as_str().unwrap().to_owned()) };
            }
        }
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

/// PHP 7.4 has no enums, and no `static` as a type.
fn cart() -> (String, &'static str) {
    let out = Command::new("php").env("XDEBUG_MODE", "off").args(["-r", "echo PHP_VERSION_ID;"]).output().unwrap();
    if String::from_utf8_lossy(&out.stdout).parse::<u32>().unwrap() >= 80100 {
        return (CART.into(), "$this = Cart { prices: [], kind: Kind::Food }");
    }
    let old = CART.replace("enum Kind: string { case Food = 'food'; }", "").replace("Kind $kind = Kind::Food", "string $kind = 'food'").replace(": static", ": self");
    (old, "$this = Cart { prices: [], kind: 'food' }")
}

const CART: &str = r#"<?php
enum Kind: string { case Food = 'food'; }
class Cart {
    private array $prices = [];
    public Kind $kind = Kind::Food;
    function add(int $price): static {
        // the next line has the code
        $this->prices[] = $price;
        return $this;
    }
    function total(): int {
        $sum = 0;
        foreach ($this->prices as $n => $p) {
            $sum += $p;
        }
        return $sum;
    }
}
$cart = (new Cart)->add(3)->add(4);
$x = 1; $y = 2;
echo $cart->total(), "\n";
"#;

#[test]
fn stops_steps_and_shows_values() {
    if !has_xdebug() {
        return;
    }
    let (code, this) = cart();
    let mut d = Debugger::new("steps", &[("cart.php", &code)], &["php", "cart.php"], &[("cart.php", 7, json!({}))]);
    let (t, at) = d.stop();
    assert_eq!(at, "breakpoint Cart->add:8");
    assert_eq!(d.locals(t), ["$price = 3", this]);
    assert_eq!(d.eval(t, 0, "$price * 2"), Ok("6".into()));
    assert_eq!(d.eval(t, 0, "$nope"), Err("there is no $nope here".into()));
    assert_eq!(d.eval(t, 0, "nope()"), Err(no_nope().into()));
    assert_eq!(d.go("continue", t), "breakpoint Cart->add:8");
    assert_eq!(d.go("stepOut", t), "step {main}:20");
    assert_eq!(d.go("next", t), "step {main}:21", "two statements on a line are one step");
    assert_eq!(d.go("stepIn", t), "step Cart->total:12");
    assert_eq!(d.eval(t, 1, "$cart->prices[1]"), Ok("4".into()), "in the calling function");
    assert_eq!(d.go("continue", t), "ended");
    assert_eq!(d.output, "7\n");
}

#[test]
fn conditions_and_logs() {
    if !has_xdebug() {
        return;
    }
    let log = json!({"condition": "$n > 0", "logMessage": "p = {$p}, {nope()}"});
    let mut d = Debugger::new("logs", &[("cart.php", &cart().0)], &["php", "cart.php"], &[("cart.php", 14, log)]);
    assert_eq!(d.stop().1, "ended");
    assert_eq!(d.logs, [format!("p = 4, ({})", no_nope())]);
}

#[test]
fn stops_only_where_nobody_catches() {
    if !has_xdebug() {
        return;
    }
    let code = r#"<?php
class Mine extends LogicException {}
function f(int $n) { return array_map(function ($x) { throw new Mine("no $x"); }, [$n]); }
try { f(1); } catch (TypeError | LogicException $e) { echo "caught\n"; }
try {
    f(2);
} catch (RuntimeException $e) {
}
"#;
    let mut d = Debugger::new("throws", &[("a.php", code)], &["php", "a.php"], &[]);
    let (t, at) = d.stop();
    assert!(at.starts_with("exception {closure") && at.ends_with(":3 Mine: no 2"), "{at}");
    // What PHP prints and where it stops come by different ways, in any order.
    while d.output.is_empty() {
        d.next();
    }
    assert_eq!(d.output, "caught\n");
    assert_eq!(d.go("continue", t), "ended");
}

#[test]
fn follows_the_php_processes_it_starts() {
    if !has_xdebug() {
        return;
    }
    let parent = "<?php\necho shell_exec('php \"a kid.php\" 5');\n";
    let mut d = Debugger::new("kids", &[("a.php", parent), ("a kid.php", "<?php\n$n = $argv[1];\necho $n + 1;\n")], &["php", "a.php"], &[("a kid.php", 3, json!({}))]);
    let (t, at) = d.stop();
    assert_eq!(at, "breakpoint {main}:3");
    assert_eq!(d.eval(t, 0, "$n"), Ok("'5'".into()));
    assert_eq!(d.go("continue", t), "ended");
    assert_eq!(d.output, "6");
}

#[test]
fn ends_the_program_with_the_debugger() {
    if !has_xdebug() {
        return;
    }
    let code = "<?php\nfile_put_contents('pid', getmypid());\n$go = 1;\nwhile (true) { usleep(1000); }\n";
    let mut d = Debugger::new("ends", &[("a.php", code)], &["php", "a.php"], &[("a.php", 3, json!({}))]);
    let (t, _) = d.stop();
    let pid = std::fs::read_to_string(d.root.join("pid")).unwrap();
    // Code that never returns does not hold it up.
    let frames = d.ask("stackTrace", json!({"threadId": t}));
    let text = json!({"type": "request", "seq": 98, "command": "evaluate", "arguments": {"expression": "(function () { while (true); })()", "frameId": frames["stackFrames"][0]["id"]}}).to_string();
    write!(d.to, "Content-Length: {}\r\n\r\n{text}", text.len()).unwrap();
    let text = json!({"type": "request", "seq": 99, "command": "disconnect"}).to_string();
    write!(d.to, "Content-Length: {}\r\n\r\n{text}", text.len()).unwrap();
    d.child.wait().unwrap();
    let running = || Command::new("kill").args(["-0", &pid]).stderr(Stdio::null()).status().unwrap().success();
    let gone = (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        !running() || std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z "))
    });
    assert!(gone, "PHP goes on without its debugger");
}

#[test]
fn stops_in_what_a_test_calls() {
    if !has_xdebug() {
        return;
    }
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("runner");
    let _ = std::fs::remove_dir_all(&root);
    let Some(tool) = runner::install(&root) else { return };
    let line = runner::CART.lines().position(|l| l.contains("[] = $price")).unwrap() as u64 + 1;
    let mut d = Debugger::start(root, &["php", tool], &[("src/Cart.php", line, json!({}))]);
    let (t, at) = d.stop();
    assert_eq!(at, format!("breakpoint App\\Cart->add:{line}"));
    assert_eq!(d.eval(t, 0, "$price"), Ok("3".into()));
    assert_eq!(d.go("continue", t), "ended");
}
