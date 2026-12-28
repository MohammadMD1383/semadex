//! The real engine over LSP, on small projects.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

fn clean_canonical(p: &std::path::Path) -> PathBuf {
    let p = p.canonicalize().unwrap();
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

fn to_uri(p: &std::path::Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    let b = s.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/' {
        out.push('/');
        out.push(b[0].to_ascii_uppercase() as char);
        out.push(':');
        for byte in s[2..].bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
    } else {
        for byte in s.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    out
}

fn from_uri(uri: &str) -> PathBuf {
    let raw = uri.strip_prefix("file://").unwrap_or(uri).as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = (raw[i] == b'%').then(|| raw.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(raw[i]);
                i += 1;
            }
        }
    }
    let s = String::from_utf8(out).unwrap();
    let b = s.as_bytes();
    if b.len() >= 4 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' && b[3] == b'/' {
        return PathBuf::from(&s[1..]);
    }
    PathBuf::from(s)
}

fn link_dir(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return;
        }
        assert!(Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(target).status().unwrap().success());
    }
}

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
        let root = clean_canonical(dir.path());
        for (name, text) in files {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_js-engine"))
            .current_dir(&root)
            .env("XDG_CACHE_HOME", root.join(".cache"))
            // The usual place depends on the system.
            .env("DENO_DIR", root.join(".cache/deno"))
            .env("SEMADEX_NO_FETCH", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let mut e = Engine { child, stdin, stdout, root, next: 1, messages: Vec::new(), _dir: dir };
        let uri = to_uri(&e.root);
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
        let mut m = self.answer(method, params);
        assert!(m.get("error").is_none(), "{method}: {}", m["error"]);
        m["result"].take()
    }

    fn answer(&mut self, method: &str, params: Value) -> Value {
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
            let m: Value = serde_json::from_slice(&body).unwrap();
            if m.get("method").is_some() {
                if let Some(id) = m.get("id") {
                    self.send(json!({"id": id, "result": null}));
                }
                self.messages.push(m);
            } else if m["id"] == id {
                return m;
            }
        }
    }

    fn uri(&self, file: &str) -> String {
        if file.is_empty() {
            format!("{}/", to_uri(&self.root))
        } else {
            to_uri(&self.root.join(file))
        }
    }

    fn open(&mut self, file: &str) {
        let text = std::fs::read_to_string(self.root.join(file)).unwrap();
        let uri = self.uri(file);
        let language = match file.rsplit('.').next().unwrap() {
            "js" => "javascript",
            "tsx" => "typescriptreact",
            _ => "typescript",
        };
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

    /// A file after an edit of several.
    fn applied(&self, file: &str, edit: &Value) -> String {
        let source = std::fs::read_to_string(self.root.join(file)).unwrap();
        let uri = self.uri(file);
        let of_file = edit["documentChanges"].as_array().into_iter().flatten().find(|c| c["textDocument"]["uri"] == uri).map(|c| &c["edits"]);
        of_file.or_else(|| edit["changes"].get(&uri)).map_or(source.clone(), |edits| applied(&source, edits))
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
fn usages_under_another_name_are_found_in_every_project() {
    let mut e = Engine::on(&[
        ("ui/tsconfig.json", CONFIG),
        ("ui/src/button.ts", "export default function Button() { return 1 }\nexport const size = 2\n"),
        ("ui/src/index.ts", "export { default as PushButton, size as buttonSize } from './button.js'\n"),
        ("app/tsconfig.json", CONFIG),
        ("app/src/a.ts", "import { PushButton, buttonSize } from '../../ui/src/index.js'\nPushButton()\nbuttonSize.toFixed()\n"),
        ("web/tsconfig.json", CONFIG),
        ("web/src/a.ts", "import B from '../../ui/src/button.js'\nB()\n"),
    ]);
    let found = references(&mut e, "ui/src/button.ts", "Button");
    assert!(["app/src/a.ts:2", "web/src/a.ts:2"].iter().all(|p| found.iter().any(|f| f == p)), "{found:?}");
    let found = references(&mut e, "ui/src/button.ts", "size");
    assert!(found.contains(&"app/src/a.ts:3".to_owned()), "{found:?}");
}

#[test]
fn components_of_frameworks_use_exports_too() {
    let vue = "<script setup lang=\"ts\">\nimport { fmt } from './fmt'\nimport Total from './total'\n</script>\n<template>\n  <p :title=\"fmt(1)\">{{ fmt(2) }} fmt</p>\n  <Total />\n</template>\n";
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "types": []}}"#),
        ("fmt.ts", "export function fmt(n: number) { return `${n}` }\n"),
        ("total.ts", "export default function total() {}\n"),
        ("a.ts", "import { fmt } from './fmt'\nfmt(1)\n"),
        ("a.vue", vue),
        ("all.ts", "export * as Ui from './ui'\n"),
        ("ui.ts", "export { fmt as Fmt } from './fmt'\nexport const Other = 1\n"),
        ("b.svelte", "<script>\nimport { Ui } from './all'\n</script>\n{Ui.Other}\n{Ui.Fmt(1)}\n"),
    ]);
    let found = references(&mut e, "fmt.ts", "fmt");
    assert!(["a.ts:2", "a.vue:2", "a.vue:6", "b.svelte:5"].iter().all(|p| found.iter().any(|f| f == p)), "{found:?}");
    assert!(!found.contains(&"b.svelte:4".to_owned()), "{found:?}");
    let found = references(&mut e, "total.ts", "total");
    assert!(["a.vue:3", "a.vue:7"].iter().all(|p| found.iter().any(|f| f == p)), "{found:?}");
    let edit = e.at("textDocument/rename", "fmt.ts", "fmt", json!({"newName": "show"}));
    assert_eq!(edit.to_string().matches("\"show\"").count(), 7, "{edit}");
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
fn usages_of_a_method_leave_out_the_classes_beside_it() {
    let mut e = Engine::on(&[
        ("tsconfig.json", CONFIG),
        ("src/a.ts", "export interface Animal { speak(): void }\nexport class Pet implements Animal { speak() {} }\nexport class Cat extends Pet { speak() {} }\nexport class Dog extends Pet { speak() {} }\nexport class Lion extends Cat {}\n"),
        ("src/b.ts", "import { Animal, Cat, Dog, Lion } from './a.js'\nexport function all(a: Animal, c: Cat, d: Dog, l: Lion, x: Cat | Dog) {\n  a.speak()\n  c.speak()\n  d.speak()\n  l.speak()\n  x.speak()\n}\n"),
    ]);
    let calls = |v: Vec<String>| v.into_iter().filter(|p| p.starts_with("src/b.ts")).collect::<Vec<_>>();
    let mut ask = |start: usize| {
        let uri = e.uri("src/a.ts");
        let line = std::fs::read_to_string(e.root.join("src/a.ts")).unwrap().lines().nth(start).unwrap().find("speak").unwrap();
        let at = json!({"textDocument": {"uri": uri}, "position": {"line": start, "character": line}});
        let mut p = at.clone();
        p["context"] = json!({"includeDeclaration": false});
        let r = e.ask("textDocument/references", p);
        let item = e.ask("textDocument/prepareCallHierarchy", at)[0].clone();
        let from = e.ask("callHierarchy/incomingCalls", json!({"item": item}));
        let ranges = from[0]["fromRanges"].as_array().map_or(0, Vec::len);
        (calls(e.places(&r)), ranges)
    };
    assert_eq!(ask(2), (["3", "4", "6", "7"].map(|l| format!("src/b.ts:{l}")).to_vec(), 4));
    assert_eq!(ask(0).0.len(), 5);
}

#[test]
fn an_outline_tells_overloads_apart() {
    let mut e = Engine::on(&[("a.ts", "export class A {\n  get(k: string): string;\n  get(\n    k: number,\n  ): number;\n  get(k: any) { return k; }\n}\nexport const f = async <T,>(a: T) => a;\nexport const g = function* (n = 1) { yield n; };\n")]);
    let uri = e.uri("a.ts");
    let r = e.ask("textDocument/documentSymbol", json!({"textDocument": {"uri": uri}}));
    let details = |v: &Value| v.as_array().unwrap().iter().map(|s| s["detail"].as_str().unwrap_or("").to_owned()).collect::<Vec<_>>();
    assert_eq!(details(&r[0]["children"]), ["(k: string): string", "(k: number): number", "(k: any)"]);
    assert_eq!(details(&r)[1..], ["<T,>(a: T)", "* (n = 1)"]);
}

#[test]
fn declarations_of_the_language_are_files() {
    let mut e = Engine::on(&[("a.ts", "export const a = [1].flatMap(x => x);\n")]);
    let r = e.at("textDocument/definition", "a.ts", "flatMap", json!({}));
    let r = if r.is_array() { r[0].clone() } else { r };
    let uri = r["uri"].as_str().or(r["targetUri"].as_str()).unwrap();
    let text = std::fs::read_to_string(from_uri(uri)).unwrap();
    assert!(text.contains("flatMap<"), "{uri}");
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
fn files_outside_every_config_get_certain_errors_only() {
    let mut e = monorepo();
    let mut errors = |file: &str| {
        e.open(file);
        let uri = e.uri(file);
        let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
        r["items"].as_array().unwrap().iter().filter(|d| d["severity"] == 1).count()
    };
    assert_eq!(errors("app/test/a.ts"), 0);
    assert_eq!(errors("app/src/index.ts"), 0);
    assert!(e.messages.iter().any(|m| m["method"] == "semadex/note"), "and it says so");

    let mut e = Engine::on(&[("x.ts", "const n: number = ''\n")]);
    e.open("x.ts");
    let uri = e.uri("x.ts");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    assert_eq!(r["items"][0]["code"], 2322, "without any config the defaults are all there is");
}

#[test]
fn components_are_called_by_what_shows_them() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "jsx": "preserve"}}"#),
        ("jsx.d.ts", "declare namespace JSX { interface Element {} interface IntrinsicElements { b: {} } interface ElementChildrenAttribute { children: {} } }\n"),
        ("card.tsx", "type Props = { children?: unknown };\nconst memo = <T,>(f: T): T => f;\nconst mark = () => null;\n\
            export const Card = memo((p: Props) => { mark(); return <b/>; });\n"),
        ("page.tsx", "import { Card } from './card';\nexport const Page = memo(() => <Card>text</Card>);\n\
            class View { render() { return <Card/>; } }\ndeclare function memo<T>(f: T): T;\n"),
    ]);
    e.open("card.tsx");
    let uri = e.uri("card.tsx");
    let at = json!({"textDocument": {"uri": uri}, "position": {"line": 3, "character": 14}});
    let item = e.ask("textDocument/prepareCallHierarchy", at.clone())[0].take();
    assert_eq!(item["name"], "Card");
    let names = |found: Value, side: &str| {
        let mut all: Vec<_> = found.as_array().unwrap().iter().map(|c| c[side]["name"].as_str().unwrap().to_owned()).collect();
        all.sort();
        all
    };
    assert_eq!(names(e.ask("callHierarchy/incomingCalls", json!({"item": item})), "from"), ["Page", "render"]);
    assert_eq!(names(e.ask("callHierarchy/outgoingCalls", json!({"item": item})), "to"), ["mark", "memo"]);

    let mut asked = at;
    asked["context"] = json!({"includeDeclaration": false});
    let usages = e.ask("textDocument/references", asked.clone());
    assert_eq!(usages.as_array().unwrap().len(), 2, "two tags, without the closing one: {usages}");
    asked["newName"] = json!("Box");
    let edit = e.ask("textDocument/rename", asked).to_string();
    assert_eq!(edit.matches("\"Box\"").count(), 5, "a rename changes the closing tag too: {edit}");

    let mut kind = |name: &str| {
        let found = e.ask("workspace/symbol", json!({"query": name}));
        found.as_array().unwrap().iter().find(|s| s["name"] == name).unwrap()["kind"].as_u64().unwrap()
    };
    assert_eq!([kind("Props"), kind("mark"), kind("Card"), kind("View")], [101, 12, 13, 5]);
}

#[test]
fn members_of_unknown_values_are_matched_by_name() {
    let mut e = Engine::on(&[
        ("app.js", "var app = exports = module.exports = {}; /** Adds one. */\napp.use = function use(fn) { this.set(1); return this; };\napp.set = function (x) {};\n"),
        ("main.js", "var mixin = require('mixin');\nmodule.exports = function make() { var a = {}; mixin(a, require('./app')); return a; };\n"),
        ("test.js", "var make = require('anything');\nmake().use(1);\nfunction f(a) { a.use(2); }\nclass Own { use() {} }\nnew Own().use();\ncall({ use: 1 });\n"),
        ("lib.js", "exports.known = function known() {};\n"),
        ("user.js", "var known = require('./lib').known;\nfunction g() { known(); }\n"),
    ]);
    assert_eq!(references(&mut e, "app.js", "use = "), ["test.js:2", "test.js:3"]);
    assert_eq!(references(&mut e, "app.js", "use(fn)"), ["test.js:2", "test.js:3"], "both names are the same function");
    assert!(e.messages.iter().any(|m| m["method"] == "semadex/note"), "and it says so");
    let r = e.at("textDocument/definition", "test.js", "use(2)", json!({}));
    assert_eq!(e.places(&r), ["app.js:2"]);

    let r = e.at("textDocument/hover", "test.js", "use(2)", json!({}));
    assert_eq!(r["contents"]["value"], "```typescript\nfunction use(fn)\n```\n\nAdds one.");
    let uri = e.uri("app.js");
    let r = e.ask("textDocument/documentSymbol", json!({"textDocument": {"uri": uri}}));
    let named: Vec<_> = r.as_array().unwrap().iter().map(|s| (s["name"].as_str().unwrap(), &s["selectionRange"]["start"]["character"], s["detail"].as_str().unwrap_or(""))).collect();
    assert_eq!(named[1..], [("use", &json!(4), "(fn)"), ("set", &json!(4), "(x)")]);

    let callers = |e: &mut Engine, file: &str, name: &str| {
        let item = e.at("textDocument/prepareCallHierarchy", file, name, json!({}))[0].clone();
        let r = e.ask("callHierarchy/incomingCalls", json!({"item": item}));
        let mut names: Vec<String> = r.as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap().to_owned()).collect();
        names.sort();
        names
    };
    assert_eq!(callers(&mut e, "app.js", "use(fn)"), ["f", "test.js"]);
    assert_eq!(callers(&mut e, "app.js", "set = "), ["use"]);
    assert_eq!(callers(&mut e, "lib.js", "known()"), ["g"]);
    let r = e.ask("workspace/symbol", json!({"query": "use"}));
    let lines: Vec<_> = r.as_array().unwrap().iter().filter(|s| s["location"]["uri"].as_str().unwrap().ends_with("app.js")).map(|s| &s["kind"]).collect();
    assert_eq!(lines, [&json!(12)]);
}

/// `line code` of the errors in a file.
fn errors(e: &mut Engine, file: &str) -> Vec<String> {
    e.open(file);
    let uri = e.uri(file);
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    let errors = r["items"].as_array().unwrap().iter().filter(|d| d["severity"] == 1);
    errors.map(|d| format!("{} {}", d["range"]["start"]["line"].as_i64().unwrap() + 1, d["code"])).collect()
}

#[test]
fn a_project_is_read_as_its_own_typescript_does() {
    let files = |version: &'static str| {
        [
            ("package.json", version),
            ("base.json", r#"{"compilerOptions": {"baseUrl": "./src", "paths": {"@/*": ["lib/*"]}}}"#),
            ("tsconfig.json", r#"{"extends": "./base.json", "compilerOptions": {"moduleResolution": "node"}, "include": ["src"]}"#),
            ("node_modules/@types/tool/index.d.ts", "declare const tool: string;\n"),
            ("node_modules/deep/package.json", r#"{"name": "deep", "version": "1.0.0", "exports": {".": "./index.js"}}"#),
            ("node_modules/deep/inner.d.ts", "export const inner: number;\n"),
            ("src/lib/a.ts", "export const a = 1;\nexport function f(x) { return x; }\n"),
            ("src/b.ts", "import { a } from 'lib/a';\nimport { f } from '@/a';\nimport { inner } from 'deep/inner';\nexport const s: string = f(a) + tool + inner;\nlet n: number = null;\n"),
        ]
    };
    let mut e = Engine::on(&files(r#"{"devDependencies": {"typescript": "^5.4.0"}}"#));
    assert_eq!(errors(&mut e, "src/b.ts"), Vec::<String>::new());
    assert_eq!(errors(&mut e, "src/lib/a.ts"), Vec::<String>::new());
    assert_eq!(references(&mut e, "src/lib/a.ts", "a = 1"), ["src/b.ts:4"]);
    // `geist` adds to its own modules by its name.
    let mut e = Engine::on(&[
        ("package.json", r#"{"devDependencies": {"typescript": "^5.4.0"}}"#),
        ("tsconfig.json", r#"{"compilerOptions": {"module": "esnext", "moduleResolution": "node"}}"#),
        ("node_modules/font/package.json", r#"{"name": "font", "version": "1.0.0", "types": "./font.d.ts", "exports": {"./font/sans": {"types": "./dist/index.d.ts"}}}"#),
        ("node_modules/font/font.d.ts", "declare module \"font/font/sans\" {\n  export const Sans: string;\n}\nexport {};\n"),
        ("node_modules/font/font/sans.d.ts", "export * from '../font';\n"),
        ("a.ts", "import { Sans } from 'font/font/sans';\nexport const s: number = Sans;\n"),
    ]);
    assert_eq!(errors(&mut e, "a.ts"), ["2 2322"]);
    let mut e = Engine::on(&files(r#"{"devDependencies": {"typescript": "~6.0.3"}}"#));
    assert_eq!(errors(&mut e, "src/b.ts"), ["4 2304", "5 2322"], "strict, and no types unless asked for");
}

#[test]
fn tests_get_the_config_beside_the_one_that_leaves_them_out() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "paths": {"@/*": ["./src/*"]}}, "exclude": ["**/*.spec.ts", "scripts", "*.ts"]}"#),
        ("tsconfig.spec.json", r#"{"extends": "./tsconfig.json", "include": ["**/*.spec.ts"], "exclude": []}"#),
        ("src/a.ts", "export const a = 1;\nexport const wrong: string = a;\n"),
        ("src/a.spec.ts", "import { a } from '@/a';\nconst s: string = a;\n"),
        ("scripts/b.ts", "import { a } from '@/a';\nimport { c } from '@/a';\nconst s: string = a;\nmissing();\nexpect(s);\n"),
    ]);
    assert_eq!(errors(&mut e, "src/a.spec.ts"), ["2 2322"]);
    assert_eq!(errors(&mut e, "src/a.ts"), ["2 2322"], "the file still belongs to its own project");
    assert_eq!(errors(&mut e, "scripts/b.ts"), ["2 2305", "4 2304"], "what is wrong with any options");
    assert_eq!(references(&mut e, "src/a.ts", "a = 1"), ["scripts/b.ts:3", "src/a.spec.ts:2", "src/a.ts:2"]);

    // A file that comes later gets there as well.
    std::fs::write(e.root.join("src/late.spec.ts"), "import { a } from '@/a';\nconst s: string = a;\n").unwrap();
    let uri = e.uri("src/late.spec.ts");
    e.send(json!({"method": "workspace/didChangeWatchedFiles", "params": {"changes": [{"uri": uri, "type": 1}]}}));
    assert_eq!(errors(&mut e, "src/late.spec.ts"), ["2 2322"]);
}

#[test]
fn a_whole_project_is_checked_in_one_request() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true}, "include": ["src"]}"#),
        ("src/good.ts", "export const n = 1;\n"),
        ("src/bad.ts", "import { n } from './good';\nexport const s: string = n;\n"),
        ("outside.ts", "const s: string = 1;\n"),
    ]);
    let mut found = |params: Value| {
        let r = e.ask("workspace/diagnostic", params);
        let one = |f: &Value| {
            let errors = f["items"].as_array().unwrap().iter().filter(|d| d["severity"] == 1).count();
            (f["uri"].as_str().unwrap().rsplit('/').next().unwrap().to_owned(), errors)
        };
        let mut all: Vec<_> = r["items"].as_array().unwrap().iter().map(one).collect();
        all.sort();
        all
    };
    // Of the file outside of every project only the syntax is looked at.
    assert_eq!(found(json!({"previousResultIds": []})), [("bad.ts".to_owned(), 1), ("good.ts".to_owned(), 0), ("outside.ts".to_owned(), 0)]);
    assert_eq!(found(json!({"previousResultIds": [], "files": []})), []);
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
    #[cfg(unix)]
    let (bin, body) = ("node_modules/.bin/prettier", "#!/bin/sh\ntr a-z A-Z\n");
    #[cfg(windows)]
    let (bin, body) = (
        "node_modules/.bin/prettier.cmd",
        "@echo off\r\nnode -e \"process.stdin.on('data',d=>process.stdout.write(d.toString().toUpperCase()))\"\r\n",
    );
    let mut e = Engine::on(&[("package.json", r#"{"prettier": {}}"#), (bin, body), ("x.ts", "let a\n")]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(e.root.join(bin), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let r = e.at("textDocument/formatting", "x.ts", "a", json!({"options": {"tabSize": 2, "insertSpaces": true}}));
    assert_eq!(r[0]["newText"], "LET A\n");
}

fn applied(source: &str, edits: &Value) -> String {
    let offset = |p: &Value| {
        let line: usize = source.split_inclusive('\n').take(p["line"].as_u64().unwrap() as usize).map(str::len).sum();
        line + p["character"].as_u64().unwrap() as usize
    };
    let mut edits: Vec<_> = edits.as_array().unwrap().iter().map(|t| (offset(&t["range"]["start"]), offset(&t["range"]["end"]), t["newText"].as_str().unwrap())).collect();
    edits.sort();
    let mut out = source.to_owned();
    for (start, end, new) in edits.into_iter().rev() {
        out.replace_range(start..end, new);
    }
    out
}

/// Puts the edits of the refactoring whose title begins with `title` into the text. What to
/// refactor stands between `«` and `»`, and new code is called `fresh`. A refusal is an error.
fn refactor(file: &str, marked: &str, title: &str) -> Result<String, String> {
    let source = marked.replace(['«', '»'], "");
    let place = |mark: char| {
        let before = marked[..marked.find(mark).unwrap()].replace('«', "");
        json!({"line": before.matches('\n').count(), "character": before.rsplit('\n').next().unwrap().chars().count()})
    };
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "allowJs": true, "jsx": "preserve", "target": "esnext"}}"#),
        ("lib.ts", "export interface Options { kind: \"a\" | \"b\" }\nexport function run(o: Options): Options { return o; }\n"),
        (file, &source),
    ]);
    e.open(file);
    let errors = |e: &mut Engine| {
        let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri(file)}}));
        r["items"].as_array().unwrap().iter().filter(|d| d["severity"] == 1).cloned().collect::<Vec<_>>()
    };
    assert_eq!(errors(&mut e), Vec::<Value>::new(), "the test's own code");
    let range = json!({"start": place('«'), "end": place('»')});
    let r = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": e.uri(file)}, "range": range, "context": {"diagnostics": []}}));
    let found = r.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().starts_with(title));
    let mut action = found.unwrap_or_else(|| panic!("no {title} in {r}")).clone();
    if let Some(reason) = action["disabled"]["reason"].as_str() {
        return Err(reason.into());
    }
    if action["data"].get("newName").is_some() {
        action["data"]["newName"] = json!("fresh");
    }
    let mut answer = e.answer("codeAction/resolve", action);
    if let Some(m) = answer["error"]["message"].as_str() {
        return Err(m.into());
    }
    let edit = answer["result"]["edit"]["changes"][e.uri(file)].take();
    let out = applied(&source, &edit);
    let uri = e.uri(file);
    e.send(json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": uri, "version": 2}, "contentChanges": [{"text": out}]}}));
    assert_eq!(errors(&mut e), Vec::<Value>::new(), "{out}");
    Ok(out)
}

#[test]
fn a_constant_goes_where_its_value_stays_the_same() {
    let near = "Extract to constant in enclosing";
    let out = refactor("a.ts", "export function f(a: number[]) {\n  // Sum.\n  return «a.length * 2» + 1;\n}\n", near).unwrap();
    assert_eq!(out, "export function f(a: number[]) {\n  const fresh = a.length * 2;\n  // Sum.\n  return fresh + 1;\n}\n");
    let out = refactor("a.ts", "export const f = (a: number[]) => a.map(x => «x * 2» + 1);\n", near).unwrap();
    assert_eq!(out, "export const f = (a: number[]) => a.map(x => {\n    const fresh = x * 2;\n    return fresh + 1;\n});\n");
    // Alone, `kind` would be a `string`.
    let out = refactor("a.ts", "import { run } from \"./lib\";\nrun(«{ kind: \"a\" }»);\n", near).unwrap();
    assert_eq!(out, "import { run } from \"./lib\";\nimport type { Options } from \"./lib\";\nconst fresh: Options = { kind: \"a\" };\nrun(fresh);\n");
    let refused = |code: &str| refactor("a.ts", code, near).unwrap_err();
    assert!(refused("declare const a: { b: string } | null;\nexport const n = a && «a.b.length»;\n").contains("only sometimes"));
    assert!(refused("declare let i: number;\nwhile («i + 1» < 9) i++;\n").contains("again each time"));
    assert!(refused("declare const a: { f(): number };\nexport const n = «a.f»();\n").contains("`this`"));
}

#[test]
fn components_keep_what_typescript_knows_of_them() {
    let refused = |code: &str, title: &str| refactor("a.ts", code, title).unwrap_err();
    let menu = "const Menu = «() => 1»;\nMenu.Item = 2;\nconsole.log(Menu.Item);\n";
    assert!(refused(menu, "Extract to constant in enclosing").contains("gets properties on line 2"));
    let menu = "«const Menu = () => 1;»\nMenu.Item = 2;\nconsole.log(Menu.Item);\n";
    assert!(refused(menu, "Extract to function in module").contains("gets properties on line 2"));
    let alias = "export function f(a: string | undefined, b: boolean) {\n  const ok = b && !!a;\n  return «ok ? a.length : 0»;\n}\n";
    assert!(refused(alias, "Extract to function in module").contains("through `ok`"));

    let tag = "declare namespace JSX { interface Element {} }\ndeclare const A: { B: () => JSX.Element };\nexport const b = <«A.B»/>;\n";
    assert!(refactor("a.tsx", tag, "Extract to constant in enclosing").unwrap_err().contains("tag"));
    let pairs = "declare const all: string[];\nexport const m: Map<string, number> = new Map(«all.map((a) => [a, a.length])»);\n";
    assert!(refactor("a.ts", pairs, "Extract to constant in enclosing").unwrap().contains("const fresh: [string, number][] = "));

    let react = "export = React;\nexport as namespace React;\ndeclare namespace React {\n  interface KeyboardEvent<T> { key: string; of: T }\n  \
        function on(f: (e: KeyboardEvent<Element> | globalThis.KeyboardEvent) => void): void;\n  \
        namespace JSX { interface Element { type: any } interface IntrinsicElements { b: {} } }\n}\n";
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "jsx": "react-jsx", "esModuleInterop": true, "types": []}}"#),
        ("node_modules/react/package.json", r#"{"name": "react", "version": "19.0.0", "types": "index.d.ts"}"#),
        ("node_modules/react/index.d.ts", react),
        ("node_modules/react/jsx-runtime.d.ts", "import * as React from './';\nexport namespace JSX {\n  interface Element extends React.JSX.Element {}\n  interface IntrinsicElements extends React.JSX.IntrinsicElements {}\n}\n"),
        ("with.tsx", "import React from 'react';\nexport const A = () => <b/>;\nReact.on((e) => { console.log(e.key); });\n"),
        ("without.tsx", "import { on } from 'react';\nexport const A = () => <b/>;\nexport const o = on;\n"),
    ]);
    let mut change = |file: &str, line: u32, from: u32, to: u32, title: &str| {
        e.open(file);
        let uri = e.uri(file);
        let range = json!({"start": {"line": line, "character": from}, "end": {"line": line, "character": to}});
        let r = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": range, "context": {"diagnostics": []}}));
        let found = r.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().starts_with(title)).cloned();
        let found = found.unwrap_or_else(|| panic!("{title} is not offered: {r}"));
        assert!(found.get("disabled").is_none(), "{found}");
        e.ask("codeAction/resolve", found)["edit"].to_string()
    };
    assert!(change("with.tsx", 1, 20, 20, "Write out the return type").contains(": React.JSX.Element"));
    let edit = change("without.tsx", 1, 20, 20, "Write out the return type");
    assert!(edit.contains(": JSX.Element") && edit.contains("import type { JSX } from 'react'"), "{edit}");
    // The other `KeyboardEvent` is the one of the DOM.
    let edit = change("with.tsx", 2, 30, 35, "Extract to function in module");
    assert!(edit.contains("React.KeyboardEvent<Element>") && !edit.contains("import type"), "{edit}");
}

#[test]
fn a_function_gets_what_it_needs_and_gives_back_what_is_needed() {
    let module = "Extract to function in module";
    let out = refactor(
        "a.ts",
        "export function f<T>(items: T[], limit: number) {\n  let n = 0;\n«  const first = items[0];\n  // Count.\n  for (const _ of items) n++;\n»  return [first, n < limit];\n}\n",
        module,
    );
    let expected = "export function f<T>(items: T[], limit: number) {\n  let n = 0;\n  const { n: newN, first } = fresh<T>(n, items);\n  n = newN;\n  return [first, n < limit];\n}\n\nfunction fresh<T>(n: number, items: T[]) {\n  const first = items[0];\n  // Count.\n  for (const _ of items) n++;\n  return { n, first };\n}\n";
    // Which of the two comes first is of no matter.
    assert_eq!(out.unwrap().replace("(items, n)", "(n, items)").replace("items: T[], n: number)", "n: number, items: T[])"), expected);
    // The function around says what these promises give.
    let out = refactor("a.ts", "export async function f(a: number): Promise<number> {\n«  return new Promise((ok) => ok(a));»\n}\n", module).unwrap();
    assert!(out.contains("function fresh(a: number): Promise<number> {"), "{out}");
    let out = refactor("a.ts", "export async function f(a: number): Promise<number> {\n«  if (a) return a;\n  return new Promise((ok) => ok(1));»\n}\n", module).unwrap();
    assert!(out.contains("function fresh(a: number): number | Promise<number> {"), "{out}");
    let out = refactor("a.js", "async function f(u) {\n«    const r = await u();\n    return r.x;»\n}\nf(null);\n", module).unwrap();
    assert_eq!(out, "async function f(u) {\n    return await fresh(u);\n}\n\nasync function fresh(u) {\n    const r = await u();\n    return r.x;\n}\nf(null);\n");
    let out = refactor("a.js", "function f(u) {\n  if (u) {\n«    var r = u();»\n  }\n  return r;\n}\nf(null);\n", module).unwrap();
    assert!(out.contains("    var r = fresh(u);\n"), "a `let` would end with the block: {out}");
    let out = refactor("a.ts", "export class A {\n  #n = 1;\n  get(by: number) {\n    return «this.#n * by»;\n  }\n}\n", "Extract to method").unwrap();
    assert_eq!(out, "export class A {\n  #n = 1;\n  get(by: number) {\n    return this.fresh(by);\n  }\n\n  private fresh(by: number) {\n    return this.#n * by;\n  }\n}\n");
}

#[test]
fn a_function_is_refused_where_the_program_would_change() {
    let refused = |code: &str| refactor("a.ts", code, "Extract to function in module").unwrap_err();
    let state = "export function f(g: () => void) {\n  let n = 0;\n  try {\n«    n = 1;\n    g();\n»  } catch {\n    return n;\n  }\n}\n";
    assert!(refused(state).contains("before an error"));
    assert!(refused("export function f(a: number) {\n«  if (a) return 1;\n»  return a + 2;\n}\n").contains("only sometimes"));
    assert!(refused("export function f(a: number[]) {\n  for (const x of a) {\n«    if (x) continue;\n»    a.pop();\n  }\n}\n").contains("outside the range"));
    assert!(refused("export function f(a: { b?: string }) {\n«  if (!a.b) throw new Error();\n»  return a.b.length;\n}\n").contains("relies on"));
    let never = "declare function fail(): never;\nexport function f(a?: string) {\n  if (!a) {\n«    fail();\n»  }\n  return a.length;\n}\n";
    assert!(refused(never).contains("never returns"));
    let empty = "export function f(g: (h: (n: number) => void) => void) {\n«  let n: number;\n»  g((m) => { n = m; });\n  return n!;\n}\n";
    assert!(refused(empty).contains("gets its value later"));
    // The constant would hold for one value of `k` only.
    let constant = |code: &str| refactor("a.ts", code, "Extract to constant").unwrap_err();
    assert!(constant("export function f(a: Record<string, 1>, l: string[]) {\n  let k: string | undefined;\n  for (const x of l) {\n    if («k !== undefined && x») a[k] = 1;\n    k = x;\n  }\n}\n").contains("relies on"));
    // `n` lives on between two calls.
    let out = refactor("a.ts", "export function f() {\n  let n = 0;\n  return () => {\n«    n = n + 1;\n    console.log(n);\n»  };\n}\n", "Extract to function in module").unwrap();
    assert!(out.contains("    n = fresh(n);\n"), "{out}");
}

#[test]
fn a_variable_is_inlined_with_the_parentheses_it_needs() {
    let inline = "Inline variable";
    let out = refactor("a.ts", "export function f(a: number, b: number) {\n  const s«» = a + b;\n  return { s, t: s * 2 };\n}\n", inline).unwrap();
    assert_eq!(out, "export function f(a: number, b: number) {\n  return { s: a + b, t: (a + b) * 2 };\n}\n");
    // Without semicolons `g()\n(...)` would be a call.
    let out = refactor("a.ts", "declare const g: () => void\nconst h«» = () => {}\ng()\nh()\n", inline).unwrap();
    assert_eq!(out, "declare const g: () => void\ng()\n;(() => {})()\n");
    let out = refactor("a.ts", "declare const c: boolean\nconst h«» = () => {}\nif (c)\n  h()\n", inline).unwrap();
    assert_eq!(out, "declare const c: boolean\nif (c)\n  (() => {})()\n");
    let refused = |code: &str| refactor("a.ts", code, inline).unwrap_err();
    assert!(refused("let i = 0;\nconst j«» = i + 1;\ni++;\nconsole.log(j);\n").contains("depends on `i`"));
    assert!(refused("const l«»: number[] = [];\nl.push(1);\nconsole.log(l);\n").contains("anew each time"));
    assert!(refused("const a = 1;\nconst b«» = a + 1;\nexport function f(a: string) { return a + b; }\n").contains("means something else"));
}

