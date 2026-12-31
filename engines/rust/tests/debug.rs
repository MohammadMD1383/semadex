//! `rust-engine debug` as the core uses it, with the real GDB, LLDB and cargo.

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
        Adapter::with(lib, false)
    }

    fn with(lib: &str, lldb: bool) -> Adapter {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        #[cfg(windows)]
        let root = root.to_str().and_then(|s| s.strip_prefix(r"\\?\")).map(PathBuf::from).unwrap_or(root);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2024\"\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), lib).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"{:?}\", std::env::args().nth(1));\n    let colors = std::io::IsTerminal::is_terminal(&std::io::stdout());\n    eprintln!(\"colors: {colors}\");\n    std::process::exit(3);\n}\n",
        )
        .unwrap();
        let mut c = Command::new(env!("CARGO_BIN_EXE_rust-engine"));
        if cfg!(target_os = "macos") || cfg!(windows) {
            // There it finds LLDB by itself.
        } else if lldb && std::env::var_os("SEMADEX_LLDB").is_none() {
            let found =
                ["/usr/bin/lldb-dap", "/usr/bin/lldb-dap-18", "/usr/bin/lldb-dap-19", "/usr/bin/lldb-dap-20", "/usr/bin/lldb-dap-21"]
                    .into_iter()
                    .find(|p| std::path::Path::new(p).is_file());
            c.env("SEMADEX_LLDB", found.expect("the tests need lldb-dap: apt install lldb"));
        } else if !lldb {
            c.env_remove("SEMADEX_LLDB");
        }
        let mut child = c.arg("debug").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        not_forever(child.id());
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

    fn wait_initialized(&mut self, request: i64) {
        if let Some(i) = self.events.iter().position(|e| e["event"] == json!("initialized")) {
            self.events.remove(i);
            return;
        }
        loop {
            let m = self.read();
            if m["type"] == json!("response") && m["request_seq"] == json!(request) {
                assert_eq!(m["success"], json!(true), "request {request} failed before initialized: {m}");
                continue;
            }
            if m["event"] == json!("initialized") {
                return;
            }
            self.events.push(m);
        }
    }

    fn start(&mut self, command: &[&str], breakpoints: Value) {
        self.start_with(command, &[("src/lib.rs", breakpoints)]);
    }

    fn start_with(&mut self, command: &[&str], breakpoints: &[(&str, Value)]) {
        self.ask("initialize", json!({}));
        let mut env = serde_json::Map::new();
        for key in [
            "PATH",
            "HOME",
            "USERPROFILE",
            "SYSTEMROOT",
            "SYSTEMDRIVE",
            "WINDIR",
            "COMSPEC",
            "PATHEXT",
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
            "COMMONPROGRAMFILES",
            "LOCALAPPDATA",
            "APPDATA",
            "TEMP",
            "TMP",
            "CARGO_HOME",
            "RUSTUP_HOME",
        ] {
            if let Ok(v) = std::env::var(key) {
                env.insert(key.into(), json!(v));
            }
        }
        let launch = json!({"command": command, "cwd": self.root, "env": env});
        let launched = self.send("launch", launch);
        self.wait_initialized(launched);
        for (file, at) in breakpoints {
            self.ask("setBreakpoints", json!({"source": {"path": self.root.join(file)}, "breakpoints": at}));
        }
        self.ask("setExceptionBreakpoints", json!({"filters": ["panic"]}));
        self.ask("configurationDone", json!({}));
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

/// Ends a program that a test would wait for forever.
fn not_forever(pid: u32) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(240));
        eprintln!("process {pid} took too long");
        #[cfg(unix)]
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        #[cfg(windows)]
        let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).status();
    });
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.seq += 1;
        let b = json!({"seq": self.seq, "type": "request", "command": "disconnect", "arguments": {}}).to_string();
        let _ = write!(self.stdin, "Content-Length: {}\r\n\r\n{b}", b.len());
        let _ = self.stdin.flush();
        let _ = self.child.wait();
    }
}

