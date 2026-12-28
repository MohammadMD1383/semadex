//! The debug adapter on real Node.js processes.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Adapter {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    seq: i64,
    events: Vec<Value>,
    root: PathBuf,
    _over: std::sync::mpsc::Sender<()>,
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
        // A stop that never comes is a failure, not a test without an end.
        let (over, wait) = std::sync::mpsc::channel::<()>();
        let id = child.id().to_string();
        std::thread::spawn(move || {
            if wait.recv_timeout(std::time::Duration::from_secs(90)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                eprintln!("the test takes longer than 90 seconds");
                let _ = Command::new("kill").arg(id).status();
            }
        });
        let mut a = Adapter { child, stdin, stdout, _over: over, seq: 0, events: Vec::new(), root, _dir: dir };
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

#[test]
fn uncaught_exceptions_in_es_modules_stop_and_caught_ones_do_not() {
    // Exact repro from issue #306: breakpoint then uncaught exception in an ES module.
    let esm = "function main() {\n  const d = new Map()\n  console.log(d.get('z').length)\n}\nmain()\n";
    let mut a = Adapter::on(&[("p.mjs", esm)]);
    a.run(&["node", "p.mjs"], "p.mjs", json!([{"line": 3}]));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "breakpoint");
    assert_eq!(a.place(&stop).0, "main p.mjs:3");
    a.ask("continue", json!({"threadId": stop["threadId"]}));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "exception");
    assert!(stop["text"].as_str().unwrap_or("").contains("TypeError"), "{stop}");
    let (place, locals) = a.place(&stop);
    assert_eq!(place, "main p.mjs:3");
    assert_eq!(locals["d"], "Map(0) {}");
    a.ask("continue", json!({"threadId": stop["threadId"]}));
    assert_eq!(a.next().0["exitCode"], 1);

    // TypeScript run as an ES module via package.json `"type": "module"`.
    let ts = "function main(): void {\n  const d = new Map<string, string>()\n  console.log(d.get('z')!.length)\n}\nmain()\n";
    let mut a = Adapter::on(&[("package.json", r#"{"type": "module"}"#), ("p.ts", ts)]);
    a.run(&["node", "p.ts"], "p.ts", json!([]));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "exception");
    assert_eq!(a.place(&stop).0, "main p.ts:3");

    // Top-level await followed by an uncaught throw stops too.
    let top_await = "await Promise.resolve()\nthrow new Error('after await')\n";
    let mut a = Adapter::on(&[("t.mjs", top_await)]);
    a.run(&["node", "t.mjs"], "t.mjs", json!([]));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "exception");
    assert_eq!(stop["text"], "Error: after await");
    assert_eq!(a.place(&stop).0, "(anonymous) t.mjs:2");

    // A caught exception in an ES module (try/catch, dynamic import catch, .catch()) must NOT stop.
    let caught = "function inner() { throw new Error('inner') }\nfunction main() {\n  try { inner() } catch {}\n}\nmain()\nasync function f() { throw new Error('async') }\nf().catch(() => {})\nasync function g() { await Promise.resolve(); throw new Error('later') }\nawait g().catch(() => {})\ntry { await import('./boom.mjs') } catch {}\nconsole.log('ok')\n";
    let mut a = Adapter::on(&[("c.mjs", caught), ("boom.mjs", "throw new Error('boom')\n")]);
    a.run(&["node", "c.mjs"], "c.mjs", json!([]));
    let (end, said) = a.next();
    assert_eq!((end["exitCode"].clone(), said), (json!(0), vec!["ok".to_owned()]));

    // A try/finally without catch is still uncaught.
    let finally_only = "function main() {\n  try {\n    throw new Error('unhandled')\n  } finally {}\n}\nmain()\n";
    let mut a = Adapter::on(&[("f.mjs", finally_only)]);
    a.run(&["node", "f.mjs"], "f.mjs", json!([]));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "exception");
    assert_eq!(a.place(&stop).0, "main f.mjs:3");

    // A rethrow inside catch stops at the rethrow line, not the inner throw.
    let rethrow = "function main() {\n  try {\n    throw new Error('first')\n  } catch (e) {\n    throw e\n  }\n}\nmain()\n";
    let mut a = Adapter::on(&[("r.mjs", rethrow)]);
    a.run(&["node", "r.mjs"], "r.mjs", json!([]));
    let (stop, _) = a.next();
    assert_eq!(stop["reason"], "exception");
    assert_eq!(a.place(&stop).0, "main r.mjs:5");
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
fn a_test_of_node_is_debugged() {
    let test = "const test = require('node:test');\ntest('a', () => {\n  const x = 1;\n  console.log(x);\n});\n";
    let mut a = Adapter::on(&[("package.json", r#"{"scripts": {"test": "node --test"}}"#), ("a.test.js", test)]);
    a.run(&["npm", "test"], "a.test.js", json!([{"line": 4}]));
    let (stop, _) = a.next();
    let (place, variables) = a.place(&stop);
    assert!(place.ends_with(" a.test.js:4") && variables["x"] == "1", "{place} {variables:?}");
    a.ask("continue", json!({"threadId": stop["threadId"]}));
    let (end, _) = a.next();
    assert_eq!(end["exitCode"], 0);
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

/// Ends with the test, also when that fails.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Node opens its inspector on one port only.
static ATTACHING: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn a_running_program_is_attached_to_and_let_go() {
    let _one = ATTACHING.lock().unwrap_or_else(|e| e.into_inner());
    let code = "require('node:http').createServer(() => console.log('asked')).listen(0, '127.0.0.1');\nlet n = 0;\nfunction tick() {\n  n++;\n  Math.max(n);\n}\nsetInterval(tick, 20);\nconsole.log('up');\n";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("a.js"), code).unwrap();
    let mut running = Running(Command::new("node").arg("a.js").current_dir(&root).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap());
    let c = &mut running.0;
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

#[test]
fn bun_attach_needs_a_listening_node_inspector() {
    if !has("bun") {
        return;
    }
    let _one = ATTACHING.lock().unwrap_or_else(|e| e.into_inner());
    for inspect in [true, false] {
        let mut a = Adapter::on(&[
            ("inspect.ts", "require('node:inspector').open(9229)"),
            ("server.ts", "setInterval(() => {}, 1000); console.log('up')"),
        ]);
        let mut bun = Command::new("bun");
        if inspect {
            bun.args(["--preload", "./inspect.ts"]);
        }
        let mut running = Running(bun.arg("server.ts").current_dir(&a.root).stdout(Stdio::piped()).spawn().unwrap());
        let c = &mut running.0;
        let mut line = String::new();
        BufReader::new(c.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "up");
        a.ask("attach", json!({"processId": c.id()}));
        if inspect {
            a.ask("configurationDone", json!({}));
            assert_eq!(a.ask("evaluate", json!({"expression": "process.pid"}))["result"], c.id().to_string());
            a.ask("disconnect", json!({"terminateDebuggee": false}));
            assert!(a.child.wait().unwrap().success());
        } else {
            let r = a.answer("configurationDone", json!({}));
            assert_eq!(r["success"], false, "{r}");
            let message = r["message"].as_str().unwrap();
            assert!(message.contains("signal") && message.contains("node:inspector") && message.contains("9229"), "{message}");
            assert!(message.contains("debug attach") && message.contains("debug start -- bun"), "{message}");
        }
        assert!(c.try_wait().unwrap().is_none(), "the program ended");
    }
}

#[test]
fn a_condition_that_fails_is_told() {
    let problems = |code: &str, breakpoints: Value| -> (Value, Vec<String>) {
        let mut a = Adapter::on(&[("a.js", code)]);
        a.run(&["node", "a.js"], "a.js", breakpoints);
        let mut msgs = Vec::new();
        loop {
            let e = if a.events.is_empty() { a.read() } else { a.events.remove(0) };
            match e["event"].as_str().unwrap() {
                "breakpoint" => {
                    if let Some(m) = e["body"]["breakpoint"]["message"].as_str() {
                        msgs.push(m.to_owned());
                    }
                }
                "stopped" | "exited" => return (e["body"].clone(), msgs),
                _ => {}
            }
        }
    };

    // Outer variable not captured by closure (fails twice with same error -> reported once).
    let code = "const other = 1;\nfunction f(n) {\n  return n + 1;\n}\nf(1);\nf(2);\nlet end = 3;\nend++;\n";
    let (stop, msgs) = problems(code, json!([{"line": 3, "condition": "other == 1"}, {"line": 8}]));
    assert_eq!(stop["reason"], "breakpoint");
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].contains("counts as not fulfilled: ReferenceError: other is not defined"), "{msgs:?}");
    assert!(msgs[0].contains("outer variables"), "{msgs:?}");

    // Typo in condition on a program that runs to completion (issue #308).
    let (end, msgs) = problems("function f(n) {\n  return n + 1;\n}\nf(1);\nf(2);\n", json!([{"line": 2, "condition": "nope > 1"}]));
    assert_eq!(end["exitCode"], 0);
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].contains("ReferenceError: nope is not defined"), "{msgs:?}");

    // Syntax error in condition.
    let (end, msgs) = problems("function f(n) {\n  return n + 1;\n}\nf(1);\n", json!([{"line": 2, "condition": "n >"}]));
    assert_eq!(end["exitCode"], 0);
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].contains("counts as not fulfilled: SyntaxError"), "{msgs:?}");

    // Condition that fails only sometimes (null item then valid item -> reports problem AND stops).
    let items = "for (const it of [null, { price: 5 }]) {\n  const x = it;\n}\n";
    let (stop, msgs) = problems(items, json!([{"line": 2, "condition": "it.price > 1"}]));
    assert_eq!(stop["reason"], "breakpoint");
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].contains("counts as not fulfilled: TypeError"), "{msgs:?}");

    // Different errors on successive runs report the last failed try.
    let changing = "for (const it of [null, undefined]) {\n  const x = it;\n}\n";
    let (end, msgs) = problems(changing, json!([{"line": 2, "condition": "it.price > 1"}]));
    assert_eq!(end["exitCode"], 0);
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    assert!(msgs[0].contains("null") && msgs[1].contains("undefined"), "{msgs:?}");
}