/// Issue 272.
#[test]
fn an_inlined_variable_keeps_the_order_of_what_is_done() {
    let head = "declare function tick(n: number): number;\ndeclare const obj: { p: number; readonly fixed: number };\nclass G {\n  n = 0;\n  get w() { return ++this.n; }\n}\ndeclare const g: G;\n";
    let inline = |body: &str| refactor("a.ts", &format!("{head}export async function f(c: boolean) {{\n{body}\n}}\n"), "Inline variable");
    let ok = |body: &str, expected: &str| {
        let out = inline(body).unwrap_or_else(|e| panic!("{body}: {e}"));
        assert!(out.contains(expected), "{out}");
    };
    let refused = |body: &str, why: &str| {
        let r = inline(body);
        assert!(r.as_ref().is_err_and(|e| e.contains(why)), "{body}: {r:?}");
    };
    ok("  const a = tick(1);\n  const b«» = tick(2);\n  return b - a;", "return tick(2) - a;");
    refused("  const a«» = tick(1);\n  const b = tick(2);\n  return b - a;", "after what line 10 does");
    refused("  const a«» = await tick(1);\n  const b = tick(5);\n  return a - b;", "after what line 10 does");
    refused("  const w«» = g.w;\n  return w + w;", "used 2 times");
    ok("  const w«» = g.w;\n  return w;", "return g.w;");
    ok("  const p«» = obj.p;\n  return p + p;", "return obj.p + obj.p;");
    refused("  const p«» = obj.p;\n  obj.p = 1;\n  return p;", "line 10 may change");
    ok("  const p«» = obj.p;\n  obj.p = p + 1;", "obj.p = obj.p + 1;");
    refused("  const p«» = obj.p;\n  tick(1);\n  return p;", "line 10 may change");
    ok("  const p«» = obj.fixed;\n  tick(1);\n  return p;", "return obj.fixed;");
    refused("  const a«» = tick(1);\n  return obj.p + a;", "line 10 looks at");
    ok("  const a«» = tick(1);\n  console.log(\"a\", a);", "console.log(\"a\", tick(1));");
    refused("  const a«» = tick(1);\n  if (c) return a;", "may not run");
    refused("  const a«» = tick(1);\n  return c && a;", "may not run");
    refused("  const a«» = tick(1);\n  if (c) return 0;\n  return a;", "may leave");
    ok("  const a«» = [1, 2].map((x) => x * 2).join();\n  const s = \"x\".trim();\n  return c ? a : s;", "return c ? [1, 2].map((x) => x * 2).join() : s;");
}

/// Issue 129.
#[test]
fn overloads_become_one_signature() {
    let join = |code: &str| refactor("a.ts", code, "Join ").unwrap();
    assert_eq!(join("export function «»f(a: string): void;\nexport function f(a: string, b: number): void;\nexport function f(a: string, b?: number) {}\n"), "export function f(a: string, b?: number): void;\nexport function f(a: string, b?: number) {}\n");
    assert_eq!(join("export interface I {\n  /** One. */\n  f(a: string): void;\n  /**\n   * Two.\n   */\n  «»f(a: () => void): void;\n  g: 1;\n}\n"), "export interface I {\n  /**\n   * One.\n   *\n   * Two.\n   */\n  f(a: string | (() => void)): void;\n  g: 1;\n}\n");
    assert_eq!(join("export class C {\n  constructor«»();\n  constructor(a: string, b: number);\n  constructor(...a: unknown[]) {}\n}\n"), "export class C {\n  constructor(...args: [] | [a: string, b: number]);\n  constructor(...a: unknown[]) {}\n}\n");
    let refused = refactor("a.ts", "declare function «»f(a: string): string;\ndeclare function f(a: number): number;\n", "Join ").unwrap_err();
    assert!(refused.contains("line 2 returns something else"), "{refused}");
}

#[test]
fn what_a_parent_class_has_in_another_form_can_be_repaired() {
    let mut e = Engine::on(&[("a.ts", "class A {\n  n = 1;\n  get v() { return 1; }\n  set v(x: number) {}\n}\nexport class B extends A {\n  v = 3;\n  f() { return super.n; }\n}\n")]);
    for (name, title) in [("v = 3", "Convert to getter and setter"), ("n; }", "Read it from `this`")] {
        let p = e.at("textDocument/diagnostic", "a.ts", name, json!({}));
        let line = if name == "n; }" { 7 } else { 6 };
        let d = p["items"].as_array().unwrap().iter().find(|d| d["range"]["start"]["line"] == line).unwrap().clone();
        let offers = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": e.uri("a.ts")}, "range": d["range"], "context": {"diagnostics": [d]}}));
        assert!(offers.as_array().unwrap().iter().any(|o| o["title"] == title && o["kind"] == "quickfix"), "{offers}");
    }
}

#[test]
fn a_constant_does_not_come_before_what_was_done_first() {
    let head = "declare function tick(n: number): number;\nclass G {\n  n = 0;\n  k = 1;\n  get w() { return ++this.n; }\n}\ndeclare const g: G;\n";
    let extract = |line: &str| refactor("a.ts", &format!("{head}export function f(x: number) {{\n  {line}\n}}\n"), "Extract to constant in enclosing");
    for ok in ["return tick(1) + «tick(2) * 0»;", "return x + «tick(2)»;", "return g.k + «tick(2)»;", "g.n = «tick(2)»;", "console.log(\"a\", «g.w»);"] {
        let r = extract(ok);
        assert_eq!(r.is_ok(), !ok.contains("tick(1)"), "{ok}: {r:?}");
    }
    for bad in ["return tick(1) + «g.w»;", "return g.n - «tick(2)»;", "g.n += «g.w»;", "return tick(1) + «g.n»;"] {
        let r = extract(bad);
        assert!(r.as_ref().is_err_and(|e| e.contains("comes before it")), "{bad}: {r:?}");
    }
    assert!(refactor("a.ts", &format!("{head}export function f() {{\n  const «»o = new G();\n  return o.w + o.w;\n}}\n"), "Destructure").unwrap_err().contains("each time it is read"));
}

/// jQuery's own minified file, which TypeScript 7 can't read.
#[test]
fn in_is_an_operator_in_a_function_in_the_head_of_a_for() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"allowJs": true}}"#),
        ("a.js", "var n, e = {};\nfor (!(function () { n in e || 1; })(); ; ) break;\nfor (var x = () => { if (n) n in e; else 2; for (n in e); }; ; ) break;\n"),
    ]);
    assert_eq!(errors(&mut e, "a.js"), Vec::<String>::new());
}

#[test]
fn an_extracted_assignment_keeps_the_value_it_starts_from() {
    let r = refactor("a.ts", "declare function g(n: number): number;\nexport function f(c: boolean) {\n  let a: number;\n  if (c) a = 1;\n  else a = 2;\n  «[a, a] = [g(a), 0];»\n  return a;\n}\n", "Extract to function in module scope").unwrap();
    assert!(r.contains("a = fresh(a);") && r.contains("function fresh(a: number) {\n  [a, a] = [g(a), 0];\n  return a;"), "{r}");
    let r = refactor("a.ts", "export function* f() {\n  «yield 1»;\n}\n", "Extract to constant in enclosing").unwrap();
    assert!(r.contains("const fresh: unknown = yield 1;"), "{r}");
}

#[test]
fn an_inlined_object_keeps_the_type_it_was_declared_with() {
    let at = |line: &str| refactor("a.ts", &format!("interface R {{ a: number; b?: number; f?: (n: number) => number }}\ndeclare function g(r: R): void;\nexport function h() {{\n  const r«»: R = {{ a: 1, f: (n) => n }};\n  {line}\n}}\n"), "Inline variable").unwrap();
    assert!(at("return r.b;").contains("return ({ a: 1, f: (n) => n } as R).b;"), "{}", at("return r.b;"));
    assert!(at("g(r);").contains("g({ a: 1, f: (n) => n });"), "{}", at("g(r);"));
    assert!(at("return r;").contains("return ({ a: 1, f: (n) => n } as R);"), "{}", at("return r;"));
}

#[test]
fn what_is_extracted_shares_nothing_that_changes() {
    let r = refactor("a.ts", "declare function t(n: number): number;\nexport function f(n: number) {\n  const g = () => n;\n  «n--;\n  t(g());»\n  return n;\n}\n", "Extract to function in module scope");
    assert!(r.as_ref().is_err_and(|e| e.contains("line 3 shares `n`")), "{r:?}");
    let r = refactor("a.js", "function f() {\n  for (let i = 0; i < 3; «i++») f();\n}\n", "Extract to function in module scope");
    assert!(r.as_ref().is_err_and(|e| e.contains("used elsewhere")), "{r:?}");
    let later = "declare function later(n: number): Promise<number>;\nexport async function f() {\n";
    let r = refactor("a.ts", &format!("{later}  return «later(await later(1))».then((x) => x);\n}}\n"), "Extract to function in module scope");
    assert!(r.as_ref().is_err_and(|e| e.contains("promise")), "{r:?}");
    let r = refactor("a.ts", &format!("{later}  «const p = later(await later(1));»\n  return p.then((x) => x);\n}}\n"), "Extract to function in module scope");
    assert!(r.as_ref().is_err_and(|e| e.contains("promise")), "{r:?}");
    let r = refactor("a.js", "function T() {}\nObject.defineProperty(T.prototype, \"g\", { get: function () { return 1; } });\nfunction f() {\n  const «»o = new T();\n  return o.g + o.p;\n}\n", "Destructure");
    assert!(r.as_ref().is_err_and(|e| e.contains("each time")), "{r:?}");
}

/// Issue 291.
#[test]
fn a_rename_leaves_what_a_re_export_goes_on_offering() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "target": "esnext", "moduleResolution": "bundler", "types": []}}"#),
        ("a.ts", "export function one() { return 1 }\n"),
        ("i.ts", "export { one } from \"./a\";\n"),
        ("s.ts", "export * from \"./a\";\n"),
        ("use.ts", "import { one } from \"./i\";\nimport * as ns from \"./i\";\nimport * as a from \"./a\";\nimport * as s from \"./s\";\none(); ns.one(); a.one(); s.one(); type T = typeof ns.one;\nexport async function f() {\n  const { one } = await import(\"./i\");\n  import(\"./i\").then((m) => m.one());\n  import(\"./i\").then(({ one }) => one());\n  const { one: o } = a;\n  return [one, o];\n}\nexport type U = T;\n"),
    ]);
    e.open("use.ts");
    let r = e.at("textDocument/rename", "a.ts", "one", json!({"newName": "ONE"}));
    let text = |f: &str| {
        applied(&std::fs::read_to_string(e.root.join(f)).unwrap(), &r["changes"][e.uri(f)])
    };
    assert_eq!(text("i.ts"), "export { ONE as one } from \"./a\";\n");
    let used = text("use.ts");
    assert!(used.contains("one(); ns.one(); a.ONE(); s.ONE(); type T = typeof ns.one;"), "{used}");
    assert!(used.contains("const { one } = await") && used.contains("m.one()") && used.contains("({ one }) => one()") && used.contains("const { ONE: o } = a;"), "{used}");
}

/// Issue 294: without types only what is plain to see.
#[test]
fn plain_javascript_that_always_throws_is_told() {
    let code = "\
class O { constructor(a) { this.x = a } static s() {} }
O(); Map();
const q = undefined; q.x;
const [x] = 5; for (const y of 5) {}
const s = 1; s();
new (() => 1)();
x1; let x1 = 1;
1n + 1;
class C extends O { constructor() { this.x = 1 } }
new RegExp(\"(\");
const ob = { a: 1 }; for (const k of ob) ob();
E1; class E1 {}
";
    let fine = "\
class O { constructor(a) { this.x = a } }
class D extends O { constructor() { return {}; } }
class E extends O { constructor() { throw new Error(\"abstract\"); } }
let z = 1; z = () => 2; z();
function later() { return t2; } const t2 = 1; later();
const m = new Map(); for (const [a, b] of m) z(a, b);
const f = function () { this.a = 1; }; new f();
const w = {}; w[Symbol.iterator] = function* () {}; for (const v of w) z(v);
new RegExp(\"[\\\\w-]+\", \"g\"); new RegExp(z);
const nn = null; nn?.y;
";
    let mut e = Engine::on(&[("package.json", r#"{"dependencies": {"gone": "1"}}"#), ("a.js", code), ("b.js", fine)]);
    let found = errors(&mut e, "a.js");
    let lines: std::collections::BTreeSet<&str> = found.iter().map(|f| f.split(' ').next().unwrap()).collect();
    assert_eq!(lines.len(), 11, "{found:?}");
    assert_eq!(errors(&mut e, "b.js"), Vec::<String>::new());
}

#[test]
fn a_move_makes_no_files_wait_for_each_other() {
    let files = [
        ("lib.ts", "export function log(s: string) { return s; }\nexport class Thing {}\nexport function lone() { return 1; }\n"),
        ("box.ts", "import { Thing, log } from \"./lib\";\n\nexport class Box extends Thing {\n  a = log(\"a\");\n}\n"),
        ("use.ts", "import { Box } from \"./box\";\nimport { log } from \"./lib\";\nexport const use = () => [new Box(), log(\"u\")];\n"),
        ("far.ts", "import { log } from \"./lib\";\nexport const far = () => log(\"f\");\n"),
    ];
    // `lib.ts` would load `box.ts`, which extends a class of it, or `box.ts` one that is loading it.
    let lib = [files[0], files[1], files[2], files[3], ("late.ts", "import { log } from \"./lib\";\nimport { Box } from \"./box\";\nexport function make() { return [new Box(), log(\"m\")]; }\n")];
    let r = move_to(&lib, "late.ts", "make", "lib");
    assert!(r.as_ref().is_err_and(|e| e.contains("`box.ts` needs `Thing` of `lib.ts`")), "{r:?}");
    let r = move_to(&files, "lib.ts", "Thing", "use");
    assert!(r.as_ref().is_err_and(|e| e.contains("`box.ts` needs `Thing` of `use.ts`")), "{r:?}");
    // A circle in which the right one always comes first does no harm.
    let two = [("a.ts", "export const one = 1;\nexport function give() { return one; }\nexport const g = () => give();\n"), ("b.ts", "import { g, give } from \"./a\";\nexport const n = [g(), give()];\n")];
    move_to(&two, "a.ts", "give", "b").unwrap();
    let out = move_to(&files, "lib.ts", "Thing", "box").unwrap();
    assert!(out["box.ts"].find("class Thing").unwrap() < out["box.ts"].find("class Box").unwrap(), "{}", out["box.ts"]);
    assert!(move_to(&files, "lib.ts", "lone", "far").is_ok());
}

/// A lone `\r` is no end of a line for the core, so it must be none for the engine.
#[test]
fn a_lone_carriage_return_moves_nothing() {
    let mut e = Engine::on(&[("a.ts", "let a = 1;\r let b = a;\nexport const c: string = b;\n")]);
    assert_eq!(errors(&mut e, "a.ts"), ["2 2322"]);
}

/// Issue 286.
#[test]
fn callers_of_a_constructor_are_those_of_super_too() {
    let mut e = Engine::on(&[("a.ts", "export class C {\n  constructor(n: number) {}\n}\nclass D extends C {\n  constructor() { super(1); }\n}\nclass E extends C {}\nexport const make = () => new C(2);\nexport const other = () => new E(3);\n")]);
    for name in ["constructor(n", "C {"] {
        let item = e.at("textDocument/prepareCallHierarchy", "a.ts", name, json!({}))[0].clone();
        let found = e.ask("callHierarchy/incomingCalls", json!({"item": item}));
        let mut names: Vec<&str> = found.as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
        names.sort_unstable();
        assert_eq!(names, ["constructor", "make", "other"], "{found}");
    }
}

#[test]
fn a_config_far_away_wins_over_a_guess() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"files": [], "references": [{"path": "./src/tsconfig.node.json"}]}"#),
        ("src/tsconfig.node.json", r#"{"compilerOptions": {"composite": true}, "include": ["node"], "references": [{"path": "./tsconfig.src.json"}]}"#),
        ("src/tsconfig.src.json", r#"{"compilerOptions": {"composite": true}, "include": ["core"]}"#),
        ("src/node/n.ts", "export {};\n"),
        ("src/core/a.ts", "export const a = { b: 1 };\na.c;\n"),
        ("scripts/s.ts", "import { a } from \"../src/core/a\";\nconsole.log(a);\n"),
    ]);
    let found = e.at("textDocument/diagnostic", "src/core/a.ts", "a.c", json!({}));
    assert!(found["items"][0]["message"].as_str().is_some_and(|m| !m.contains("a guess")), "{found}");
}

#[test]
fn a_method_takes_a_mapped_type_along_without_its_key() {
    let code = "class C {\n  f<A extends string, N extends { a: 1 } & { [K in A]: number[] }>(n: N, a: A) {\n    return «n[a].map((x) => x + n.a)»;\n  }\n}\n";
    let out = refactor("a.ts", code, "Extract to method").unwrap();
    assert!(out.contains("<N extends { a: 1 } & { [K in A]: number[] }, A extends string>("), "{out}");
}

#[test]
fn a_name_out_of_an_unknown_object_is_declared_where_it_stands() {
    let mut e = Engine::on(&[("a.ts", "declare const v: any;\nexport const { payload } = v;\n")]);
    let found = e.at("textDocument/definition", "a.ts", "payload", json!({}));
    assert_eq!(found[0]["range"]["start"], json!({"line": 1, "character": 15}), "{found}");
}

#[test]
fn a_type_is_extracted_with_the_type_parameters_it_needs() {
    let alias = "Extract to type alias";
    let out = refactor("a.ts", "/** Docs. */\nexport function f<T extends string, U>(a: «{ k: T }», b: U) {\n  return [a, b];\n}\n", alias).unwrap();
    assert_eq!(out, "type fresh<T extends string> = { k: T };\n\n/** Docs. */\nexport function f<T extends string, U>(a: fresh<T>, b: U) {\n  return [a, b];\n}\n");
    let out = refactor("a.ts", "export const a: «{\n  b: number;\n}» = { b: 1 };\n", "Extract to interface").unwrap();
    assert_eq!(out, "interface fresh {\n  b: number;\n}\n\nexport const a: fresh = { b: 1 };\n");
    let refused = |code: &str| refactor("a.ts", code, alias).unwrap_err();
    assert!(refused("export type P<T> = { [K in «keyof T»]: T[K] };\n").contains("readonly"));
    assert!(refused("export type E<T> = T extends («infer U»)[] ? U : never;\n").contains("infer"));
    assert!(refused("export function f(a: number, b: «typeof a») { return a + b; }\n").contains("`a` is declared inside"));
}

#[test]
fn functions_change_their_form_when_nothing_else_changes() {
    let ok = |code: &str, title: &str, expected: &str| assert_eq!(refactor("a.tsx", code, title).unwrap(), expected, "{title}: {code}");
    let arrow = "Convert to arrow function";
    let named = "Convert to function declaration";
    ok("export async function «»f<T>(a: T): Promise<T> { return a; }\nf(1);\n", arrow, "export const f = async <T,>(a: T): Promise<T> => { return a; };\nf(1);\n");
    ok("export const a = [1].map(«»function (x) { return x; });\n", arrow, "export const a = [1].map((x) => { return x; });\n");
    ok("export const a = «»function () { return 1; } as () => unknown;\n", arrow, "export const a = (() => { return 1; }) as () => unknown;\n");
    ok("export const «»f = async (a = 1) => ({ a }); // x\n", named, "export async function f(a = 1) {\n    return { a };\n} // x\n");
    ok("const «»f = function* (a: number) { yield a; };\n", named, "function* f(a: number) { yield a; }\n");
    ok("export const f = <T,>(a: T): T[] «»=> {\n  return [a];\n};\n", named, "export function f<T,>(a: T): T[] {\n  return [a];\n}\n");
    let refused = |code: &str, title: &str| refactor("a.ts", code, title).unwrap_err();
    assert!(refused("f();\nfunction «»f() {}\n", arrow).contains("line 1 uses it before"));
    assert!(refused("function «»f(this: Date) { return this; }\n", arrow).contains("its own `this`"));
    assert!(refused("function «»f(n: number) { if (n) f(n - 1); return 0; }\n", arrow).contains("return type"));
    assert!(refused("function «»f() {}\nnew (f as any)();\nf.prototype;\n", arrow).contains("prototype"));
    assert!(refused("export class A { m() { const «»f = () => this; return f; } }\n", named).contains("code around it"));
    assert!(refused("const «»f: () => void = () => {};\n", named).contains("type of its own"));
    assert!(refused("export function g(a?: { b: number }) {\n  if (!a) return;\n  const «»f = () => a.b;\n  return f;\n}\n", named).contains("known about `a`"));
    assert_eq!(refactor("a.ts", "export const «»f = (n: number) => { throw new Promise(() => n); };\n", named).unwrap(), "export function f(n: number): never { throw new Promise(() => n); }\n");
}

#[test]
fn conditions_become_optional_chains() {
    let title = "Convert to optional chain";
    let ok = |code: &str, expected: &str| {
        let head = "declare const a: { b?: { c(): number; d: string[]; e?: () => void }; n: number | null } | undefined;\n";
        assert_eq!(refactor("a.ts", &format!("{head}{code}"), title).unwrap(), format!("{head}{expected}"), "{code}");
    };
    ok("export const x = a «»&& a.b && a.b.c();\n", "export const x = a?.b?.c();\n");
    ok("export const x = a && a.b && a.b.«»d[0].length;\n", "export const x = a?.b?.d[0].length;\n");
    ok("if (1 && a?.b «»&& a.b.e && a.b.e()) {}\n", "if (1 && a?.b?.e?.()) {}\n");
    ok("export const x = a «»? a.b : undefined;\n", "export const x = a?.b;\n");
    ok("export const x = a?.b «»&& a.b[\"d\"];\n", "export const x = a?.b?.[\"d\"];\n");
    let refused = |code: &str| refactor("a.ts", code, title).unwrap_err();
    assert!(refused("declare const s: string | undefined;\nexport const n = s «»&& s.length;\n").contains("empty"));
    assert!(refused("declare const s: { a: 1 } | null;\nexport const n = s «»&& s.a;\n").contains("null"));
}

#[test]
fn a_property_gets_accessors() {
    let title = "Convert to getter and setter";
    let ok = |code: &str, expected: &str| assert_eq!(refactor("a.ts", code, title).unwrap(), expected, "{code}");
    ok(
        "export class A {\n  protected «»x?: number = 1; // one\n  constructor() {\n    this.x = 2;\n  }\n}\n",
        "export class A {\n  private _x?: number = 1; // one\n  protected get x(): number | undefined {\n    return this._x;\n  }\n  protected set x(value: number | undefined) {\n    this._x = value;\n  }\n  constructor() {\n    this._x = 2;\n  }\n}\n",
    );
    ok("export class A {\n  static readonly «»x = 1;\n}\n", "export class A {\n  private static readonly _x = 1;\n  static get x() {\n    return A._x;\n  }\n}\n");
    assert!(refactor("a.ts", "class A { x = 1; }\nexport class B extends A {\n  «»x = 2;\n}\n", title).unwrap_err().contains("parent"));
}

#[test]
fn code_is_converted_to_its_other_forms() {
    let ok = |code: &str, title: &str, expected: &str| assert_eq!(refactor("a.tsx", code, title).unwrap(), expected, "{title}: {code}");
    ok("export const «»f = async (a: number) => [a];\n", "Write out the return type", "export const f = async (a: number): Promise<number[]> => [a];\n");
    ok("export function «»f(a = (1) /* ) */) { return { a }; }\n", "Write out the return type", "export function f(a = (1) /* ) */): { a: number; } { return { a }; }\n");
    ok("[1].map(a «»=> () => a);\n", "Write out the return type", "[1].map((a): (() => number) => () => a);\n");
    ok("export const «»f = (a: unknown) => typeof a === \"string\";\n", "Write out the return type", "export const f = (a: unknown): a is string => typeof a === \"string\";\n");
    ok("import { run } from \"./lib\";\nexport const «»f = () => run({ kind: \"a\" });\n", "Write out the return type", "import { run } from \"./lib\";\nimport type { Options } from \"./lib\";\nexport const f = (): Options => run({ kind: \"a\" });\n");
    ok("export const f = () «»=> ({ a: 1 });\n", "Add braces", "export const f = () => {\n    return { a: 1 };\n};\n");
    ok("export const f = () «»=> {\n  return { a: 1 }.a;\n};\n", "Remove braces", "export const f = () => ({ a: 1 }.a);\n");
    ok("declare const a: number;\nexport const s = 1 + a + \" it's `\" + «»(a + 1) + '${\"';\n", "Convert to template", "declare const a: number;\nexport const s = `${1 + a} it's \\`${a + 1}\\${\"`;\n");
    ok("import * as «»lib from \"./lib\";\nexport const run = (o: lib.Options) => lib.run(o);\n", "Convert namespace import", "import { type Options, run as libRun } from \"./lib\";\nexport const run = (o: Options) => libRun(o);\n");
    ok("import { run, type Options as «»O } from \"./lib\";\nexport const a = (o: O) => ({ run, b: run(o) });\n", "Convert named imports", "import * as fresh from \"./lib\";\nexport const a = (o: fresh.Options) => ({ run: fresh.run, b: fresh.run(o) });\n");
    let refused = |code: &str, title: &str| refactor("a.ts", code, title).unwrap_err();
    assert!(refused("export function «»f() { class A { private a = 1 } return new A(); }\n", "Write out").contains("can't be used there"));
    assert!(refused("export const f = () «»=> { return /* why */ 1; };\n", "Remove braces").contains("comments"));
    assert!(refused("import * as «»lib from \"./lib\";\nexport const a = { lib };\n", "Convert namespace").contains("line 2 uses `lib` as a whole"));
    assert!(refused("import { «»run } from \"./lib\";\nexport { run };\n", "Convert named imports").contains("line 2 exports"));
}

#[test]
fn chains_of_promises_become_async_functions() {
    let ok = |body: &str, expected: &str| {
        let lib = "declare const get: (a: string) => Promise<{ json(): Promise<number[]>; ok: boolean }>;\ndeclare const log: (a: unknown) => void;\n";
        assert_eq!(refactor("a.ts", &format!("{lib}{body}"), "Convert to async").unwrap(), format!("{lib}{expected}"));
    };
    ok(
        "export function «»load(url: string) {\n  return get(url).then(r => r.json()).then(all => all.length);\n}\n",
        "export async function load(url: string) {\n  const r = await get(url);\n  const all = await r.json();\n  return all.length;\n}\n",
    );
    ok(
        "export const «»load = (url: string): Promise<number> => get(url).then((r) => {\n  // Why.\n  if (!r.ok) throw new Error(url);\n  return r.json();\n}).then(([a]) => a);\n",
        "export const load = async (url: string): Promise<number> => {\n  const r = await get(url);\n  // Why.\n  if (!r.ok) throw new Error(url);\n  const [a] = await r.json();\n  return a;\n};\n",
    );
    ok(
        "export class A {\n  «»load(r: string) {\n    if (!r) return Promise.resolve(false);\n    if (r > \"a\")\n      return get(r).then(r => r.ok);\n    return get(r).then(r => { r = r; return r.ok; }).catch(e => { log(e); return false; }).finally(() => log(1));\n  }\n}\n",
        "export class A {\n  async load(r: string) {\n    if (!r) return Promise.resolve(false);\n    if (r > \"a\") {\n      const r2 = await get(r);\n      return r2.ok;\n    }\n    try {\n      let r3 = await get(r);\n      r3 = r3; return r3.ok;\n    } catch (e: any) {\n      log(e); return false;\n    } finally {\n      log(1);\n    }\n  }\n}\n",
    );
    ok(
        "declare const save: (a: unknown) => Promise<string>;\nexport function «»both(a: string) {\n  if (a) {\n    return get(a).then(x => { log(x); });\n  }\n  return get(a).catch(() => null).then(x => save(x)).then(save).then(log);\n}\n",
        "declare const save: (a: unknown) => Promise<string>;\nexport async function both(a: string) {\n  if (a) {\n    const x = await get(a);\n    log(x);\n    return;\n  }\n  let x;\n  try {\n    x = await get(a);\n  } catch {\n    x = null;\n  }\n  const result = await save(x);\n  return log(await save(result));\n}\n",
    );
    let refused = |code: &str| refactor("a.ts", &format!("declare const p: Promise<number>;\n{code}"), "Convert to async").unwrap_err();
    assert!(refused("export function «»f() { try { return p.then(a => a); } catch { return p; } }\n").contains("in a `try`"));
    assert!(refused("export const «»f = (b: boolean) => { if (b) return 1; return p.then(a => a); };\n").contains("always returns a `Promise`"));
    assert!(refused("export const «»f = () => p.then(a => { if (a) return 1; return 2; }).then(b => b);\n").contains("returns before the end"));
}

#[test]
fn code_is_found_and_replaced_by_its_shape() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "target": "esnext", "module": "esnext"}}"#),
        ("lib.ts", "export const isEmpty = (a: unknown[]) => a.length === 0;\nexport const none = (a: unknown[], b = 0) => a.length === b;\nexport const other = 1;\n"),
        ("a.ts", "import { isEmpty } from \"./lib\";\nexport const f = (x: number[] | null) => isEmpty(x || []) && !isEmpty([isEmpty([])]);\n"),
        ("b.ts", "import { isEmpty, other } from './lib'\nexport const g = [other, isEmpty(\n  [1], // one\n), isEmpty(/* two */ [2])]\n"),
        ("c.ts", "function isEmpty(a: unknown[]) { return !a }\nexport const h = isEmpty([]);\nexport const s = (a: string, b: number[]) => a.indexOf(\"x\") !== -1 || b.indexOf(1) !== -1;\n"),
        ("d.ts", "import { none } from \"./lib\";\nexport const n = none([]);\n"),
    ]);
    let root = e.root.clone();
    let mut run = |task: &str, args: &[&str]| e.ask("semadex/task", json!({"task": task, "args": args, "cwd": root}));
    let found = run("find", &["isEmpty($a)"]);
    let text = found["text"].as_str().unwrap();
    assert!(text.contains("a.ts:2:42  isEmpty(x || [])") && text.contains("`isEmpty` has 2 meanings here:\n  c.ts:1, in 1 place: --at c.ts\n  lib.ts:1, in 5 places: --at a.ts"), "{text}");
    assert_eq!(run("find", &["isEmpty($a)", "--at", "c.ts"])["data"]["count"], 1);
    assert_eq!(run("find", &["$a.indexOf($b) !== -1"])["data"]["count"], 2);
    assert_eq!(run("find", &["$a.indexOf($b) !== -1", "--where", "a=string"])["data"]["matches"][0]["text"], "a.indexOf(\"x\") !== -1");
    let done = run("replace", &["isEmpty($a)", "none($a)", "--at", "a.ts", "--apply"]);
    let text = done["text"].as_str().unwrap();
    assert!(text.contains("no new errors") && text.contains("b.ts:4: there is a comment in it"), "{text}");
    let read = |f: &str| std::fs::read_to_string(e.root.join(f)).unwrap();
    assert_eq!(read("a.ts"), "import { none } from \"./lib\";\nexport const f = (x: number[] | null) => none(x || []) && !none([none([])]);\n");
    assert_eq!(read("b.ts"), "import { isEmpty, other, none } from './lib'\nexport const g = [other, none([1], // one\n), isEmpty(/* two */ [2])]\n");
    let mut run = |task: &str, args: &[&str]| e.ask("semadex/task", json!({"task": task, "args": args, "cwd": root}));
    run("replace", &["none($a)", "$a.length === 0", "a.ts", "--apply"]);
    run("replace", &["export const s = $f;", "", "--apply"]);
    let read = |f: &str| std::fs::read_to_string(e.root.join(f)).unwrap();
    assert_eq!(read("a.ts"), "export const f = (x: number[] | null) => (x || []).length === 0 && !([[].length === 0].length === 0);\n");
    assert_eq!(read("c.ts"), "function isEmpty(a: unknown[]) { return !a }\nexport const h = isEmpty([]);\n");
}

#[test]
fn an_export_changes_its_form_everywhere() {
    let convert = |files: &[(&str, &str)], name: &str| across(files, "a.ts", name, "Convert", "made");
    let files = [
        ("a.ts", "export default function go() { return 1; }\nexport const other = 2;\n"),
        ("b.ts", "import go, { other } from \"./a\";\nexport { default } from \"./a\";\nexport const b = go() + other;\n"),
        ("c.ts", "import run, * as all from \"./a\";\nexport { default as x } from \"./a\";\nexport const c = [run(), all.default(), all.other];\n"),
    ];
    let named = convert(&files, "go").unwrap();
    assert_eq!(named["a.ts"], "export function go() { return 1; }\nexport const other = 2;\n");
    assert_eq!(named["b.ts"], "import { go, other } from \"./a\";\nexport { go as default } from \"./a\";\nexport const b = go() + other;\n");
    assert_eq!(named["c.ts"], "import * as all from \"./a\";\nimport { go as run } from \"./a\";\nexport { go as x } from \"./a\";\nexport const c = [run(), all.go(), all.other];\n");
    let files: Vec<(&str, &str)> = named.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
    let back = convert(&files, "go").unwrap();
    assert_eq!(back["a.ts"], "export default function go() { return 1; }\nexport const other = 2;\n");
    assert_eq!(back["b.ts"], "import go, { other } from \"./a\";\nexport { default } from \"./a\";\nexport const b = go() + other;\n");
    let unnamed = convert(&[("a.ts", "export default async () => 1;\n"), ("b.ts", "import type x from \"./a\";\nexport type T = typeof x;\n")], "default").unwrap();
    assert_eq!(unnamed["a.ts"], "export const made = async () => 1;\n");
    assert_eq!(unnamed["b.ts"], "import type { made as x } from \"./a\";\nexport type T = typeof x;\n");
    let constant = convert(&[("a.ts", "export const n = 1;\n"), ("b.ts", "import { type n } from \"./a\";\nexport type T = typeof n;\n")], "n = ").unwrap();
    assert_eq!(constant["a.ts"], "const n = 1;\nexport default n;\n");
    assert_eq!(constant["b.ts"], "import type n from \"./a\";\nexport type T = typeof n;\n");
    let bare = convert(&[("a.ts", "export const n = { a: 1 }\n;(n as any).a = 2\n"), ("b.ts", "import { n } from \"./a\"\nn.a\n")], "n = ").unwrap();
    assert_eq!(bare["a.ts"], "const n = { a: 1 }\nexport default n\n;(n as any).a = 2\n");
    let lazy = convert(&[("a.ts", "export default 1;\n"), ("b.ts", "export const b = import(\"./a\");\n")], "default");
    assert!(lazy.unwrap_err().contains("line 1 uses the module as a whole"));
    assert!(convert(&[("a.ts", "export default 1;\n")], "default").unwrap_err().contains("no file here imports it"));
}

#[test]
fn quick_fixes_follow_the_settings_of_the_project() {
    let config = r#"{"compilerOptions": {"strict": true, "module": "node16", "noPropertyAccessFromIndexSignature": true, "allowUnreachableCode": false}}"#;
    let mut e = Engine::on(&[("tsconfig.json", config), ("package.json", r#"{"type": "module"}"#), ("lib/index.ts", "export const go = 1;\n")]);
    let cases = [
        ("Name the file", "export * from \"./lib\";\n", "export * from \"./lib/index.js\";\n"),
        ("Read it as", "declare const a: { [k: string]: number };\nexport const b = a.c;\n", "declare const a: { [k: string]: number };\nexport const b = a[\"c\"];\n"),
        ("Remove what never", "export function f() {\n  return 1;\n  f();\n}\n", "export function f() {\n  return 1;\n}\n"),
    ];
    for (i, (title, source, expected)) in cases.into_iter().enumerate() {
        let file = format!("case{i}.ts");
        std::fs::write(e.root.join(&file), source).unwrap();
        e.open(&file);
        let uri = e.uri(&file);
        let problems = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].take();
        let d = &problems[0];
        let actions = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": d["range"], "context": {"diagnostics": [d], "only": ["quickfix"]}}));
        let action = actions.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().starts_with(title)).unwrap_or_else(|| panic!("{title}: {problems} {actions}"));
        assert_eq!(applied(source, &action["edit"]["changes"][&uri]), expected);
    }
}

/// Each case: the title of a fix, code with an error, and the code once it is repaired.
fn repairs(e: &mut Engine, ending: &str, cases: &[(&str, String, String)]) {
    let mut wrong = String::new();
    for (i, (title, source, expected)) in cases.iter().enumerate() {
        let file = format!("case{i}.{ending}");
        std::fs::write(e.root.join(&file), source).unwrap();
        e.open(&file);
        let uri = e.uri(&file);
        let problems = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].take();
        let mut titles = Vec::new();
        let mut out = None;
        for d in problems.as_array().unwrap() {
            let actions = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": d["range"], "context": {"diagnostics": [d], "only": ["quickfix"]}}));
            for a in actions.as_array().into_iter().flatten() {
                let t = a["title"].as_str().unwrap();
                titles.push(t.to_owned());
                if t.starts_with(title) && out.is_none() {
                    let changes = a["edit"]["changes"].as_object().unwrap();
                    let (file, edits) = changes.iter().next().unwrap();
                    let before = if *file == uri { source.clone() } else { std::fs::read_to_string(e.root.join(file.rsplit('/').next().unwrap())).unwrap() };
                    out = Some(applied(&before, edits));
                }
            }
        }
        if out.as_ref() != Some(expected) {
            wrong += &format!("{title}\n  offered {titles:?} for {problems}\n  got  {out:?}\n  want {expected:?}\n");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn quick_fixes_that_only_typescript_6_had() {
    let base = r#""strict": true, "target": "esnext", "module": "esnext", "moduleResolution": "bundler", "experimentalDecorators": true, "jsx": "preserve", "types": [], "exactOptionalPropertyTypes": true"#;
    let config = format!(r#"{{"compilerOptions": {{{base}}}}}"#);
    let mut e = Engine::on(&[
        ("tsconfig.json", &config),
        ("jsx.d.ts", "declare namespace JSX { interface IntrinsicElements { [k: string]: any } interface Element {} }\n"),
        ("own.ts", "import \"./jsx\";\n\n/** Goes. */\nfunction go() {}\nconst a = 1, b = 2;\nexport const x = [go, a, b];\n"),
        ("star.ts", "export default function star() {}\n"),
    ]);
    let cases = [
        ("Make the file a module", "const zero = await 1;\nconsole.log(zero);\n", "const zero = await 1;\nconsole.log(zero);\n\nexport {};\n"),
        ("Call the decorator", "const d = () => (a: Function) => {};\n@d\nexport class A {}\n", "const d = () => (a: Function) => {};\n@d()\nexport class A {}\n"),
        ("Write `string | undefined`", "export let a: string? = undefined;\n", "export let a: string | undefined = undefined;\n"),
        ("Write `P in K`", "type K = \"a\" | \"b\";\nexport type M = { [K]: 1 };\n", "type K = \"a\" | \"b\";\nexport type M = { [P in K]: 1 };\n"),
        ("Write `arg0: string`", "export type F = (string) => void;\n", "export type F = (arg0: string) => void;\n"),
        ("Read the type with", "interface A { b: { c: 1 } }\nexport type T = A.b.c;\n", "interface A { b: { c: 1 } }\nexport type T = A[\"b\"][\"c\"];\n"),
        ("Make it a mapped type", "type K = \"a\" | \"b\";\nexport type M = { [k: K]: 1 };\n", "type K = \"a\" | \"b\";\nexport type M = { [k in K]: 1 };\n"),
        ("Let `T` extend `string`", "type S<A extends string> = A;\nexport type M<T> = S<T>;\n", "type S<A extends string> = A;\nexport type M<T extends string> = S<T>;\n"),
        ("Convert to arrow function", "export class A {\n  n = 1;\n  m() {\n    [1].forEach(function (x) { this.n = x; });\n  }\n}\n", "export class A {\n  n = 1;\n  m() {\n    [1].forEach((x) => { this.n = x; });\n  }\n}\n"),
        ("Put the mark at", "export type T = [a: string?];\n", "export type T = [a?: string];\n"),
        ("Put the mark at", "export type T = [a: ...string[]];\n", "export type T = [...a: string[]];\n"),
        ("Return the last value", "export function f(): number {\n  1 + 1;\n}\n", "export function f(): number {\n  return 1 + 1;\n}\n"),
        ("Return the last value", "export const f: () => number = () => {\n  Math.random();\n};\n", "export const f: () => number = () => {\n  return Math.random();\n};\n"),
        ("Add `new`", "class A {}\nexport const a = A();\n", "class A {}\nexport const a = new A();\n"),
        ("Add the parameter `n: number`", "function f() {}\nexport const n = 1;\nf(n);\n", "function f(n: number) {}\nexport const n = 1;\nf(n);\n"),
        ("Add the parameter `arg1?: string`", "export function f(a: number) {}\nf(1, \"\");\n", "export function f(a: number, arg1?: string) {}\nf(1, \"\");\n"),
        ("Say that the promise", "export const p = new Promise(r => r());\n", "export const p = new Promise<void>(r => r());\n"),
        ("Call `super()` first", "class A {}\nexport class B extends A {\n  n: number;\n  constructor() {\n    this.n = 1;\n    super();\n  }\n}\n", "class A {}\nexport class B extends A {\n  n: number;\n  constructor() {\n    super();\n    this.n = 1;\n  }\n}\n"),
        ("Use `Number.isNaN`", "export const f = (a: number) => a !== NaN;\n", "export const f = (a: number) => !Number.isNaN(a);\n"),
        ("Write `:`", "export const a = { b = 1 };\n", "export const a = { b: 1 };\n"),
        ("Change `extends` to", "interface I {}\nexport class A extends I {}\n", "interface I {}\nexport class A implements I {}\n"),
        ("Change `extends` to", "interface I {}\ninterface J {}\nexport class A extends I implements J {}\n", "interface I {}\ninterface J {}\nexport class A implements I, J {}\n"),
        ("Change `implements` to", "class I { a = 1 }\nexport class A implements I {}\n", "class I { a = 1 }\nexport class A extends I {}\n"),
        ("Add `this.`", "export class A {\n  #a = 1;\n  m() { return #a; }\n}\n", "export class A {\n  #a = 1;\n  m() { return this.#a; }\n}\n"),
        ("Add `typeof`", "export type T = import(\"./own\");\n", "export type T = typeof import(\"./own\");\n"),
        ("Leave out the", "class A { get b() { return 1; } }\nexport const b = new A().b();\n", "class A { get b() { return 1; } }\nexport const b = new A().b;\n"),
        ("Write two imports", "import type own, { x } from \"./own\";\nexport type T = [typeof own, typeof x];\n", "import type own from \"./own\";\nimport type { x } from \"./own\";\nexport type T = [typeof own, typeof x];\n"),
        ("Write `,`", "export const a = {\n  b: 1\n  c: 2\n};\n", "export const a = {\n  b: 1,\n  c: 2\n};\n"),
        ("Write `,`", "export const a = {\n  b: 1;\n  c: 2\n};\n", "export const a = {\n  b: 1,\n  c: 2\n};\n"),
        ("Declare `a` with `const`", "a = 1;\nexport const b = [a];\n", "const a = 1;\nexport const b = [a];\n"),
        ("Declare `a` with `let`", "a = 1;\na++;\nexport {};\n", "let a = 1;\na++;\nexport {};\n"),
        ("Declare `a` with `const`", "for (a of [1]) console.log(a);\nexport {};\n", "for (const a of [1]) console.log(a);\nexport {};\n"),
        ("Give `a` the type `string | number`", "let a;\nexport const f = () => a;\na = 1;\na = \"\";\n", "let a: string | number;\nexport const f = () => a;\na = 1;\na = \"\";\n"),
        ("Give `a` the type `number`", "export class A {\n  a;\n  m() { this.a = 1; }\n}\n", "export class A {\n  a: number;\n  m() { this.a = 1; }\n}\n"),
        ("Let the property be", "interface A { b?: string }\nexport const f = (a: A) => { a.b = undefined; };\n", "interface A { b?: string | undefined }\nexport const f = (a: A) => { a.b = undefined; };\n"),
        ("Import what the module exports", "import * as star from \"./star\";\nstar();\n", "import star from \"./star\";\nstar();\n"),
        ("Add `await`", "declare const p: Promise<{ a: number }>;\nexport const f = async () => p.a;\n", "declare const p: Promise<{ a: number }>;\nexport const f = async () => (await p).a;\n"),
        ("Add `await`", "declare const p: Promise<number>;\nexport async function f() {\n  const n: number = p;\n  return n;\n}\n", "declare const p: Promise<number>;\nexport async function f() {\n  const n: number = await p;\n  return n;\n}\n"),
        ("Add `await`", "declare const p: Promise<number>;\nexport const f = async () => Math.abs(p);\n", "declare const p: Promise<number>;\nexport const f = async () => Math.abs(await p);\n"),
        ("Add `await`", "declare const p: Promise<number>;\nexport const f = async () => p * 2;\n", "declare const p: Promise<number>;\nexport const f = async () => await p * 2;\n"),
        ("Add `await`", "declare const p: Promise<number>;\nexport const f = async () => 1 < p;\n", "declare const p: Promise<number>;\nexport const f = async () => 1 < await p;\n"),
        ("Add `await`", "declare const p: Promise<number[]>;\nexport async function f() {\n  for (const a of p) console.log(a);\n}\n", "declare const p: Promise<number[]>;\nexport async function f() {\n  for (const a of await p) console.log(a);\n}\n"),
        ("Make the function async", "export const f: () => Promise<number> = () => 1;\n", "export const f: () => Promise<number> = async () => 1;\n"),
        ("Export `go` from own.ts", "import { go } from \"./own\";\ngo();\n", "import \"./jsx\";\n\n/** Goes. */\nexport function go() {}\nconst a = 1, b = 2;\nexport const x = [go, a, b];\n"),
        ("Export `b` from own.ts", "import { b } from \"./own\";\nb;\n", "import \"./jsx\";\n\n/** Goes. */\nfunction go() {}\nconst a = 1, b = 2;\nexport const x = [go, a, b];\n\nexport { b };\n"),
        ("Change to `getSize`", "class A { getSize() {} }\nexport class B extends A {\n  override getSise() {}\n}\n", "class A { getSize() {} }\nexport class B extends A {\n  override getSize() {}\n}\n"),
    ];
    let cases = cases.map(|(t, a, b)| (t, a.to_owned(), b.to_owned()));
    repairs(&mut e, "ts", &cases);
    let cases = [
        ("Put the elements in", "export const a = <a /><b />;\n", "export const a = <><a /><b /></>;\n"),
        ("Put the elements in", "export const a = (\n  <a>1</a>\n  <b />\n);\n", "export const a = (\n  <>\n    <a>1</a>\n    <b />\n  </>\n);\n"),
        ("Write it as a string", "export const a = <a>1 > 2</a>;\n", "export const a = <a>1 {\">\"} 2</a>;\n"),
    ];
    repairs(&mut e, "tsx", &cases.map(|(t, a, b)| (t, a.to_owned(), b.to_owned())));

    let config = r#"{"compilerOptions": {"strict": true, "target": "esnext", "module": "esnext", "allowJs": true, "checkJs": true, "noUnusedParameters": true, "noUnusedLocals": true}}"#;
    let mut e = Engine::on(&[("tsconfig.json", config)]);
    let cases = [
        ("Remove", "export function f<T>(): void {}\n", "export function f(): void {}\n"),
        ("Remove", "export function f<T, U>(): void {}\n", "export function f(): void {}\n"),
    ];
    repairs(&mut e, "ts", &cases.map(|(t, a, b)| (t, a.to_owned(), b.to_owned())));
    let config = r#"{"compilerOptions": {"strict": true, "target": "esnext", "module": "esnext", "allowJs": true, "checkJs": true}}"#;
    let mut e = Engine::on(&[("tsconfig.json", config)]);
    let cases = [
        ("Rename `a` to `b`", "/**\n * @param {number} a The one.\n */\nexport function f(b) {}\n", "/**\n * @param {number} b The one.\n */\nexport function f(b) {}\n"),
        ("Remove the comment for `a`", "/**\n * @param {number} a The one.\n *   And more.\n * @param {number} b\n */\nexport const f = (b) => {};\n", "/**\n * @param {number} b\n */\nexport const f = (b) => {};\n"),
    ];
    repairs(&mut e, "js", &cases.map(|(t, a, b)| (t, a.to_owned(), b.to_owned())));
}

#[test]
fn quick_fixes_repair_the_error_they_belong_to() {
    let config = r#"{"compilerOptions": {"strict": true, "target": "esnext", "module": "esnext", "verbatimModuleSyntax": true, "noImplicitOverride": true, "allowUnusedLabels": false, "noUnusedLocals": true, "noUnusedParameters": true}}"#;
    let mut e = Engine::on(&[("tsconfig.json", config), ("lib.ts", "export interface Options { kind: string; size: number; tags: string[]; run(a: string): void }\nexport class Total { x = 1 }\nexport const go = () => 1;\n")]);
    let lib = "import { go } from \"./lib\";\ngo();\n";
    let cases: Vec<(&str, String, String)> = [
        ("Change to `length`", "export const n = [1].lenght;\n", "export const n = [1].length;\n"),
        ("Change to `Total`", "import { Totl } from \"./lib\";\nexport const t = [Totl, { Totl }];\n", "import { Total } from \"./lib\";\nexport const t = [Total, { Totl: Total }];\n"),
        ("Change to \"right\"", "export const a: \"left\" | \"right\" = \"rigth\";\n", "export const a: \"left\" | \"right\" = \"right\";\n"),
        ("Make the function async", "export class A {\n  static f(): number {\n    return await 1;\n  }\n}\n", "export class A {\n  static async f(): Promise<number> {\n    return await 1;\n  }\n}\n"),
        ("Import or export it as a type", "import { Options } from \"./lib\";\nexport let o: Options;\n", "import { type Options } from \"./lib\";\nexport let o: Options;\n"),
        ("Call `super()` first", "class A {}\nexport class B extends A {\n  constructor() {}\n}\n", "class A {}\nexport class B extends A {\n  constructor() {\n    super();\n  }\n}\n"),
        ("Say that `a`", "export class A {\n  a: number;\n}\n", "export class A {\n  a!: number;\n}\n"),
        ("Let `a` be", "export class A {\n  a: () => void;\n}\n", "export class A {\n  a: (() => void) | undefined;\n}\n"),
        ("Change `const` to `let`", "export function f() {\n  const a = 1;\n  a = 2;\n  return a;\n}\n", "export function f() {\n  let a = 1;\n  a = 2;\n  return a;\n}\n"),
        ("Call the function", "declare function ok(): boolean;\nexport const a = () => { if (ok) return 1; return 2; };\n", "declare function ok(): boolean;\nexport const a = () => { if (ok()) return 1; return 2; };\n"),
        ("Add `override`", "class A { m() {} }\nexport class B extends A {\n  public async m() {}\n}\n", "class A { m() {} }\nexport class B extends A {\n  public override async m() {}\n}\n"),
        ("Remove `override`", "class A {}\nexport class B extends A {\n  override m() {}\n}\n", "class A {}\nexport class B extends A {\n  m() {}\n}\n"),
        ("Add the missing properties", "import type { Options } from \"./lib\";\nexport const o: Options = {\n  kind: \"a\",\n};\n", "import type { Options } from \"./lib\";\nexport const o: Options = {\n  kind: \"a\",\n  size: 0,\n  tags: [],\n  run: () => { throw new Error(\"Not implemented\"); },\n};\n"),
        ("Declare property `n`", "export class A {\n  m() {\n    this.n = 1;\n  }\n}\n", "export class A {\n  private n: number;\n  m() {\n    this.n = 1;\n  }\n}\n"),
        ("Declare method `go`", "export class A {}\nconst name = \"x\";\nnew A().go(name, 1);\n", "export class A {\n    go(name: string, arg1: number): void {\n        throw new Error(\"Not implemented\");\n    }\n}\nconst name = \"x\";\nnew A().go(name, 1);\n"),
        ("Implement the inherited", "abstract class A<T> {\n  abstract n: T;\n  protected abstract f(a: T, b?: string): Promise<T>;\n}\nexport class B extends A<number> {}\n", "abstract class A<T> {\n  abstract n: T;\n  protected abstract f(a: T, b?: string): Promise<T>;\n}\nexport class B extends A<number> {\n  n: number;\n\n  protected f(a: number, b?: string): Promise<number> {\n    throw new Error(\"Not implemented\");\n  }\n}\n"),
        ("Remove unused `Total`", "import { go, Total } from \"./lib\";\ngo();\n", lib),
        ("Remove unused", "import { Total } from \"./lib\";\nimport { go } from \"./lib\";\ngo();\n", lib),
        ("Remove unused `a`", "import { go } from \"./lib\";\nconst a = go();\n", lib),
        ("Remove unused `f`", "import { go } from \"./lib\";\n\n/** Docs. */\nfunction f() {}\n\ngo();\n", "import { go } from \"./lib\";\n\ngo();\n"),
        ("Return a `Promise`", "export async function f(): number {\n  return 1;\n}\n", "export async function f(): Promise<number> {\n  return 1;\n}\n"),
        ("Import or export it as a value", "import type { Options, Total } from \"./lib\";\nexport const t = new Total();\nexport let o: Options;\n", "import { type Options, Total } from \"./lib\";\nexport const t = new Total();\nexport let o: Options;\n"),
        ("Convert through `unknown`", "export const a = \"a\" as number;\n", "export const a = \"a\" as unknown as number;\n"),
        ("Go on only when `a.b` is there", "export const f = (a: { b?: { c: number } }) => a.b.c;\n", "export const f = (a: { b?: { c: number } }) => a.b?.c;\n"),
        ("Go on only when `a.b` is there", "export const f = (a: { b?: () => number }) => a.b();\n", "export const f = (a: { b?: () => number }) => a.b?.();\n"),
        ("Go on only when `a` is there", "export const f = (a?: { c: number }) => 1 + a.c;\n", "export const f = (a?: { c: number }) => 1 + a?.c;\n"),
        ("Give `a` the type `string | number`", "const f = a => [a];\nexport const all = [f(\"\"), f(1)];\n", "const f = (a: string | number) => [a];\nexport const all = [f(\"\"), f(1)];\n"),
        ("Declare function `make`", "export const f = <A extends object, B = A>(a: A, b: B[]): A => make(a, b);\n", "export const f = <A extends object, B = A>(a: A, b: B[]): A => make(a, b);\n\nfunction make<A extends object, B>(a: A, b: B[]): A {\n    throw new Error(\"Not implemented\");\n}\n"),
        ("Declare function `make`", "export const n: number = make<string>(1);\n", "export const n: number = make<string>(1);\n\nfunction make<T>(arg0: number): number {\n    throw new Error(\"Not implemented\");\n}\n"),
        ("Declare function `make`", "const name = \"a\";\nexport const n: number = make(name, 1);\n", "const name = \"a\";\nexport const n: number = make(name, 1);\n\nfunction make(name: string, arg1: number): number {\n    throw new Error(\"Not implemented\");\n}\n"),
        ("Remove the unused label", "a: for (;;) {\n  break;\n}\nexport {};\n", "for (;;) {\n  break;\n}\nexport {};\n"),
        ("Rename unused `a`", "export const f = (a: number, b: number) => b;\n", "export const f = (_a: number, b: number) => b;\n"),
    ]
    .iter()
    .map(|(t, a, b)| (*t, a.to_string(), b.to_string()))
    .collect();
    repairs(&mut e, "ts", &cases);
}

#[test]
fn mistakes_that_only_types_show_are_warnings() {
    let config = r#"{"compilerOptions": {"strict": true, "target": "esnext", "module": "esnext"}}"#;
    let source = "declare function save(): Promise<void>;\nexport async function f(a: number[]) {\n  save();\n  // eslint-disable-next-line @typescript-eslint/no-floating-promises -- on purpose\n  save();\n  void save();\n  delete a[0];\n  if (save()) await 1;\n}\n";
    let mut e = Engine::on(&[("tsconfig.json", config), ("a.ts", source), ("b.js", "export const f = async () => {};\nf();\n")]);
    let uri = e.uri("a.ts");
    e.open("a.ts");
    e.open("b.js");
    let problems = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].take();
    let mut found: Vec<_> = problems.as_array().unwrap().iter().filter(|d| d["source"] == "lint").map(|d| (d["range"]["start"]["line"].as_u64().unwrap() + 1, d["code"].as_str().unwrap(), d["severity"].as_u64().unwrap())).collect();
    found.sort();
    assert_eq!(found, [(3, "no-floating-promises", 2), (7, "no-array-delete", 2), (8, "await-thenable", 3), (8, "no-misused-promises", 2)]);
    let d = problems.as_array().unwrap().iter().find(|d| d["code"] == "no-floating-promises").unwrap();
    let actions = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": d["range"], "context": {"diagnostics": [d], "only": ["quickfix"]}}));
    let results: Vec<String> = actions.as_array().unwrap().iter().map(|a| applied(source, &a["edit"]["changes"][&uri])).collect();
    assert!(results.iter().any(|r| *r == source.replacen("  save();", "  await save();", 1)), "{actions}");
    let js = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri("b.js")}}));
    assert!(js["items"].as_array().unwrap().iter().all(|d| d["source"] != "lint"), "{js}");
}