#[test]
fn a_test_stops_where_asked_and_at_its_panic() {
    stops_and_panics(false);
}

#[test]
fn lldb_stops_there_too() {
    stops_and_panics(true);
}

fn stops_and_panics(lldb: bool) {
    let mut a = Adapter::with(LIB, lldb);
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
    let text = s["text"].as_str().unwrap().replace('\\', "/");
    assert!(text.starts_with("src/lib.rs:23:9: assertion `left == right` failed\n  left: 5\n right: 6"), "{s}");
    let (function, line, _) = a.place(&s["threadId"]);
    assert_eq!((function.as_str(), line), ("shop::tests::sums", 23));
}

#[test]
fn a_program_gets_its_arguments_and_gives_its_exit_code() {
    for lldb in [false, true] {
        let mut a = Adapter::with(LIB, lldb);
        a.start(&["cargo", "run", "--", "one two"], json!([]));
        assert_eq!(a.event("exited")["exitCode"], json!(3));
        let (out, err) = (a.output("stdout"), a.output("stderr"));
        assert!(out.contains("Some(\"one two\")"), "lldb: {lldb}, {out:?}");
        // GDB passes both on as one. On macOS/Windows it is LLDB.
        let both = if lldb || cfg!(target_os = "macos") || cfg!(windows) { &err } else { &out };
        assert!(both.contains("colors: false"), "lldb: {lldb}, {out:?} {err:?}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn programs_that_a_test_starts_are_followed() {
    let mut a = Adapter::new(LIB);
    let run = "\
use std::process::Command;
fn run(word: &str) -> Option<i32> {
    let mut code = Command::new(\"true\").status().unwrap().code();
    code = Command::new(env!(\"CARGO_BIN_EXE_shop\")).arg(word).status().unwrap().code();
    code
}
#[test]
fn one() {
    assert_eq!(run(\"one\"), Some(3));
}
#[test]
fn two() {
    assert_eq!(run(\"two\"), Some(3));
}
";
    std::fs::create_dir(a.root.join("tests")).unwrap();
    std::fs::write(a.root.join("tests/cli.rs"), run).unwrap();
    let both = [("tests/cli.rs", json!([{"line": 3}])), ("src/main.rs", json!([{"line": 2}]))];
    a.start_with(&["cargo", "test", "--test", "cli"], &both);
    for word in ["one", "two"] {
        let thread = a.event("stopped")["threadId"].clone();
        let (function, line, v) = a.place(&thread);
        assert_eq!((function.as_str(), line, &v["word"]), ("cli::run", 3, &json!(format!("{word:?}"))));
        // A step goes over a program without a breakpoint, though GDB stops at its start and end.
        a.ask("next", json!({"threadId": thread}));
        let s = a.event("stopped");
        assert_eq!((s["reason"].clone(), a.place(&s["threadId"]).1), (json!("step"), 4), "{s}");
        a.ask("continue", json!({"threadId": thread}));
        let s = a.event("stopped");
        let (function, line, _) = a.place(&s["threadId"]);
        assert_eq!((s["reason"].clone(), function.as_str(), line), (json!("breakpoint"), "shop::main", 2), "{s}");
        a.ask("next", json!({"threadId": s["threadId"]}));
        let s = a.event("stopped");
        assert_eq!(a.place(&s["threadId"]).1, 3);
        a.ask("continue", json!({"threadId": s["threadId"]}));
    }
    assert_eq!(a.event("exited")["exitCode"], json!(0));
    let out = a.output("stdout");
    assert!(out.contains("2 passed") && !out.contains("Reading symbols") && !out.contains("executing new"), "{out}");
}

#[test]
fn a_step_goes_into_closures_that_the_library_calls() {
    let lib = "\
pub fn sum(v: &[u32]) -> u32 {
    let by = 3;
    let all: u32 = v.iter().map(|x| {
        let y = x * by;
        y + 1
    }).sum();
    all
}
#[cfg(test)]
mod tests {
    #[test]
    fn sums() {
        assert_eq!(super::sum(&[1, 2]), 11);
    }
}
";
    for lldb in [false, true] {
        let mut a = Adapter::with(lib, lldb);
        a.start(&["cargo", "test", "sums"], json!([{"line": 2}]));
        let mut thread = a.event("stopped")["threadId"].clone();
        let mut lines = Vec::new();
        for _ in 0..12 {
            a.ask("stepIn", json!({"threadId": thread}));
            let s = a.event("stopped");
            assert_eq!(s["reason"], json!("step"), "{s}");
            thread = s["threadId"].clone();
            let (function, line, _) = a.place(&thread);
            lines.push((function.contains("closure"), line));
            if line > 6 {
                break;
            }
        }
        lines.dedup();
        let inside: Vec<u64> = lines.iter().filter(|l| l.0).map(|l| l.1).filter(|l| [4, 5].contains(l)).collect();
        assert_eq!(inside, [4, 5, 4, 5], "lldb: {lldb}, {lines:?}");
        // The compiler may have nothing for the line with `all`.
        assert!(lines.last().is_some_and(|l| !l.0 && l.1 > 6), "lldb: {lldb}, {lines:?}");
    }
}

const LOOP: &str = "\
pub fn tick(n: u32) -> u32 {
    let twice = n * 2;
    std::hint::black_box(twice)
}
#[cfg(target_os = \"linux\")]
pub fn allow() {
    // Where Linux lets only parents debug.
    unsafe extern \"C\" {
        fn prctl(option: i32, who: usize) -> i32;
    }
    unsafe { prctl(0x59616d61, usize::MAX) };
}
#[cfg(not(target_os = \"linux\"))]
pub fn allow() {}
";

#[test]
fn a_running_program_is_joined_and_let_go() {
    for (lldb, stopped) in [(false, true), (false, false), (true, true), (true, false)] {
        let mut a = Adapter::with(LOOP, lldb);
        let main = "fn main() {\n    shop::allow();\n    let mut n = 0;\n    while n < 3000 {\n        n += 1;\n        shop::tick(n);\n        \
            println!(\"{n}\");\n        std::thread::sleep(std::time::Duration::from_millis(10));\n    }\n}\n";
        std::fs::write(a.root.join("src/main.rs"), main).unwrap();
        assert!(Command::new("cargo").args(["build", "-q"]).current_dir(&a.root).status().unwrap().success());
        let shop = a.root.join(format!("target/debug/shop{}", std::env::consts::EXE_SUFFIX));
        let mut p = Command::new(shop).stdout(Stdio::piped()).spawn().unwrap();
        not_forever(p.id());
        let mut said = BufReader::new(p.stdout.take().unwrap()).lines().map(|l| l.unwrap().parse::<u32>().unwrap());
        assert_eq!(said.next(), Some(1));

        a.ask("initialize", json!({}));
        let attached = a.send("attach", json!({"pid": p.id(), "cwd": a.root}));
        a.wait_initialized(attached);
        let source = json!({"path": a.root.join("src/lib.rs")});
        a.ask("setBreakpoints", json!({"source": source, "breakpoints": [{"line": 3}]}));
        a.ask("setExceptionBreakpoints", json!({"filters": ["panic"]}));
        a.ask("configurationDone", json!({}));
        let s = a.event("stopped");
        assert_eq!(s["reason"], json!("breakpoint"), "{s}");
        let (function, line, v) = a.place(&s["threadId"]);
        assert_eq!((function.as_str(), line), ("shop::tick", 3));
        let n: u32 = v["n"].as_str().unwrap().parse().unwrap();
        assert_eq!(v["twice"], json!((n * 2).to_string()));
        a.ask("continue", json!({"threadId": s["threadId"]}));
        let again = a.event("stopped");
        assert_eq!(a.place(&again["threadId"]).2["n"], json!((n + 1).to_string()));

        if !stopped {
            a.ask("setBreakpoints", json!({"source": source, "breakpoints": []}));
            a.ask("continue", json!({"threadId": again["threadId"]}));
        }
        drop(a);
        assert!(said.any(|m| m > n + 20), "it runs on");
        assert!(p.try_wait().unwrap().is_none());
        p.kill().unwrap();
        p.wait().unwrap();
    }
}

const VALUES: &str = r#"
use std::cell::{Cell, RefCell};
use std::collections::*;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
#[derive(Clone)]
pub enum Kind { Plain, Named { tag: String }, Pair(u8, char) }
#[derive(Clone)]
pub struct Item { pub price: u32, pub kind: Kind, pub next: Option<Box<Item>> }
#[derive(Clone, Copy)]
pub enum Level { Low, High = 7 }
pub struct Wrap(pub i64);
pub trait Shape { fn area(&self) -> f64; fn times(&self, n: u8) -> f64 { self.area() * n as f64 } }
impl Shape for Wrap { fn area(&self) -> f64 { self.0 as f64 } }
pub fn look(items: &[Item], text: &str) -> usize {
    let (small, minus, large, half, letter, yes, unit) = (200u8, -3i8, 1u128 << 100, 1.5f32, 'é', true, ());
    let three = (1u8, 'x', "s");
    let nested = vec![vec![1u8, 2], vec![]];
    let quoted = String::from("a\"b\n");
    let (some, none, no_text, first) = (Some(3u32), None::<u32>, None::<String>, items.first());
    let bad: Result<u8, String> = Err("bad".into());
    let kinds = [Kind::Plain, Kind::Named { tag: "t".into() }, Kind::Pair(1, 'z')];
    let levels = [Level::Low, Level::High];
    let map = HashMap::from([("k".to_string(), 1u32)]);
    let set = HashSet::from([9u16]);
    let tree: BTreeMap<u32, String> = (0..30).map(|i| (i, i.to_string())).collect();
    let letters = BTreeSet::from(['a', 'b']);
    let mut ring: VecDeque<i32> = (0..4).collect();
    ring.pop_front();
    ring.extend([9, 10]);
    let count = Rc::new(Wrap(4));
    let shared = Arc::new(Mutex::new(vec![1u8]));
    let cell = (Cell::new(3u8), RefCell::new("r".to_string()));
    let counted: Rc<str> = "rc".into();
    let bytes: Rc<[u8]> = Rc::from([1u8, 2, 3]);
    let part = &three.2[..1];
    let shape: Box<dyn Shape> = Box::new(Wrap(8));
    let path = std::path::PathBuf::from("/tmp/x");
    let by = Three { a: 1, b: 1.5, c: 0 };
    std::hint::black_box(&by);
    std::hint::black_box((&small, &minus, &large, &half, &letter, &yes, &unit, &three, &nested, &quoted, &some, &none));
    std::hint::black_box((&no_text, &first, &bad, &kinds, &levels, &map, &set, &tree, &letters, &ring, &count, &shared));
    std::hint::black_box((&cell, &counted, &bytes, &part, &shape, &path));
    let (base, mut hits) = (small as u32, 0);
    let more = |n: u32| base + n;
    let title = move |i: &Item, end: char| format!("{}{}{end}", i.price, base);
    let mut hit = || { hits += 1; hits };
    let twice = |n: i64| n * 2;
    fn or_nine(n: Option<u32>, i: Option<&Item>, s: Option<&str>) -> u32 {
        n.unwrap_or(9) + i.map_or(0, |i| i.price * 10) + s.map_or(0, |s| s.len() as u32 * 100)
    }
    std::hint::black_box(or_nine(some, first, None));
    fn wide(a: Option<u16>, b: u8, c: u8, d: i128, e: u8) -> String { format!("{a:?} {b} {c} {d} {e} é") }
    let (big, word) = (-7i128 << 70, std::ffi::OsStr::new("wé"));
    std::hint::black_box((wide(None, 1, 2, big, 3), word));
    fn costs(i: &Item, more: u32) -> u32 { i.price + more }
    fn total(all: &[u8]) -> usize { all.iter().map(|n| usize::from(*n)).sum::<usize>() + all.len() }
    fn length(s: &str) -> usize { s.len() }
    let three_bytes = [1u8, 2, 3];
    std::hint::black_box((costs(&items[0], 1), total(&nested[0]), length(&quoted), total(&three_bytes)));
    let priced = BTreeMap::from([(1u8, items[0].clone())]);
    let (other, all_names) = (Mutex::new(5u8), std::sync::RwLock::new(vec!["n"]));
    let (held, names) = (other.lock().unwrap(), all_names.read().unwrap());
    std::hint::black_box((&priced, &held, &names));
    let gone = { let s = quoted.clone(); move || s };
    std::hint::black_box((more(1), title(&items[0], '.'), hit(), twice(2)));
    std::hint::black_box((&more, &title, &mut hit, &twice));
    let end = text.len(); // here
    gone();
    end
}
#[derive(Clone, Copy)]
pub struct Three { pub a: u32, pub b: f32, pub c: u32 }
impl Item {
    pub fn cost(&self, more: Option<u32>) -> Option<u32> { Some(self.price + more.unwrap_or(0)) }
    pub fn three(&self, by: Three) -> Three { Three { a: by.a + self.price, b: by.b * 2.0, c: 9 } }
    pub fn pair(&self) -> (u8, u32) { (1, self.price) }
    pub fn tag(&self) -> &str { "tag" }
    pub fn title(&self) -> String { format!("item {}", self.price) }
    pub fn half(&self) -> Option<f64> { Some(0.5) }
    pub fn into_kind(self) -> Kind { self.kind }
    pub fn fails(&self) -> u8 { panic!("never") }
}
pub trait Sum { fn sum_all(&self) -> u32; }
impl Sum for [Item] { fn sum_all(&self) -> u32 { self.iter().map(|i| i.price).sum() } }
impl Sum for str { fn sum_all(&self) -> u32 { self.bytes().map(u32::from).sum() } }
#[test]
fn all_is_compiled() {
    let i = Item { price: 2, kind: Kind::Plain, next: None };
    let _ = (i.cost(None), i.three(Three { a: 1, b: 1.5, c: 1 }).c, i.pair(), i.tag(), i.title(), i.half(), [i.clone()].sum_all());
    let _ = ("a".sum_all(), Wrap(1).times(2), i.price == 7 && i.fails() == 1);
    i.into_kind();
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn looks() {
        let last = Item { price: 1, kind: Kind::Pair(4, 'q'), next: None };
        let items = [Item { price: 2, kind: Kind::Plain, next: Some(Box::new(last)) }];
        assert_eq!(look(&items, "text"), 4);
    }
}
"#;

#[test]
fn lldb_shows_values_as_rust_writes_them() {
    values_look_like_rust(true);
}

#[test]
#[cfg(target_os = "linux")]
fn gdb_shows_values_as_rust_writes_them() {
    values_look_like_rust(false);
}

fn values_look_like_rust(lldb: bool) {
    let mut a = Adapter::with(VALUES, lldb);
    // Many projects save time so, and then there would be no variables.
    let manifest = a.root.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(manifest, text + "[profile.dev]\ndebug = \"line-tables-only\"\n").unwrap();
    let line = VALUES.lines().position(|l| l.contains("// here")).unwrap() + 1;
    a.start(&["cargo", "test", "looks"], json!([{"line": line}]));
    let s = a.event("stopped");
    let thread = &s["threadId"];
    let (_, _, v) = a.place(thread);
    for (name, value) in [
        ("items", "&[Item { price: 2, kind: Plain, next: Some(&Item { price: 1, kind: Pair {…}, next: None }) }]"),
        ("text", "\"text\""),
        ("small", "200"),
        ("minus", "-3"),
        ("large", "1267650600228229401496703205376"),
        ("half", "1.5"),
        ("letter", "'é'"),
        ("yes", "true"),
        ("unit", "()"),
        ("three", "(1, 'x', \"s\")"),
        ("nested", "[[1, 2], []]"),
        ("quoted", "\"a\\\"b\\n\""),
        ("some", "Some(3)"),
        ("none", "None"),
        ("no_text", "None"),
        ("bad", "Err(\"bad\")"),
        ("kinds", "[Plain, Named { tag: \"t\" }, Pair(1, 'z')]"),
        ("levels", "[Low, High]"),
        ("map", "{\"k\": 1}"),
        ("set", "{9}"),
        ("letters", "{'a', 'b'}"),
        ("ring", "[1, 2, 3, 9, 10]"),
        ("count", "Rc(Wrap(4))"),
        ("shared", "Arc(Mutex([1]))"),
        ("cell", "(Cell(3), RefCell(\"r\"))"),
        ("counted", "Rc(\"rc\")"),
        ("bytes", "Rc([1, 2, 3])"),
        ("part", "\"s\""),
        ("shape", "Box(Wrap(8))"),
        ("path", "\"/tmp/x\""),
    ] {
        assert_eq!(v[name], json!(value), "{name}");
    }
    let tree = v["tree"].as_str().unwrap();
    assert!(tree.starts_with("{0: \"0\", 1: \"1\", ") && tree.ends_with("19: \"19\", … 10 more}"), "{tree}");
    for (code, value) in [
        ("items[0].next.unwrap().price", "1"),
        ("items[0].price * 2 + 1", "5"),
        ("kinds[1].tag == \"t\"", "true"),
        ("nested[0].len() == 2 && small > 100", "true"),
        ("no_text.is_none()", "true"),
        ("shared.lock().unwrap()[0]", "1"),
        ("cell.1", "RefCell(\"r\")"),
        ("*first.unwrap()", "Item { price: 2, kind: Plain, next: Some(&Item { price: 1, kind: Pair(4, 'q'), next: None }) }"),
        ("shape.0", "8"),
    ] {
        assert_eq!(a.eval(thread, code), value, "{code}");
    }
    for (code, value) in [
        ("items[0].cost(some)", "Some(5)"),
        ("items[0].cost(none).unwrap() + 1", "3"),
        ("items[0].three(by).c + items[0].three(by).a", "12"),
        ("items[0].pair().1", "2"),
        ("items[0].tag().len()", "3"),
        ("items[0].title() == \"item 2\"", "true"),
        ("items[0].half()", "Some(0.5)"),
        ("shape.area()", "8.0"),
        ("shape.times(2) == 16.0", "true"),
        ("count.area() > 4.5", "false"),
        ("items.sum_all()", "2"),
        ("quoted.sum_all()", "239"),
    ] {
        assert_eq!(a.eval(thread, code), value, "{code}");
    }
    // What no debugger knows, and what is not in the program because nothing calls it.
    for (code, value) in [
        ("items.iter().map(|i| i.pair().1 + 1).collect::<Vec<_>>()", "[3]"),
        ("items.iter().filter(|i| matches!(i.kind, Kind::Plain) && i.price > 1).count()", "1"),
        ("kinds.iter().any(|k| matches!(k, Kind::Named { tag } if tag == \"t\"))", "true"),
        ("kinds[2] == Kind::Pair(1, 'z')", "true"),
        ("levels[1] == Level::Low", "false"),
        ("match &kinds[2] { Kind::Pair(n, 'a'..='z') => *n as u32 + 1, _ => 0 }", "2"),
        ("if let Some(n) = some { n * 2 } else { 0 }", "6"),
        ("some.map(|n| n + 1).unwrap_or_default()", "4"),
        ("some == Some(3) && none.is_none()", "true"),
        ("map[\"k\"] + map.get(\"x\").copied().unwrap_or(5)", "6"),
        ("set.contains(&9)", "true"),
        ("tree.values().filter(|s| s.len() == 2).count()", "20"),
        ("tree.iter().map(|(n, _)| n).sum::<u32>()", "435"),
        ("ring.iter().rev().take(2).collect::<Vec<_>>()", "[10, 9]"),
        ("quoted.chars().filter(|c| c.is_alphabetic()).collect::<String>()", "\"ab\""),
        ("shared.lock().unwrap().len()", "1"),
        ("nested.iter().flatten().map(|n| *n as i32 - 3).min()", "Some(-2)"),
        ("letter.is_uppercase() || !yes", "false"),
        ("minus as u8", "253"),
        ("small + 100", "`200 + 100` is 300, which is outside of `u8`: the program would panic or wrap around"),
        ("format!(\"{}: {:?}\", small, three.1)", "\"200: 'x'\""),
        ("path.extension().is_none()", "true"),
        ("items[0].next.as_ref().unwrap().next.unwrap()", "this is `None`, so `unwrap` would panic"),
        ("items[small as usize].price", "index 200 is outside: there is 1 entry"),
        ("items[1]", "index 1 is outside: there is 1 entry"),
        ("(some, half * 2.0)", "(Some(3), 3.0)"),
        ("more(5) + 1", "206"),
        ("title(&items[0], '!')", "\"2200!\""),
        ("hit()", "2"),
        ("wide(None, 5, 6, big, 7)", "\"None 5 6 -8264141345021879123968 7 é\""),
        ("word.len() + 1", "4"),
        ("word", "\"wé\""),
        ("or_nine(None, None, None)", "9"),
        ("or_nine(Some(4), Some(&items[0]), Some(\"abc\"))", "324"),
        ("or_nine(some, first, Some(&quoted))", "423"),
        ("or_nine(Some(text), None, None)", "it takes a `core::option::Option<u32>`, not one of `&str`"),
        ("priced[&1].title()", "\"item 2\""),
        ("priced.values().map(|i| i.pair().1).sum::<u32>()", "2"),
        ("*held + 1", "6"),
        ("names[0].len() + names.len()", "2"),
        ("costs(&items[0], 5)", "7"),
        ("items.iter().map(|i| costs(i, 1)).sum::<u32>()", "3"),
        ("total(&nested[0]) + length(&quoted)", "9"),
        ("total(&three_bytes)", "9"),
        ("length(&text[1..])", "3"),
        ("length(&*quoted)", "4"),
        ("costs(&text, 5)", "argument 1 is a `&&str`, and it takes a `&shop::Item`"),
        ("[1, 2].into_iter().map(twice).sum::<i64>()", "6"),
        ("more(\"x\")", "argument 1 is a `&str`, and it takes a `u32`"),
        ("gone()", "the closure `gone` owns `s` and may use it up, so it is not called"),
        ("Rc::strong_count(&count)", "1"),
        ("Arc::weak_count(&shared) + Arc::strong_count(&shared)", "1"),
    ] {
        let f = a.ask("stackTrace", json!({"threadId": thread}))["stackFrames"][0]["id"].clone();
        let seq = a.send("evaluate", json!({"expression": code, "frameId": f}));
        let m = a.answer(seq);
        assert_eq!(m["body"]["result"].as_str().or(m["message"].as_str()), Some(value), "{code}");
    }
    for (code, why) in [
        ("items[0].into_kind()", "would use it up"),
        ("items[0].fails()", "panicked"),
        ("items[0].nothing()", "has no method `nothing`"),
        ("shape.times()", "it takes 1 argument, and 0 are given"),
    ] {
        let f = a.ask("stackTrace", json!({"threadId": thread}))["stackFrames"][0]["id"].clone();
        let seq = a.send("evaluate", json!({"expression": code, "frameId": f}));
        let said = a.answer(seq)["message"].as_str().unwrap_or("").to_owned();
        assert!(said.contains(why), "{code}: {said}");
    }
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