#[test]
fn workers_that_run_already_are_attached_to() {
    let _one = ATTACHING.lock().unwrap_or_else(|e| e.into_inner());
    let code = "const { Worker, isMainThread, workerData } = require('node:worker_threads');\nif (isMainThread) {\n  new Worker(__filename, { workerData: 'old' });\n  setTimeout(() => new Worker(__filename, { workerData: 'new' }), 1500);\n  setInterval(() => {}, 1000);\n  console.log('up');\n} else {\n  let n = 0;\n  setInterval(function tick() {\n    n++;\n    Math.max(n, workerData.length);\n  }, 20);\n}\n";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("a.js"), code).unwrap();
    let mut running = Running(Command::new("node").arg("a.js").current_dir(&root).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap());
    let c = &mut running.0;
    BufReader::new(c.stdout.as_mut().unwrap()).read_line(&mut String::new()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut a = Adapter::on(&[]);
    a.ask("attach", json!({"processId": c.id()}));
    a.ask("setBreakpoints", json!({"source": {"path": root.join("a.js")}, "breakpoints": [{"line": 11, "condition": "n == 1 || workerData == 'old'"}]}));
    a.ask("configurationDone", json!({}));
    let (stop, _) = a.next();
    assert_eq!(a.place(&stop).0, "tick a.js:11");
    a.ask("setBreakpoints", json!({"source": {"path": root.join("a.js")}, "breakpoints": [{"line": 11, "condition": "workerData == 'new'"}]}));
    a.ask("continue", json!({"threadId": stop["threadId"]}));
    let (stop, _) = a.next();
    assert_eq!(a.place(&stop).0, "tick a.js:11", "one that starts later stops too");
    a.ask("disconnect", json!({"terminateDebuggee": false}));
    assert!(a.child.wait().unwrap().success());
    assert!(c.try_wait().unwrap().is_none(), "the program ended");
}