#[test]
fn a_package_that_nobody_declares_is_a_warning() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"name": "me", "dependencies": {"known": "1"}, "devDependencies": {"@types/typed": "1"}}"#),
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "types": []}, "include": ["src"]}"#),
        ("node_modules/known/index.d.ts", "export const a: 1;"),
        ("node_modules/@types/typed/index.d.ts", "export const b: 1;"),
        ("node_modules/@deep/hidden/index.d.ts", "export const c: 1;"),
        ("src/a.ts", "import { a } from \"known\";\nimport { b } from \"typed\";\nimport { c } from \"@deep/hidden\";\n// eslint-disable-next-line import/no-extraneous-dependencies\nexport * from \"@deep/hidden\";\nexport const x = [a, b, c];\n"),
    ]);
    e.open("src/a.ts");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri("src/a.ts")}}));
    let found: Vec<_> = r["items"].as_array().unwrap().iter().map(|d| (d["range"]["start"]["line"].as_u64().unwrap() + 1, d["code"].as_str())).collect();
    assert_eq!(found, [(3, Some("undeclared-package"))], "{r}");
}

type Files = std::collections::BTreeMap<String, String>;

fn move_to(files: &[(&str, &str)], file: &str, name: &str, to: &str) -> Result<Files, String> {
    across(files, file, name, "Move to another file", to)
}

#[test]
fn an_import_is_changed_in_a_file_of_two_projects() {
    // `a` comes first and wants file extensions, so `./x` leads nowhere there.
    let strict = r#"{"compilerOptions": {"module": "nodenext"}, "files": ["../lib/index.ts"]}"#;
    let mut e = Engine::on(&[("a/tsconfig.json", strict), ("a/package.json", r#"{"type": "module"}"#), ("package.json", r#"{"type": "module"}"#), ("lib/index.ts", "export { x } from \"./x\";\n"), ("lib/x.ts", "export const x = 1;\n"), ("tsconfig.json", r#"{"compilerOptions": {"module": "esnext", "moduleResolution": "bundler"}, "include": ["lib"]}"#)]);
    e.open("lib/x.ts");
    let place = json!({"line": 0, "character": 13});
    let r = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": e.uri("lib/x.ts")}, "range": {"start": place, "end": place}, "context": {"diagnostics": []}}));
    let action = r.as_array().unwrap().iter().find(|a| a["title"] == "Convert named export to default export").unwrap().clone();
    let r = e.ask("codeAction/resolve", action);
    let index = e.uri("lib/index.ts");
    assert_eq!(r["edit"]["changes"][&index][0]["newText"], "default as x", "{r}");
}

/// Runs a refactoring at the first `name` in `file` and gives all files as they are then, after
/// checking them.
fn across(files: &[(&str, &str)], file: &str, name: &str, title: &str, new_name: &str) -> Result<Files, String> {
    let mut all = vec![("tsconfig.json", r#"{"compilerOptions": {"strict": true, "jsx": "preserve", "target": "esnext", "module": "esnext", "moduleResolution": "bundler", "isolatedModules": true, "verbatimModuleSyntax": true}}"#)];
    all.extend(files);
    let mut e = Engine::on(&all);
    e.open(file);
    let source = files.iter().find(|f| f.0 == file).unwrap().1;
    let at = source.find(name).unwrap();
    let place = json!({"line": source[..at].matches('\n').count(), "character": at - source[..at].rfind('\n').map_or(0, |i| i + 1)});
    let r = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": e.uri(file)}, "range": {"start": place, "end": place}, "context": {"diagnostics": []}}));
    let mut action = r.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().starts_with(title)).unwrap_or_else(|| panic!("not offered: {r}")).clone();
    if let Some(reason) = action["disabled"]["reason"].as_str() {
        return Err(reason.into());
    }
    if action["data"].get("newName").is_some() {
        action["data"]["newName"] = json!(new_name);
    }
    let answer = e.answer("codeAction/resolve", action);
    if let Some(m) = answer["error"]["message"].as_str() {
        return Err(m.into());
    }
    let mut now: Files = files.iter().map(|(n, t)| (n.to_string(), t.to_string())).collect();
    let edit = &answer["result"]["edit"];
    let simple = edit["changes"].as_object().into_iter().flatten().map(|(uri, edits)| json!({"uri": uri, "edits": edits}));
    for c in edit["documentChanges"].as_array().into_iter().flatten().cloned().chain(simple) {
        let uri = c["uri"].as_str().or(c["textDocument"]["uri"].as_str()).unwrap();
        let n = uri.strip_prefix(&e.uri("")).unwrap().to_owned();
        let old = now.entry(n).or_default();
        if c["edits"].is_array() {
            *old = applied(old, &c["edits"]);
        }
    }
    let mut all: Vec<(&str, &str)> = all[..1].to_vec();
    all.extend(now.iter().map(|(n, t)| (n.as_str(), t.as_str())));
    let mut e = Engine::on(&all);
    for n in now.keys() {
        e.open(n);
        let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri(n)}}));
        let errors: Vec<_> = r["items"].as_array().unwrap().iter().filter(|d| d["severity"] == 1).collect();
        assert!(errors.is_empty(), "{n}: {errors:?}\n{now:#?}");
    }
    Ok(now)
}

#[test]
fn moved_code_takes_its_imports_along_and_importers_follow() {
    let files = [
        ("src/a.ts", "import { x, type T } from \"./x\";\nimport { y } from \"./y\";\n\nconst base = 1;\n\n/** Adds. */\nexport function add(t: T): number {\n  return t + x + base;\n}\n\nexport const twice = () => add(1) * 2 + y;\n"),
        ("src/x.ts", "export type T = number;\nexport const x = 1;\n"),
        ("src/y.ts", "export const y = 1;\n"),
        ("src/use.ts", "import { add, twice } from \"./a\";\nexport const n = add(1) + twice();\n"),
        ("src/as.ts", "import { add as plus } from \"./a\";\nexport const n = plus(1);\n"),
    ];
    let out = move_to(&files, "src/a.ts", "add", "math/add").unwrap();
    assert_eq!(out["src/math/add.ts"], "import { x, type T } from \"../x\";\nimport { base } from \"../a\";\n\n/** Adds. */\nexport function add(t: T): number {\n  return t + x + base;\n}\n");
    assert_eq!(out["src/a.ts"], "import { y } from \"./y\";\nimport { add } from \"./math/add\";\n\nexport const base = 1;\n\nexport const twice = () => add(1) * 2 + y;\n");
    assert_eq!(out["src/use.ts"], "import { twice } from \"./a\";\nimport { add } from \"./math/add\";\nexport const n = add(1) + twice();\n");
    assert_eq!(out["src/as.ts"], "import { add as plus } from \"./math/add\";\nexport const n = plus(1);\n");
    // Into a file that is there and imports it.
    let out = move_to(&files, "src/a.ts", "add", "use.ts").unwrap();
    assert_eq!(out["src/use.ts"], "import { twice } from \"./a\";\nimport { x, type T } from \"./x\";\nimport { base } from \"./a\";\nexport const n = add(1) + twice();\n\n/** Adds. */\nexport function add(t: T): number {\n  return t + x + base;\n}\n");
}

#[test]
fn a_name_is_imported_as_other_files_import_it() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "types": []}}"#),
        ("package.json", r#"{"name": "root"}"#),
        ("app/package.json", r#"{"name": "app", "dependencies": {"ui": "1"}}"#),
        // The package here and its types above it.
        ("app/node_modules/ui/package.json", r#"{"name": "ui", "version": "1.0.0", "main": "index.js"}"#),
        ("app/node_modules/ui/index.js", "exports.useRef = () => {};\n"),
        ("node_modules/@types/ui/package.json", r#"{"name": "@types/ui", "version": "1.0.0", "types": "index.d.ts"}"#),
        ("node_modules/@types/ui/index.d.ts", "export function useRef(): void;\nexport function other(): void;\n"),
        ("app/a.ts", "export const Tip = 1;\nexport interface Shape { a: number }\n"),
        ("app/b.ts", "export const Tip = 2;\n"),
        ("app/one.ts", "import { useRef } from \"ui\";\nimport { Tip } from \"./b\";\nimport type { Shape } from \"./a\";\nexport const s: Shape = { a: Tip };\nuseRef();\n"),
        ("app/new.ts", "import { other } from \"ui\";\nother();\nuseRef();\nexport const t = Tip;\nexport let s: Shape;\n"),
    ]);
    e.open("app/new.ts");
    let uri = e.uri("app/new.ts");
    let found = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    let mut first = |name: &str| {
        let is = |d: &&Value| d["message"].as_str().unwrap().contains(&format!("'{name}'"));
        let d = found["items"].as_array().unwrap().iter().find(is).unwrap();
        let context = json!({"diagnostics": [d], "only": ["quickfix"]});
        let r = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": d["range"], "context": context}));
        (r[0]["title"].as_str().unwrap_or("").to_owned(), r[0]["edit"].to_string())
    };
    let (title, edit) = first("useRef");
    assert!(title.ends_with("import from \"ui\"") && edit.contains(", useRef"), "{title} {edit}");
    assert!(first("Tip").0.ends_with("import from \"./b\""));
    let (title, edit) = first("Shape");
    assert!(title.ends_with("import from \"./a\"") && edit.contains("Shape"), "{title} {edit}");
}

#[test]
fn commonjs_code_takes_its_requires_along_and_users_follow() {
    let files = [
        ("a.js", "'use strict'\n\nconst path = require('node:path')\nconst { one, two: second } = require('./lib/n')\n\n// Adds.\nfunction add (a) {\n  return path.join(a, second)\n}\nadd.twice = true\n\nfunction rest () {\n  return one\n}\n\nmodule.exports = {\n  add,\n  rest\n}\n"),
        ("lib/n.js", "'use strict'\nexports.one = '1'\nexports.two = '2'\n"),
        ("b.js", "const { add, rest } = require('./a')\nmodule.exports = { x: add('') + rest(), y: 1 }\n"),
        ("c.js", "const a = require('./a')\nexports.z = a.add('')\n"),
        ("d.js", "const all = require('./a').add\nexports.w = all\n"),
    ];
    let out = move_to(&files, "a.js", "add", "lib/add").unwrap();
    assert_eq!(out["lib/add.js"], "'use strict'\n\nconst path = require('node:path')\nconst { two: second } = require('./n')\n\n// Adds.\nfunction add (a) {\n  return path.join(a, second)\n}\nadd.twice = true\n\nmodule.exports = { add }\n");
    assert_eq!(out["a.js"], "'use strict'\n\nconst { one } = require('./lib/n')\n\nfunction rest () {\n  return one\n}\n\nmodule.exports = {\n  rest\n}\n");
    assert_eq!(out["b.js"], "const { rest } = require('./a')\nconst { add } = require('./lib/add')\nmodule.exports = { x: add('') + rest(), y: 1 }\n");
    assert_eq!(out["c.js"], "const { add } = require('./lib/add')\nexports.z = add('')\n");
    assert_eq!(out["d.js"], "const all = require('./lib/add').add\nexports.w = all\n");
    // Into a file that is there, and that used it.
    let out = move_to(&files, "a.js", "add", "b").unwrap();
    assert!(out["b.js"].starts_with("const { rest } = require('./a')\nconst path = require('node:path')\nconst { two: second } = require('./lib/n')\n\n// Adds.\nfunction add"), "{}", out["b.js"]);
    assert!(out["b.js"].ends_with("module.exports = { x: add('') + rest(), y: 1, add }\n"), "{}", out["b.js"]);
    // A file that passes the whole module on still finds everything there.
    let mut more = files.to_vec();
    more.push(("e.js", "const a = require('./a')\nmodule.exports = Object.keys(a)\n"));
    let out = move_to(&more, "a.js", "add", "add").unwrap();
    assert!(out["a.js"].contains("const { add } = require('./add')\n") && out["a.js"].contains("  add,\n"), "{}", out["a.js"]);
    assert_eq!(out["c.js"], files[3].1);
}

#[test]
fn commonjs_code_moves_to_where_it_means_the_same() {
    let files = [
        ("a.js", "const out = [];\nlet total = 0;\nfunction add(n) { total += n; return out; }\nfunction read() { return total; }\nclass Base { constructor(a, b) { this.a = a; } }\nfunction log(v) { out.push(v); }\nmodule.exports = { out, total, add, read, Base, log };\n"),
        ("b.js", "const { log, Base } = require('./a');\nclass Sub extends Base {}\nmodule.exports = { Sub };\n"),
        ("c.js", "const { log, total, Base } = require('./a');\nconst { Sub } = require('./b');\nfunction f() { return total; }\nlog(new Base(1, 2));\nmodule.exports = { f, Sub };\n"),
    ];
    // `total` has another value by then, which `require` does not tell.
    assert!(move_to(&files, "a.js", "read", "d").unwrap_err().contains("`total`, which changes"));
    assert!(move_to(&files, "c.js", "f()", "a").unwrap_err().contains("the first value of `total`"));
    // What extends it comes after it, and no second `require` of a file.
    let out = move_to(&files, "a.js", "Base", "b").unwrap();
    assert!(out["b.js"].starts_with("const { log } = require('./a');\n\nclass Base {") || out["b.js"].starts_with("const { log } = require('./a');\nclass Base {"), "{}", out["b.js"]);
    assert!(out["c.js"].starts_with("const { log, total } = require('./a');\nconst { Sub, Base } = require('./b');\nfunction"), "{}", out["c.js"]);
    let out = move_to(&files, "a.js", "log(v)", "b").unwrap();
    assert!(out["b.js"].starts_with("const { Base, out } = require('./a');\nclass Sub"), "{}", out["b.js"]);
}

#[test]
fn what_runs_a_constructor_is_found_through_require() {
    let mut e = Engine::on(&[
        ("a.js", "class A {\n  constructor(p, q) { this.p = p; }\n}\nfunction tick(n) { return n; }\nmodule.exports = { A };\nexports.tick = tick;\n"),
        ("b.js", "const { A, tick } = require('./a');\nclass B extends A { constructor() { super(1, 2); } }\nclass C extends A {}\nconst a = require('./a');\nmodule.exports = [new A(1, 2), new B(), new C(3, 4), new a.A(5, 6), tick(1)];\n"),
        ("c.js", "const { tick } = require('./a');\ntick(2);\n"),
    ]);
    e.open("a.js");
    let lines = |v: &Value| v.as_array().unwrap().iter().filter(|l| l["uri"].as_str().unwrap().ends_with("b.js")).map(|l| l["range"]["start"]["line"].as_u64().unwrap()).collect::<Vec<_>>();
    let mut class = lines(&e.at("textDocument/references", "a.js", "A {", json!({"context": {"includeDeclaration": false}})));
    class.sort();
    assert_eq!(class, [0, 1, 2, 4, 4]);
    let mut made = lines(&e.at("textDocument/references", "a.js", "constructor", json!({"context": {"includeDeclaration": false}})));
    made.sort();
    assert_eq!(made, [1, 4, 4, 4]);
}

#[test]
fn usages_in_files_that_other_tools_run() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"type": "module"}"#),
        ("tsconfig.json", r#"{"compilerOptions": {"module": "nodenext", "types": []}}"#),
        ("pkg/tsconfig.json", r#"{"extends": "../tsconfig.json", "compilerOptions": {"module": "esnext", "moduleResolution": "bundler", "paths": {"~/*": ["./src/*"]}}, "include": ["src"]}"#),
        ("pkg/tests/tsconfig.json", r#"{"extends": "../tsconfig.json", "include": ["."]}"#),
        ("pkg/src/a.ts", "export function look() {}\n"),
        ("pkg/tests/a.ts", "import { look } from \"~/a\";\nlook();\n"),
        ("b.ts", "export function other() {}\n"),
        ("i.ts", "export { other } from \"./b\";\n"),
        // Without the `.js` that these options ask for.
        ("b.spec.ts", "import { other } from \"./i\";\nother();\n"),
        ("docs/.vitepress/config.mts", "import { other } from \"../../b\";\nother();\n"),
    ]);
    // Loads the config at the top, which has all files.
    let r = e.at("textDocument/references", "b.ts", "other", json!({"context": {"includeDeclaration": false}}));
    let found = e.places(&r);
    assert!(found.contains(&"b.spec.ts:2".to_owned()) && found.contains(&"docs/.vitepress/config.mts:2".to_owned()), "{found:?}");
    let r = e.at("textDocument/references", "pkg/src/a.ts", "look", json!({"context": {"includeDeclaration": false}}));
    assert_eq!(e.places(&r), ["pkg/tests/a.ts:2"]);
}

