//! The real engine over LSP, on small projects.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Engine {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    root: PathBuf,
    next: i64,
    messages: Vec<Value>,
    _dir: tempfile::TempDir,
}

impl Engine {
    fn on(files: &[(&str, &str)]) -> Engine {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (name, text) in files {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_js-engine"))
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let mut e = Engine { child, stdin, stdout, root, next: 1, messages: Vec::new(), _dir: dir };
        let uri = format!("file://{}", e.root.display());
        let r = e.ask("initialize", json!({"processId": null, "rootUri": uri, "workspaceFolders": [{"uri": uri, "name": "x"}],
            "capabilities": {"workspace": {"workspaceEdit": {"documentChanges": true}},
                "textDocument": {"documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}}}));
        assert_eq!(r["capabilities"]["typeHierarchyProvider"], true);
        e.send(json!({"method": "initialized", "params": {}}));
        e
    }

    fn send(&mut self, mut m: Value) {
        m["jsonrpc"] = json!("2.0");
        let b = m.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{b}", b.len()).unwrap();
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(json!({"id": id, "method": method, "params": params}));
        loop {
            let mut len = 0;
            loop {
                let mut l = String::new();
                assert!(self.stdout.read_line(&mut l).unwrap() > 0, "the engine ended");
                if l == "\r\n" {
                    break;
                }
                if let Some(n) = l.strip_prefix("Content-Length: ") {
                    len = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            self.stdout.read_exact(&mut body).unwrap();
            let mut m: Value = serde_json::from_slice(&body).unwrap();
            if m.get("method").is_some() {
                if let Some(id) = m.get("id") {
                    self.send(json!({"id": id, "result": null}));
                }
                self.messages.push(m);
            } else if m["id"] == id {
                assert!(m.get("error").is_none(), "{method}: {}", m["error"]);
                return m["result"].take();
            }
        }
    }

    fn uri(&self, file: &str) -> String {
        format!("file://{}", self.root.join(file).display())
    }

    fn open(&mut self, file: &str) {
        let text = std::fs::read_to_string(self.root.join(file)).unwrap();
        let uri = self.uri(file);
        let language = if file.ends_with(".js") { "javascript" } else { "typescript" };
        self.send(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": uri, "languageId": language, "version": 1, "text": text}}}));
    }

    /// Opens the file, as the core does, and asks at the first mention of `name`.
    fn at(&mut self, method: &str, file: &str, name: &str, extra: Value) -> Value {
        self.open(file);
        let text = std::fs::read_to_string(self.root.join(file)).unwrap();
        let (line, l) = text.lines().enumerate().find(|(_, l)| l.contains(name)).unwrap();
        let mut p = json!({"textDocument": {"uri": self.uri(file)}, "position": {"line": line, "character": l.find(name).unwrap()}});
        p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.ask(method, p)
    }

    /// `file:line` of locations or hierarchy items.
    fn places(&self, v: &Value) -> Vec<String> {
        let root = self.uri("");
        let mut out: Vec<String> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                let r = l.get("selectionRange").unwrap_or(&l["range"]);
                format!("{}:{}", l["uri"].as_str().unwrap().trim_start_matches(&root), r["start"]["line"].as_u64().unwrap() + 1)
            })
            .collect();
        out.sort();
        out
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const CONFIG: &str = r#"{"compilerOptions": {"strict": true, "module": "nodenext", "types": []}, "include": ["src"]}"#;

/// Two packages where one uses the other, and a test that no config includes.
fn monorepo() -> Engine {
    Engine::on(&[
        ("core/tsconfig.json", CONFIG),
        ("core/src/index.ts", "export interface Shape { area(): number }\nexport abstract class Base implements Shape {\n  abstract area(): number\n  label() { return '' }\n}\n"),
        ("app/tsconfig.json", CONFIG),
        ("app/src/index.ts", "import { Base as B } from '../../core/src/index.js'\nexport class Circle extends B { area() { return 3 } }\nnew Circle().label()\n"),
        ("app/test/a.ts", "import { Circle } from '../src/index.js'\nlet untyped\nconst n: number = new Circle().label()\n"),
    ])
}

fn references(e: &mut Engine, file: &str, name: &str) -> Vec<String> {
    let r = e.at("textDocument/references", file, name, json!({"context": {"includeDeclaration": false}}));
    e.places(&r)
}

#[test]
fn symbols_are_found_before_any_file_is_open() {
    let mut e = monorepo();
    let r = e.ask("workspace/symbol", json!({"query": "circ"}));
    assert_eq!(r[0]["name"], "Circle");
}

#[test]
fn usages_come_from_every_project_and_from_files_outside_them() {
    let mut e = monorepo();
    assert_eq!(references(&mut e, "core/src/index.ts", "label"), ["app/src/index.ts:3", "app/test/a.ts:3"]);
}

#[test]
fn a_changed_file_is_seen_even_if_only_the_engine_has_it_open() {
    let mut e = monorepo();
    references(&mut e, "core/src/index.ts", "label");
    std::fs::write(e.root.join("app/src/index.ts"), "import { Base } from '../../core/src/index.js'\n\n\ndeclare const b: Base; b.label()\n").unwrap();
    let uri = e.uri("app/src/index.ts");
    e.send(json!({"method": "workspace/didChangeWatchedFiles", "params": {"changes": [{"uri": uri, "type": 2}]}}));
    assert_eq!(references(&mut e, "core/src/index.ts", "label"), ["app/src/index.ts:4"]);
}

#[test]
fn types_know_their_direct_parents_and_children() {
    let mut e = monorepo();
    let mut near = |file: &str, name: &str, step: &str| {
        let items = e.at("textDocument/prepareTypeHierarchy", file, name, json!({}));
        let r = e.ask(&format!("typeHierarchy/{step}"), json!({"item": items[0]}));
        e.places(&r)
    };
    assert_eq!(near("core/src/index.ts", "Shape", "subtypes"), ["core/src/index.ts:2"]);
    assert_eq!(near("core/src/index.ts", "Base", "subtypes"), ["app/src/index.ts:2"], "through an import alias");
    assert_eq!(near("app/src/index.ts", "Circle", "supertypes"), ["core/src/index.ts:2"]);
}

#[test]
fn files_outside_every_config_get_syntax_errors_only() {
    let mut e = monorepo();
    let mut errors = |file: &str| {
        e.open(file);
        let uri = e.uri(file);
        let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
        r["items"].as_array().unwrap().iter().filter(|d| d["severity"] == 1).count()
    };
    assert_eq!(errors("app/test/a.ts"), 0);
    assert_eq!(errors("app/src/index.ts"), 0);
    assert!(e.messages.iter().any(|m| m["method"] == "window/showMessage"), "and it says so");

    let mut e = Engine::on(&[("x.ts", "const n: number = ''\n")]);
    e.open("x.ts");
    let uri = e.uri("x.ts");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    assert_eq!(r["items"][0]["code"], 2322, "without any config the defaults are all there is");
}

#[test]
fn commonjs_exports_are_followed_into_other_files() {
    let mut e = Engine::on(&[
        ("lib.js", "exports.one = () => 1\n"),
        ("a.js", "const lib = require('./lib')\nlib.one()\n"),
        ("b.js", "const { one } = require('./lib')\none()\n"),
        ("c.js", "const other = { one: 1 }\nother.one\n"),
    ]);
    assert_eq!(references(&mut e, "lib.js", "one"), ["a.js:2", "b.js:1", "b.js:2"]);
    let r = e.at("textDocument/rename", "lib.js", "one", json!({"newName": "uno"}));
    let mut edits: Vec<String> = Vec::new();
    for (uri, changes) in r["changes"].as_object().unwrap() {
        for t in changes.as_array().unwrap() {
            let line = t["range"]["start"]["line"].as_u64().unwrap() + 1;
            edits.push(format!("{}:{line} {}", uri.rsplit('/').next().unwrap(), t["newText"].as_str().unwrap()));
        }
    }
    edits.sort();
    assert_eq!(edits, ["a.js:2 uno", "b.js:1 uno: one", "lib.js:1 uno"]);
}

#[test]
fn a_configured_formatter_is_used_or_asked_for() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"prettier": {}}"#),
        ("node_modules/.bin/prettier", "#!/bin/sh\ntr a-z A-Z\n"),
        ("x.ts", "let a\n"),
    ]);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(e.root.join("node_modules/.bin/prettier"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let r = e.at("textDocument/formatting", "x.ts", "a", json!({"options": {"tabSize": 2, "insertSpaces": true}}));
    assert_eq!(r[0]["newText"], "LET A\n");
}