/// Whether a program can be tried here. CI has them all.
fn has(program: &str) -> bool {
    let there = Command::new(program).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    assert!(there || std::env::var_os("CI").is_none(), "no {program}");
    there
}

const CART: &str = "export interface Item {\n  price: number;\n}\nexport function total(items: Item[]): number {\n  let sum = 0;\n  for (const i of items) {\n    sum += i.price;\n  }\n  return sum;\n}\n";
const SHOP: &str = "import { total } from './cart.ts';\nconst items = [{ price: 2 }, { price: 3 }];\nconsole.log('total', total(items));\n";

fn shop(command: &[&str]) {
    let mut a = Adapter::on(&[("cart.ts", CART), ("shop.ts", SHOP)]);
    a.run(command, "cart.ts", json!([{"line": 7, "logMessage": "{i.price}"}, {"line": 9, "condition": "sum > 4"}]));
    let (stop, said) = a.next();
    assert_eq!(said, ["2", "3"]);
    assert_eq!(a.place(&stop), ("total cart.ts:9".into(), json!({"sum": "5", "items": "[ { price: 2 }, { price: 3 } ]"})));
    a.ask("stepOut", json!({"threadId": stop["threadId"]}));
    let (stop, _) = a.next();
    assert!(a.place(&stop).0.ends_with("shop.ts:3"));
    a.ask("continue", json!({"threadId": stop["threadId"]}));
    let (end, said) = a.next();
    assert_eq!((end["exitCode"].clone(), said), (json!(0), vec!["total 5".to_owned()]));
}