#[test]
fn usages_that_typescript_does_not_follow_back() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"type": "module"}"#),
        ("lib/a.js", "export function look(a) { return a; }\nfunction part() {}\nexport { part };\n"),
        ("test/t.cjs", "const { look, part } = require('../lib/a.js');\nlook(2);\npart();\n"),
        ("test/u.js", "export async function f() {\n  const { look } = await import('../lib/a.js');\n  return look(1);\n}\n"),
        ("h.d.ts", "import './v';\ninterface Quiet { a: number }\nexport interface Loud { q: Quiet }\n"),
        ("r.d.ts", "import { Loud } from './h';\ndeclare namespace all { export type { Loud } }\ndeclare function all(): Loud;\nexport = all;\n"),
        ("v.ts", "import { Quiet } from './h';\nimport { Loud } from './r';\nexport const v: Quiet = { a: 1 };\nexport const l: Loud = { q: v };\n"),
    ]);
    let of = |e: &mut Engine, file: &str, name: &str| {
        let r = e.at("textDocument/references", file, name, json!({"context": {"includeDeclaration": false}}));
        e.places(&r)
    };
    assert_eq!(of(&mut e, "lib/a.js", "look"), ["test/t.cjs:1", "test/t.cjs:2", "test/u.js:2", "test/u.js:3"]);
    let part = of(&mut e, "lib/a.js", "part");
    assert!(part.contains(&"test/t.cjs:3".to_owned()), "{part:?}");
    // From the word before the name too.
    for at in ["Quiet {", "interface Quiet"] {
        let quiet = of(&mut e, "h.d.ts", at);
        assert!(quiet.contains(&"v.ts:3".to_owned()), "{quiet:?}");
    }
    assert!(of(&mut e, "h.d.ts", "Loud").contains(&"v.ts:4".to_owned()));
    let r = e.at("textDocument/rename", "lib/a.js", "look", json!({"newName": "see"}));
    let text = |f: &str| applied(&std::fs::read_to_string(e.root.join(f)).unwrap(), &r["changes"][e.uri(f)]);
    assert!(text("test/t.cjs").starts_with("const { see: look, part } = require('../lib/a.js');\nlook(2);"), "{}", text("test/t.cjs"));
    assert!(text("test/u.js").contains("const { see: look } = await"), "{}", text("test/u.js"));
}

#[test]
fn commonjs_code_stays_where_files_would_load_each_other() {
    let files = [
        ("a.js", "const n = 1;\nfunction f() { return n; }\nfunction g() { return f() + n; }\nlet count = 0;\nfunction up() { count++; }\nexports.g = g;\nexports.h = function () { return exports.g(); };\nmodule.exports.k = f;\n"),
        ("b.js", "const { g } = require('./a');\nconst k = g();\nmodule.exports = { k };\n"),
        ("c.js", "const { k } = require('./b');\nmodule.exports = k;\n"),
        ("e.mjs", "export const e = 1;\n"),
    ];
    let refused = |name: &str, to: &str| move_to(&files, "a.js", name, to).unwrap_err();
    assert!(refused("f()", "f").contains("it uses `n`, and the old file still uses `f`"));
    assert!(refused("up", "up").contains("assigns `count`"));
    assert!(refused("h =", "h").contains("uses `exports`"));
    assert!(refused("n =", "b").contains("load"), "a needs b, which needs a");
    assert!(refused("n =", "e.mjs").contains("CommonJS"));
    let out = move_to(&files, "a.js", "n =", "n").unwrap();
    assert!(out["a.js"].starts_with("const { n } = require('./n');\n\nfunction f()"), "{}", out["a.js"]);
    assert_eq!(out["n.js"], "const n = 1;\n\nexports.n = n;\n");
}

#[test]
fn a_moved_component_takes_its_properties_along() {
    let files = [
        ("types.d.ts", "declare module 'react' { const React: { memo<T>(f: T): T }; export default React; export const useState: () => void; }\n\
            declare namespace JSX { interface Element {} interface IntrinsicElements { b: {} } }\n"),
        ("a.tsx", "import React from \"react\";\nimport \"./types.d.ts\";\n\nconst Item = () => <b/>;\nexport const Menu = () => <b/>;\n\nconst other = React.memo(1);\nMenu.Item = Item;\nexport { other };\n"),
        ("b.tsx", "import React, { useState } from \"react\";\nexport const b = React.memo(useState);\n"),
        ("c.ts", "export const c = 1;\n"),
        ("use.tsx", "import { Menu } from \"./a\";\nexport const use = [<Menu/>, Menu.Item];\n"),
    ];
    let out = move_to(&files, "a.tsx", "Menu", "b").unwrap();
    assert_eq!(out["b.tsx"], "import React, { useState } from \"react\";\nimport { Item } from \"./a\";\nexport const b = React.memo(useState);\n\nexport const Menu = () => <b/>;\n\nMenu.Item = Item;\n");
    assert_eq!(out["a.tsx"], "import React from \"react\";\nimport \"./types.d.ts\";\n\nexport const Item = () => <b/>;\n\nconst other = React.memo(1);\nexport { other };\n");
    assert!(move_to(&files, "a.tsx", "Menu", "c.ts").unwrap_err().contains("needs a `.tsx` file"));
}

#[test]
fn the_old_file_keeps_exporting_what_cannot_follow() {
    let files = [
        ("a.ts", "export const one = 1;\nexport interface I { a: number }\nlet n = 0;\nexport const next = () => ++n;\n"),
        ("all.ts", "export * from \"./a\";\n"),
        ("star.ts", "import * as a from \"./a\";\nexport const i: a.I = { a: a.one };\n"),
        ("through.ts", "import { one } from \"./all\";\nexport const n = one;\n"),
    ];
    let out = move_to(&files, "a.ts", "one", "one.ts").unwrap();
    assert!(out["a.ts"].starts_with("export { one } from \"./one\";\n"), "{out:#?}");
    let out = move_to(&files, "a.ts", "I", "i.ts").unwrap();
    assert!(out["a.ts"].starts_with("export type { I } from \"./i\";\n"), "{out:#?}");
    let refused = |name: &str, to: &str| move_to(&files, "a.ts", name, to).unwrap_err();
    assert!(refused("next", "n.ts").contains("assigns `n`"));
    assert!(refused("n = 0", "n.ts").contains("assigns `n`"));
    let cycle = [("a.ts", "const a = () => 1;\nexport const b = a();\nexport const c = () => b;\n")];
    assert!(move_to(&cycle, "a.ts", "b =", "b.ts").unwrap_err().contains("while they load"));
}

/// Issue 265.
#[test]
fn strings_that_name_a_property_are_usages_of_it() {
    let a = "export interface T { four: number; five?: string }\nexport interface U { four: number }\nexport type P = Pick<T, \"four\" | \"five\">;\nexport type O = Omit<T, 'four'>;\nexport type Not = Omit<U, 'four'>;\nexport const k: keyof T = \"four\";\nexport const s: string = \"four\";\ntype Mine<A, K extends keyof A> = A[K];\nexport type M = Mine<T, \"four\">;\nexport type X = Exclude<keyof T, \"four\">;\n";
    let b = "import type { T, U } from \"./a.js\";\ndeclare const t: T;\ndeclare const u: U;\nfunction get<A, K extends keyof A>(from: A, key: K): A[K] { return from[key]; }\nget(t, \"four\");\nget(u, \"four\");\nexport function f(k: keyof T) {\n  if (k === \"four\") return 1;\n  switch (k) { case \"four\": return 2; }\n  return \"four\" in t ? [\"four\"] : (\"four\" as keyof T);\n}\nexport const all: (keyof T)[] = [\"five\", \"four\"];\n";
    let mut e = Engine::on(&[("tsconfig.json", "{}"), ("package.json", r#"{"type": "module"}"#), ("a.ts", a), ("b.ts", b)]);
    e.open("a.ts");
    let at = json!({"textDocument": {"uri": e.uri("a.ts")}, "position": {"line": 0, "character": 22}, "context": {"includeDeclaration": true}});
    let found = e.ask("textDocument/references", at.clone());
    let mut lines: Vec<String> = found.as_array().unwrap().iter().map(|l| format!("{}:{}", l["uri"].as_str().unwrap().rsplit('/').next().unwrap(), l["range"]["start"]["line"].as_u64().unwrap() + 1)).collect();
    lines.sort_by_key(|l| (l.as_bytes()[0], l[5..].parse::<u32>().unwrap()));
    assert_eq!(lines, ["a.ts:1", "a.ts:3", "a.ts:4", "a.ts:6", "a.ts:9", "a.ts:10", "b.ts:5", "b.ts:8", "b.ts:9", "b.ts:10", "b.ts:10", "b.ts:12"]);
    let edit = e.ask("textDocument/rename", json!({"textDocument": at["textDocument"], "position": at["position"], "newName": "six"}));
    let count = edit.to_string().matches("\"newText\":\"six\"").count();
    assert_eq!(count, lines.len(), "{edit}");
}

/// Issue 268.
#[test]
fn a_changed_signature_is_one_that_is_allowed() {
    let code = "interface I {\n  run(a: number, b?: string, ...rest: number[]): void;\n}\nclass C implements I {\n  run(a: number, b?: string, ...rest: number[]) {}\n}\nexport const o: I = { run(a: number, b = \"x\", ...rest: number[]) {} };\nexport function f(i: I) {\n  i.run(1);\n  i.run(1, \"s\", 2, 3);\n  new C().run(4);\n}\n";
    let change = |list: &str| across(&[("a.ts", code)], "a.ts", "run", "Change signature", list).map(|mut o| o.remove("a.ts").unwrap());
    let has = |out: &str, all: &[&str]| all.iter().for_each(|a| assert!(out.contains(a), "{a} in {out}"));
    let out = change("b, a, ...rest").unwrap();
    has(&out, &["I {\n  run(b: string | undefined, a: number, ...rest: number[]): void;", "I {\n  run(b: string | undefined, a: number, ...rest: number[]) {}", "{ run(b = \"x\", a: number, ...rest: number[]) {} }", "i.run(undefined, 1);", "i.run(\"s\", 1, 2, 3);"]);
    let out = change("b: string = \"d\", a, ...rest").unwrap();
    has(&out, &["I {\n  run(b: string | undefined, a: number, ...rest: number[]): void;", "I {\n  run(b: string = \"d\", a: number, ...rest: number[]) {}"]);
    let out = change("a, b = \"d\"").unwrap();
    has(&out, &["run(a: number, b?: string): void;", "I {\n  run(a: number, b = \"d\") {}", "i.run(1, \"s\");"]);
    let out = change("a?, b, ...rest").unwrap();
    has(&out, &["run(a?: number, b?: string, ...rest: number[]): void;"]);
}

#[test]
fn a_changed_signature_reaches_callers() {
    let files = [
        ("a.ts", "export interface Log { write(text: string, level: number): void }\nexport class File implements Log {\n  write(line: string, level: number) { console.log(level, line); }\n}\nexport const pad = (s: string, n: number) => s.padEnd(n);\nexport class P { constructor(public a: number, b?: string) {} }\nexport class Q extends P { constructor() { super(1); } }\nexport const each = [\"a\"].map(s => pad(s, 1));\nexport function on(f: typeof pad) { return f; }\n"),
        ("b.ts", "import { type Log, P, pad } from \"./a\";\nexport const go = (l: Log) => { l.write(\"x\", 1); l.write(pad(\"y\", 2), 3); };\nexport const p = new P(1, \"b\");\n"),
        ("c.ts", "import { on, pad } from \"./a\";\non(pad);\n"),
    ];
    let change = |name: &str, list: &str| across(&files, "a.ts", name, "Change signature", list);
    let given = [("a.ts", "declare function on(all: Record<string, (a: number, b: string) => void>): void;\non({ add(a: number, b: string) {} });\ninterface I { go(a: number, b: string): void }\nexport const i: I = { go(a: number, b: string) {} };\ni.go(1, \"\");\n")];
    assert!(across(&given, "a.ts", "add", "Change signature", "b, a").unwrap_err().contains("is given to"));
    assert!(across(&given, "a.ts", "go", "Change signature", "b, a").is_ok());
    let out = change("write", "level, tag: string = \"t\", text").unwrap();
    assert!(out["a.ts"].starts_with("export interface Log { write(level: number, tag: string, text: string): void }"), "{out:#?}");
    assert!(out["a.ts"].contains("  write(level: number, tag: string, line: string) {"), "{out:#?}");
    assert!(out["b.ts"].contains("l.write(1, \"t\", \"x\"); l.write(3, \"t\", pad(\"y\", 2));"), "{out:#?}");
    let out = change("constructor", "a, c: boolean = true").unwrap();
    assert!(out["a.ts"].contains("constructor(public a: number, c: boolean) {}") && out["a.ts"].contains("super(1, true)"), "{out:#?}");
    assert!(out["b.ts"].contains("new P(1, true)"), "{out:#?}");
    assert!(change("pad", "s").unwrap_err().contains("line 5 still uses `n`"));
    assert!(change("pad", "n, s").unwrap_err().contains("c.ts:2"));
    let apart = [("a.ts", "type F = (a: number) => number;\nexport const twice: F = (a) => a * 2;\n")];
    assert!(across(&apart, "a.ts", "twice", "Change signature", "a, b: number = 1").unwrap_err().contains("`F`"));
    assert!(change("write", "text, level, x: string").unwrap_err().contains("what callers pass"));
}

#[test]
fn parameters_become_one_object_everywhere() {
    let files = [
        ("a.ts", "export interface Log { write(text: string, level?: number): void }\nexport class A implements Log {\n  write(line: string, level = 1) {\n    console.log(line, level);\n  }\n}\nexport function all(a = 1, ...more: string[]) { return [a, ...more]; }\nexport function is(a: unknown, b: number): a is number { return a === b; }\n"),
        ("b.ts", "import { type Log, all } from \"./a\";\nconst level = 2;\nconst l = [\"x\"];\nexport const go = (g: Log) => { g.write(\"x\", level); g.write(\"y\"); };\nall();\nall(2, ...l);\nall(\n  undefined,\n  \"b\",\n  \"c\",\n);\n"),
        ("c.ts", "import { all } from \"./a\";\nexport const x = [1].map(n => all(n));\n"),
    ];
    let change = |name: &str| across(&files, "a.ts", name, "Convert parameters", "");
    let out = change("write").unwrap();
    assert!(out["a.ts"].starts_with("export interface Log { write(options: { text: string; level?: number }): void }"), "{out:#?}");
    assert!(out["a.ts"].contains("  write({ text: line, level = 1 }: { text: string; level?: number }) {"), "{out:#?}");
    assert!(out["b.ts"].contains("g.write({ text: \"x\", level }); g.write({ text: \"y\" });"), "{out:#?}");
    let out = change("all").unwrap();
    assert!(out["a.ts"].contains("function all({ a = 1, more = [] }: { a?: number; more?: string[] } = {})"), "{out:#?}");
    assert!(out["b.ts"].ends_with("all();\nall({ a: 2, more: l });\nall(\n  {\n    more: [\"b\", \"c\"],\n  },\n);\n"), "{out:#?}");
    assert!(out["c.ts"].contains("all({ a: n })"), "{out:#?}");
    assert!(change("is").unwrap_err().contains("return type"));
    let apart = [("a.ts", "interface C { close(code?: number, why?: string): void }\nexport const c: C = { close(code = 1, why) { console.log(code, why); } };\nexport const d = { close(code: number, why: string) { console.log(code, why); } };\nexport const e: C = d as C;\n")];
    assert!(across(&apart, "a.ts", "close(code = 1", "Convert parameters", "").unwrap_err().contains("left out"));
}

#[test]
fn a_value_becomes_a_parameter_that_callers_may_leave_out() {
    let title = "Extract to parameter";
    let out = refactor("a.ts", "export function f(a: number) {\n  return a * «60»;\n}\nf(1);\n", title).unwrap();
    assert_eq!(out, "export function f(a: number, fresh = 60) {\n  return a * fresh;\n}\nf(1);\n");
    // Alone, `fresh` would be a `string`.
    let out = refactor("a.ts", "function go(way: \"up\" | \"down\") { return way; }\nexport const f = () => go(«\"up\"»);\n", title).unwrap();
    assert!(out.contains("f = (fresh: \"down\" | \"up\" = \"up\") => go(fresh)"), "{out}");
    let refused = |code: &str| refactor("a.ts", code, title).unwrap_err();
    assert!(refused("function f(a: number) { return a * «60»; }\nexport const b = [1].map(f);\n").contains("without a call"));
    assert!(refused("export function f(a: number) { const b = a + 1; return «b * 2»; }\n").contains("does not exist yet"));
    assert!(refused("export function f(a: number) { a++; return «a * 2»; }\n").contains("is changed"));
    assert!(refused("export function f(a: { k: \"a\"; x: 1 } | { k: \"b\" }) { return a.k === «\"a\"» ? a.x : 0; }\n").contains("the literal itself"));
}

#[test]
fn a_value_becomes_a_field() {
    let title = "Extract to field";
    let out = refactor("a.ts", "export class A {\n  b() {\n    return «60 * 60» + 1;\n  }\n}\n", title).unwrap();
    assert_eq!(out, "export class A {\n  private readonly fresh = 60 * 60;\n\n  b() {\n    return this.fresh + 1;\n  }\n}\n");
    let out = refactor("a.ts", "export class A {\n  static b() {\n    return «\"x\"»;\n  }\n}\n", title).unwrap();
    assert!(out.contains("private static readonly fresh = \"x\";") && out.contains("return A.fresh;"), "{out}");
    assert!(refactor("a.ts", "class B {}\nexport class A extends B {\n  c: number;\n  constructor() {\n    super();\n    this.c = «60»;\n  }\n}\n", title).unwrap_err().contains("super()"));
}

#[test]
fn an_object_is_taken_apart_where_only_its_members_are_read() {
    let out = refactor("a.ts", "export function f(«»o: { a: number; b: string }) {\n  return o.a + o.b.length;\n}\n", "Destructure 'o'").unwrap();
    assert_eq!(out, "export function f({ a, b }: { a: number; b: string }) {\n  return a + b.length;\n}\n");
    let refused = |code: &str| refactor("a.ts", code, "Destructure 'o'").unwrap_err();
    assert!(refused("export function f(«»o: { a: number }) {\n  console.log(o);\n  return o.a;\n}\n").contains("as a whole"));
    assert!(refused("export function f(«»o: { a: number }) {\n  o.a = 2;\n  return o.a;\n}\n").contains("changes"));
    // What is called on it may need its object: `app.listen` of Express does.
    assert!(refused("declare function app(): { get: (a: string) => void };\nconst «»o = app();\no.get('a');\n").contains("may need its object"));
    assert!(refused("const «»o = { b: 1, get() { return this.b; } };\no.get();\n").contains("may need its object"));
    let out = refactor("a.ts", "const «»o = { a: (n: number) => n, b() { return 2; } };\no.a(o.b());\n", "Destructure 'o'").unwrap();
    assert!(out.starts_with("const { a, b } = ") && out.ends_with("a(b());\n"), "{out}");
    let out = refactor("a.ts", "declare function useQuery(): { data: 1; refetch: () => void };\nconst «»q = useQuery();\nq.refetch();\n", "Destructure 'q'").unwrap();
    assert!(out.contains("const { refetch } = useQuery();\nrefetch();"), "{out}");
    let out = refactor("a.ts", "declare const o: { a: { b: number } };\nexport const «»c = o.a.b;\n", "Convert to object destructuring").unwrap();
    assert!(out.ends_with("export const { b: c } = o.a;\n"), "{out}");
}

#[test]
fn an_interface_has_what_the_class_shows() {
    let code = "export class «»A<T> {\n  readonly a = 1;\n  private b = 2;\n  constructor(public c: T) {}\n  d(e: number, f = \"\"): T { return this.c; }\n  get g() { return this.b; }\n  static h() {}\n}\n";
    let out = refactor("a.ts", code, "Extract interface").unwrap();
    assert!(out.starts_with("export interface fresh<T> {\n  readonly a: number;\n  c: T;\n  d(e: number, f?: string): T;\n  readonly g: number;\n}\n\nexport class A<T> implements fresh<T> {\n"), "{out}");
}

#[test]
fn a_member_goes_to_the_class_above() {
    let base = "export class Base {\n  a = 1;\n\n  b() {}\n}\n";
    let files = [
        ("base.ts", base),
        ("util.ts", "export const twice = (n: number) => n * 2;\n"),
        ("sub/c.ts", "import { Base } from \"../base\";\nimport { twice } from \"../util\";\n\ninterface Way { up: boolean }\n\nexport class C extends Base {\n  /** Why. */\n  private c = 2;\n\n  // How.\n  d(w: Way) {\n    return w.up ? twice(this.a) : 0;\n  }\n\n  e() {\n    return this.c;\n  }\n}\n"),
    ];
    let up = |name: &str| across(&files, "sub/c.ts", name, "Pull '", "");
    let now = up("c = 2").unwrap();
    assert_eq!(now["base.ts"], "export class Base {\n  a = 1;\n  /** Why. */\n  protected c = 2;\n\n  b() {}\n}\n");
    assert!(now["sub/c.ts"].contains("extends Base {\n  // How."), "{now:?}");
    let now = up("d(w").unwrap();
    assert_eq!(now["base.ts"], "import { twice } from \"./util\";\nimport type { Way } from \"./sub/c\";\n\nexport class Base {\n  a = 1;\n\n  b() {}\n\n  // How.\n  d(w: Way) {\n    return w.up ? twice(this.a) : 0;\n  }\n}\n");
    assert!(now["sub/c.ts"].starts_with("import { Base } from \"../base\";\n\nexport interface Way"), "{now:?}");
    assert!(up("e()").unwrap_err().contains("uses `c`, which stays in `C`"));
    let other = [("base.ts", base), ("c.ts", "import { Base } from \"./base\";\nexport class C extends Base {\n  c = 2;\n}\n"), ("d.ts", "import { Base } from \"./base\";\nexport class D extends Base {\n  c = \"\";\n}\n")];
    assert!(across(&other, "c.ts", "c = 2", "Pull 'c'", "").unwrap_err().ends_with("at d.ts:3"));
}

#[test]
fn members_go_to_the_classes_below() {
    let files = [
        ("base.ts", "import { twice } from \"./util\";\n\ninterface Way { up: boolean }\n\nexport class Base {\n  private a = 1;\n\n  /** Why. */\n  d(w: Way) {\n    return w.up ? twice(this.a) : 0;\n  }\n\n  e() {\n    return this.a;\n  }\n}\n"),
        ("util.ts", "export const twice = (n: number) => n * 2;\n"),
        ("sub/c.ts", "import { Base } from \"../base\";\n\nexport class C extends Base {\n  c = 2;\n}\n"),
        ("d.ts", "import { Base } from \"./base\";\n\nexport class D extends Base {\n  d() {\n    return 1;\n  }\n}\nnew D().d();\n"),
    ];
    let down = |files: &[(&str, &str)], name: &str| across(files, "base.ts", name, "Push '", "");
    let now = down(&files, "d(w").unwrap();
    assert_eq!(now["base.ts"], "export interface Way { up: boolean }\n\nexport class Base {\n  protected a = 1;\n\n  e() {\n    return this.a;\n  }\n}\n");
    assert_eq!(now["sub/c.ts"], "import { Base } from \"../base\";\nimport { twice } from \"../util\";\nimport type { Way } from \"../base\";\n\nexport class C extends Base {\n  c = 2;\n\n  /** Why. */\n  d(w: Way) {\n    return w.up ? twice(this.a) : 0;\n  }\n}\n");
    assert_eq!(now["d.ts"], files[3].1, "it has its own");
    assert!(down(&files, "a = 1").unwrap_err().contains("line 10 of `Base` uses `a`"));
    let mut asked = files.to_vec();
    asked.push(("x.ts", "import { Base } from \"./base\";\nexport const x = (b: Base) => b.d({ up: true });\n"));
    assert!(down(&asked, "d(w").unwrap_err().ends_with("at x.ts:2"));
    asked.pop();
    asked.push(("x.ts", "import { C } from \"./sub/c\";\nexport const x = (b: C) => b.d({ up: true });\n"));
    assert!(down(&asked, "d(w").is_ok());
}

#[test]
fn a_method_needs_no_object() {
    let a = "export class A {\n  /** Why. */\n  private async b(n: number) {\n    return n;\n  }\n\n  c() {\n    return [1].map(this.b);\n  }\n\n  sum(a: number) {\n    return a + 1;\n  }\n\n  static join(a: string) {\n    return a + \"!\";\n  }\n}\n";
    let files = [("a.ts", a), ("b.ts", "import type { A } from \"./a\";\nexport const x = (a: { a: A }) => a.a.sum(1);\n"), ("c.ts", "import { A } from \"./a\";\nexport const x = A.join(\"\");\n")];
    let now = across(&files, "a.ts", "b(n", "Make '", "").unwrap();
    assert!(now["a.ts"].contains("  /** Why. */\n  private static async b(n: number)") && now["a.ts"].contains(".map(A.b)"), "{now:?}");
    let now = across(&files, "a.ts", "sum(", "Make '", "").unwrap();
    assert!(now["a.ts"].contains("  static sum(a: number)"), "{now:?}");
    assert_eq!(now["b.ts"], "import { A } from \"./a\";\nexport const x = (a: { a: A }) => A.sum(1);\n");
    let now = across(&files, "a.ts", "join", "Convert static", "").unwrap();
    assert!(now["a.ts"].ends_with("    return a + 1;\n  }\n}\n\nexport function join(a: string) {\n  return a + \"!\";\n}\n"), "{now:?}");
    assert_eq!(now["c.ts"], "import { join } from \"./a\";\nexport const x = join(\"\");\n");
    let refused = |a: &str, name: &str| across(&[("a.ts", a)], "a.ts", name, "Make '", "").unwrap_err();
    assert_eq!(refused(a, "c()"), "line 8 uses `this`");
    assert!(refused("interface I { b(): void }\nclass A implements I {\n  b() {}\n}\n", "b() {}").contains("`I` asks for it"));
    assert!(refused("class A {\n  b() {}\n}\nclass B extends A {\n  b() {}\n}\n", "b() {}").contains("a.ts:5 declares it too"));
    assert!(refused("class A {\n  b() {}\n}\nnew A().b();\n", "b() {}").contains("does something"));
}

#[test]
fn a_boolean_means_the_opposite() {
    let files = [
        ("a.ts", "export function «»isOpen(n: number): boolean {\n  if (n > 3) return true;\n  return n === 1;\n}\n"),
        ("b.ts", "import { isOpen } from \"./a\";\nexport const x = isOpen(1) ? 1 : 2;\nexport const y = !isOpen(2);\n"),
    ];
    let now = across(&[("a.ts", &files[0].1.replace("«»", "")), files[1]], "a.ts", "isOpen", "Invert boolean", "isClosed").unwrap();
    assert_eq!(now["a.ts"], "export function isClosed(n: number): boolean {\n  if (n > 3) return false;\n  return n !== 1;\n}\n");
    assert_eq!(now["b.ts"], "import { isClosed } from \"./a\";\nexport const x = !isClosed(1) ? 1 : 2;\nexport const y = isClosed(2);\n");

    let refused = |code: &str| across(&[("a.ts", code), ("node_modules/lib/index.d.ts", "export function set(o: { open: boolean }): void;\n"), ("node_modules/lib/package.json", r#"{"name": "lib", "types": "index.d.ts"}"#)], "a.ts", "open", "Invert boolean", "closed").unwrap_err();
    assert!(refused("declare const lib: any;\nlib.set({ open: true });\n").contains("isn't known here"));
    assert!(refused("function set(name: string, o: {}) { return [name, o]; }\nset(\"a\", { open: true });\n").contains("isn't known here"));
    assert!(refused("import { set } from \"lib\";\nset({ open: true });\n").contains("a package"));
    assert!(refused("export const all: R = { open: true, b: true };\ntype R = Record<\"open\" | \"b\", boolean>;\n").contains("isn't known here"));
    let own = "function set(o: string | { open: boolean }) { return o; }\nset({ open: true });\n";
    let now = across(&[("a.ts", own)], "a.ts", "open", "Invert boolean", "closed").unwrap();
    assert_eq!(now["a.ts"], "function set(o: string | { closed: boolean }) { return o; }\nset({ closed: false });\n");
}

#[test]
fn members_go_to_a_new_class_above() {
    let title = "Extract superclass";
    let out = refactor("a.ts", "export class A<T> {\n  «private b?: T;\n\n  c() {\n    return this.b;\n  }»\n\n  constructor(readonly d: number) {\n    this.b = undefined;\n  }\n}\n", title).unwrap();
    assert_eq!(out, "export class fresh<T> {\n  protected b?: T;\n\n  c() {\n    return this.b;\n  }\n}\n\nexport class A<T> extends fresh<T> {\n  constructor(readonly d: number) {\n    super();\n    this.b = undefined;\n  }\n}\n");
    let out = refactor("a.ts", "class B { x = 1; }\nexport class A extends B {\n  constructor() { super(); }\n\n  «c() { return super.toString() + this.x; }»\n}\n", title).unwrap();
    assert_eq!(out, "class B { x = 1; }\nexport class fresh extends B {\n  c() { return super.toString() + this.x; }\n}\n\nexport class A extends fresh {\n  constructor() { super(); }\n}\n");
    let refused = |code: &str| refactor("a.ts", code, title).unwrap_err();
    assert!(refused("export class A {\n  a = 1;\n  «b() { return this.a; }»\n}\n").contains("uses `a`"));
    assert!(refused("export class A {\n  «a: number;»\n  constructor() { this.a = 1; }\n}\n").contains("in the constructor"));
    assert!(refused("export class A {\n  «#a = 1;»\n  b() { return this.#a; }\n}\n").contains("`#a`"));
    assert!(refused("export class «»A {\n  a = 1;\n}\n").contains("select the members"));
}

#[test]
fn only_what_nothing_uses_is_deleted() {
    let files = [
        ("a.ts", "export function used() {}\n\n/** Docs. */\nexport function unused(): void {\n  unused();\n}\n\nexport class A {\n  a = 1;\n\n  b() {}\n}\n"),
        ("b.ts", "import { A, used } from \"./a\";\nused();\nnew A().b();\n"),
    ];
    let delete = |name: &str| across(&files, "a.ts", name, "Safe delete", "");
    assert_eq!(delete("unused").unwrap()["a.ts"], "export function used() {}\n\nexport class A {\n  a = 1;\n\n  b() {}\n}\n");
    assert!(delete("a = 1").unwrap()["a.ts"].contains("class A {\n  b() {}\n}"));
    assert_eq!(delete("used").unwrap_err(), "it is used at b.ts:1, b.ts:2");
    assert_eq!(delete("b()").unwrap_err(), "it is used at b.ts:3");
}

#[test]
fn a_function_is_inlined_where_that_changes_nothing() {
    let title = "Inline function";
    let one = |code: &str| across(&[("a.ts", code)], "a.ts", "zed", title, "").map(|mut o| o.remove("a.ts").unwrap());
    let out = one("const zed = (a: number, b: number) => a * b;\nexport const n = (x: number) => zed(x + 1, 2) ** 2;\n").unwrap();
    assert_eq!(out, "export const n = (x: number) => ((x + 1) * 2) ** 2;\n");
    let out = one("function zed(s: string) {\n  return console.log(s);\n}\nzed(String(1));\n").unwrap();
    assert_eq!(out, "console.log(String(1));\n");
    let out = one("const zed = (a: number) => a + a;\nexport const n = zed(Math.random());\n").unwrap();
    assert_eq!(out, "const a = Math.random();\nexport const n = a + a;\n");
    assert!(one("const zed = (a: number) => a + a;\nexport const n = Math.random() + zed(Math.random());\n").unwrap_err().contains("computed once"));
    assert!(one("const zed = (a: number) => a;\nexport const n = [1].map(zed);\n").unwrap_err().contains("without calling"));
    assert!(one("const k = 1;\nconst zed = () => k;\nexport const n = (k: string) => k + zed();\n").unwrap_err().contains("`k` means something else"));
}

#[test]
fn a_function_of_several_statements_is_inlined() {
    let one = |code: &str| across(&[("a.ts", code)], "a.ts", "zed", "Inline function", "").map(|mut o| o.remove("a.ts").unwrap());
    // As a value: the last `return` gives it, names that clash get others.
    let sum = "function zed(list: number[], start = 0) {\n  // Adds up.\n  let sum = start;\n  for (const n of list) sum += n; // one\n\n  return sum;\n}\n";
    let out = one(&format!("{sum}export function f(sum: number, all: number[]) {{\n  const total = zed(all) + sum;\n  return total;\n}}\n")).unwrap();
    assert_eq!(out, "export function f(sum: number, all: number[]) {\n  // Adds up.\n  let sum1 = 0;\n  for (const n of all) sum1 += n; // one\n\n  const total = sum1 + sum;\n  return total;\n}\n");
    let out = one(&format!("{sum}export function f(all: number[]) {{\n  const total = zed(all.slice(1), 5);\n  return total;\n}}\n")).unwrap();
    assert_eq!(out, "export function f(all: number[]) {\n  const list = all.slice(1);\n  // Adds up.\n  let total = 5;\n  for (const n of list) total += n; // one\n\n  return total;\n}\n");
    // Early returns stay where the caller returns the result.
    let early = "const zed = (n?: number) => {\n  if (!n) return 'none';\n  return `${n}`;\n};\n";
    let out = one(&format!("{early}export const f = (n: number) => zed(n);\n")).unwrap();
    assert_eq!(out, "export const f = (n: number) => {\n  if (!n) return 'none';\n  return `${n}`;\n};\n");
    assert!(one(&format!("{early}export const f = (n: number) => zed(n) + 1;\n")).unwrap_err().contains("no statements can stand"));
    assert!(one(&format!("{early}export function f(n: number) {{\n  const s = zed(n);\n  return s;\n}}\n")).unwrap_err().contains("returns early"));
    // Braces where there were none, and a function that does nothing.
    let out = one("function zed(s: string) {\n  console.log(s);\n  console.log(s);\n}\nexport function f(b: boolean) {\n  if (b) zed('a');\n  else zed('b');\n}\n").unwrap();
    assert_eq!(out, "export function f(b: boolean) {\n  if (b) {\n    console.log('a');\n    console.log('a');\n  }\n  else {\n    console.log('b');\n    console.log('b');\n  }\n}\n");
    let out = one("function zed() {}\nexport function f() {\n  zed();\n  return 1;\n}\n").unwrap();
    assert_eq!(out, "export function f() {\n  return 1;\n}\n");
    // Async functions, patterns and rest parameters.
    let out = one("async function zed({ url, tries = 1 }: { url: string; tries?: number }, ...more: string[]) {\n  const r = await fetch(url + tries + more);\n  return r.text();\n}\nexport async function f(url: string) {\n  const text = await zed({ url }, 'a', url);\n  return text;\n}\n").unwrap();
    assert_eq!(out, "export async function f(url: string) {\n  const { url: url1, tries = 1 }: { url: string; tries?: number } = { url };\n  const more: string[] = ['a', url];\n  const r = await fetch(url1 + tries + more);\n  const text = await r.text();\n  return text;\n}\n");
    // An object that is taken apart at once.
    let out = one("function zed() {\n  const a = Math.random();\n  const b = [a];\n  return { a, b, c: a + 1, d: 4 };\n}\nexport function f(a: number) {\n  const { a: x, c, b } = zed();\n  return [a, x, c, b];\n}\n").unwrap();
    assert_eq!(out, "export function f(a: number) {\n  const x = Math.random();\n  const b = [x];\n  const c = x + 1;\n  return [a, x, c, b];\n}\n");
    // What happens before the call has to stay before it.
    let pop = "let left = 3;\nfunction zed() {\n  left -= 1;\n  return left;\n}\n";
    assert!(one(&format!("{pop}export const n = left + zed();\n")).unwrap_err().contains("no statements can stand"));
    assert!(one(&format!("{pop}export const n = () => {{\n  while (zed()) console.log(1);\n}};\n")).unwrap_err().contains("no statements can stand"));
    let out = one(&format!("{pop}export const n = Math.max(1, zed(), left);\n")).unwrap();
    assert_eq!(out, "let left = 3;\nleft -= 1;\nexport const n = Math.max(1, left, left);\n");
}

#[test]
fn a_method_is_inlined() {
    let one = |code: &str| across(&[("a.ts", code)], "a.ts", "zed", "Inline function", "").map(|mut o| o.remove("a.ts").unwrap());
    let out = one("export class A {\n  private n = 0;\n  private zed(by: number) {\n    this.n += by;\n    return this.n;\n  }\n  up() {\n    return this.zed(1);\n  }\n  both(o: A) {\n    const by = o.zed(2);\n    this.zed(by);\n  }\n}\n").unwrap();
    assert_eq!(out, "export class A {\n  private n = 0;\n  up() {\n    this.n += 1;\n    return this.n;\n  }\n  both(o: A) {\n    o.n += 2;\n    const by = o.n;\n    this.n += by;\n  }\n}\n");
    let out = one("class A {\n  n = 1;\n  zed() {\n    return () => this.n;\n  }\n}\nconst a = new A();\nexport const n = a.zed()();\n").unwrap();
    assert_eq!(out, "class A {\n  n = 1;\n}\nconst a = new A();\nexport const n = (() => a.n)();\n");
    assert!(one("export class A {\n  zed() {\n    return 1;\n  }\n  n = this.zed();\n}\n").unwrap_err().contains("exported"));
    assert!(one("class A {\n  zed() {\n    return 1;\n  }\n}\nclass B extends A {\n  zed() {\n    return 2;\n  }\n}\nexport const n = new B().zed();\n").unwrap_err().contains("other ways than `new`"));
    assert!(one("interface I {\n  zed(): number;\n}\nclass A implements I {\n  zed() {\n    return 1;\n  }\n}\nexport const n = new A();\n").is_err());
    assert!(one("class A {\n  #n = 1;\n  zed() {\n    return this.#n;\n  }\n}\nconst a = new A();\nexport const n = a.zed();\n").unwrap_err().contains("outside the class"));
}

#[test]
fn a_function_that_builds_objects_becomes_a_class() {
    let config = ("tsconfig.json", r#"{"compilerOptions": {"allowJs": true, "module": "commonjs", "target": "esnext"}, "include": ["*.js"]}"#);
    let one = |files: &[(&str, &str)]| {
        let mut all = vec![config];
        all.extend(files);
        let mut e = Engine::on(&all);
        for (n, _) in files {
            e.open(n);
        }
        let source = files[0].1;
        let at = source.find("function Zed").unwrap() + 9;
        let place = json!({"line": source[..at].matches('\n').count(), "character": at - source[..at].rfind('\n').map_or(0, |i| i + 1)});
        let r = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": e.uri("a.js")}, "range": {"start": place, "end": place}, "context": {"diagnostics": []}}));
        let action = r.as_array().unwrap().iter().find(|a| a["title"] == "Convert 'Zed' to a class").unwrap_or_else(|| panic!("not offered: {r}")).clone();
        if let Some(reason) = action["disabled"]["reason"].as_str() {
            return Err(reason.to_owned());
        }
        let answer = e.answer("codeAction/resolve", action);
        match answer["error"]["message"].as_str() {
            Some(m) => Err(m.to_owned()),
            None => Ok(applied(source, &answer["result"]["edit"]["changes"][e.uri("a.js")])),
        }
    };
    let base = "'use strict'\n\nvar util = require('util')\nvar Emitter = require('events')\n\nmodule.exports = Zed\n\n/**\n * A shop.\n * @constructor\n * @param {string} name\n */\nfunction Zed (name) {\n  Emitter.call(this)\n  this.name = name\n}\nutil.inherits(Zed, Emitter)\n\nZed.VERSION = 1\n\n// Opens it.\nZed.prototype.open = function open (at) {\n  this.emit('open', at)\n}\n\nZed.make = function* () { yield new Zed('a') }\nZed.prototype.kind = 'shop'\n";
    let out = one(&[("a.js", base), ("b.js", "const Zed = require('./a')\nnew Zed('b').open(1)\n")]).unwrap();
    assert_eq!(out, "'use strict'\n\nvar util = require('util')\nvar Emitter = require('events')\n\nclass Zed extends Emitter {\n  /**\n   * A shop.\n   * @param {string} name\n   */\n  constructor(name) {\n    super()\n    this.name = name\n  }\n\n  // Opens it.\n  open(at) {\n    this.emit('open', at)\n  }\n\n  static *make() { yield new Zed('a') }\n}\n\nmodule.exports = Zed\n\nZed.VERSION = 1\n\nZed.prototype.kind = 'shop'\n");
    assert!(one(&[("a.js", base), ("b.js", "const Zed = require('./a')\nZed('b')\n")]).unwrap_err().contains("b.js:2 calls it without `new`"));
    // An empty line below comments, and a class that has to come earlier.
    let out = one(&[("a.js", "'use strict'\n\nexports.Zed = Zed\n\n/** A shop. */\n\nfunction Zed () {}\n\n/**\n * Opens it.\n */\n\nZed.prototype.open = function () {\n  return 1\n}\n\nexports.n = 1\n")]).unwrap();
    assert_eq!(out, "'use strict'\n\n/** A shop. */\nclass Zed {\n  /**\n   * Opens it.\n   */\n  open() {\n    return 1\n  }\n}\n\nexports.Zed = Zed\n\nexports.n = 1\n");
    // One object for all methods.
    let out = one(&[("a.js", "function Zed() {}\nZed.prototype = {\n  constructor: Zed,\n  n: 1,\n  /** Says it. */\n  say: function () {\n    return this.n;\n  },\n  get two() {\n    return 2;\n  },\n};\nnew Zed().say();\n")]).unwrap();
    assert_eq!(out, "class Zed {\n  /** Says it. */\n  say() {\n    return this.n;\n  }\n\n  get two() {\n    return 2;\n  }\n}\nZed.prototype.n = 1;\nnew Zed().say();\n");
    let refused = |code: &str| one(&[("a.js", code)]).unwrap_err();
    assert!(refused("function Zed() {\n  if (!(this instanceof Zed)) return new Zed();\n}\n").contains("without `new`"));
    assert!(refused("function A() {}\nfunction Zed() {}\nZed.prototype = Object.create(A.prototype);\nnew Zed();\n").contains("would run it"));
    assert!(refused("function Zed() {}\nZed.prototype = new Array();\nnew Zed();\n").contains("replaces its `prototype`"));
    assert!(refused("function Zed() {\n  count = 1;\n}\nnew Zed();\n").contains("global variable"));
}

const SHOP: &[(&str, &str)] = &[
    ("package.json", r#"{"name": "shop", "main": "dist/index.js", "scripts": {"seed": "node scripts/seed.js"}}"#),
    ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "outDir": "dist"}, "include": ["src"]}"#),
    ("src/index.ts", "export * from './cart'\nimport './setup'\n"),
    ("src/setup.ts", "import { tax, type Rate } from './money/index'\nlet r: Rate = tax(1)\nconsole.log(r, new URL('./worker.ts', import.meta.url))\n"),
    ("src/worker.ts", "postMessage(1)\n"),
    ("src/cart.ts", "import type { Rate } from './money/index'\nexport function total(r: Rate) { return r }\n"),
    ("src/money/index.ts", "export * from './rates'\nexport { round } from './round'\n"),
    (
        "src/money/rates.ts",
        "export type Rate = number\nexport const tax = (n: number): Rate => half(n)\nexport const half = (n: number) => n / 2\nexport function gone() {}\nexport const forTests = 1\n/** @public */\nexport const kept = 1\n",
    ),
    ("src/money/round.ts", "export const round = (n: number) => Math.round(n)\n"),
    ("src/money/rates.test.ts", "import { forTests } from './rates'\ntest('it', () => { forTests })\n"),
    ("src/setup.test.ts", "test('it', async () => { await import('./setup') })\n"),
    ("src/cart.test.ts", "import { total } from './cart'\ntest('it', () => { total(1) })\n"),
    ("src/old.ts", "import { older } from './older'\nolder()\n"),
    ("src/older.ts", "import './old'\nexport function older() {}\n"),
    ("scripts/seed.js", "console.log(1)\n"),
];

fn task(e: &mut Engine, name: &str, args: &[&str]) -> Value {
    let cwd = e.root.display().to_string();
    let mut v = e.ask("semadex/task", json!({"task": name, "args": args, "cwd": cwd}));
    assert_eq!(v["ok"], true, "{v}");
    v["data"].take()
}

fn names(v: &Value, key: &str) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| x[key].as_str().unwrap().to_owned()).collect()
}

#[test]
fn a_whole_folder_becomes_typescript() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"allowJs": true, "module": "commonjs", "target": "esnext", "strict": true}}"#),
        ("lib/index.js", "const Shop = require('./shop')\nconst { add } = require('./math')\n\nvar app = module.exports = {}\napp.shop = new Shop('a')\napp.sum = add(1, 2)\n"),
        ("lib/shop.js", "module.exports = Shop\n\n/** @param {string} name */\nfunction Shop(name) {\n  this.name = name\n}\n\nShop.prototype.say = function () {\n  return this.name\n}\n"),
        ("lib/math.js", "exports.add = function (a, b) {\n  return a + b\n}\n"),
        ("lib/view.js", "export const View = () => <p>1</p>\n"),
        ("vite.config.js", "module.exports = {}\n"),
    ]);
    let found = task(&mut e, "typescript", &["lib"]);
    assert_eq!(found["classes"], json!(["lib/shop.js:4 Shop"]));
    assert_eq!(found["files"].as_array().unwrap().len(), 4);
    assert!(e.root.join("lib/shop.js").exists());
    let done = task(&mut e, "typescript", &["lib", "--apply"]);
    let mut to = names(&done["files"], "to");
    to.sort();
    assert_eq!(to, ["lib/index.ts", "lib/math.ts", "lib/shop.ts", "lib/view.tsx"]);
    let read = |n: &str| std::fs::read_to_string(e.root.join(n)).unwrap();
    assert_eq!(read("lib/shop.ts"), "class Shop {\n  name: string\n\n  constructor(name: string) {\n    this.name = name\n  }\n\n  say() {\n    return this.name\n  }\n}\n\nexport = Shop\n");
    assert_eq!(read("lib/math.ts"), "export const add = function (a: number, b: number) {\n  return a + b\n}\n");
    assert_eq!(read("lib/index.ts"), "import Shop from './shop'\nimport { add } from './math'\n\nvar app: Record<string, any> = {}\napp.shop = new Shop('a')\napp.sum = add(1, 2)\n\nexport = app\n");
    assert!(e.root.join("vite.config.js").exists() && !e.root.join("lib/shop.js").exists());
}

