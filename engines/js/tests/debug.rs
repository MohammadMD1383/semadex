//! The debug adapter on real Node.js processes.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Adapter {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    seq: i64,
    events: Vec<Value>,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Adapter {
    fn on(files: &[(&str, &str)]) -> Adapter {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (name, text) in files {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_js-engine")).arg("debug").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let mut a = Adapter { child, stdin, stdout, seq: 0, events: Vec::new(), root, _dir: dir };
        a.ask("initialize", json!({}));
        a
    }

    fn read(&mut self) -> Value {
        let mut len = 0;
        loop {
            let mut l = String::new();
            assert!(self.stdout.read_line(&mut l).unwrap() > 0, "the adapter is gone; it said {:?}", self.events);
            if l.trim().is_empty() {
                break;
            }
            len = l.trim().rsplit(' ').next().unwrap().parse().unwrap();
        }
        let mut b = vec![0; len];
        self.stdout.read_exact(&mut b).unwrap();
        serde_json::from_slice(&b).unwrap()
    }

    fn answer(&mut self, command: &str, arguments: Value) -> Value {
        self.seq += 1;
        let body = json!({"seq": self.seq, "type": "request", "command": command, "arguments": arguments}).to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        loop {
            let m = self.read();
            if m["type"] == "response" {
                assert_eq!(m["request_seq"], self.seq);
                return m;
            }
            self.events.push(m);
        }
    }

    fn ask(&mut self, command: &str, arguments: Value) -> Value {
        let m = self.answer(command, arguments);
        assert_eq!(m["success"], true, "{command}: {m}");
        m["body"].clone()
    }

    fn run(&mut self, command: &[&str], file: &str, breakpoints: Value) {
        let (root, env) = (self.root.clone(), json!({"PATH": std::env::var("PATH").unwrap()}));
        self.ask("launch", json!({"command": command, "cwd": root, "env": env}));
        self.ask("setBreakpoints", json!({"source": {"path": root.join(file)}, "breakpoints": breakpoints}));
        self.ask("setExceptionBreakpoints", json!({"filters": ["uncaught"]}));
        self.ask("configurationDone", json!({}));
    }

    /// The next stop, or the end, and what was said before it.
    fn next(&mut self) -> (Value, Vec<String>) {
        let mut said = Vec::new();
        loop {
            let e = if self.events.is_empty() { self.read() } else { self.events.remove(0) };
            match e["event"].as_str().unwrap() {
                "stopped" | "exited" => return (e["body"].clone(), said),
                "output" => said.push(e["body"]["output"].as_str().unwrap().trim_end().to_owned()),
                _ => {}
            }
        }
    }

    /// Where a stopped thread is, and its local variables.
    fn place(&mut self, stop: &Value) -> (String, Value) {
        let stack = self.ask("stackTrace", json!({"threadId": stop["threadId"]}));
        let f = &stack["stackFrames"][0];
        let file = f["source"]["path"].as_str().unwrap().rsplit('/').next().unwrap();
        let place = format!("{} {file}:{}", f["name"].as_str().unwrap(), f["line"]);
        let scopes = self.ask("scopes", json!({"frameId": f["id"]}));
        assert_eq!(scopes["scopes"][0]["name"], "Locals");
        let all = self.ask("variables", json!({"variablesReference": scopes["scopes"][0]["variablesReference"]}));
        let list = all["variables"].as_array().unwrap().iter().map(|v| (v["name"].as_str().unwrap().to_owned(), v["value"].clone()));
        (place, Value::Object(list.collect()))
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        // It ends its program, and removes its files, by itself.
        let body = r#"{"seq":0,"type":"request","command":"disconnect"}"#;
        if write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).is_err() || std::thread::panicking() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

const SUM: &str = "function sum(list) {\n  let all = 0;\n  for (const n of list) {\n    all += n;\n  }\n  return all;\n}\nconsole.log(sum([1, 2, 3]));\nnull.x;\n";

#[test]
fn a_program_stops_shows_values_and_goes_on() {
    let mut a = Adapter::on(&[("a.js", SUM)]);
    a.run(&["node", "a.js"], "a.js", json!([{"line": 4, "condition": "n === 2"}, {"line": 6, "logMessage": "all is {all}, {list.map(n => ({ n }))[0]}"}]));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "breakpoint");
    assert_eq!(a.place(&stop), ("sum a.js:4".into(), json!({"n": "2", "list": "[ 1, 2, 3 ]", "all": "1"})));
    let frame = a.ask("stackTrace", json!({"threadId": 1}))["stackFrames"][0]["id"].clone();
    assert_eq!(a.ask("evaluate", json!({"expression": "all = 10, { all }", "frameId": frame}))["result"], "{ all: 10 }");
    assert_eq!(a.answer("evaluate", json!({"expression": "nope", "frameId": frame}))["message"], "ReferenceError: nope is not defined");
    a.ask("next", json!({"threadId": 1}));
    let (stop, _) = a.next();
    let (place, locals) = a.place(&stop);
    // Whether `n` still has a value at the head of the loop depends on the version of V8.
    assert_eq!((place.as_str(), &locals["all"]), ("sum a.js:3", &json!("12")));
    a.ask("stepOut", json!({"threadId": 1}));
    let (stop, said) = a.next();
    assert_eq!(said, ["all is 15, { n: 1 }"]);
    assert_eq!(a.place(&stop).0, "(anonymous) a.js:8");
    a.ask("continue", json!({"threadId": 1}));
    let (stop, said) = a.next();
    assert_eq!((stop["reason"].as_str(), said), (Some("exception"), vec!["15".to_owned()]));
    assert_eq!(stop["text"], "TypeError: Cannot read properties of null (reading 'x')");
    assert_eq!(a.place(&stop).0, "(anonymous) a.js:9");
    a.ask("continue", json!({"threadId": 1}));
    assert_eq!(a.next().0["exitCode"], 1);
}

/// `src/a.ts` compiled so that its line 2 is line 1.
const MAPPED: &str = "const f = n => { return n + 1; };\nconsole.log(f(1));\n//# sourceMappingURL=";
const SOURCE: &str = "type N = number;\nconst f = (n: N) => { return n + 1; };\n\nconsole.log(f(1));\n";

#[test]
fn breakpoints_in_the_source_stop_the_compiled_code() {
    // 1:0 is 2:0 of the source, 1:17 is 2:22, and 2:0 is 4:0.
    let map = r#"{"version":3,"sources":["../src/a.ts"],"mappings":"AACA,iBAAsB;AAEtB"}"#;
    for (name, separate) in [("dist/a.cjs", true), ("dist/a.mjs", true), ("dist/b.cjs", false), ("dist/b.mjs", false)] {
        let url = if separate { "a.map".to_owned() } else { format!("data:application/json,{}", map.replace('"', "%22")) };
        let mut a = Adapter::on(&[("src/a.ts", SOURCE), ("dist/a.map", map), (name, &format!("{MAPPED}{url}\n"))]);
        a.run(&["node", name], "src/a.ts", json!([{"line": 2}, {"line": 4}]));
        let (stop, _) = a.next();
        assert_eq!(stop["reason"], "breakpoint", "{name}");
        assert_eq!(a.place(&stop).0, "(anonymous) a.ts:2", "{name}");
        a.ask("continue", json!({"threadId": 1}));
        let (stop, _) = a.next();
        assert_eq!(a.place(&stop).0, "(anonymous) a.ts:4", "{name}");
    }
}

#[test]
fn programs_started_by_the_program_are_debugged_too() {
    let mut a = Adapter::on(&[("a.js", "require('child_process').execFileSync(process.execPath, ['b.js'], { stdio: 'inherit' });\n"), ("b.js", "const x = { a: [1] };\nconsole.log(x);\n")]);
    a.run(&["sh", "-c", "node a.js; exit 3"], "b.js", json!([{"line": 2}]));
    let (stop, _) = a.next();
    assert_eq!(stop["threadId"], 2);
    let (place, variables) = a.place(&stop);
    assert_eq!((place.as_str(), &variables["x"]), ("(anonymous) b.js:2", &json!("{ a: [ 1 ] }")));
    a.ask("continue", json!({"threadId": 2}));
    let (end, said) = a.next();
    assert_eq!((end["exitCode"].as_i64(), said), (Some(3), vec!["{ a: [ 1 ] }".to_owned()]));
}

#[test]
fn a_pause_waits_for_code_of_the_program() {
    let mut a = Adapter::on(&[("a.js", "let n = 0;\nconsole.log('up');\nsetInterval(function tick() {\n  n++;\n}, 20);\n")]);
    a.run(&["node", "a.js"], "a.js", json!([]));
    while !a.events.iter().any(|e| e["body"]["category"] == "stdout") {
        let e = a.read();
        a.events.push(e);
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    // Node's timer code runs first, and is not shown.
    a.ask("pause", json!({"threadId": 1}));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "pause");
    assert_eq!(a.place(&stop).0, "tick a.js:4");
}

#[test]
fn a_worker_thread_stops_on_its_own() {
    let main = "const { Worker } = require('node:worker_threads');\nconst flag = new Int32Array(new SharedArrayBuffer(4));\nconst w = new Worker('./w.js', { workerData: flag });\nAtomics.wait(flag, 0, 0);\nconsole.log('main', flag[0]);\n";
    let worker = "const { workerData: flag } = require('node:worker_threads');\nconst n = 7;\nflag[0] = n;\nAtomics.notify(flag, 0);\n";
    let mut a = Adapter::on(&[("m.js", main), ("w.js", worker)]);
    a.run(&["node", "m.js"], "w.js", json!([{"line": 3}]));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "breakpoint", "{stop}");
    let threads = a.ask("threads", json!({}));
    assert!(threads["threads"][1]["name"].as_str().unwrap().ends_with(", worker 1)"), "{threads}");
    assert_eq!(a.place(&stop).0, "(anonymous) w.js:3");
    a.ask("continue", json!({"threadId": stop["threadId"]}));
    let (end, said) = a.next();
    assert_eq!((end["exitCode"].clone(), said), (json!(0), vec!["main 7".to_owned()]));
}