#[test]
fn deno_is_debugged() {
    if has("deno") {
        shop(&["deno", "run", "shop.ts"]);
    }
}

#[test]
fn bun_is_debugged() {
    if has("bun") {
        shop(&["bun", "shop.ts"]);
    }
}

#[test]
fn a_page_is_debugged() {
    // An application there, which is not in PATH.
    let mac = cfg!(target_os = "macos");
    if !mac && !Path::new("/opt/pw-browsers/chromium").exists() && !has("google-chrome") {
        return;
    }
    let page = "<button id=b>More</button>\n<script src=built/app.js></script>\n<script>\n  add(2);\n</script>\n";
    // As a compiler would make it, one line further down.
    let built = "'use strict';\nlet count = 0;\nfunction add(n) {\n  count += n;\n  console.log('now', { count });\n}\ndocument.querySelector('#b').onclick = () => add(1);\n//# sourceMappingURL=app.js.map\n";
    let source = "let count: number = 0;\nfunction add(n: number) {\n  count += n;\n  console.log('now', { count });\n}\ndocument.querySelector('#b').onclick = () => add(1);\n";
    let map = json!({"version": 3, "sources": ["../app.ts"], "sourcesContent": [source], "names": [], "mappings": ";AAAA;AACA;EACE;EACA;AACF;AACA"});
    let mut a = Adapter::on(&[("index.html", page), ("built/app.js", built), ("built/app.js.map", &map.to_string()), ("app.ts", source)]);
    let browser = if Path::new("/opt/pw-browsers/chromium").exists() { "/opt/pw-browsers/chromium" } else if mac { "browser" } else { "google-chrome" };
    a.run(&[browser, "index.html"], "app.ts", json!([{"line": 3}]));
    let (stop, _) = a.next();
    assert_eq!(a.place(&stop), ("add app.ts:3".into(), json!({"n": "2"})));
    let stack = a.ask("stackTrace", json!({"threadId": stop["threadId"]}));
    assert!(stack["stackFrames"][1]["source"]["path"].as_str().unwrap().ends_with("/index.html"), "{stack}");
    assert_eq!(stack["stackFrames"][1]["line"], 4);
    a.ask("continue", json!({"threadId": stop["threadId"]}));
    let mut said = Vec::new();
    loop {
        let e = if a.events.is_empty() { a.read() } else { a.events.remove(0) };
        match e["event"].as_str().unwrap() {
            "output" => said.push(e["body"]["output"].as_str().unwrap().trim_end().to_owned()),
            "semadex/waiting" => break,
            _ => {}
        }
    }
    assert_eq!(said, ["now { count: 2 }"]);
    assert_eq!(a.ask("evaluate", json!({"expression": "document.querySelector('#b')"}))["result"], "<button id=\"b\">More</button>");
    // A click stops in its handler, and the question does not hang.
    a.ask("evaluate", json!({"expression": "document.querySelector('#b').click()"}));
    let (stop, _) = a.next();
    assert_eq!(a.place(&stop), ("add app.ts:3".into(), json!({"n": "1"})));
}