#[test]
fn unused_exports_and_files_are_told_from_what_tests_and_tools_use() {
    let mut e = Engine::on(SHOP);
    let v = task(&mut e, "unused", &[]);
    assert_eq!(names(&v["unused"], "name"), ["gone", "round"]);
    assert_eq!(v["unused"][1]["passed_on_by"], json!(["src/money/index.ts"]));
    assert_eq!(names(&v["used_by_tests"], "name"), ["forTests"]);
    assert_eq!(names(&v["used_in_own_file"], "name"), ["half"]);
    assert_eq!(v["files"], json!(["src/old.ts", "src/older.ts"]));
    let v = task(&mut e, "unused", &["src/money", "--entry", "src/old.ts"]);
    assert_eq!((names(&v["unused"], "name").len(), v["files"].clone()), (2, json!([])));
}

#[test]
fn unused_exports_of_commonjs_files_are_found() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"name": "a", "main": "index.js"}"#),
        ("index.js", "const a = require('./lib/a');\nconst { two } = require('./lib/b');\nconst c = require('./lib/c');\nconst d = require('./lib/d');\na.used();\na.m();\ntwo();\nc.x;\nconsole.log(d);\n"),
        ("lib/a.js", "function used() { return own(); }\nfunction never() {}\nfunction own() {}\nmodule.exports = { used, never, own, m() { return this.n(); }, n() {}, k: 1 };\nmodule.exports.__esModule = true;\n"),
        ("lib/b.js", "exports.one = () => 1;\nexports.two = exports.three = function () { return exports.one(); };\nmodule.exports.four = 4;\n"),
        // Whoever holds the whole object can read all of it.
        ("lib/c.js", "const o = { x: 1, y: 2 };\nmodule.exports = o;\n"),
        ("lib/d.js", "exports.z = 1;\n"),
    ]);
    let v = task(&mut e, "unused", &[]);
    assert_eq!(names(&v["unused"], "name"), ["never", "k", "three", "four"], "{v}");
    assert_eq!(names(&v["used_in_own_file"], "name"), ["own", "n", "one"], "{v}");
}

#[test]
fn tests_are_affected_by_what_they_run_and_not_by_types() {
    let mut e = Engine::on(SHOP);
    let v = task(&mut e, "affected-tests", &["src/money/rates.ts"]);
    assert_eq!(names(&v["tests"], "file"), ["src/money/rates.test.ts", "src/setup.test.ts"], "the nearest first");
    assert_eq!(v["tests"][1]["through"], json!(["r in src/setup.ts", "src/money/rates.ts"]));
    assert_eq!((v["by_types"].clone(), v["of"].clone()), (json!(["src/cart.test.ts"]), json!(3)));
    // Nobody takes `round` from the file between them.
    assert_eq!(task(&mut e, "affected-tests", &["src/money/round.ts"])["tests"], json!([]));
    assert_eq!(names(&task(&mut e, "affected-tests", &["src/money/index.ts"])["tests"], "file"), ["src/setup.test.ts"]);
}

#[test]
fn tests_are_affected_by_the_functions_that_changed() {
    let old = "export const a = () => 1;\nexport const b = () => a() + 1;\nexport const c = () => 3;\nconst log = (x: number) => x;\nexport const d = log(4);\n";
    let test = |n: &str| format!("import {{ {n} }} from \"./u\";\ntest(\"{n}\", () => void {n});\n");
    let tests: Vec<(String, String)> = ["a", "b", "c"].iter().map(|n| (format!("{n}.test.ts"), test(n))).collect();
    let mut files = vec![("tsconfig.json", "{}"), ("u.ts", old), ("k.ts", "export class K { m() { return import(\"./u\").then((u) => u.c()); } }\n"), ("k.test.ts", "import { K } from \"./k\";\ntest(\"k\", () => new K().m());\n")];
    files.extend(tests.iter().map(|(n, t)| (n.as_str(), t.as_str())));
    let mut e = Engine::on(&files);
    let git = |e: &Engine, args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&e.root).args(args).output().unwrap().status.success());
    git(&e, &["init", "-q"]);
    git(&e, &["add", "."]);
    git(&e, &["-c", "user.name=a", "-c", "user.email=a@a", "commit", "-qm", "a"]);
    let mut after = |new: &str| {
        std::fs::write(e.root.join("u.ts"), new).unwrap();
        let v = task(&mut e, "affected-tests", &[]);
        (names(&v["tests"], "file"), v["changed"].clone())
    };
    let all = ["a.test.ts", "b.test.ts", "c.test.ts", "k.test.ts"];
    assert_eq!(after(&old.replace("=> 1", "=> 9")), (vec!["a.test.ts".to_owned(), "b.test.ts".into()], json!(["a in u.ts"])));
    assert_eq!(after(&old.replace("=> 3", "=> 9")).0, ["c.test.ts", "k.test.ts"]);
    // Calls run when the file is loaded, and so does what they call.
    assert_eq!(after(&old.replace("=> x", "=> -x")).0, all);
    assert_eq!(after(&format!("// Why.\n{}", old.replace(";\n", "; // How.\n"))).0, Vec::<String>::new());
    assert_eq!(after(&format!("{old}console.log(1);\n")).0, all);
    assert_eq!(names(&task(&mut e, "affected-tests", &["u.ts:2"])["tests"], "file"), ["b.test.ts"]);
}

#[test]
fn failed_tests_are_told_by_name_place_and_message() {
    let test = "const { describe, it } = require(\"node:test\");\nconst { add } = require(\"../add\");\ndescribe(\"add\", () => {\n  it(\"adds\", () => {\n    if (add(1, 2) !== 3) throw new Error(\"wrong sum\");\n  });\n  it(\"adds text\", () => add(\"a\", 1));\n});\n";
    let mut e = Engine::on(&[
        ("package.json", r#"{"scripts": {"test": "node --test test/"}}"#),
        ("add.js", "exports.add = (a, b) => {\n  if (typeof a !== \"number\") throw new TypeError(\"no number\");\n  return a + b + 1;\n};\n"),
        ("test/add.test.js", test),
        ("test/bad.test.js", "require(\"./missing\");\n"),
    ]);
    let mut failed = |args: &[&str]| {
        let mut v = e.ask("semadex/task", json!({"task": "tests", "args": args, "cwd": e.root}));
        assert_eq!(v["ok"], false, "{v}");
        v["data"].take()
    };
    let v = failed(&["test/add.test.js"]);
    assert_eq!(names(&v["failed"], "at"), ["test/add.test.js:5", "test/add.test.js:7"], "{v}");
    assert_eq!((v["failed"][0]["name"].clone(), v["failed"][1]["thrown_at"].clone()), (json!("add > adds"), json!("add.js:2")));
    assert!(v["failed"][0]["message"].as_str().unwrap().contains("wrong sum"), "{v}");
    let v = failed(&["test/add.test.js:7"]);
    assert_eq!(names(&v["failed"], "name"), ["add > adds text"]);
    let v = failed(&["test/bad.test.js"]);
    assert!(v["failed"][0]["message"].as_str().unwrap().contains("Cannot find module './missing'"), "{v}");
    let r = e.answer("semadex/task", json!({"task": "tests", "args": ["add.js"], "cwd": e.root}));
    assert!(r["error"]["message"].as_str().unwrap().contains("affected-tests add.js"), "{r}");
}

#[test]
fn lines_that_no_test_runs_are_told() {
    let a = "import { b } from \"./b.ts\";\ntype X = { a: number };\nexport function one(x: X) {\n  if (x.a > 1) {\n    return b(x.a);\n  }\n  return 0;\n}\n";
    let mut e = Engine::on(&[
        ("package.json", r#"{"type": "module", "scripts": {"test": "node --test"}}"#),
        ("tsconfig.json", r#"{"compilerOptions": {"allowImportingTsExtensions": true, "noEmit": true}}"#),
        ("a.ts", a),
        ("b.ts", "export const b = (n: number) => {\n  return n;\n};\n"),
        ("c.ts", "export const c = 1;\n"),
        ("a.test.ts", "import { test } from \"node:test\";\nimport { one } from \"./a.ts\";\ntest(\"one\", () => { one({ a: 0 }); });\n"),
    ]);
    let files = |v: &Value| v["files"].as_array().unwrap().iter().map(|f| (f["file"].as_str().unwrap().to_owned(), f["never_ran"].clone())).collect::<Vec<_>>();
    let v = task(&mut e, "coverage", &[]);
    assert_eq!(files(&v), [("a.ts".to_owned(), json!([[5, 5]])), ("b.ts".to_owned(), json!([[2, 2]]))], "{v}");
    assert_eq!((v["lines"].clone(), v["ran"].clone(), v["never_loaded"].clone()), (json!(5), json!(3), json!(["c.ts"])));
    let v = task(&mut e, "coverage", &["c.ts"]);
    assert_eq!((files(&v), v["test_files"].clone()), (vec![("c.ts".to_owned(), json!([[1, 1]]))], json!([])));
    let git = |e: &Engine, args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&e.root).args(args).output().unwrap().status.success());
    git(&e, &["init", "-q"]);
    git(&e, &["add", "."]);
    git(&e, &["-c", "user.name=a", "-c", "user.email=a@a", "commit", "-qm", "a"]);
    std::fs::write(e.root.join("a.ts"), a.replace("return 0", "return 7").replace("b(x.a)", "b(x.a + 1)")).unwrap();
    let v = task(&mut e, "coverage", &["--since", "HEAD"]);
    assert_eq!((files(&v), v["lines"].clone()), (vec![("a.ts".to_owned(), json!([[5, 5]]))], json!(2)));
}

#[test]
fn a_profile_names_what_takes_the_time() {
    let map = "data:application/json;base64,eyJ2ZXJzaW9uIjozLCJzb3VyY2VzIjpbImIudHMiXSwibWFwcGluZ3MiOiJBQUdBO0FBQ0E7QUFDQTtBQUNBO0FBQ0E7QUFDQSJ9";
    let mut e = Engine::on(&[
        ("package.json", r#"{"scripts": {"test": "node --test", "work": "node a.js 200"}}"#),
        ("a.js", "const { busy } = require(\"./b.js\");\nfunction outer(ms) {\n  return busy(ms);\n}\nouter(Number(process.argv[2]));\n"),
        // Its lines are three further down in `b.ts`.
        ("b.js", &format!("exports.busy = function busy(ms) {{\n  const end = Date.now() + ms;\n  let s = \"\";\n  while (Date.now() < end) s = JSON.stringify([s.length]);\n  return s;\n}};\n//# sourceMappingURL={map}\n")),
        ("a.test.js", "require(\"node:test\")(\"a\", () => require(\"./b.js\").busy(200));\n"),
        ("s.js", "while (true);\n"),
    ]);
    let of = |v: &Value, name: &str| v["functions"].as_array().unwrap().iter().find(|f| f["name"] == name).unwrap_or_else(|| panic!("{name}: {v}")).clone();
    let v = task(&mut e, "profile", &["a.js", "200"]);
    let (busy, outer) = (of(&v, "busy"), of(&v, "outer"));
    assert_eq!((busy["file"].clone(), busy["line"].clone(), outer["line"].clone()), (json!("b.ts"), json!(4), json!(2)), "{v}");
    assert!(busy["own_ms"].as_f64().unwrap() > 50.0 && outer["ms"].as_f64() >= busy["ms"].as_f64(), "{v}");
    assert_eq!((v["lines"][0]["file"].clone(), v["lines"][0]["line"].clone()), (json!("b.ts"), json!(7)), "{v}");
    for words in [&["work"][..], &["test", "a.test.js"]] {
        let v = task(&mut e, "profile", words);
        assert_eq!(of(&v, "busy")["line"], 4);
    }
    // One that never comes to rest.
    let v = task(&mut e, "profile", &["--seconds", "1", "s.js"]);
    assert_eq!(v["lines"][0]["file"], "s.js", "{v}");
}

#[test]
fn files_that_need_each_other_are_a_cycle_unless_only_for_types() {
    let mut e = Engine::on(SHOP);
    let v = task(&mut e, "import-cycles", &[]);
    assert_eq!(v["cycles"], json!([{"group": 2, "files": ["src/older.ts", "src/old.ts"]}]));
}

#[test]
fn folders_that_use_each_other_are_told_with_their_imports() {
    let mut e = Engine::on(&[
        ("tsconfig.json", "{}"),
        ("src/a/x.ts", "import { y } from \"../b/y\";\nimport type { Z } from \"../c\";\nimport fs from \"node:fs\";\nexport const x: Z = y;\n"),
        ("src/b/y.ts", "export const y = 1;\nexport const later = () => import(\"../a/x\");\n"),
        ("src/c.ts", "export { x } from \"./a/x\";\nexport type Z = number;\n"),
        ("test/a.test.ts", "import { x } from \"../src/a/x\";\ntest(\"x\", () => x);\n"),
    ]);
    let v = task(&mut e, "dependencies", &[]);
    // `a` needs `c` for a type only.
    assert_eq!(v["circles"], json!([{"in": "src", "members": ["src/a", "src/b"], "places": ["src/a/x.ts:1", "src/b/y.ts:2"]}]));
    assert_eq!(names(&v["packages"], "to"), ["node:fs"]);
    let v = task(&mut e, "dependencies", &["src/b"]);
    assert_eq!((names(&v["uses"], "to"), names(&v["used_by"], "to")), (vec!["src/a/x.ts".to_owned()], vec!["src/a/x.ts".to_owned()]));
    let cwd = e.root.display().to_string();
    assert_eq!(e.ask("semadex/task", json!({"task": "dependencies", "args": ["--cycles"], "cwd": cwd}))["ok"], false);
}

#[test]
fn what_breaks_with_another_version_of_a_package_is_told_with_its_uses() {
    let old = "export interface Options { deep?: boolean; name: string; /** a */ size: 'a' | 'b' }\n\
        export declare function run<T>(a: T, o?: Options): Promise<T>;\nexport declare const gone: number;\n\
        export declare class Base { close(): void; private x: 1; }\nexport declare class Box extends Base { put(a: string): this; }\n";
    let new = "export interface Options { name: string; size: 'a' | 'b' | 'c'; must: number }\n\
        export declare function run<U>(a: U, o: Options, more?: 1): Promise<U>;\n\
        export declare class Base { close(now: boolean): void; private y: 1; }\nexport declare class Box extends Base { put(a: string | number): this; }\nexport declare const added: 1;\n";
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"module": "preserve", "strict": true}, "include": ["src"]}"#),
        ("package.json", r#"{"dependencies": {"pkg": "1"}}"#),
        ("node_modules/pkg/package.json", r#"{"name": "pkg", "version": "1.0.0", "types": "index.d.ts", "peerDependencies": {"react": "17"}}"#),
        ("node_modules/pkg/index.d.ts", old),
        (".cache/semadex/api/pkg@2.0.0/tsconfig.json", r#"{"files": []}"#),
        (".cache/semadex/api/pkg@2.0.0/node_modules/pkg/package.json", r#"{"name": "pkg", "version": "2.0.0", "types": "index.d.ts", "peerDependencies": {"react": "19"}}"#),
        (".cache/semadex/api/pkg@2.0.0/node_modules/pkg/index.d.ts", new),
        ("src/a.ts", "import { run, gone as g, Box } from 'pkg';\nexport const a = run(g, {\n  deep: true, name: '', size: 'a' });\nnew Box().close();\n"),
    ]);
    let v = task(&mut e, "api-diff", &["pkg@2.0.0"]);
    let all: Vec<(String, String, Value)> = v["breaks_users"].as_array().unwrap().iter().map(|c| (c["name"].as_str().unwrap().into(), c["change"].as_str().unwrap().into(), c["used_at"].clone())).collect();
    let one = |n: &str, c: &str, at: &[&str]| (n.to_owned(), c.to_owned(), json!(at));
    assert_eq!(all, [
        // `Box` has it from there.
        one("Base.close", "needs `now: boolean`", &["src/a.ts:4"]),
        one("Options.deep", "is gone", &["src/a.ts:3"]),
        one("Options.size", "is `'a' | 'b' | 'c'`, was `'a' | 'b'`", &["src/a.ts:3"]),
        one("gone", "is gone", &["src/a.ts:1"]),
        one("run", "`o` has to be given", &["src/a.ts:1", "src/a.ts:2"]),
    ]);
    assert_eq!((names(&v["breaks_implementers"], "name"), v["new"].clone()), (vec!["Options.must".to_owned()], json!(["added"])));
    assert_eq!(v["package_json"], json!(["asks for react 19 beside it, was 17"]));
}

#[test]
fn a_package_json_is_checked_and_can_be_asked() {
    let own = r#"{
  "name": "Bad Name", "version": "1.0", "type": "esm",
  "main": "lib/b.js", "types": "dist/a.d.ts",
  "bin": {"x": "lib/a.js"},
  "exports": {".": {"default": "./lib/a.js", "types": "./lib/c.d.ts"}, "sub": "lib/a.js"},
  "scripts": {
    "build": "tsc -p tsconfig.none.json", "prebuild:x": "x", "build:x": "\"a\" && npm run buidl && node lib/zz.js",
    "all": "cd sub && npm run own && npm run build", "all": "npm run build:x -w a && npm run build"
  },
  "dependancies": {},
  "dependencies": {"react": "^1..0", "tagged": "next", "none": "workspace:*", "in": "workspace:^", "gone": "1", "old": "^2.0"},
  "devDependencies": {"react": "^18", "there": "1.x || 3"}
}
"#;
    let mut e = Engine::on(&[
        ("package.json", own),
        ("tsconfig.json", "{}"),
        ("lib/a.js", "import { a } from 'there';\nimport 'there/deep';\na;\n"),
        ("sub/package.json", r#"{"name": "in", "private": true, "main": "none.js", "scripts": {"own": "cd .. && npm run build"}}"#),
        ("node_modules/old/package.json", r#"{"name": "old", "version": "1.9.0"}"#),
        ("node_modules/there/package.json", r#"{"name": "there", "version": "1.9.0", "description": "It is there."}"#),
        ("node_modules/tagged/package.json", r#"{"name": "tagged", "version": "0.0.1-x"}"#),
        ("node_modules/react/package.json", r#"{"name": "react", "version": "18.3.1"}"#),
        ("ci.yml", "- run: npm run build\n- run: npm run build:x\n"),
        ("sub/README.md", "npm run build\n"),
    ]);
    let uri = e.uri("package.json");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    let found: Vec<String> = r["items"].as_array().unwrap().iter().map(|d| format!("{} {}: {}", d["range"]["start"]["line"], d["code"].as_str().unwrap(), d["message"].as_str().unwrap())).collect();
    let mut found: Vec<&str> = found.iter().map(String::as_str).collect();
    found.sort_by_key(|f| f.split(' ').next().unwrap().parse::<u32>().unwrap());
    assert_eq!(found, [
        "1 version: npm refuses the version \"1.0\"; it has to be like `1.2.3`",
        "1 name: npm refuses to publish a package with the name `Bad Name`; it takes small letters, digits, `-`, `.` and `_`",
        "1 type: Node only knows \"module\" and \"commonjs\" here, so \"esm\" does nothing",
        "2 missing-file: `main` names `lib/b.js`, which isn't there",
        "3 no-shebang: `lib/a.js` doesn't start with `#!/usr/bin/env node`, so a shell can't run it",
        "4 exports: Node refuses `exports` with the key `sub`; it has to start with `.`, as the others here do",
        "4 exports: nothing gets to `types`, since `default` before it fits always; it belongs last",
        "4 missing-file: `exports` names `./lib/c.d.ts`, which isn't there",
        "4 exports: Node refuses `lib/a.js` in `exports`; a path has to start with `./`",
        "6 missing-file: there is no file `tsconfig.none.json`",
        "6 missing-script: there is no script `buidl`; did you mean `build`?",
        "6 missing-file: there is no file `lib/zz.js`",
        "7 duplicate-key: `all` is here twice; only the one in line 8 counts",
        "7 missing-script: there is no script `build` in that folder",
        "9 unknown-key: npm doesn't know `dependancies`; did you mean `dependencies`?",
        "10 listed-twice: `react` is also in `devDependencies`; npm takes this one",
        "10 version-range: `^1..0` is no range of versions, so npm can't install `react`",
        "10 workspace: no package of this repository has the name `none`",
        "10 not-installed: `gone` is not installed; `npm install` does it",
        "10 not-installed: 1.9.0 of `old` is installed, which `^2.0` doesn't allow; `npm install` gets another",
    ]);
    // The end of a name that stands behind an escape.
    let typo = r["items"].as_array().unwrap().iter().find(|d| d["message"].as_str().unwrap().contains("buidl")).unwrap();
    let at = own.lines().nth(6).unwrap().find("buidl").unwrap();
    assert_eq!((&typo["range"]["start"]["character"], &typo["range"]["end"]["character"]), (&json!(at), &json!(at + 5)));
    let all = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    assert!(names(&all["items"], "uri").contains(&e.uri("sub/package.json")));

    let symbols = e.ask("textDocument/documentSymbol", json!({"textDocument": {"uri": uri}}));
    let scripts = symbols.as_array().unwrap().iter().find(|s| s["name"] == "scripts").unwrap();
    assert_eq!(names(&scripts["children"], "name"), ["build", "prebuild:x", "build:x", "all", "all"]);
    let lines = |v: &Value| -> Vec<String> { v.as_array().unwrap().iter().map(|l| format!("{}:{}", l["uri"].as_str().unwrap().rsplit('/').next().unwrap(), l["range"]["start"]["line"].as_u64().unwrap() + 1)).collect() };
    let at = |word: &str| {
        let i = own.find(word).unwrap() + 1;
        let line = own[..i].matches('\n').count();
        json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": i - own[..i].rfind('\n').unwrap() - 1}, "context": {"includeDeclaration": false}})
    };
    let found = e.ask("textDocument/references", at("\"build\""));
    assert_eq!(lines(&found), ["package.json:8", "package.json:1", "ci.yml:1"]);
    let found = e.ask("textDocument/references", at("\"there\""));
    assert_eq!(lines(&found), ["a.js:1", "a.js:2"]);
    let found = e.ask("textDocument/definition", at("\"there\""));
    assert!(found[0]["uri"].as_str().unwrap().ends_with("node_modules/there/package.json"));
    let found = e.ask("textDocument/hover", at("\"there\""));
    assert!(found["contents"]["value"].as_str().unwrap().starts_with("**there 1.9.0**, asked for as `1.x || 3`\n\nIt is there."));
    let mut p = at("\"build:x\"");
    p["newName"] = json!("make");
    let r = e.ask("textDocument/rename", p);
    let edits = |f: &str| r["changes"][e.uri(f)].as_array().unwrap().iter().map(|e| e["newText"].as_str().unwrap()).collect::<Vec<_>>();
    // `-w a` runs that of another package.
    assert_eq!((edits("package.json"), edits("ci.yml")), (vec!["make"; 2], vec!["make"]));
}

#[test]
fn what_surely_fails_in_plain_javascript_is_found() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"type": "module"}"#),
        (".eslintrc.json", r#"{"globals": {"FROM_CONFIG": "readonly"}}"#),
        ("b.js", "export function foo(a, b) { return a + b; }\nexport const obj = { one: 1 };\nexport class Cart { add() {} }\nexport class Open { }\nfor (const n of ['x']) Open.prototype[n] = foo;\n"),
        ("page.js", "window.app = {};\nconst shared = 1;\n"),
        ("other.js", "const shared = 2;\nshared;\nfromAPage();\n"),
        ("a.js", "import { foo, bar, obj, Cart, Open } from './b.js';\n\
            import * as all from './b.js';\nimport './none.js';\n/* global told, more */\n/** @type {Nowhere} */\n\
            const k = 1;\nk = 2;\ncnsole.log(told, app, FROM_CONFIG, __dirname, typeof maybe);\nfoo(1);\nobj.two;\nobj.added = 1;\nobj.added;\n\
            new Cart().remove();\nnew Open().some;\nMath.flor(1);\nall.nope;\n// eslint-disable-next-line no-undef\nquiet();\nfunction F() { this.a = 1; }\nnew F().b;\nwindow.anything;\n"),
        ("near.js", "/** @private */\nexport class Pool { run() {}\n/** @private */ size() {}\n/** @private */ lost() {} }\nfunction helper(c) { return helperr(c); }\nundefinedFn(helper);\nnull.x;\n"),
        ("flow.js", "/**\n * @flow strict\n */\nexport type A = {| a: ?string |};\nexport function g(a: A): %checks { return a.b; }\n"),
        ("user.js", "import { Pool } from './near.js';\nnew Pool().size();\n"),
    ]);
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    let found = |r: &Value, file: &str| -> Vec<String> {
        let mut all: Vec<(u64, String)> = r.as_array().unwrap().iter().filter(|d| d["severity"].as_u64().unwrap() <= 2)
            .map(|d| (d["range"]["start"]["line"].as_u64().unwrap() + 1, format!("{} {}", d["code"], if d["severity"] == 1 { "error" } else { "warning" }))).collect();
        all.sort();
        assert!(!all.is_empty(), "{file}");
        all.into_iter().map(|(l, c)| format!("{l} {c}")).collect()
    };
    let of = |f: &str| r["items"].as_array().unwrap().iter().find(|i| i["uri"].as_str().unwrap().ends_with(f)).unwrap()["items"].clone();
    let wanted = ["1 2305 error", "3 2882 error", "7 2588 error", "8 2552 error", "10 2339 warning", "13 2339 warning", "15 2551 error", "16 2339 error"];
    assert_eq!(found(&of("/a.js"), "a.js"), wanted);
    // Two pages can have a `shared` each.
    assert_eq!(found(&of("/other.js"), "other.js"), ["3 2304 warning"]);
    let one = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri("a.js")}}));
    assert_eq!(found(&one["items"], "a.js"), wanted);
    assert_eq!(found(&of("/flow.js"), "flow.js"), ["5 2339 error"]);
    // Like another name, which TypeScript only hints at.
    let near = of("/near.js");
    assert_eq!(found(&near, "near.js"), ["5 2552 error", "6 2304 error", "7 18050 error"]);
    let unread: Vec<_> = near.as_array().unwrap().iter().filter(|d| d["code"] == 6133).map(|d| d["message"].as_str().unwrap()).collect();
    assert_eq!(unread, ["'lost' is declared but its value is never read."]);
}