#[test]
fn a_running_program_is_attached_to_and_let_go() {
    let code = "require('node:http').createServer(() => console.log('asked')).listen(0, '127.0.0.1');\nlet n = 0;\nfunction tick() {\n  n++;\n  Math.max(n);\n}\nsetInterval(tick, 20);\nconsole.log('up');\n";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("a.js"), code).unwrap();
    let mut c = Command::new("node").arg("a.js").current_dir(&root).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    BufReader::new(c.stdout.as_mut().unwrap()).read_line(&mut String::new()).unwrap();
    // Twice, because the first has to leave the process as it was.
    for _ in 0..2 {
        let mut a = Adapter::on(&[]);
        a.ask("attach", json!({"processId": c.id()}));
        a.ask("setBreakpoints", json!({"source": {"path": root.join("a.js")}, "breakpoints": [{"line": 5, "condition": "n > 3"}]}));
        a.ask("configurationDone", json!({}));
        let (stop, _) = a.next();
        assert_eq!((&stop["reason"], a.place(&stop).0), (&json!("breakpoint"), "tick a.js:5".to_owned()));
        a.ask("disconnect", json!({"terminateDebuggee": false}));
        assert!(a.child.wait().unwrap().success());
        assert!(c.try_wait().unwrap().is_none(), "the program ended");
    }
    c.kill().unwrap();
    let mut said = String::new();
    c.stdout.take().unwrap().read_to_string(&mut said).unwrap();
    assert_eq!(said, "", "its own server got a request");
    c.wait().unwrap();
    // A program that knows nothing of the signal would end from it.
    let mut a = Adapter::on(&[]);
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    a.ask("attach", json!({"processId": other.id()}));
    let r = a.answer("configurationDone", json!({}));
    assert!(r["message"].as_str().unwrap().contains("not Node.js"), "{r}");
    assert!(other.try_wait().unwrap().is_none());
    other.kill().unwrap();
    other.wait().unwrap();
}