#[test]
fn a_package_is_known_by_its_declarations() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"types": []}}"#),
        ("a.ts", "export {}\n"),
        ("node_modules/lib/package.json", r#"{"name": "lib", "version": "1.2.3", "types": "index.d.ts", "exports": {".": {"types": "./index.d.ts"}, "./more": {"types": "./more.d.ts"}}}"#),
        ("node_modules/lib/index.d.ts", "import { Base } from './inner'\nexport * from './inner'\nexport declare const it: Base\n"),
        (
            "node_modules/lib/inner.d.ts",
            "/**\n * Adds up. Slowly.\n */\nexport declare function add(a: number): number\nexport declare function add(\n  a: string,\n): string\nexport interface Base { /** Ends it. */ end(): void }\nexport declare class Big<T> implements Base { of: T; end(): void }\nexport declare class Bigger extends Big<string> {}\n",
        ),
        ("node_modules/lib/more.d.ts", "declare function more(): void\ndeclare namespace more { const x: 1 }\nexport = more\n"),
        ("node_modules/plain/package.json", r#"{"name": "plain", "main": "main.js"}"#),
        ("node_modules/plain/main.js", "/** Doubles. */\nmodule.exports = function twice(n) { return n * 2 }\n"),
    ]);
    let v = task(&mut e, "package-api", &["lib"]);
    assert_eq!(names(&v["exports"], "name"), ["add", "Big", "Bigger", "it", "Base"]);
    assert_eq!(names(&v["exports"], "signature")[..3], ["function add(a: number): number  (+1 overloads)", "class Big<T> implements Base", "class Bigger extends Big<string>"]);
    assert_eq!((v["exports"][0]["about"].clone(), v["entries"].clone(), v["version"].clone()), (json!("Adds up."), json!(["lib/more"]), json!("1.2.3")));
    // An inherited member, and a value with its type.
    let v = task(&mut e, "package-api", &["lib", "Bigger.end", "it"]);
    assert_eq!(names(&v["found"], "name"), ["Bigger.end", "it"]);
    assert_eq!((names(&v["found"][1]["declarations"], "kind"), &v["found"][1]["type"]), (vec!["constant".to_owned(), "interface".to_owned()], &json!("Base")));
    assert_eq!(names(&task(&mut e, "package-api", &["lib/more"])["exports"], "signature"), ["export = function more(): void", "const x: 1"]);
    let v = task(&mut e, "package-api", &["plain"]);
    assert_eq!((v["exports"][0]["signature"].clone(), v["exports"][0]["about"].clone()), (json!("module.exports = function twice(n)"), json!("Doubles.")), "{v}");
    let r = e.answer("semadex/task", json!({"task": "package-api", "args": ["nothing"], "cwd": "/"}));
    assert!(r["error"]["message"].as_str().unwrap().contains("not installed"), "{r}");
}

/// Applies the edits of a move and gives the lines that changed.
fn moved(e: &mut Engine, from: &str, to: &str) -> Vec<String> {
    let edit = e.ask("workspace/willRenameFiles", json!({"files": [{"oldUri": e.uri(from), "newUri": e.uri(to)}]}));
    let mut out = Vec::new();
    for d in edit["documentChanges"].as_array().into_iter().flatten() {
        let file = d["textDocument"]["uri"].as_str().unwrap().strip_prefix(&e.uri("")).unwrap().to_owned();
        let text = std::fs::read_to_string(e.root.join(&file)).unwrap();
        for c in d["edits"].as_array().unwrap() {
            let line = c["range"]["start"]["line"].as_u64().unwrap() as usize;
            let (a, b) = (c["range"]["start"]["character"].as_u64().unwrap() as usize, c["range"]["end"]["character"].as_u64().unwrap() as usize);
            out.push(format!("{file}:{} {} -> {}", line + 1, &text.lines().nth(line).unwrap()[a..b], c["newText"].as_str().unwrap()));
        }
    }
    out.sort();
    out
}

#[test]
fn imports_follow_a_moved_file_or_folder() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "allowJs": true, "types": [], "paths": {"@/*": ["./src/*"]}}}"#),
        ("src/a.ts", "import { b } from './lib/b'\nimport './look.css'\nexport const a = b\n"),
        ("src/look.css", ""),
        ("src/lib/b.ts", "import { c } from './c'\nexport const b = c\n"),
        ("src/lib/c.ts", "export const c = 1\n"),
        ("src/lib/b.test.ts", "import { b } from '@/lib/b'\ndeclare const vi: any\nvi.mock('./c', () => ({ c: 2 }))\nvi.mock('@/lib/c')\nnew URL('./c.ts', import.meta.url)\nb\n"),
        ("src/old.js", "const { b } = require('./lib/b')\nmodule.exports = b\n"),
        ("src/A.vue", "<script setup>\nimport { b } from './lib/b'\nimport { c } from '@/lib/c'\n</script>\n<template><img src=\"./look.css\"></template>\n"),
        ("src/main.ts", "import A from './A.vue'\nA\n"),
    ]);
    assert_eq!(moved(&mut e, "src/lib/c.ts", "src/other/d.ts"), [
        "src/A.vue:3 @/lib/c -> @/other/d",
        "src/lib/b.test.ts:3 ./c -> ../other/d",
        "src/lib/b.test.ts:4 @/lib/c -> @/other/d",
        "src/lib/b.test.ts:5 ./c.ts -> ../other/d.ts",
        "src/lib/b.ts:1 ./c -> ../other/d",
    ]);
    assert_eq!(moved(&mut e, "src/lib", "src/deep/er"), [
        "src/A.vue:2 ./lib/b -> ./deep/er/b",
        "src/A.vue:3 @/lib/c -> @/deep/er/c",
        "src/a.ts:1 ./lib/b -> ./deep/er/b",
        "src/lib/b.test.ts:1 @/lib/b -> @/deep/er/b",
        "src/lib/b.test.ts:4 @/lib/c -> @/deep/er/c",
        "src/old.js:1 ./lib/b -> ./deep/er/b",
    ]);
    assert_eq!(moved(&mut e, "src", "code"), ["tsconfig.json:1 ./src/* -> ./code/*"]);
    assert_eq!(moved(&mut e, "src/A.vue", "src/ui/B.vue"), [
        "src/A.vue:2 ./lib/b -> ../lib/b",
        "src/A.vue:5 ./look.css -> ../look.css",
        "src/main.ts:1 ./A.vue -> ./ui/B.vue",
    ]);
    assert_eq!(moved(&mut e, "src/look.css", "src/ui/look.css"), ["src/A.vue:5 ./look.css -> ./ui/look.css", "src/a.ts:2 ./look.css -> ./ui/look.css"]);
}

#[test]
fn a_moved_file_keeps_the_ending_and_settings_name_it() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"allowImportingTsExtensions": true, "noEmit": true, "module": "nodenext"}}"#),
        ("package.json", "{\n\"name\": \"lib\",\n\"main\": \"./src/a\",\n\"exports\": {\"./src/a.ts\": \"./src/a.ts\"},\n\"scripts\": {\"go\": \"node src/a.ts dist/src/a.ts\"}\n}\n"),
        ("b/package.json", r#"{"scripts": {"go": "node src/a.ts"}}"#),
        ("b/src/a.ts", "export {};\n"),
        (".github/workflows/ci.yml", "run: node src/a.ts\n"),
        ("src/a.ts", "export const a = 1;\n"),
        ("src/main.ts", "import { a } from \"./a.ts\";\na;\n"),
    ]);
    let expected = [
        ".github/workflows/ci.yml:1 src/a.ts -> src/c/a.ts",
        "package.json:3 ./src/a -> ./src/c/a",
        "package.json:4 ./src/a.ts -> ./src/c/a.ts",
        "package.json:5 src/a.ts -> src/c/a.ts",
        "src/main.ts:1 ./a.ts -> ./c/a.ts",
    ];
    assert_eq!(moved(&mut e, "src/a.ts", "src/c/a.ts"), expected);
}

fn found(e: &mut Engine) -> Vec<String> {
    let r = e.ask("workspace/diagnostic", json!({}));
    let mut out = Vec::new();
    for f in r["items"].as_array().unwrap() {
        let file = f["uri"].as_str().unwrap().strip_prefix(&e.uri("")).unwrap().to_owned();
        out.extend(f["items"].as_array().unwrap().iter().filter(|d| d["severity"] != 4).map(|d| format!("{file}:{} {} {}", d["range"]["start"]["line"].as_u64().unwrap() + 1, d["severity"], d["code"]).replace('"', "")));
    }
    out.sort();
    out
}

#[test]
fn files_outside_of_every_config_get_the_nearest_options() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true}, "include": ["src"]}"#),
        ("src/a.ts", "export const a: number = 'a';\n"),
        // The name is wrong with any options, the type perhaps.
        ("scripts/b.ts", "const b: number = 'b';\nnope;\nexport {};\n"),
        ("scripts/c.ts", "import { x } from 'gone';\nconst c: number = 'c';\n__dirname;\n"),
        ("test/fixtures/d.ts", "const d: number = 'd';\nnope;\nexport {};\n"),
    ]);
    assert_eq!(found(&mut e), ["scripts/b.ts:1 2 2322", "scripts/b.ts:2 1 2304", "src/a.ts:1 1 2322"]);
}

#[test]
fn lint_follows_what_the_project_sets() {
    let code = "async function f() {}\nf();\n[1].sort();\nif (Math) throw 'a';\nexport {};\n";
    let base = [("tsconfig.json", r#"{"compilerOptions": {"strict": true, "target": "es2022"}}"#), ("src/a.ts", code), ("test/a.ts", code)];
    let with = |more: &[(&str, &str)]| found(&mut Engine::on(&[&base[..], more].concat()));
    let flat = "export default config(...preset, {
        rules: { '@typescript-eslint/no-floating-promises': 'off', '@typescript-eslint/only-throw-error': ['error', {}] },
    }, { files: ['test/**/*.ts'], rules: { '@typescript-eslint/no-floating-promises': 1, '@typescript-eslint/only-throw-error': 0 } });";
    let expected = ["src/a.ts:3 2 require-array-sort-compare", "src/a.ts:4 2 only-throw-error", "test/a.ts:2 2 no-floating-promises", "test/a.ts:3 2 require-array-sort-compare"];
    assert_eq!(with(&[("eslint.config.mjs", flat)]), expected);
    let old = [
        (".eslintrc.yml", "root: true\nrules:\n  '@typescript-eslint/require-array-sort-compare': off\n"),
        ("test/.eslintrc.json", r#"{"overrides": [{"files": "*.ts", "rules": {"@typescript-eslint/no-floating-promises": ["off"]}}]} // c"#),
    ];
    assert_eq!(with(&old), ["src/a.ts:2 2 no-floating-promises"]);
    let ox = [(".oxlintrc.json", r#"{"rules": {"typescript/no-floating-promises": "allow"}, "overrides": [{"files": ["src/*.ts"], "rules": {"typescript/require-array-sort-compare": "off"}}]}"#)];
    assert_eq!(with(&ox), ["test/a.ts:3 2 require-array-sort-compare"]);
}

#[test]
fn an_import_is_offered_only_where_it_helps() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "target": "esnext", "module": "node16", "verbatimModuleSyntax": true, "types": []}}"#),
        ("package.json", r#"{"type": "module"}"#),
        ("lib.ts", "export interface Kind { a: 1 }\nexport const from = 1, make = () => 1;\n"),
        ("old/package.json", r#"{"type": "commonjs"}"#),
        ("old/tool-box.ts", "const make = () => 1;\nexport = { make };\n"),
        ("old/parts.ts", "namespace parts { export const part = () => 1; }\nexport = parts;\n"),
    ]);
    let mut offers = |file: &str, source: &str| -> Vec<(String, String)> {
        std::fs::write(e.root.join(file), source).unwrap();
        e.open(file);
        let uri = e.uri(file);
        let problems = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].take();
        let mut all = Vec::new();
        for d in problems.as_array().unwrap() {
            let found = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": d["range"], "context": {"diagnostics": [d], "only": ["quickfix"]}}));
            for a in found.as_array().unwrap() {
                all.push((a["title"].as_str().unwrap().to_owned(), applied(source, &a["edit"]["changes"][&uri])));
            }
        }
        all
    };
    // A keyword with a slip in it leaves loose names.
    let broken = offers("a.ts", "import tyep { Kind } from './lib.js';\nexport let k: Kind;\n");
    assert!(!broken.iter().any(|(t, _)| t.contains("import from") || t.contains("missing imports") || t.starts_with("Declare function")), "{broken:?}");
    // An error further away is no reason.
    let far = offers("b.ts", "export const a = make();\n\n\n\nexport const b = = 1;\n");
    assert!(far.iter().any(|(t, _)| t == "Add import from \"./lib.js\""), "{far:?}");
    let all = offers("c.ts", "export let k: Kind;\nexport const m = make();\n");
    let all = all.iter().find(|(t, _)| t == "Add all missing imports").unwrap();
    assert!(all.1.contains("type Kind"), "{all:?}");
    let itself = offers("d.ts", "export const madeUp = useMadeUp();\n");
    assert!(!itself.iter().any(|(t, _)| t == "Change to `madeUp`"), "{itself:?}");
    let old = offers("old/a.ts", "const a = part();\nexport = a;\n");
    let (_, text) = old.iter().find(|(t, _)| t.contains("`parts.part`")).unwrap_or_else(|| panic!("{old:?}"));
    assert!(text.contains("import parts = require(\"./parts\")") && text.contains("const a = parts.part();"), "{text}");
    let old = offers("old/b.ts", "import mine = require(\"./parts.js\");\nconst a = part();\nexport = [a, mine];\n");
    assert_eq!(old[0], ("Use `mine.part`".to_owned(), "import mine = require(\"./parts.js\");\nconst a = mine.part();\nexport = [a, mine];\n".to_owned()));
}

#[test]
fn sorted_imports_keep_the_style_of_the_file() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "types": []}}"#),
        ("lib.ts", "export interface Kind { a: 1 }\nexport const go = 1, make = () => 1;\n"),
        ("node_modules/ext/index.d.ts", "declare global { interface Own { x: 1 } }\nexport type A = 1;\n"),
        ("a.ts", "import type {} from 'ext'\nimport {\n  make,\n  go,\n} from './lib'\nimport { Kind } from './lib'\n\nexport * from './z'\nexport * from './b'\nexport const x: Own = { x: 1 }, y = [make, go]\n"),
        ("b.ts", "import { go } from './lib'\nimport type {} from 'ext'\n\nexport const x: Own = { x: 1 }, y = go\n"),
        ("z.ts", "export const z = make()\n"),
    ]);
    let mut organized = |file: &str| {
        let uri = e.uri(file);
        let source = std::fs::read_to_string(e.root.join(file)).unwrap();
        e.open(file);
        let end = json!({"line": source.matches('\n').count(), "character": 0});
        let found = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": {"start": {"line": 0, "character": 0}, "end": end}, "context": {"diagnostics": [], "only": ["source.organizeImports"]}}));
        applied(&source, &found[0]["edit"]["changes"][&uri])
    };
    assert_eq!(organized("a.ts"), "import type {} from 'ext'\nimport {\n  go,\n  make,\n} from './lib'\n\nexport * from './z'\nexport * from './b'\nexport const x: Own = { x: 1 }, y = [make, go]\n");
    let b = organized("b.ts");
    assert!(b.contains("import type {} from 'ext'\n") && b.contains("import { go } from './lib'\n"), "{b}");
    e.open("z.ts");
    let uri = e.uri("z.ts");
    let d = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"][0].take();
    let found = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": d["range"], "context": {"diagnostics": [d], "only": ["quickfix"]}}));
    let add = found.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().starts_with("Add import")).unwrap();
    assert_eq!(applied("export const z = make()\n", &add["edit"]["changes"][&uri]).lines().next(), Some("import { make } from \"./lib\""));
}

#[test]
fn a_search_finds_own_names_first() {
    let many: String = (0..300).map(|i| format!("export interface L{i} {{ value: {i} }}\n")).collect();
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "types": ["big"]}}"#),
        ("node_modules/@types/big/index.d.ts", &format!("{many}export const onlyThere: 1;\n")),
        ("z.ts", "export class Z { value = 1; getUserName() {} }\nexport type T = 1;\nexport const f = () => 1;\n"),
    ]);
    let mut names = |query: &str| {
        let found = e.ask("workspace/symbol", json!({"query": query}));
        found.as_array().unwrap().iter().map(|s| format!("{} {} {}", s["name"].as_str().unwrap(), s["kind"], s["location"]["uri"].as_str().unwrap().rsplit('/').next().unwrap())).collect::<Vec<_>>()
    };
    let all = names("value");
    assert_eq!(all[0], "value 7 z.ts", "{:?}", all.iter().filter(|n| n.contains("z.ts")).collect::<Vec<_>>());
    assert_eq!(names("getName")[0], "getUserName 6 z.ts");
    assert_eq!(names("onlyThere"), ["onlyThere 13 index.d.ts"]);
    assert_eq!(names("alue").iter().filter(|n| n.ends_with(" z.ts")).count(), 1);
    assert_eq!(names("vlue"), Vec::<String>::new());
}

#[test]
fn implementations_of_a_property_give_it_a_value() {
    let source = "export interface P { x: number }\nexport class A implements P { x = 1 }\nconst x = 2;\nexport const all: P[] = [{ x: 1 }, { x }, new A()];\nexport const sum = all.map(p => p.x);\nexport abstract class B implements P { abstract x: number }\n";
    let mut e = Engine::on(&[("tsconfig.json", r#"{"compilerOptions": {"strict": true}}"#), ("a.ts", source)]);
    e.open("a.ts");
    let uri = e.uri("a.ts");
    let found = e.ask("textDocument/implementation", json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 21}}));
    let places: Vec<_> = found.as_array().unwrap().iter().map(|l| (l["range"]["start"]["line"].as_u64().unwrap(), l["range"]["start"]["character"].as_u64().unwrap())).collect();
    assert_eq!(places, [(1, 30), (3, 27), (3, 37)]);
}

#[test]
fn a_public_name_follows_a_move_only_where_a_pattern_makes_it() {
    let package = |exports: &str| format!(r#"{{"name": "@own/lib", "exports": {exports}}}"#);
    let config = r#"{"compilerOptions": {"module": "esnext", "moduleResolution": "bundler", "types": [], "paths": {"@own/lib/*": ["./src/*.ts"]}}}"#;
    for (exports, edits) in [(r#"{"./package.json": "./package.json", "./*": "./dist/*.js"}"#, 1), (r#"{"./deep/x": "./dist/deep/x.js", "./*": "./dist/*.js"}"#, 0)] {
        let mut e = Engine::on(&[("package.json", &package(exports)), ("tsconfig.json", config), ("src/deep/x.ts", "export const x = 1\n"), ("test/x.ts", "import { x } from '@own/lib/deep/x'\nx\n")]);
        let found = moved(&mut e, "src/deep/x.ts", "src/deep/y.ts");
        assert_eq!(found.iter().filter(|f| f.contains("@own/lib/deep/y")).count(), edits, "{found:?}");
    }
}

#[test]
fn what_tsrs_leaves_out_follows_a_move_too() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "jsx": "react-jsx", "types": []}}"#),
        ("package.json", "{\n  \"name\": \"me\",\n  \"exports\": {\"./more\": \"./lib/a/more.ts\"}\n}\n"),
        ("user.ts", "import type { C } from 'me/more'\nexport type D = C\n"),
        ("context.ts", "export interface Context { a: 1 }\n"),
        ("jsx/jsx-runtime.ts", "export const jsx = 1\n"),
        ("lib/more.ts", ""),
        ("lib/a/more.ts", "import type { Context } from '../../context'\ndeclare module '../../context' {\n  interface Context { b: 2 }\n}\nexport type C = Context\n"),
        ("lib/a/view.tsx", "/** @jsxImportSource ../../jsx */\nexport const v = 1\n"),
    ]);
    assert_eq!(moved(&mut e, "lib/a", "lib/b/c"), [
        "lib/a/more.ts:1 ../../context -> ../../../context",
        "lib/a/more.ts:2 ../../context -> ../../../context",
        "lib/a/view.tsx:1 ../../jsx -> ../../../jsx",
        "package.json:3 ./lib/a -> ./lib/b/c",
    ]);
}

#[test]
fn a_check_does_not_depend_on_what_was_asked_before() {
    let strict = |s: bool| format!(r#"{{"compilerOptions": {{"strict": {s}, "module": "esnext", "moduleResolution": "bundler", "types": []}}}}"#);
    let mut e = Engine::on(&[
        ("a/tsconfig.json", &strict(false)),
        ("a/x.ts", "export const n: number = null\n"),
        ("a/y.ts", "import { n } from './x'\nexport const m = n\n"),
        ("b/tsconfig.json", &strict(true)),
        ("b/z.ts", "import { n } from '../a/x'\nn\n"),
    ]);
    // Loads only the stricter project, which has `a/x.ts` as well.
    e.at("textDocument/hover", "b/z.ts", "n", json!({}));
    let r = e.ask("workspace/diagnostic", json!({}));
    let errors: Vec<&Value> = r["items"].as_array().unwrap().iter().flat_map(|f| f["items"].as_array().unwrap()).filter(|d| d["severity"] == 1).collect();
    assert_eq!(errors, Vec::<&Value>::new());
}

#[test]
fn an_open_file_keeps_its_place_in_the_project() {
    // TypeScript loses what is added to `Map` after a module that adds to it through `index`.
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "types": []}, "include": ["src"]}"#),
        ("src/context.ts", "export interface Map {}\n"),
        ("src/index.ts", "export type { Map } from './context'\n"),
        ("src/more/0/add.ts", "declare module '../../context' {\n  interface Map { zero: 1 }\n}\nexport {}\n"),
        ("src/more/a/add.ts", "interface A { a: 1 }\ndeclare module '../../context' {\n  interface Map extends A {}\n}\nexport {}\n"),
        ("src/more/a/use.ts", "import type { Map } from '../../context'\nimport './add'\nexport const a = (m: Map) => m.a\n"),
        ("src/more/b/add.ts", "declare module '../..' {\n  interface Map { b: 1 }\n}\nexport {}\n"),
    ]);
    e.open("src/more/a/use.ts");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri("src/more/a/use.ts")}}));
    assert_eq!(r["items"], json!([]));
}

#[test]
fn a_config_that_another_extends_learns_of_new_files() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"files": [], "references": [{"path": "./tsconfig.a.json"}, {"path": "./tsconfig.b.json"}]}"#),
        ("tsconfig.a.json", r#"{"extends": "./tsconfig.b.json", "include": ["a"]}"#),
        ("tsconfig.b.json", r#"{"compilerOptions": {"composite": true, "module": "esnext", "moduleResolution": "bundler", "types": []}, "include": ["b"]}"#),
        ("a/x.ts", "export const x = 1\n"),
        ("b/y.ts", "import { z } from './z'\nexport const y = z\n"),
    ]);
    let errors = |e: &mut Engine| {
        let r = e.ask("workspace/diagnostic", json!({}));
        r["items"].as_array().unwrap().iter().flat_map(|f| f["items"].as_array().unwrap().clone()).filter(|d| d["severity"] == 1).map(|d| d["code"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(errors(&mut e), [json!(2307)]);
    std::fs::write(e.root.join("b/z.ts"), "export const z = 1\n").unwrap();
    let uri = e.uri("b/z.ts");
    e.send(json!({"method": "workspace/didChangeWatchedFiles", "params": {"changes": [{"uri": uri, "type": 1}]}}));
    assert_eq!(errors(&mut e), Vec::<Value>::new());
}

/// As Yarn keeps a package.
fn archive(e: &Engine, package: &str, files: &[(&str, &str)]) {
    let path = e.root.join(format!(".yarn/cache/{package}.zip"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, text) in files {
        zip.start_file(format!("node_modules/{package}/{name}"), zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

fn plug_n_play(more: &str) -> String {
    let data = r#"{"enableTopLevelFallback": true, "fallbackPool": [], "packageRegistryData": [
        [null, [[null, {"packageLocation": "./", "packageDependencies": [["top", "npm:1"]]}]]],
        ["a", [["workspace:a", {"packageLocation": "./a/", "packageDependencies": [["plugin", "virtual:12345#npm:1"], ["other", ["peer", "npm:2"]], ["b", "workspace:b"]MORE]}]]],
        ["b", [["workspace:b", {"packageLocation": "./b/", "packageDependencies": []}]]],
        ["top", [["npm:1", {"packageLocation": "./.yarn/cache/top.zip/node_modules/top/", "packageDependencies": []}]]],
        ["late", [["npm:1", {"packageLocation": "./.yarn/cache/late.zip/node_modules/late/", "packageDependencies": []}]]],
        ["peer", [["npm:2", {"packageLocation": "./.yarn/cache/peer.zip/node_modules/peer/", "packageDependencies": []}]]],
        ["plugin", [["virtual:12345#npm:1", {"packageLocation": "./.yarn/__virtual__/plugin-virtual-1234567890/0/cache/plugin.zip/node_modules/plugin/", "packageDependencies": [["peer", "npm:2"]]}]]]
    ]}"#;
    format!("const RAW_RUNTIME_STATE =\n'{}';\n", data.replace("MORE", more).replace('\n', "\\\n"))
}

#[test]
fn packages_of_yarn_plug_n_play() {
    let mut e = Engine::on(&[
        (".pnp.cjs", &plug_n_play("")),
        ("package.json", "{}"),
        ("a/package.json", "{}"),
        ("b/package.json", "{}"),
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "types": []}}"#),
        ("a/x.ts", "import { p } from 'plugin'\nimport { two } from 'other/two'\nimport { b } from 'b/index'\nexport const n: number = p.two + two + b\n"),
        ("b/index.ts", "import { t } from 'top'\nexport const b: number = t\n"),
        ("c.ts", "import { t } from 'top'\nexport const c: number = t\n"),
        ("a/late.ts", "import { late } from 'late'\nlate.toFixed()\n"),
    ]);
    archive(&e, "top", &[("package.json", r#"{"types": "i.d.ts"}"#), ("i.d.ts", "export const t: string\n")]);
    archive(&e, "late", &[("index.d.ts", "export const late: number\n")]);
    archive(&e, "peer", &[("index.d.ts", "export interface Peer { two: 2 }\n"), ("two.d.ts", "export const two: 2\n")]);
    archive(&e, "plugin", &[("package.json", r#"{"exports": {"types": "./p.d.ts"}}"#), ("p.d.ts", "import { Peer } from 'peer'\nexport const p: Peer\n")]);
    let errors = |e: &mut Engine| {
        let r = e.ask("workspace/diagnostic", json!({}));
        let root = e.uri("");
        let mut out: Vec<String> = r["items"].as_array().unwrap().iter().flat_map(|f| {
            let name = f["uri"].as_str().unwrap().trim_start_matches(&root).to_owned();
            f["items"].as_array().unwrap().iter().map(move |d| format!("{name} {}", d["message"].as_str().unwrap()))
        }).collect();
        out.sort();
        out
    };
    assert_eq!(errors(&mut e), [
        "a/late.ts Cannot find module 'late' or its corresponding type declarations.",
        // Yarn lets a package import only what it lists.
        "b/index.ts Cannot find module 'top': b/package.json does not list it",
        "c.ts Type 'string' is not assignable to type 'number'.",
    ]);
    let r = e.at("textDocument/definition", "a/x.ts", "p.two", json!({}));
    let file = from_uri(r[0]["uri"].as_str().or(r[0]["targetUri"].as_str()).unwrap());
    assert!(file.to_string_lossy().replace('\\', "/").ends_with("/node_modules/plugin/p.d.ts") && std::fs::read_to_string(&file).unwrap().contains("Peer"), "{file:?}");
    // `yarn add late` in `a`.
    std::fs::write(e.root.join(".pnp.cjs"), plug_n_play(r#", ["late", "npm:1"]"#)).unwrap();
    assert_eq!(errors(&mut e).len(), 2);
}

/// What Deno has in its cache for an address.
fn fetched(url: &str, headers: &str, body: &str) -> (String, String) {
    use sha2::{Digest, Sha256};
    let (host, path) = url.strip_prefix("https://").unwrap().split_once('/').unwrap();
    let name = format!(".cache/deno/remote/https/{host}/{:x}", Sha256::digest(format!("/{path}")));
    (name, format!("{body}\n// denoCacheMetadata={{\"headers\":{{{headers}}},\"url\":\"{url}\"}}"))
}

#[test]
fn deno_finds_its_modules_in_its_own_places() {
    let cached = [
        fetched("https://jsr.io/@s/path/1.2.0_meta.json", "", r#"{"exports": {".": "./mod.ts", "./join": "./src/join.ts"}}"#),
        fetched("https://jsr.io/@s/path/1.2.0/mod.ts", "", "export * from './src/join.ts';\n"),
        fetched("https://jsr.io/@s/path/1.2.0/src/join.ts", "", "import { n } from 'npm:plain@^2';\nexport const join = (a: string): string => a + n;\n"),
        fetched("https://x.io/lib", r#""location":"/lib@3.js""#, ""),
        fetched("https://x.io/lib@3.js", r#""x-typescript-types":"./lib.d.ts""#, "export const lib = 1"),
        fetched("https://x.io/lib.d.ts", "", "export const lib: number;\n"),
        fetched("https://x.io/std/a.ts", "", "export * from './b.ts';\n"),
        fetched("https://x.io/std/b.ts", "", "export const b = 1;\n"),
    ];
    let mut files = vec![
        ("deno.json", r#"{
            // The names in this project.
            "workspace": ["./member"],
            "imports": {"@s/path": "jsr:@s/path@1", "$std/": "https://x.io/std/", "~/": "./src/", "plain": "npm:plain@2", "gone": "jsr:@s/gone@1"},
        }"#),
        ("deno.lock", r#"{"version": "5", "specifiers": {"jsr:@s/path@1": "1.2.0", "npm:plain@2": "2.1.0", "npm:@o/p@1": "1.0.0"},
            "npm": {"plain@2.1.0": {"dependencies": ["inner@1.0.0"]}, "inner@1.0.0": {}, "inner@0.9.0": {}, "@o/p@1.0.0": {}}}"#),
        ("member/deno.json", r#"{"name": "@me/member", "exports": {".": "./mod.ts", "./more": "./more.ts"}}"#),
        ("member/mod.ts", "export const m = 'm';\n"),
        ("member/more.ts", "import { join } from '@s/path/join';\nexport const more = join('a');\n"),
        ("src/own.ts", "export const own = true;\n"),
        ("src/a.ts", "import { join } from '@s/path';
import { join as same } from 'jsr:@s/path@^1.0.0/join';
import { n } from 'plain';
import { p } from 'npm:@o/p@1';
import { sub } from 'npm:@o/p@1/sub';
import { b } from '$std/a.ts';
import { lib } from 'https://x.io/lib';
import { own } from '~/own.ts';
import { more } from '@me/member/more';
export const all: [0, 0, 0, 0, 0, 0, 0, 0, 0] = [join('a'), same('a'), n, p, sub, b, lib, own, more];
"),
        ("src/typed.ts", "// @ts-types=\"./types/b.d.ts\"\nimport d, { n } from \"./b.js\";\n// @ts-types=\"./types/c.d.ts\"\nimport { plain } from \"npm:typed@2\";\nexport const typed: [2, 1, 3] = [d, n, plain];\n"),
        ("src/b.js", "export const n = 1;\nexport default 2;\n"),
        ("src/types/b.d.ts", "export const n: 1;\ndeclare const d: 2;\nexport default d;\n"),
        ("src/types/c.d.ts", "export const plain: 3;\n"),
        ("src/untyped.ts", "import { a } from 'npm:untyped@1';\na.b.c();\n"),
        (".cache/deno/npm/registry.npmjs.org/untyped/1.0.0/package.json", "{}"),
        ("src/unknown.ts", "import 'npm:unknown@1';\nimport 'gone';\n"),
        (".cache/deno/npm/registry.npmjs.org/plain/2.1.0/package.json", r#"{"types": "i.d.ts"}"#),
        (".cache/deno/npm/registry.npmjs.org/plain/2.1.0/i.d.ts", "export { n } from 'inner';\n"),
        // A newer one that nobody asked for.
        (".cache/deno/npm/registry.npmjs.org/plain/2.2.0/package.json", "{}"),
        (".cache/deno/npm/registry.npmjs.org/inner/1.0.0/index.d.ts", "export const n: 7;\n"),
        (".cache/deno/npm/registry.npmjs.org/@o/p/1.0.0/package.json", r#"{"exports": {".": {"types": "./p.d.ts"}, "./sub": {"import": {"types": "./s.d.ts"}}}}"#),
        (".cache/deno/npm/registry.npmjs.org/@o/p/1.0.0/p.d.ts", "export const p: 8;\n"),
        (".cache/deno/npm/registry.npmjs.org/@o/p/1.0.0/s.d.ts", "export const sub: 9;\n"),
        (".cache/deno/npm/registry.npmjs.org/inner/1.0.0/package.json", "{}"),
    ];
    files.extend(cached.iter().map(|(f, t)| (f.as_str(), t.as_str())));
    let mut e = Engine::on(&files);
    let r = e.ask("workspace/diagnostic", json!({}));
    let mut found: Vec<&str> = r["items"].as_array().unwrap().iter().flat_map(|f| f["items"].as_array().unwrap()).filter(|d| d["severity"] == 1).map(|d| d["message"].as_str().unwrap()).collect();
    found.sort();
    let is_not = |t: &str| format!("Type '{t}' is not assignable to type '0'.");
    let mut wanted: Vec<String> = ["string", "string", "7", "8", "9", "1", "number", "true", "string"].map(is_not).into();
    for name in ["npm:unknown@1", "gone"] {
        wanted.push(format!("Cannot find module or type declarations for side-effect import of '{name}'. `deno cache src/unknown.ts` fetches what is missing."));
    }
    wanted.sort();
    assert_eq!(found, wanted);
    // To a file that a person can open, too.
    let r = e.at("textDocument/definition", "src/a.ts", "join('a'), same", json!({}));
    let file = from_uri(r[0]["uri"].as_str().or(r[0]["targetUri"].as_str()).unwrap());
    assert!(file.to_string_lossy().replace('\\', "/").ends_with("/https/jsr.io/@s/path/1.2.0/src/join.ts") && file.is_file(), "{file:?}");
    // Who uses the package goes on using its name, and what has the path gets the new one with its ending.
    let edit = e.ask("workspace/willRenameFiles", json!({"files": [{"oldUri": e.uri("member/more.ts"), "newUri": e.uri("member/less.ts")}]}));
    let mut texts: Vec<(&str, &str)> = edit["documentChanges"].as_array().unwrap().iter().flat_map(|d| d["edits"].as_array().unwrap().iter().map(|x| (d["textDocument"]["uri"].as_str().unwrap().rsplit('/').next().unwrap(), x["newText"].as_str().unwrap()))).collect();
    texts.sort();
    assert_eq!(texts, [("deno.json", "./less.ts")]);
}

#[test]
fn deno_brings_its_own_names_and_runs_its_own_tests() {
    if Command::new("deno").arg("--version").output().is_err() {
        return;
    }
    let mut e = Engine::on(&[
        ("deno.json", r#"{"tasks": {"test": "deno test --allow-read"}, "exclude": [".cache"]}"#),
        ("a.ts", "import { readFileSync } from 'node:fs';\nexport const a: number = Deno.readTextFileSync('x');\nexport const b: number = readFileSync('x', 'utf8');\n"),
        ("a_test.ts", "Deno.test('good', () => {});\nDeno.test('bad', () => {\n  throw new Error('no <way>');\n});\n"),
    ]);
    let r = e.ask("workspace/diagnostic", json!({}));
    let found: Vec<&Value> = r["items"].as_array().unwrap().iter().flat_map(|f| f["items"].as_array().unwrap()).filter(|d| d["severity"] == 1).map(|d| &d["message"]).collect();
    assert_eq!(found, ["Type 'string' is not assignable to type 'number'."; 2]);
    let cwd = e.root.clone();
    let mut run = |name: &str| e.ask("semadex/task", json!({"task": name, "args": [], "cwd": cwd}));
    let r = run("verify");
    assert!(r["ok"] == false && r["data"]["problems"].as_array().unwrap().len() == 2, "{}", r["text"]);
    let r = run("tests");
    assert_eq!((&r["data"]["passed"], &r["data"]["failed"][0]["at"], &r["data"]["failed"][0]["message"]), (&json!(1), &json!("a_test.ts:3"), &json!("Error: no <way>")), "{}", r["text"]);
}

/// The text of a file after it moved.
fn converted(e: &mut Engine, from: &str, to: &str) -> String {
    let edit = e.ask("workspace/willRenameFiles", json!({"files": [{"oldUri": e.uri(from), "newUri": e.uri(to)}]}));
    let own = e.uri(from);
    let mut text = std::fs::read_to_string(e.root.join(from)).unwrap();
    let docs = edit["documentChanges"].as_array().unwrap().iter().filter(|d| d["textDocument"]["uri"] == own.as_str());
    let mut all: Vec<&Value> = docs.flat_map(|d| d["edits"].as_array().unwrap()).collect();
    let place = |v: &Value| (v["line"].as_u64().unwrap() as usize, v["character"].as_u64().unwrap() as usize);
    all.sort_by_key(|c| std::cmp::Reverse((place(&c["range"]["start"]), place(&c["range"]["end"]))));
    let at = |t: &str, (line, column): (usize, usize)| t.split_inclusive('\n').take(line).map(str::len).sum::<usize>() + column;
    for c in all {
        let (start, end) = (at(&text, place(&c["range"]["start"])), at(&text, place(&c["range"]["end"])));
        text.replace_range(start..end, c["newText"].as_str().unwrap());
    }
    text
}

#[test]
fn comments_become_types() {
    let config = r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "allowJs": true, "checkJs": true, "types": []}}"#;
    let a = "/** @import { B } from './b.js' */
/**
 * What to do.
 * @typedef {object} Options
 * @property {string} name its name
 * @property {number} [size]
 */

/**
 * Holds things.
 * @template T
 */
export class Box {
  /** @private */
  count = 0;

  /**
   * @param {T} first the first
   * @param {Options} [options]
   */
  constructor(first, options) {
    /** @type {T[]} what is inside */
    this.all = [first];
    this.name = options?.name;
  }

  /**
   * Finds.
   * @template {keyof B} K
   * @param {(t: T) => boolean} test
   * @param {...K} keys
   * @returns {T | undefined}
   */
  find(test, ...keys) {
    return this.all.find(t => test(t));
  }
}

/**
 * @overload
 * @param {string} a
 * @returns {string}
 */
/**
 * @overload
 * @param {number} a
 * @returns {number}
 */
/** @param {string | number} a */
export function same(a) {
  return /** @type {any} */ (a);
}

/** @type {Map<string, ?B>} */
export const known = new Map();
var made = () => 1;
made.times = 0;
";
    let mut e = Engine::on(&[("tsconfig.json", config), ("a.js", a), ("b.js", "/** @typedef {{ x: 1 }} B */\nexport {};\n")]);
    assert_eq!(converted(&mut e, "a.js", "a.ts"), "import type { B } from './b.js';
/** What to do. */
export type Options = {
  /** its name */
  name: string;
  size?: number;
};

/**
 * Holds things.
 */
export class Box<T> {
  /** what is inside */
  all: T[];
  name: string | undefined;

  private count = 0;

  /**
   * @param first the first
   */
  constructor(first: T, options?: Options) {
    this.all = [first];
    this.name = options?.name;
  }

  /**
   * Finds.
   */
  find<K extends keyof B>(test: (t: T) => boolean, ...keys: K[]): T | undefined {
    return this.all.find(t => test(t));
  }
}

export function same(a: string): string;
export function same(a: number): number;
export function same(a: string | number) {
  return (a as any);
}

export const known: Map<string, B | null> = new Map();
const made = () => 1;
made.times = 0;
");
}

#[test]
fn commonjs_becomes_modules_of_typescript() {
    let config = r#"{"compilerOptions": {"module": "commonjs", "strict": false, "allowJs": true, "checkJs": true, "types": []}, "include": ["*.js"]}"#;
    let mut e = Engine::on(&[
        ("tsconfig.json", config),
        ("package.json", "{}"),
        ("list.js", "'use strict';\n\nconst { two } = require('./two');\nconst Item = require('./item');\n\nfunction one(a, b) {\n  return two + a + b;\n}\n\nmodule.exports = { one, two: two, Item };\none(1);\n"),
        ("two.js", "exports.two = 2;\nexports.names = {};\nexports.names.a = 1;\n"),
        ("item.js", "/** @typedef {String} Name */\nclass Item {}\nItem.all = [1];\nmodule.exports = Item;\n"),
        ("later.js", "module.exports = { a: 1, b() {} };\nif (Date) module.exports.a = 2;\n"),
        ("use.js", "const { one } = require('./list');\none(1, 2);\n"),
    ]);
    assert_eq!(converted(&mut e, "list.js", "list.ts"), "import { two } from './two';\nimport Item from './item';\n\nfunction one(a: number, b?: number) {\n  return two + a + b;\n}\n\nexport { one, two, Item };\none(1);\n");
    assert_eq!(converted(&mut e, "two.js", "two.ts"), "export const two = 2;\nexport const names: Record<string, any> = {};\nnames.a = 1;\n");
    assert_eq!(converted(&mut e, "item.js", "item.ts"), "type Name = string;\nclass Item {\n    declare static all: number[];\n}\nItem.all = [1];\nexport = Item;\n\ndeclare namespace Item {\n  export { Name };\n}\n");
    assert_eq!(converted(&mut e, "later.js", "later.ts"), "const later = { a: 1, b() {} };\nif (Date) later.a = 2;\n\nexport = later;\n");
}

#[test]
fn mistakes_in_a_config_are_told() {
    let of = |config: &str, version: &str| {
        let package = format!(r#"{{"devDependencies": {{"typescript": "{version}"}}}}"#);
        let mut e = Engine::on(&[("tsconfig.json", config), ("package.json", &package), ("src/a.ts", "export const a = 1;\n")]);
        let uri = e.uri("src/a.ts");
        let one = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["relatedDocuments"].clone();
        assert_eq!(one, e.ask("workspace/diagnostic", json!({}))["relatedDocuments"]);
        let items = one[e.uri("tsconfig.json")]["items"].as_array().cloned().unwrap_or_default();
        items.iter().map(|d| format!("{}:{} {}", d["range"]["start"]["line"], d["range"]["start"]["character"], d["code"])).collect::<Vec<_>>()
    };
    assert_eq!(of(r#"{"compilerOptions": {"strict": true}}"#, "7.1.0"), Vec::<String>::new());
    assert_eq!(of("{\"compilerOptions\": {\n\"stict\": true,\n\"target\": \"es2077\"}}", "7.1.0"), ["1:0 5025", "2:10 6046"]);
    assert_eq!(of("{\"compilerOptions\": {\n\"types\": [\"nothing\"]}}", "5.4.0"), ["1:10 2688"]);
    assert_eq!(of(r#"{"include": ["scr"]}"#, "7.1.0"), ["0:0 18003"]);
    assert_eq!(of("{\n\"extends\": \"./none.json\"}", "7.1.0").len(), 1);
    // What the project's own version knows is right.
    let old = "{\"compilerOptions\": {\n\"target\": \"es5\", \"baseUrl\": \".\"}}";
    assert_eq!(of(old, "5.4.0"), Vec::<String>::new());
    assert_eq!(of(old, "6.0.0"), ["1:17 5101", "1:0 5107"]);
    assert_eq!(of(old, "7.0.0"), ["1:17 5102", "1:0 5108"]);
}

#[test]
fn what_is_extracted_keeps_the_types_it_had() {
    let module = "Extract to function in module";
    // Every call names the type parameters, so defaults only stand in the way.
    let out = refactor("a.ts", "export function f<D extends Date, R extends Date = D>(a: D, b: R) {\n«  b.setTime(1);\n  a.setTime(b.getTime());\n»  return b;\n}\n", module).unwrap();
    assert!(!out.contains("= D>(b") && out.contains("R extends Date") && out.matches("= D").count() == 1, "{out}");
    // `make` learns what it makes from where it stands.
    let code = "interface Fn<T> { run(a: string): T | null }\ndeclare function make<T extends string | number>(o: { all: Record<string, T> | string[] }): Fn<T>;\nexport const both: { a: Fn<\"x\"> } = { a: «make({ all: [] })» };\n";
    let out = refactor("a.ts", code, "Extract to constant").unwrap();
    assert!(out.contains("const fresh: Fn<\"x\"> = make({ all: [] });"), "{out}");
    let plain = "declare function wrap<T>(o: T): { t: T };\nexport const a: { t: string } = «wrap(String(1))»;\nexport const b = 1;\n";
    let out = refactor("a.ts", plain, module).unwrap();
    assert!(out.contains("function fresh() {"), "the argument says it all: {out}");
    // `freeze` keeps the `"a"`, and the result says what `kind` is.
    let freeze = "interface N { kind: \"a\" }\ndeclare function freeze<T>(o: T): Readonly<T>;\nexport const make: (n: number) => N = (n) => {\n  n++;\n  return freeze({ kind: \"a\" });\n};\n";
    let out = refactor("a.ts", &freeze.replace("{ kind: \"a\" })", "«{ kind: \"a\" }»)"), module).unwrap();
    assert!(out.contains("fresh(): { kind: \"a\"; } {"), "{out}");
    let out = refactor("a.ts", &freeze.replace("  return", "«  return").replace(";\n};", ";\n»};"), module).unwrap();
    assert!(out.contains("fresh(): N {"), "{out}");
    let out = refactor("a.ts", "export async function f(g: (h: () => Promise<{ k: \"a\" }>) => void) {\n  g(async () => {\n«    await 1;\n    return { k: \"a\" };\n»  });\n}\n", module).unwrap();
    assert!(out.contains("async function fresh(): Promise<{ k: \"a\"; }> {"), "{out}");
    let out = refactor("a.ts", "declare const s: string;\nexport const [a, b] = «s ? [1, s] : [undefined, s]»;\nexport const n: string = b;\n", module).unwrap();
    assert!(out.contains("fresh(): ["), "{out}");
    // An inner function would make an `any` of it.
    let evolving = "export function f(g: (a: unknown) => void) {\n  let seen;\n  seen = [1];\n«  g({ seen });\n»}\n";
    assert!(refactor("a.ts", evolving, "Extract to inner function").unwrap_err().contains("declare its type first"));
    // `T[number]` needs a list.
    let out = refactor("a.ts", "export type E<T> = T extends readonly unknown[] ? Set<«T[number]»> : never;\n", "Extract to type alias").unwrap();
    assert!(out.contains("type Fresh<T extends readonly unknown[]> = T[number];") || out.contains("<T extends readonly unknown[]> = T[number];"), "{out}");
}

#[test]
fn packages_that_are_not_there_are_said_once() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"name": "all", "dependencies": {"near": "1", "gone": "1", "here": "1", "there": "1"}}"#),
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "types": []}}"#),
        ("node_modules/here/package.json", r#"{"name": "here", "types": "i.d.ts"}"#),
        ("node_modules/here/i.d.ts", "export const here: number\n"),
        ("node_modules/there/package.json", r#"{"name": "there", "types": "i.d.ts"}"#),
        ("node_modules/there/i.d.ts", "export const there: number\n"),
        ("near/package.json", r#"{"name": "near", "types": "dist/i.d.ts"}"#),
        // `gone` is not installed, `near` not built, and nobody lists `unknown`.
        ("a.ts", "import { on } from 'gone'\nimport { near } from 'near'\nimport 'unknown/x'\nimport { x } from 'unknown'\nimport { here } from 'here'\non((e) => e)\nnear(x)\nconst t: string = here\nexport { t }\n"),
        ("sample/package.json", r#"{"dependencies": {"gone": "1", "far": "1", "away": "1"}}"#),
        ("sample/b.ts", "import { on } from 'gone'\nimport { nothing } from './c'\nconst t: string = 1\nexport { on, nothing, t }\n"),
        ("sample/c.ts", "export {}\n"),
    ]);
    link_dir(&e.root.join("near"), &e.root.join("node_modules/near"));
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    let of = |f: &str| -> Vec<String> {
        let all = r["items"].as_array().unwrap().iter().filter(|i| i["uri"].as_str().unwrap().ends_with(f)).flat_map(|i| i["items"].as_array().unwrap().clone());
        all.filter(|d| d["severity"] == 1).map(|d| format!("{} {}", d["range"]["start"]["line"].as_u64().unwrap() + 1, d["code"])).collect()
    };
    assert_eq!(of("/a.ts"), ["3 2882", "4 2307", "8 2322"]);
    // Without most of its packages only what can't come from them stays.
    assert_eq!(of("/sample/b.ts"), Vec::<String>::new());
}

#[test]
fn a_package_that_is_not_built_is_read_from_its_sources() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"name": "all", "dependencies": {"near": "1", "made": "1"}}"#),
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "types": [], "module": "nodenext"}}"#),
        ("near/package.json", r#"{"name": "near", "type": "module", "exports": {".": {"types": "./dist/index.d.ts", "default": "./dist/index.js"}, "./*": "./dist/*.js"}}"#),
        ("near/src/index.ts", "export const near = (n: number) => n;\nexport default 1;\n"),
        ("near/src/deep.ts", "export const deep = 1;\n"),
        ("near/test/a.ts", "import one, { near } from '../dist/index.js';\nnear('');\none.toFixed();\n"),
        ("a.ts", "import { near } from 'near';\nimport { deep } from 'near/deep';\nnear('');\nconst t: string = deep;\nexport { t };\n"),
        ("t.test-d.ts", "import { expectError } from 'tsd';\nimport { near } from 'near';\nexpectError(near(''));\nnear('');\n"),
        ("node_modules/tsd/package.json", r#"{"name": "tsd", "types": "i.d.ts"}"#),
        ("node_modules/tsd/i.d.ts", "export const expectError: (e: unknown) => void;\n"),
        ("node_modules/made/package.json", r#"{"name": "made"}"#),
        (".gitignore", "made/\n.tool\n"),
        ("b.ts", "import { x } from './made/x.js';\nexport const y = x((e) => e);\nexport const z: string = 1;\n"),
        ("app/package.json", r#"{"name": "app"}"#),
        ("app/tsconfig.json", r#"{"extends": "./.tool/tsconfig.json"}"#),
        ("app/c.ts", "import { x } from '$lib/x';\nexport const y = defineX(x);\n"),
    ]);
    link_dir(&e.root.join("near"), &e.root.join("node_modules/near"));
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    let mut all: Vec<String> = Vec::new();
    for i in r["items"].as_array().unwrap() {
        let f = i["uri"].as_str().unwrap().strip_prefix(&e.uri("")).unwrap().to_owned();
        all.extend(i["items"].as_array().unwrap().iter().filter(|d| d["severity"] == 1).map(|d| format!("{f} {} {}", d["range"]["start"]["line"].as_u64().unwrap() + 1, d["code"])));
    }
    all.sort();
    assert_eq!(all, ["a.ts 3 2345", "a.ts 4 2322", "b.ts 3 2322", "near/test/a.ts 2 2345", "t.test-d.ts 4 2345"]);
    let r = e.ask("textDocument/definition", json!({"textDocument": {"uri": e.uri("a.ts")}, "position": {"line": 2, "character": 1}}));
    assert!(r.to_string().contains("near/src/index.ts"), "{r}");
}

#[test]
fn what_the_tools_of_a_project_ignore_is_not_checked() {
    let mut e = Engine::on(&[
        ("package.json", "{}"),
        ("eslint.config.js", "import { globalIgnores } from 'eslint/config';\nexport default [globalIgnores(['cases/**', '!cases/own.js']), { ignores: ['only.js'], rules: {} }];\n"),
        (".prettierignore", "tests/input\nsrc/odd.js\n"),
        ("cases/bad.js", "let = = 1;\n"),
        ("cases/own.js", "let = = 1;\n"),
        ("tests/input/bad.js", "let = = 1;\n"),
        ("src/odd.js", "let = = 1;\n"),
        ("only.js", "let = = 1;\n"),
        ("old.js", "with (Math) { max(1, 2); }\nvar public = 010;\n"),
    ]);
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    let mut with: Vec<(String, String)> = r["items"].as_array().unwrap().iter().filter(|i| i["kind"] == "unchanged" || i["items"].as_array().is_some_and(|a| a.iter().any(|d| d["severity"] == 1)))
        .map(|i| (i["uri"].as_str().unwrap().rsplit('/').next().unwrap().to_owned(), i["kind"].as_str().unwrap().to_owned())).collect();
    with.sort();
    let shown: Vec<String> = with.iter().map(|(f, k)| format!("{f} {k}")).collect();
    assert_eq!(shown, ["bad.js unchanged", "bad.js unchanged", "odd.js full", "only.js full", "own.js full"]);
}

#[test]
fn node_reads_plain_javascript() {
    let mut e = Engine::on(&[
        ("package.json", "{}"),
        ("bin.js", "#!/usr/bin/env node\nreturn;\n"),
        ("esm.js", "import fs from 'fs';\nawait fs;\n"),
        ("view.js", "exports.a = <div/>;\n"),
    ]);
    assert_eq!(task(&mut e, "verify", &[])["problems"], json!([]));
    let mut e = Engine::on(&[("package.json", "{}"), ("a.cjs", "let a = 1;\nlet b = 2, a = 3;\n")]);
    let cwd = e.root.display().to_string();
    let v = e.ask("semadex/task", json!({"task": "verify", "args": [], "cwd": cwd}));
    assert_eq!((v["ok"].clone(), v["data"]["problems"][0].clone()), (json!(false), json!({"file": "a.cjs", "line": 2, "col": 12, "severity": "error", "message": "Identifier 'a' has already been declared"})), "{v}");
}

#[test]
fn each_callee_is_named_once() {
    let mut e = Engine::on(&[
        ("package.json", "{}"),
        ("view.js", "function View(o) {\n  this.path = this.lookup(o);\n  JSON.parse(o);\n  [1].reduce(plus, 0);\n}\nView.prototype.lookup = function lookup(n) { return n; };\nfunction plus(a, b) { return a + b; }\n"),
    ]);
    let item = e.ask("textDocument/prepareCallHierarchy", json!({"textDocument": {"uri": e.uri("view.js")}, "position": {"line": 0, "character": 10}}))[0].clone();
    let calls = e.ask("callHierarchy/outgoingCalls", json!({"item": item}));
    let mut all: Vec<String> = calls.as_array().unwrap().iter().map(|c| c["to"]["name"].as_str().unwrap().to_owned()).collect();
    all.sort();
    assert_eq!(all, ["lookup", "parse", "reduce"]);
}

#[test]
fn code_that_cannot_do_what_it_was_written_for_is_found() {
    let code = "export function f(a, b, x) {
  if (a) x(); else if (b) x(1); else if (a && x) x(2);
  if (a = b) x();
  if ((a = b)) x();
  switch (b) { case 1: x(); break; case 1: x(); }
  a = a;
  a === b;
  x(a.b || a.b, a && b && a, a.b || x() || a.b, a !== a, a.c - a.c);
  x([1].map((n) => { x(n); }), [1].map((n) => { if (n) return 1; }), [1].filter((n) => { throw n; }));
  [1].map((n) => { x(n); });
  new Promise(async (done) => done());
  try { x(); } finally { for (const n of b) break; return 1; }
}
export function g(a, x) {
  for (let i = 0; i < 9; i--) x(i);
  for (let i = 9; i > 0; i--) x(i);
  'a'.trim();
  a.trim();
  x(a ? x : x, [1].length < 0, a.length < 0, !a in x, /a[]/, /[^]/);
  if (a) { x(); } else { x(); }
  // eslint-disable-next-line no-self-assign
  a = a;
  x(a === NaN, typeof a === 'strnig', a === [], { k: 1, get k() {}, k: 2 }, (a?.b).c, [...a?.b]);
}
class C { m() {} static m() {} m() {} }
";
    let mut e = Engine::on(&[("package.json", "{}"), (".eslintrc.json", r#"{"rules": {"for-direction": "off"}}"#), ("a.js", code), ("b.ts", "export const a = (x: any) => ({ k: x || x, l: x === NaN });\n")]);
    let mut of = |file: &str| -> Vec<String> {
        let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri(file)}}));
        let mut all: Vec<(u64, String)> = r["items"].as_array().unwrap().iter().filter(|d| d["source"] == "lint").map(|d| (d["range"]["start"]["line"].as_u64().unwrap() + 1, d["code"].as_str().unwrap().to_owned())).collect();
        all.sort();
        all.into_iter().map(|(l, c)| format!("{l} {c}")).collect()
    };
    assert_eq!(of("a.js"), [
        "2 no-dupe-else-if", "3 no-cond-assign", "5 no-duplicate-case", "6 no-self-assign", "7 no-unused-expressions", "8 no-identical-expressions", "8 no-identical-expressions", "9 array-callback-return",
        "11 no-async-promise-executor", "12 no-unsafe-finally", "17 no-ignored-return", "19 no-all-duplicated-branches", "19 no-collection-size-mischeck", "19 no-empty-character-class", "19 no-unsafe-negation",
        "20 no-all-duplicated-branches", "23 no-constant-binary-expression", "23 no-dupe-keys", "23 no-unsafe-optional-chaining", "23 no-unsafe-optional-chaining", "23 use-isnan", "23 valid-typeof", "25 no-dupe-class-members",
    ]);
    assert_eq!(of("b.ts"), ["1 no-identical-expressions"]);
}

#[test]
fn a_fresh_clone_has_no_errors_of_its_own_making() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"devDependencies": {"zx": "8", "@types/chrome": "1", "presets": "1"}, "dependencies": {"a": "1", "b": "1", "c": "1"}}"#),
        ("node_modules/a/package.json", "{}"),
        ("node_modules/b/package.json", "{}"),
        ("node_modules/c/package.json", "{}"),
        ("tsconfig.json", r#"{"extends": "presets/base.json", "include": ["src"]}"#),
        (".gitignore", "*.d.ts\nschema.ts\n"),
        ("src/names.ts", "import 'zx/globals';\nawait fs.remove('a');\nchrome.runtime;\nmatchMedia('a');\nexport {};\n"),
        ("src/made.ts", "import { a } from './schema.js';\nimport { b } from './gone.js';\nexport const c = [a, b];\n"),
        ("run.mjs", "await import(import.meta.url);\n"),
        // `no-misused-promises` of tsrs fails on it.
        ("src/key.tsx", "declare const k: string;\nexport const o: { [n: string]: () => void } = { [k]: async () => {} };\nexport function f() { await 1; }\n"),
        ("test/node_modules/broken/index.js", "module.exports = {;\n"),
    ]);
    let files = ["src/names.ts", "src/made.ts", "run.mjs", "src/key.tsx", "test/node_modules/broken/index.js"].map(|f| e.uri(f));
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": [], "files": files}));
    let mut found = Vec::new();
    for i in r["items"].as_array().unwrap() {
        let name = i["uri"].as_str().unwrap().rsplit('/').next().unwrap();
        found.extend(i["items"].as_array().into_iter().flatten().filter(|d| d["severity"] == 1).map(|d| format!("{name} {}", d["code"])));
        assert!(name != "index.js" || i["kind"] == "unchanged");
    }
    found.sort();
    assert_eq!(found, ["key.tsx 1308", "made.ts 2307"]);
}

#[test]
fn what_an_older_typescript_or_a_generated_client_explains_is_no_error() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"dependencies": {"@prisma/client": "5", "near": "1"}, "devDependencies": {"typescript": "5.4"}}"#),
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "types": [], "target": "es2022", "module": "nodenext"}}"#),
        ("node_modules/typescript/package.json", r#"{"name": "typescript", "version": "5.4.2"}"#),
        // `Map.keys()` gives a `MapIterator`, which 5.4 calls an `IterableIterator`.
        ("keys.ts", "export const of = (m: Map<string, number>): { next(): { value: 1 } } => m.keys();\nexport const n: string = 1;\n"),
        ("node_modules/@prisma/client/package.json", r#"{"name": "@prisma/client", "version": "5.0.0", "types": "index.d.ts"}"#),
        ("node_modules/@prisma/client/index.d.ts", "export * from '.prisma/client';\n"),
        ("db.ts", "import { PrismaClient, type User } from '@prisma/client';\nexport const all = (u: User[]) => new PrismaClient().user.many(u);\n"),
        ("near.test-d.ts", "import { expectError } from 'other-tsd';\nimport { near } from './near.js';\nexpectError(near(''));\nnear('');\n"),
        ("near.ts", "export const near = (n: number) => n;\n"),
        // The version of the project says that at the first line of the call.
        ("on.ts", "declare function on(a: string, b: string[]): void;\ndeclare function on(a: string[], b: string): void;\n// @ts-expect-error\non(\n  'a',\n  'b'\n);\n// @ts-expect-error\non('a', []);\non(\n  'a',\n  'b'\n);\n"),
    ]);
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    let mut all: Vec<String> = Vec::new();
    for i in r["items"].as_array().unwrap() {
        let f = i["uri"].as_str().unwrap().strip_prefix(&e.uri("")).unwrap().to_owned();
        all.extend(i["items"].as_array().unwrap().iter().filter(|d| d["severity"] == 1 && d["code"] != 2307).map(|d| format!("{f} {} {}", d["range"]["start"]["line"].as_u64().unwrap() + 1, d["code"])));
    }
    all.sort();
    assert_eq!(all, ["keys.ts 2 2322", "near.test-d.ts 4 2345", "on.ts 11 2769", "on.ts 8 2578"]);
}

#[test]
fn functions_that_a_class_gets_from_a_whole_module_are_followed() {
    let files = [
        ("css.ts", "export function css(this: unknown, a?: string): number {\n  return a ? 1 : 0;\n}\nexport const other = 1;\n"),
        ("c.ts", "import * as Css from './css';\ntype CssType = typeof Css;\nexport class C<T> {\n  t?: T;\n}\nexport interface C<T> extends CssType {}\nObject.assign(C.prototype, Css);\n"),
        ("use.ts", "import { C } from './c';\nnew C<number>().css('b');\nconst { css } = new C<string>();\nexport const all = [css, { css: 1 }.css];\n"),
    ];
    let mut e = Engine::on(&files);
    for f in files {
        e.open(f.0);
    }
    let at = json!({"textDocument": {"uri": e.uri("css.ts")}, "position": {"line": 0, "character": 16}});
    let mut p = at.clone();
    p["context"] = json!({"includeDeclaration": false});
    let r = e.ask("textDocument/references", p);
    let mut places: Vec<String> = r.as_array().unwrap().iter().map(|l| format!("{}:{}", l["uri"].as_str().unwrap().rsplit('/').next().unwrap(), l["range"]["start"]["line"])).collect();
    places.sort();
    assert_eq!(places, ["use.ts:1", "use.ts:2"]);
    let mut p = at;
    p["newName"] = json!("style");
    let edit = e.ask("textDocument/rename", p);
    let uri = e.uri("use.ts");
    let edits = edit["changes"].get(&uri).or_else(|| edit["documentChanges"].as_array()?.iter().find(|d| d["textDocument"]["uri"] == json!(uri))?.get("edits")).unwrap();
    assert_eq!(applied(files[2].1, edits), "import { C } from './c';\nnew C<number>().style('b');\nconst { style: css } = new C<string>();\nexport const all = [css, { css: 1 }.css];\n");
    // Who takes the file whole finds everything in it.
    let out = move_to(&files, "css.ts", "css", "css2").unwrap();
    assert!(out["css.ts"].contains("export { css } from \"./css2\""), "{}", out["css.ts"]);
}

#[test]
fn moved_code_keeps_all_of_its_comment_and_the_braces_of_the_file() {
    let files = [
        ("a.ts", "import type {C} from './all';\n\nexport const x = 1; // about x\n\n/**\nAdds.\n\n```\nadd(1);\n```\n*/\n// eslint-disable-next-line\nexport const add = (n: number): C => ({c: n});\n"),
        ("all.ts", "export * from './c';\n"),
        ("c.ts", "export interface C {\n  c: number;\n}\n"),
    ];
    let out = move_to(&files, "a.ts", "add = ", "b").unwrap();
    assert_eq!(out["a.ts"], "export {add} from './b';\nexport const x = 1; // about x\n");
    assert_eq!(out["b.ts"], "import type {C} from './all';\n\n/**\nAdds.\n\n```\nadd(1);\n```\n*/\n// eslint-disable-next-line\nexport const add = (n: number): C => ({c: n});\n");
    // That file only passes `C` on.
    let out = move_to(&files, "a.ts", "add = ", "all").unwrap();
    assert!(out["all.ts"].starts_with("import type {C} from './c';\n\nexport * from './c';\n"), "{}", out["all.ts"]);
}

#[test]
fn plain_javascript_takes_no_types_of_new_parameters() {
    let files = [("a.js", "export function f(a) {\n  return a;\n}\nf(1);\n")];
    let out = across(&files, "a.js", "f(a)", "Change signature", "a, b: number = 2, c?: string").unwrap();
    assert_eq!(out["a.js"], "export function f(a, b, c) {\n  return a;\n}\nf(1, 2);\n");
}

#[test]
fn a_file_can_give_away_all_it_has() {
    let files = [("a.mjs", "// @ts-check\n\n/** Doubles. */\nexport function twice(n) {\n  return n * 2;\n}\n"), ("b.cjs", "const { twice } = require('./a.mjs');\ntwice(1);\n"), ("c.mjs", "import { twice } from './a.mjs';\nexport const x = twice(2);\n")];
    let out = move_to(&files, "a.mjs", "twice", "c.mjs").map_err(|e| panic!("{e}"));
    assert!(out.unwrap()["c.mjs"].contains("return n * 2;"));
}

#[test]
fn moved_javascript_takes_the_types_of_its_comments_along() {
    let files = [
        ("a.js", "import { one } from './one.js';\n\n/**\n@import {\n  A,\n  B,\n} from './types.js'\n*/\n\n/** @param {A | import('./types.js').C} a */\nexport const f = (a) => one(a);\n\nexport const g = 1;\n"),
        ("one.js", "export const one = (x) => x;\n"),
        ("types.js", "/** @typedef {{ a: 1 }} A */\n/** @typedef {{ b: 1 }} B */\n/** @typedef {{ c: 1 }} C */\nexport {};\n"),
        ("sub/b.js", "/**\n@import { B } from '../types.js'\n*/\n\n/** @type {B} */\nexport const b = { b: 1 };\n"),
    ];
    let out = move_to(&files, "a.js", "f =", "sub/c").unwrap();
    assert_eq!(out["sub/c.js"], "import { one } from '../one.js';\n\n/** @import { A } from '../types.js' */\n\n/** @param {A | import('../types.js').C} a */\nexport const f = (a) => one(a);\n");
    assert!(out["a.js"].contains("@import {\n  A,\n  B,\n} from './types.js'\n*/\n"), "{}", out["a.js"]);
    let out = move_to(&files, "a.js", "f =", "sub/b.js").unwrap();
    assert!(out["sub/b.js"].starts_with("/**\n@import { B } from '../types.js'\n*/\n\nimport { one } from '../one.js';\n") || out["sub/b.js"].starts_with("import { one } from '../one.js';\n"), "{}", out["sub/b.js"]);
    let files = [("v.js", "function a() {}\n\nclass V {\n  b() { a(); }\n}\n\nmodule.exports = { V };\n"), ("u.js", "const { V } = require('./v');\nnew V();\n")];
    let out = move_to(&files, "v.js", "V {", "w").unwrap();
    assert_eq!(out["v.js"], "function a() {}\n\nmodule.exports = { a };\n");
}

#[test]
fn an_inlined_parameter_keeps_a_type_that_allows_more() {
    let inline = |code: &str, name: &str| across(&[("a.ts", code)], "a.ts", name, "Inline function", "").map(|mut f| f.remove("a.ts").unwrap());
    let out = inline("interface D extends E {\n  data?: number;\n}\ninterface E {\n  e: 1;\n}\nfunction set(d: D) {\n  d.data = 1;\n}\nexport function f(e: E) {\n  set(e);\n}\n", "set").unwrap();
    assert!(out.contains("  const d: D = e;\n  d.data = 1;\n"), "{out}");
    let out = inline("const has = (e: { code?: string }) => e.code !== undefined && e.code.length > 1;\nexport function f(e: unknown) {\n  if (has(e as { code?: string })) return 1;\n  return 2;\n}\n", "has").unwrap();
    assert!(out.contains("  const e1 = e as { code?: string };\n  if (e1.code !== undefined && e1.code.length > 1) return 1;\n"), "{out}");
    let out = inline("function make(o?: { a: 1 }) {\n  o = { a: 1, ...o };\n  return o.a;\n}\nexport const n = make();\n", "make").unwrap();
    assert!(out.starts_with("let o = undefined as { a: 1 } | undefined;\no = { a: 1, ...o };\nexport const n = o.a;\n"), "{out}");
}

#[test]
fn what_only_the_lines_above_use_is_not_given_back() {
    let code = "class A {\n  /**\n   * @param {string} b\n   */\n  m(b) {\n    b.trim();\n    «b = b + 1;\n    this.log(b);»\n  }\n  /** @param {string} x */\n  log(x) {}\n}\nmodule.exports = A;\n";
    let out = refactor("a.js", code, "Extract to method").unwrap();
    assert!(out.contains("b.trim();\n    this.fresh(b);\n") && out.contains("fresh(b) {\n    b = b + 1;\n    this.log(b);\n  }"), "{out}");
    let shared = "export function a(b: number) {\n  const c = () => b;\n  «b = b + 1;\n  console.log(b);»\n  c();\n}\n";
    let out = refactor("a.ts", shared, "Extract to function in module").unwrap();
    assert!(out.contains("b = fresh(b);"), "{out}");
}

#[test]
fn a_function_does_not_know_what_a_guard_found_out() {
    let types = "interface Node { kind: string }\ninterface Table extends Node { table: string }\ndeclare function is(n: Node): n is Table;\n";
    let code = format!("{types}export function a(b: {{ node: Node }}) {{\n  if (is(b.node)) {{\n    «console.log(b.node.table);»\n  }}\n}}\n");
    assert!(refactor("a.ts", &code, "Extract to function in module").unwrap_err().contains("`b.node` was checked before"));
    let code = "export function a(b: string | undefined) {\n  if («!b») return 0;\n  return b.length;\n}\n";
    assert!(refactor("a.ts", code, "Extract to parameter").unwrap_err().contains("line 3 relies on the check"));
}

#[test]
fn a_require_can_be_selected() {
    // It means `require` for any name, so no name was ever free.
    let mut e = Engine::on(&[("a.js", "const c = require('./b');\nmodule.exports = c;\n"), ("b.js", "module.exports = 1;\n")]);
    e.open("a.js");
    let range = json!({"start": {"line": 0, "character": 10}, "end": {"line": 0, "character": 17}});
    let r = e.answer("textDocument/codeAction", json!({"textDocument": {"uri": e.uri("a.js")}, "range": range, "context": {"diagnostics": []}}));
    assert!(r["error"].is_null(), "{r}");
}

#[test]
fn types_in_comments_are_no_statements() {
    let code = "«/** @typedef {{ a: 1 }} A */\n\n/** @type {A} */\nconst x = { a: 1 };\nx.a;\n»x;\n";
    let out = refactor("a.js", code, "Extract to function in module").unwrap();
    assert!(out.starts_with("/** @typedef {{ a: 1 }} A */\n\nconst x = fresh();") && out.contains("    /** @type {A} */\n    const x = { a: 1 };\n    x.a;\n"), "{out}");
    let between = "«const x = 1;\n/** @typedef {{ a: 1 }} A */\nx;\n»/** @type {A} */\nexport let y;\n";
    assert!(refactor("a.js", between, "Extract").unwrap_err().contains("declares types"));
}

#[test]
fn a_name_with_a_type_that_names_it_too_has_offers() {
    let mut e = Engine::on(&[("a.ts", "declare const s: { f(n: number): void };\nconst t = s;\nexport const u = t.f(1 as Parameters<typeof t.f>[0]);\n")]);
    e.open("a.ts");
    let at = json!({"line": 1, "character": 6});
    let r = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": e.uri("a.ts")}, "range": {"start": at, "end": at}, "context": {"diagnostics": []}}));
    assert!(!r.as_array().unwrap().is_empty());
}

#[test]
fn properties_of_literals_that_a_call_gives_back() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true}}"#),
        ("a.ts", "export interface Row { size: number; id: string }\n\
                  export function rows(all: string[]): Row[] {\n  return all.map(id => ({ size: id.length, id }));\n}\n"),
    ]);
    let r = e.at("textDocument/references", "a.ts", "size", json!({"context": {"includeDeclaration": false}}));
    assert_eq!(e.places(&r), ["a.ts:3"]);
    let after = |e: &mut Engine, name: &str| {
        let edit = e.at("textDocument/rename", "a.ts", name, json!({"newName": "renamed"}));
        e.applied("a.ts", &edit)
    };
    let t = after(&mut e, "size: number");
    assert!(t.contains("{ renamed: number;") && t.contains("({ renamed: id.length, id })"), "{t}");
    let t = after(&mut e, "id: string");
    assert!(t.contains("renamed: string }") && t.contains("size: id.length, renamed: id })"), "{t}");
    let t = after(&mut e, "id }));");
    assert!(t.contains("map(renamed => ({ size: renamed.length, id: renamed }))") && t.contains("id: string }"), "the variable: {t}");
    let t = after(&mut e, "size: id");
    assert!(t.contains("{ renamed: number;") && t.contains("({ renamed: id.length, id })"), "asked at the literal: {t}");
}

#[test]
fn usages_name_the_places_whose_type_is_not_known() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true}}"#),
        ("a.ts", "export class Report {\n  add() {}\n}\nnew Report().add();\n"),
        ("b.ts", "declare const any: any;\nany.add();\nnew Set<number>().add(1);\n"),
    ]);
    let r = e.at("textDocument/references", "a.ts", "add", json!({"context": {"includeDeclaration": false}}));
    assert_eq!(e.places(&r), ["a.ts:4"]);
    let notes: Vec<&str> = e.messages.iter().filter(|m| m["method"] == "semadex/note").filter_map(|m| m["params"]["message"].as_str()).collect();
    assert_eq!(notes, ["1 more place has this name on a value whose type is not known: b.ts:2"]);
}

#[test]
fn static_methods_override_each_other() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler"}}"#),
        ("a.ts", "export class S {\n  static t() { return 1; }\n  static run() { return this.t(); }\n}\nexport class M extends S {}\n"),
        ("b.ts", "import { S, M } from \"./a\";\nexport class T extends M { static t() { return 2; } }\nexport class U { static t() {} }\nS.t() + T.t(); U.t();\n"),
    ]);
    let r = e.at("textDocument/implementation", "a.ts", "t()", json!({}));
    assert_eq!(e.places(&r), ["a.ts:2", "b.ts:2"]);
    let edit = e.at("textDocument/rename", "b.ts", "t() { return 2", json!({"newName": "look"}));
    let (a, b) = (e.applied("a.ts", &edit), e.applied("b.ts", &edit));
    assert!(a.contains("static look()") && a.contains("this.look()"), "{a}");
    assert!(b.contains("static look() { return 2") && b.contains("S.look() + T.look(); U.t();"), "{b}");
}

#[test]
fn moved_code_keeps_the_meaning_of_its_names() {
    let files = [
        ("a.ts", "import { passed } from \"./index\";\nimport { far } from \"./far\";\nconst k = 2;\n\
                  export function one() { return k; }\nexport function two() { return far(); }\n\
                  export function three() { return structuredClone(1); }\nexport function Event() {}\n\
                  export function four() { return passed(); }\n"),
        ("b.ts", "const k = 100;\nfunction far() { return k; }\nfunction structuredClone(n: number) { return n + far(); }\n\
                  export function passed() { return structuredClone(1); }\nexport const e = new Event(\"x\");\n"),
        ("index.ts", "export { passed } from \"./b\";\n"),
        ("far.ts", "export function far() { return 1; }\n"),
    ];
    for (name, why) in [("one", "`k` means something else"), ("two", "`far` means something else"), ("three", "`structuredClone` means something else"), ("Event", "that file uses the `Event`")] {
        let r = move_to(&files, "a.ts", name, "b.ts");
        assert!(r.as_ref().is_err_and(|m| m.starts_with(why)), "{name}: {r:?}");
    }
    let now = move_to(&files, "a.ts", "four", "b.ts").unwrap();
    assert!(now["b.ts"].contains("return passed()") && !now["b.ts"].contains("import"), "it comes home: {}", now["b.ts"]);
}

#[test]
fn a_name_renamed_where_it_is_imported_changes_there_only() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"module": "esnext", "moduleResolution": "bundler"}}"#),
        ("a.ts", "export function look() {}\n"),
        ("b.ts", "import { look } from \"./a\";\nlook();\n"),
        ("c.ts", "import { look } from \"./a\";\nlook();\n"),
    ]);
    let edit = e.at("textDocument/rename", "b.ts", "look();", json!({"newName": "see"}));
    assert_eq!(e.applied("b.ts", &edit), "import { look as see } from \"./a\";\nsee();\n");
    assert!(e.applied("c.ts", &edit).contains("import { look }") && e.applied("a.ts", &edit).contains("look"));
}

#[test]
fn a_config_whose_base_is_not_installed_has_no_error_for_it() {
    let mut e = Engine::on(&[
        ("package.json", r#"{"devDependencies": {"@x/tsconfig": "1", "typescript": "^5.8.0"}}"#),
        ("tsconfig.json", r#"{"extends": "@x/tsconfig", "compilerOptions": {"exactOptionalPropertyTypes": true}}"#),
        ("a.ts", "import { b } from \"./b.js\";\nexport const c = (d) => b;\n"),
        ("b.ts", "export const b: { n?: number } = {};\n"),
    ]);
    e.open("a.ts");
    let uri = e.uri("a.ts");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    let config = &r["relatedDocuments"][e.uri("tsconfig.json")]["items"];
    assert!(r["items"].as_array().unwrap().iter().all(|d| d["severity"] != 1) && config.as_array().is_none_or(Vec::is_empty), "{r}");
}

#[test]
fn strings_that_name_a_key_of_a_value() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true}}"#),
        ("a.ts", "export const all = { small: 1, large: 2 } as const;\nexport type Size = keyof typeof all;\n\
                  export class Box { constructor(readonly size: Size, readonly other?: string) {} }\n\
                  new Box(\"small\", \"small\");\nexport const o: { size?: Size } = { size: \"small\" };\n\
                  export function f(): Size { return \"small\"; }\nexport const k: keyof typeof all = \"small\";\n"),
    ]);
    let edit = e.at("textDocument/rename", "a.ts", "small", json!({"newName": "tiny"}));
    let t = e.applied("a.ts", &edit);
    assert!(t.contains("{ tiny: 1") && t.contains("Box(\"tiny\", \"small\")") && t.contains("{ size: \"tiny\" }") && t.contains("return \"tiny\"") && t.contains("all = \"tiny\""), "{t}");
}

#[test]
fn callees_of_dynamic_imports_and_reassigned_functions() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true, "module": "esnext", "moduleResolution": "bundler", "types": []}}"#),
        ("load.ts", "export function load() { return 1; }\n"),
        ("a.ts", "export async function run() {\n  const { load } = await import('./load');\n  let local = () => 1;\n  local = () => 2;\n  return load() + local();\n}\n"),
    ]);
    let item = e.at("textDocument/prepareCallHierarchy", "a.ts", "run", json!({}))[0].clone();
    let calls = e.ask("callHierarchy/outgoingCalls", json!({"item": item}));
    let all = calls.as_array().unwrap();
    assert!(all.iter().any(|c| c["to"]["name"] == "load" && c["to"]["uri"] == e.uri("load.ts")
        && c["fromRanges"].as_array().unwrap().iter().any(|r| r["start"]["line"] == 4)), "{calls}");
    assert!(all.iter().any(|c| c["to"]["name"] == "local" && c["to"]["uri"] == e.uri("a.ts")
        && c["fromRanges"].as_array().unwrap().iter().any(|r| r["start"]["line"] == 4)), "{calls}");
}

#[test]
fn implementations_of_interface_accessors_are_concrete() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"strict": true}}"#),
        ("a.ts", "export interface P { get value(): number }\nexport interface Q extends P { get value(): number }\nexport class A implements Q { get value() { return 1; } }\nexport const p: P = new A();\np.value;\n"),
    ]);
    let r = e.at("textDocument/implementation", "a.ts", "value", json!({}));
    assert_eq!(e.places(&r), ["a.ts:3"], "{r}");
}

#[test]
fn references_from_an_import_exclude_the_original_declaration() {
    let mut e = Engine::on(&[
        ("tsconfig.json", r#"{"compilerOptions": {"module": "esnext", "moduleResolution": "bundler"}}"#),
        ("a.ts", "export function look() {}\nlook();\n"),
        ("b.ts", "import { look } from './a';\nlook();\n"),
    ]);
    let found = references(&mut e, "b.ts", "look();");
    assert_eq!(found, ["a.ts:2", "b.ts:2"]);
}

#[test]
fn flow_types_are_checked_with_suppressions_and_flowconfig_rules() {
    let mut e = Engine::on(&[
        (
            ".flowconfig",
            "[ignore]\n.*/ignored/.*\n\n[untyped]\n.*/untyped\\.js$\n\n[options]\nall=true\nsuppress_comment=\\\\(.\\\\|\\n\\\\)*\\\\$CustomSuppress\n",
        ),
        (
            "src/valid.js",
            "// @flow strict\n\
             export opaque type UserId: string = string;\n\
             export type User = {| +name: string, age: ?number, role?: mixed |};\n\
             export type Admin = {| ...User, level: number |};\n\
             export type Mapper = (string, ?number, ...Array<boolean>) => boolean;\n\
             export enum Status of string { Ok = 'ok', Err = 'err', ... }\n\
             export function id<+T: { id: string }>(x: T): T { return (x: any); }\n\
             export function isStr(x: mixed): %checks { return typeof x === 'string'; }\n\
             export type RO = $ReadOnly<User>;\n\
             export type PartialUser = $Shape<User>;\n\
             export type UserKey = $Keys<User>;\n\
             export type SureString = $NonMaybeType<?string>;\n\
             export type Diffed = $Diff<Admin, User>;\n\
             export class Box { value: number; constructor(v: number) { this.value = v; } }\n\
             export type BoxCtor = Class<Box>;\n\
             /*:: type CommentOnly = {| count: number |}; */\n\
             export function fromComment(c /*: CommentOnly */) /*: number */ { return c.count; }\n\
             export function useAll(a: Admin, k: UserKey, s: SureString, d: Diffed, C: BoxCtor): number {\n\
               const ok: Status = Status.Ok;\n\
               const m: Mapper = (t, n) => t.length > (n ?? 0);\n\
               const p: PartialUser = { name: a.name };\n\
               const r: RO = a;\n\
               return a.name.length + d.level + k.length + s.length + new C(1).value + (ok === Status.Ok && m(p.name ?? '', 1) && isStr(r.name) ? 1 : 0);\n\
             }\n",
        ),
        (
            "src/errors.js",
            "// @flow\n\
             import type { User, UserKey, SureString } from './valid';\n\
             export function bad(u: User): number {\n\
               u.name = 'changed';\n\
               const n = u.age.toFixed(1);\n\
               const missing = u.nope;\n\
               // $FlowFixMe[incompatible-type]\n\
               const ok1: number = 'suppressed';\n\
               // $FlowExpectedError\n\
               const ok2: number = 'also suppressed';\n\
               // $CustomSuppress\n\
               const ok3: number = 'custom suppressed';\n\
               const badKey: UserKey = 'not_a_key';\n\
               const badNull: SureString = null;\n\
               return n.length + missing + ok1 + ok2 + ok3 + badKey.length + badNull.length;\n\
             }\n",
        ),
        (
            "src/unmarked.js",
            "export function add(a: number, b: number): number { return a + b; }\nexport const wrong: number = add('no', 1);\n",
        ),
        ("src/noflow.js", "// @noflow\nexport const ignored: number = 'not checked';\n"),
        ("src/untyped.js", "// @flow\nexport const untyped: number = 'not checked';\n"),
        ("ignored/skip.js", "// @flow\nexport const skipped: number = 'not checked';\n"),
    ]);
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    let items_of = |suffix: &str| -> Vec<Value> {
        r["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["uri"].as_str().unwrap().ends_with(suffix))
            .map(|i| i["items"].as_array().unwrap().clone())
            .unwrap_or_default()
    };
    let errs_of = |suffix: &str| -> Vec<(u64, i64)> {
        let mut out: Vec<(u64, i64)> = items_of(suffix)
            .into_iter()
            .filter(|d| d["severity"] == 1)
            .map(|d| (d["range"]["start"]["line"].as_u64().unwrap() + 1, d["code"].as_i64().unwrap_or(0)))
            .collect();
        out.sort();
        out
    };
    assert_eq!(errs_of("/src/valid.js"), vec![], "valid Flow file had errors: {:?}", items_of("/src/valid.js"));
    let bad = errs_of("/src/errors.js");
    // Lines 4 (readonly u.name), 5 (u.age possibly null/undefined), 6 (u.nope missing),
    // 13 (UserKey mismatch), 14 (SureString null mismatch). Suppressed lines 8, 10, 12 must not appear.
    let bad_lines: Vec<u64> = bad.iter().map(|(l, _)| *l).collect();
    assert!(bad_lines.contains(&4), "expected readonly error on line 4: {bad:?}");
    assert!(bad_lines.contains(&5), "expected nullability error on line 5: {bad:?}");
    assert!(bad_lines.contains(&6), "expected missing property error on line 6: {bad:?}");
    assert!(bad_lines.contains(&13), "expected $Keys error on line 13: {bad:?}");
    assert!(bad_lines.contains(&14), "expected $NonMaybeType error on line 14: {bad:?}");
    assert!(!bad_lines.contains(&8) && !bad_lines.contains(&10) && !bad_lines.contains(&12), "suppressed lines leaked: {bad:?}");
    // `all=true` checks unmarked.js without `@flow` pragma.
    assert!(!errs_of("/src/unmarked.js").is_empty(), "all=true should check unmarked.js");
    // `@noflow`, `[untyped]`, and `[ignore]` files report no errors.
    assert_eq!(errs_of("/src/noflow.js"), vec![]);
    assert_eq!(errs_of("/src/untyped.js"), vec![]);
    assert_eq!(errs_of("/ignored/skip.js"), vec![]);
}

#[test]
fn flow_config_libs_name_mapper_and_js_flow_declarations() {
    let mut e = Engine::on(&[
        (
            ".flowconfig",
            "[libs]\nflow-typed\n\n[options]\nmodule.name_mapper='^@shared/\\(.*\\)$' -> '<PROJECT_ROOT>/shared/\\1'\n",
        ),
        (
            "flow-typed/globals.js",
            "declare class RuntimeEnv {\n  static port(): number;\n}\n\
             declare module 'virtual-pkg' {\n  declare export function compute(n: number): string;\n}\n",
        ),
        ("shared/util.js", "// @flow\nexport function double(n: number): number { return n * 2; }\n"),
        ("lib/calc.js", "export function sum(a, b) { return { total: a + b }; }\n"),
        (
            "lib/calc.js.flow",
            "// @flow\nexport type Sum = {| total: number |};\ndeclare export function sum(a: number, b: number): Sum;\n",
        ),
        (
            "src/app.js",
            "// @flow\n\
             import { double } from '@shared/util';\n\
             import { compute } from 'virtual-pkg';\n\
             import { sum, type Sum } from '../lib/calc';\n\
             export const port: number = RuntimeEnv.port();\n\
             export const doubled: number = double(port);\n\
             export const label: string = compute(doubled);\n\
             export const ok: Sum = sum(1, 2);\n\
             export const bad: number = compute(1);\n\
             export const badSum = sum('wrong', 2);\n",
        ),
    ]);
    let diag = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri("src/app.js")}}));
    let err_lines: Vec<u64> = diag["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["severity"] == 1)
        .map(|d| d["range"]["start"]["line"].as_u64().unwrap() + 1)
        .collect();
    assert!(err_lines.contains(&9), "expected error on compute(1) assigned to number: {diag}");
    assert!(err_lines.contains(&10), "expected error on sum('wrong', 2): {diag}");
    assert!(!err_lines.iter().any(|l| *l <= 8), "valid lines 1-8 had errors: {diag}");

    // Go-to-definition on `sum` lands in `lib/calc.js.flow` (never virtual `.d.ts`) at line 3.
    let def = e.at("textDocument/definition", "src/app.js", "sum(1, 2)", json!({}));
    assert_eq!(e.places(&def), ["lib/calc.js.flow:3"], "{def}");

    // Go-to-definition on `double` through `module.name_mapper` lands in `shared/util.js`.
    let def_util = e.at("textDocument/definition", "src/app.js", "double(port)", json!({}));
    assert_eq!(e.places(&def_util), ["shared/util.js:2"], "{def_util}");
}

#[test]
fn flow_navigation_rename_hierarchy_completion_and_live_edits() {
    let mut e = Engine::on(&[
        (".flowconfig", "[options]\n"),
        (
            "types.js",
            "// @flow\n\
             export interface Named { +label: ?string }\n\
             export class Base implements Named { label: ?string; id: number; constructor(id: number) { this.id = id; } }\n\
             export class Child extends Base { extra: ?string; }\n\
             export function format(prefix: ?string, item: Named, count: ?number): ?string { return item.label; }\n",
        ),
        (
            "use.js",
            "// @flow\n\
             import { Child, format, type Named } from './types';\n\
             const c = new Child(1);\n\
             export const out: ?string = format(null, c, 2);\n\
             export const check: Named = c;\n",
        ),
    ]);
    // Definition of `format` (appears after `?string` expansion on line 4 of use.js).
    let def = e.at("textDocument/definition", "use.js", "format(null", json!({}));
    assert_eq!(e.places(&def), ["types.js:5"], "{def}");

    // References to `format` from `types.js`.
    assert_eq!(references(&mut e, "types.js", "format("), ["use.js:4"]);

    // Hover on `item` (shifted right by `?string` expansion on line 5 of types.js).
    let hover = e.at("textDocument/hover", "types.js", "item: Named", json!({}));
    assert!(hover["contents"]["value"].as_str().unwrap_or("").contains("Named"), "{hover}");

    // Document symbols and workspace symbols must not leak synthetic Flow helpers.
    e.open("types.js");
    let dsyms = e.ask("textDocument/documentSymbol", json!({"textDocument": {"uri": e.uri("types.js")}}));
    let dnames = names(&dsyms, "name");
    assert!(dnames.contains(&"Named".to_owned()) && dnames.contains(&"format".to_owned()), "{dnames:?}");
    assert!(!dnames.iter().any(|n| n.starts_with("__flow_")), "{dnames:?}");
    let wsyms = e.ask("workspace/symbol", json!({"query": "Child"}));
    assert!(wsyms.as_array().unwrap().iter().any(|s| s["name"] == "Child" && s["location"]["uri"] == e.uri("types.js")), "{wsyms}");

    // Type hierarchy on `Base`: supertype `Named`, subtype `Child`.
    let item = e.at("textDocument/prepareTypeHierarchy", "types.js", "Base implements", json!({}))[0].clone();
    let supers = e.ask("typeHierarchy/supertypes", json!({"item": item.clone()}));
    let subs = e.ask("typeHierarchy/subtypes", json!({"item": item}));
    assert_eq!(names(&supers, "name"), ["Named"], "{supers}");
    assert_eq!(names(&subs, "name"), ["Child"], "{subs}");

    // Rename `item` on line 5 (after `?string` expansion): must preserve original Flow syntax exactly.
    let rename = e.at("textDocument/rename", "types.js", "item: Named", json!({"newName": "entry"}));
    let after = e.applied("types.js", &rename);
    assert!(
        after.contains("export function format(prefix: ?string, entry: Named, count: ?number): ?string { return entry.label; }"),
        "rename corrupted Flow syntax: {after}"
    );

    // Completion on `c.` offers fields from `Base` and `Child` without synthetic helpers.
    let comp_text = "// @flow\nimport { Child } from './types';\nconst c = new Child(1);\nc.\n";
    let uri = e.uri("use.js");
    e.send(json!({"method": "textDocument/didChange", "params": {
        "textDocument": {"uri": uri, "version": 2}, "contentChanges": [{"text": comp_text}]}}));
    let comp = e.ask("textDocument/completion", json!({"textDocument": {"uri": uri}, "position": {"line": 3, "character": 2}}));
    let comp_items = comp.as_array().or_else(|| comp["items"].as_array()).unwrap();
    let labels: Vec<&str> = comp_items.iter().filter_map(|i| i["label"].as_str()).collect();
    assert!(labels.contains(&"label") && labels.contains(&"extra") && labels.contains(&"id"), "{labels:?}");
    assert!(!labels.iter().any(|l| l.starts_with("__flow_")), "{labels:?}");

    // Live edit toggling `@flow` on and off updates diagnostics cleanly.
    e.send(json!({"method": "textDocument/didChange", "params": {
        "textDocument": {"uri": uri, "version": 3}, "contentChanges": [{"text": "// @flow\nexport const x: number = 'oops';\n"}]}}));
    let d1 = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    assert!(d1["items"].as_array().unwrap().iter().any(|d| d["severity"] == 1), "expected Flow error after live edit: {d1}");
    e.send(json!({"method": "textDocument/didChange", "params": {
        "textDocument": {"uri": uri, "version": 4}, "contentChanges": [{"text": "// @noflow\nexport const x: number = 'oops';\n"}]}}));
    let d2 = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    assert!(d2["items"].as_array().unwrap().is_empty(), "expected no errors after switching to @noflow: {d2}");
}

#[test]
fn flow_graph_tasks_and_typescript_conversion() {
    let mut e = Engine::on(&[
        (".flowconfig", "[options]\n"),
        ("package.json", r#"{"name": "flow-app", "main": "src/index.js"}"#),
        (
            "src/model.js",
            "// @flow strict\n\
             export opaque type Id: string = string;\n\
             export type Item = {| +id: Id, title: ?string |};\n\
             export function make(id: Id, title: ?string): $ReadOnly<Item> { return ({ id, title }: any); }\n\
             export function unusedHelper(x: ?number): number { return x ?? 0; }\n",
        ),
        (
            "src/view.js",
            "// @flow\n\
             import type { Item } from './model';\n\
             export component Card(item: Item) { return <div>{item.title}</div>; }\n",
        ),
        (
            "src/index.js",
            "// @flow\n\
             import { make } from './model';\n\
             import { Card } from './view';\n\
             export const el = Card({ item: make('1', 'hi') });\n",
        ),
    ]);
    // Graph task `unused` parses Flow files and finds `unusedHelper`.
    let unused = task(&mut e, "unused", &[]);
    assert_eq!(names(&unused["unused"], "name"), ["unusedHelper"], "{unused}");

    // Renaming a Flow `.js` file to `.ts` produces clean TypeScript edits.
    let edit = e.ask("workspace/willRenameFiles", json!({"files": [{"oldUri": e.uri("src/model.js"), "newUri": e.uri("src/model.ts")}]}));
    let converted = e.applied("src/model.js", &edit);
    assert!(!converted.contains("@flow"), "pragma should be removed: {converted}");
    assert!(converted.contains("export        type Id = string;") || converted.contains("type Id = string;"), "{converted}");
    assert!(converted.contains("readonly id: Id"), "{converted}");
    assert!(converted.contains("Readonly<Item>"), "{converted}");
    assert!(converted.contains("as  any") || converted.contains("as any"), "{converted}");

    // Bulk `typescript` task converts the Flow folder into `.ts` and `.tsx`.
    let done = task(&mut e, "typescript", &["src", "--apply"]);
    let mut to = names(&done["files"], "to");
    to.sort();
    assert_eq!(to, ["src/index.ts", "src/model.ts", "src/view.tsx"], "{done}");
    let view_ts = std::fs::read_to_string(e.root.join("src/view.tsx")).unwrap();
    assert!(view_ts.contains("export function Card({ item }: { item: Item })"), "{view_ts}");
}

#[test]
fn flow_verify_runs_flow_binary_or_notes_when_missing() {
    // Without `flow` binary installed, verify does not run `node --check` on Flow syntax and notes `flow` is missing.
    let mut e = Engine::on(&[
        (".flowconfig", "[options]\n"),
        ("package.json", "{}"),
        ("a.js", "// @flow\nexport type T = {| x: ?number |};\n"),
    ]);
    let cwd = e.root.display().to_string();
    let v = e.ask("semadex/task", json!({"task": "verify", "args": [], "cwd": cwd}));
    assert_eq!(v["ok"], json!(false), "{v}");
    assert_eq!(v["data"]["problems"], json!([]), "{v}");
    let notes = v["data"]["notes"].as_array().unwrap();
    assert!(notes.iter().any(|n| n.as_str().unwrap_or("").contains("Flow is not installed")), "expected note about missing flow binary: {v}");

    // With a local `node_modules/.bin/flow` script emitting `flow check --json` output, verify reports the problems.
    {
        let mut e = Engine::on(&[
            (".flowconfig", "[options]\n"),
            ("package.json", "{}"),
            ("src/a.js", "// @flow\nexport const n: number = 'bad';\n"),
        ]);
        let target = e.root.join("src/a.js");
        let payload = json!({
            "passed": false,
            "errors": [{
                "level": "error",
                "message": [{
                    "descr": "Cannot assign string to n because string is incompatible with number.",
                    "path": target.to_string_lossy(),
                    "line": 2,
                    "start": 26
                }]
            }]
        })
        .to_string();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin = e.root.join("node_modules/.bin/flow");
            std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
            std::fs::write(&bin, format!("#!/bin/sh\nprintf '%s\\n' '{payload}'\nexit 2\n")).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        {
            let bin = e.root.join("node_modules/.bin/flow.cmd");
            let data = e.root.join("flow-out.json");
            std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
            std::fs::write(&data, &payload).unwrap();
            std::fs::write(&bin, format!("@echo off\r\ntype \"{}\"\r\nexit /b 2\r\n", data.display())).unwrap();
        }
        let cwd = e.root.display().to_string();
        let v = e.ask("semadex/task", json!({"task": "verify", "args": [], "cwd": cwd}));
        assert_eq!(v["ok"], json!(false), "{v}");
        assert_eq!(
            v["data"]["problems"],
            json!([{"file": "src/a.js", "line": 2, "col": 26, "severity": "error", "message": "Cannot assign string to n because string is incompatible with number."}]),
            "{v}"
        );
    }
}

