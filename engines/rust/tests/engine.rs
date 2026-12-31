//! The real engine over LSP, with ridx and rust-analyzer, on small projects.
//! `scripts/build-engines.sh rust` has to run once before.

use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Engine {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    root: PathBuf,
    next: i64,
    _dirs: [tempfile::TempDir; 2],
}

impl Engine {
    fn on(files: &[(&str, &str)]) -> Engine {
        let mut e = Engine::loading(files);
        let mut busy = HashSet::from([json!("rust-engine/load").to_string()]);
        while !busy.is_empty() {
            let m = e.read();
            let token = m["params"]["token"].to_string();
            match m["params"]["value"]["kind"].as_str() {
                Some("begin") => drop(busy.insert(token)),
                Some("end") => drop(busy.remove(&token)),
                _ => {}
            }
        }
        e
    }

    /// Without waiting for the index.
    fn loading(files: &[(&str, &str)]) -> Engine {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let root = dirs[0].path().canonicalize().unwrap();
        #[cfg(windows)]
        let root = root.to_str().and_then(|s| s.strip_prefix(r"\\?\")).map(PathBuf::from).unwrap_or(root);
        for (name, text) in files {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        // The engine looks for the other programs beside itself.
        let exe = std::env::consts::EXE_SUFFIX;
        let program = dirs[1].path().join(format!("rust-engine{exe}"));
        std::fs::copy(env!("CARGO_BIN_EXE_rust-engine"), &program).unwrap();
        let bin =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/rust/bin").canonicalize().expect("run scripts/build-engines.sh rust");
        for t in ["ridx", "ridx-driver", "rust-analyzer"] {
            let name = format!("{t}{exe}");
            let (src, dst) = (bin.join(&name), dirs[1].path().join(&name));
            #[cfg(unix)]
            std::os::unix::fs::symlink(&src, &dst).unwrap();
            #[cfg(windows)]
            std::fs::hard_link(&src, &dst).or_else(|_| std::fs::copy(&src, &dst).map(|_| ())).unwrap();
        }
        let start = || Command::new(&program).current_dir(&root).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
        // A copy is busy for a moment when another test started a program while it was written.
        let mut child = (0..50)
            .find_map(|_| start().map_err(|_| std::thread::sleep(std::time::Duration::from_millis(20))).ok())
            .expect("the engine starts");
        let (stdin, stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let mut e = Engine { child, stdin, stdout, root, next: 1, _dirs: dirs };
        let uri = file_uri(&e.root);
        let capabilities = json!({"window": {"workDoneProgress": true}, "workspace": {"workspaceEdit": {"documentChanges": true}},
            "textDocument": {"documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}});
        e.ask(
            "initialize",
            json!({"processId": null, "rootUri": uri, "workspaceFolders": [{"uri": uri, "name": "x"}], "capabilities": capabilities}),
        );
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
            let m = self.read();
            if m.get("method").is_none() && m["id"] == id {
                return m;
            }
        }
    }

    fn read(&mut self) -> Value {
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
        if m.get("method").is_some()
            && let Some(id) = m.get("id")
        {
            self.send(json!({"id": id, "result": null}));
        }
        m
    }

    fn uri(&self, file: &str) -> String {
        if file.is_empty() { format!("{}/", file_uri(&self.root)) } else { file_uri(&self.root.join(file)) }
    }

    fn text(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.join(file)).unwrap()
    }

    /// Writes a file and tells the engine, as the core does before a question.
    fn write(&mut self, file: &str, text: &str) {
        let path = self.root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        let uri = self.uri(file);
        self.send(json!({"method": "workspace/didChangeWatchedFiles", "params": {"changes": [{"uri": uri, "type": 2}]}}));
    }

    /// The place where `mark` starts, moved on by `skip` characters.
    fn at(&self, file: &str, mark: &str, skip: usize) -> Value {
        let text = self.text(file);
        let i = text.find(mark).unwrap_or_else(|| panic!("no `{mark}` in {file}")) + skip;
        let line = text[..i].matches('\n').count();
        json!({"line": line, "character": i - text[..i].rfind('\n').map_or(0, |n| n + 1)})
    }

    fn place(&self, file: &str, mark: &str, skip: usize) -> Value {
        json!({"textDocument": {"uri": self.uri(file)}, "position": self.at(file, mark, skip)})
    }

    /// `file:line` of locations, sorted.
    fn lines(&self, locations: &Value) -> Vec<String> {
        let one = [locations.clone()];
        let all = locations.as_array().map_or(&one[..], Vec::as_slice);
        let prefix = self.uri("");
        let mut out: Vec<String> = all
            .iter()
            .map(|l| {
                let raw = l["uri"].as_str().unwrap();
                let rel = raw.strip_prefix(&prefix).unwrap_or(raw);
                format!("{rel}:{}", l["range"]["start"]["line"].as_u64().unwrap() + 1)
            })
            .collect();
        out.sort();
        out
    }
}

fn file_uri(p: &Path) -> String {
    let raw = p.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('\\', "/");
    let mut s = String::from("file://");
    let has_drive = clean.len() >= 2 && clean.as_bytes()[0].is_ascii_alphabetic() && clean.as_bytes()[1] == b':';
    if has_drive {
        s.push('/');
    }
    for (i, b) in clean.bytes().enumerate() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => s.push(b as char),
            b':' if has_drive && i == 1 => s.push(':'),
            _ => s.push_str(&format!("%{b:02X}")),
        }
    }
    s
}

impl Engine {

    fn problems(&mut self, file: &str) -> Vec<String> {
        let r = self.ask("textDocument/diagnostic", json!({"textDocument": {"uri": self.uri(file)}}));
        let line = |d: &Value| {
            format!("{} {} {}", d["range"]["start"]["line"].as_u64().unwrap() + 1, d["severity"], d["message"].as_str().unwrap())
        };
        r["items"].as_array().unwrap().iter().map(line).collect()
    }

    fn actions(&mut self, file: &str, from: Value, to: Value, only: &[&str]) -> Vec<Value> {
        let context = if only.is_empty() { json!({"diagnostics": []}) } else { json!({"diagnostics": [], "only": only}) };
        let p = json!({"textDocument": {"uri": self.uri(file)}, "range": {"start": from, "end": to}, "context": context});
        self.ask("textDocument/codeAction", p).as_array().unwrap().clone()
    }

    /// Text of the files after an edit.
    fn edited(&self, edit: &Value, file: &str) -> String {
        let uri = self.uri(file);
        let mut edits: Vec<Value> = edit["changes"][&uri].as_array().cloned().unwrap_or_default();
        for d in edit["documentChanges"].as_array().into_iter().flatten().filter(|d| d["textDocument"]["uri"] == json!(uri)) {
            edits.extend(d["edits"].as_array().unwrap().iter().cloned());
        }
        assert!(!edits.is_empty(), "nothing changes in {file}: {edit}");
        let mut text = self.text(file);
        let offset = |t: &str, p: &Value| {
            let line = p["line"].as_u64().unwrap() as usize;
            t.split_inclusive('\n').take(line).map(str::len).sum::<usize>() + p["character"].as_u64().unwrap() as usize
        };
        let mut spans: Vec<(usize, usize, &str)> = edits
            .iter()
            .map(|e| (offset(&text, &e["range"]["start"]), offset(&text, &e["range"]["end"]), e["newText"].as_str().unwrap()))
            .collect();
        spans.sort_by_key(|s| (s.0, s.1));
        for (from, to, new) in spans.into_iter().rev() {
            text.replace_range(from..to, new);
        }
        text
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.send(json!({"method": "exit"}));
        let _ = self.child.wait();
    }
}

fn titled<'a>(actions: &'a [Value], part: &str) -> &'a Value {
    actions.iter().find(|a| a["title"].as_str().unwrap().contains(part)).unwrap_or_else(|| panic!("no action `{part}` in {actions:#?}"))
}

const LIB: &str = "\
use std::fmt::Display;
use std::rc::Rc;

pub mod cart;
#[cfg(feature = \"extra\")]
pub mod extra;
pub use cart::Cart;

macro_rules! price {
    ($name:ident, $v:expr) => {
        pub fn $name() -> u32 {
            $v
        }
    };
}
price!(apple, 3);

/// Something to buy.
pub trait Item {
    fn cost(&self) -> u32;
}

pub fn total(c: &Cart) -> u32 {
    let extra = 1;
    c.sum() + apple() + extra
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rc() {
        assert_eq!(*Rc::new(total(&Cart::default())), 4);
    }
}
";

const CART: &str = "\
use crate::Item;

pub struct Pear;

impl Item for Pear {
    fn cost(&self) -> u32 {
        2
    }
}

#[derive(Default)]
pub struct Cart {
    pub items: Vec<Pear>,
}

impl Cart {
    pub fn sum(&self) -> u32 {
        self.items.iter().map(|i| i.cost()).sum()
    }
}
";

fn shop() -> Engine {
    Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nextra = []\n"),
        ("src/lib.rs", LIB),
        ("src/cart.rs", CART),
        ("src/extra.rs", "pub fn nothing() {}\n"),
        ("tests/it.rs", "#[test]\nfn it() {\n    assert_eq!(shop::Cart::default().sum(), 0);\n}\n"),
    ])
}

#[test]
fn code_is_found_through_traits_macros_and_targets() {
    let mut e = shop();
    let p = e.place("src/lib.rs", "apple() +", 0);
    let d = e.ask("textDocument/definition", p);
    assert_eq!(e.lines(&d), ["src/lib.rs:16"]);
    let mut p = e.place("src/cart.rs", "sum(&self)", 0);
    p["context"] = json!({"includeDeclaration": false});
    let r = e.ask("textDocument/references", p);
    assert_eq!(e.lines(&r), ["src/lib.rs:25", "tests/it.rs:3"]);
    let p = e.place("src/lib.rs", "Item {", 0);
    let i = e.ask("textDocument/implementation", p);
    assert_eq!(e.lines(&i), ["src/cart.rs:5"]);

    let mut p = e.place("src/lib.rs", "cost(", 0);
    p["newName"] = json!("price_of");
    let r = e.ask("textDocument/rename", p);
    assert!(e.edited(&r, "src/lib.rs").contains("fn price_of(&self)"));
    let cart = e.edited(&r, "src/cart.rs");
    assert!(cart.contains("fn price_of(&self)") && cart.contains("i.price_of()"), "{cart}");

    let p = e.place("src/lib.rs", "price!(apple", 0);
    let x = e.ask("semadex/expandMacro", p);
    assert!(x["expansion"].as_str().unwrap().contains("pub fn apple() -> u32"), "{x}");
}

#[test]
fn the_compiler_reports_problems_of_every_target() {
    let mut e = shop();
    let p = e.problems("src/lib.rs");
    assert_eq!(p.len(), 2, "{p:?}");
    assert!(p[0].starts_with("1 2 unused import: `std::fmt::Display`"), "{p:?}");
    assert!(p[1].starts_with("2 2 unused import: `std::rc::Rc`") && p[1].contains("its tests, does use it"), "{p:?}");
    assert!(e.problems("src/extra.rs")[0].contains("cargo does not compile this file"));

    // Only what no target needs is removed.
    let zero = json!({"line": 0, "character": 0});
    let a = e.actions("src/lib.rs", zero.clone(), zero, &["source.organizeImports"]);
    assert_eq!(e.edited(&a[0]["edit"], "src/lib.rs"), LIB.replace("use std::fmt::Display;\n", ""));

    // A mistake, what follows from it, and the compiler's own way out.
    e.write("src/cart.rs", &CART.replace("self.items.iter()", "self.itemz.iter()"));
    let p = e.problems("src/cart.rs");
    assert!(p.len() == 1 && p[0].starts_with("18 1 no field `itemz` on type `&Cart`"), "{p:?}");
    assert!(e.problems("tests/it.rs")[0].contains("a crate that this one needs has errors"));
    let at = e.at("src/cart.rs", "itemz", 0);
    let a = e.actions("src/cart.rs", at.clone(), at, &["quickfix"]);
    assert_eq!(e.edited(&a[0]["edit"], "src/cart.rs"), CART);
    e.write("src/cart.rs", CART);
    assert!(e.problems("src/cart.rs").is_empty());

    // Wrong calls of the project's own macro, for which the compiler names a place in the macro.
    let lib = LIB.replacen("mod cart", "macro_rules! len { ($a:expr) => { $a.len() } }\nmod cart", 1);
    assert!(lib.contains("macro_rules! len"));
    e.write("src/lib.rs", &lib);
    e.write("src/cart.rs", &format!("{CART}\npub fn wrong() -> [usize; 3] {{\n    [len!(\"a\"), len!(1u8), len!(2u8)]\n}}\n"));
    let p = e.problems("src/cart.rs");
    assert!(p.len() == 1 && p[0].contains(" 1 no method named `len` found for type `u8`"), "{p:?}");
    let p = e.problems("src/lib.rs");
    assert!(p.iter().any(|p| p.contains("no method named `len`")), "{p:?}");
}

#[test]
fn refactorings_take_a_name_and_tell_what_they_broke() {
    let mut e = shop();
    let near = json!({"textDocument": {"uri": e.uri("src/lib.rs")}});
    assert!(e.ask("semadex/newErrors", near.clone()).is_null(), "nothing was checked before");
    let (from, to) = (e.at("src/lib.rs", "c.sum() + apple()", 0), e.at("src/lib.rs", "c.sum() + apple()", 17));
    let a = e.actions("src/lib.rs", from, to, &[]);
    let mut a = titled(&a, "Extract into variable").clone();
    a["data"]["newName"] = json!("base");
    let a = e.ask("codeAction/resolve", a);
    let new = e.edited(&a["edit"], "src/lib.rs");
    assert!(new.contains("let base = c.sum() + apple();\n    base + extra"), "{new}");

    let at = e.at("src/cart.rs", "sum(&self)", 0);
    let a = e.actions("src/cart.rs", at.clone(), at, &[]);
    let refused = titled(&a, "Delete `sum`")["disabled"]["reason"].as_str().unwrap();
    assert!(refused.contains("src/lib.rs:25") && refused.contains("tests/it.rs:3"), "{refused}");

    let at = e.at("src/cart.rs", "sum(&self)", 0);
    let a = e.actions("src/cart.rs", at.clone(), at, &[]);
    let mut a = titled(&a, "Change the signature of `sum`").clone();
    assert_eq!(a["data"]["newName"], "");
    // A result of another type fits nowhere here.
    a["data"]["newName"] = json!("less: u32 = 0 -> i64");
    let refused = e.answer("codeAction/resolve", a.clone())["error"]["message"].to_string();
    assert!(refused.contains("does not compile") && refused.contains("src/lib.rs:25:"), "{refused}");
    a["data"]["newName"] = json!("less: u32 = 0 -> u32");
    let a = e.ask("codeAction/resolve", a);
    assert!(e.edited(&a["edit"], "src/cart.rs").contains("pub fn sum(&self, less: u32) -> u32 {"));
    assert!(e.edited(&a["edit"], "src/lib.rs").contains("c.sum(0) + apple()"));
    assert!(e.edited(&a["edit"], "tests/it.rs").contains("default().sum(0), 0"));

    e.problems("src/lib.rs");
    e.write("src/lib.rs", &new);
    assert_eq!(e.ask("semadex/newErrors", near.clone())["items"], json!([]));
    e.write("src/lib.rs", &new.replace("let base", "let other"));
    let r = e.ask("semadex/newErrors", near);
    assert_eq!(
        r["items"][0]["items"][0]["message"].as_str().unwrap().lines().next(),
        Some("cannot find value `base` in this scope: not found in this scope")
    );
}

#[test]
fn a_change_is_compiled_before_it_is_shown() {
    let set = "use std::collections::HashSet;\npub struct Set {\n    all: HashSet<u8>,\n}\npub fn few() -> usize {\n    HashSet::from([1, 2]).len()\n}\n\
        impl Set {\n    pub fn new() -> Set {\n        Set { all: HashSet::new() }\n    }\n}\n";
    let lib = "mod set;\npub fn a() -> usize {\n    set::few()\n}\npub fn b() {\n    set::Set::new();\n}\n";
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        ("src/lib.rs", lib),
        ("src/set.rs", set),
    ]);
    e.problems("src/lib.rs");
    let mut inline = |name: &str| {
        let at = e.at("src/lib.rs", name, 0);
        let a = e.actions("src/lib.rs", at.clone(), at, &[]);
        let a = titled(&a, "Inline `").clone();
        let r = e.answer("codeAction/resolve", a);
        if r["error"].is_null() { Ok(e.edited(&r["result"]["edit"], "src/lib.rs")) } else { Err(r["error"]["message"].to_string()) }
    };
    // What the code needs comes with it.
    let new = inline("few()").unwrap();
    assert!(new.contains("use std::collections::HashSet;") && new.contains("HashSet::from([1, 2]).len()"), "{new}");
    let refused = inline("new()").unwrap_err();
    assert!(refused.contains("does not compile") && refused.contains("private"), "{refused}");
    // The project itself was left alone.
    assert_eq!(std::fs::read_to_string(e.root.join("src/lib.rs")).unwrap(), lib);
    let o = Command::new("cargo").args(["check", "-v", "--all-targets"]).current_dir(&e.root).output().unwrap();
    let said = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success() && !said.contains("Checking"), "{said}");
}

#[test]
fn a_workspace_beside_the_main_one_is_part_of_the_project() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[workspace]\nmembers = [\"lib\"]\nexclude = [\"fuzz\", \"other\"]\nresolver = \"3\"\n"),
        ("lib/Cargo.toml", "[package]\nname = \"lib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        ("lib/src/lib.rs", "pub trait Run {}\npub fn go() -> u8 {\n    1\n}\npub fn twice() -> u8 {\n    go() + go()\n}\n"),
        (
            "fuzz/Cargo.toml",
            "[package]\nname = \"fuzz\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nlib = { path = \"../lib\" }\n[workspace]\n",
        ),
        ("fuzz/src/main.rs", "use lib::go;\nstruct Fast;\nimpl lib::Run for Fast {}\nfn main() {\n    println!(\"{}\", go());\n}\n"),
        ("other/Cargo.toml", "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n"),
        ("other/src/lib.rs", "pub fn alone() {}\n"),
    ]);
    let refs = |e: &mut Engine, file: &str, mark: &str, skip: usize| {
        let mut p = e.place(file, mark, skip);
        p["context"] = json!({"includeDeclaration": false});
        let r = e.ask("textDocument/references", p);
        e.lines(&r)
    };
    let all = ["fuzz/src/main.rs:1", "fuzz/src/main.rs:5", "lib/src/lib.rs:6", "lib/src/lib.rs:6"];
    assert_eq!(refs(&mut e, "lib/src/lib.rs", "go()", 0), all);
    assert_eq!(refs(&mut e, "fuzz/src/main.rs", "go()", 0), all);

    for (file, mark, skip) in [("lib/src/lib.rs", "go()", 0), ("fuzz/src/main.rs", "go()", 0)] {
        let mut p = e.place(file, mark, skip);
        p["newName"] = json!("start");
        let r = e.ask("textDocument/rename", p);
        assert_eq!(e.edited(&r, "lib/src/lib.rs").matches("start()").count(), 3);
        assert_eq!(e.edited(&r, "fuzz/src/main.rs").matches("start").count(), 2);
    }

    let p = e.place("lib/src/lib.rs", "go()", 0);
    let item = e.ask("textDocument/prepareCallHierarchy", p)[0].clone();
    let calls = e.ask("callHierarchy/incomingCalls", json!({"item": item}));
    let mut by: Vec<&str> = calls.as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
    by.sort();
    assert_eq!(by, ["main", "twice"]);
    let p = e.place("lib/src/lib.rs", "Run", 0);
    let i = e.ask("textDocument/implementation", p);
    assert_eq!(e.lines(&i), ["fuzz/src/main.rs:3"]);

    let at = e.at("lib/src/lib.rs", "twice", 0);
    let a = e.actions("lib/src/lib.rs", at.clone(), at, &[]);
    assert!(titled(&a, "Delete `twice`")["disabled"].is_null());
    let at = e.at("lib/src/lib.rs", "go()", 0);
    let a = e.actions("lib/src/lib.rs", at.clone(), at, &[]);
    assert!(titled(&a, "Delete `go`")["disabled"]["reason"].as_str().unwrap().contains("fuzz/src/main.rs:5"));

    let s = e.ask("workspace/symbol", json!({"query": "alone"}));
    assert_eq!(s[0]["name"], "alone", "{s}");

    // Lines move in one workspace, and the other one knows.
    let moved = format!("// one more line\n{}", e.text("lib/src/lib.rs"));
    e.write("lib/src/lib.rs", &moved);
    let all = ["fuzz/src/main.rs:1", "fuzz/src/main.rs:5", "lib/src/lib.rs:7", "lib/src/lib.rs:7"];
    assert_eq!(refs(&mut e, "lib/src/lib.rs", "go()", 0), all);
    assert_eq!(refs(&mut e, "fuzz/src/main.rs", "go()", 0), all);
}

#[test]
fn a_large_workspace_beside_the_main_one_is_indexed_on_the_side() {
    let lock: String = (0..220).map(|i| format!("[[package]]\nname = \"p{i}\"\nversion = \"0.1.0\"\n\n")).collect();
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"lib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\nexclude = [\"apps\"]\n"),
        ("src/lib.rs", "pub fn go() -> u8 {\n    1\n}\n"),
        (
            "apps/Cargo.toml",
            "[package]\nname = \"apps\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nlib = { path = \"..\" }\n[workspace]\n",
        ),
        ("apps/Cargo.lock", &format!("version = 4\n\n{lock}")),
        ("apps/src/main.rs", "fn main() {\n    println!(\"{}\", lib::go());\n}\n"),
    ]);
    let mut rename = e.place("src/lib.rs", "go()", 0);
    rename["newName"] = json!("start");
    let r = e.answer("textDocument/rename", rename.clone());
    let why = r["error"]["message"].as_str().unwrap_or_else(|| panic!("{r}"));
    assert!(why.contains("being indexed for the first time") && why.contains("220 packages"), "{why}");
    // A question about one of its files waits.
    let mut uses = e.place("apps/src/main.rs", "go()", 0);
    uses["context"] = json!({"includeDeclaration": false});
    let r = e.ask("textDocument/references", uses);
    assert_eq!(e.lines(&r), ["apps/src/main.rs:2"]);
    let r = e.ask("textDocument/rename", rename);
    assert!(e.edited(&r, "apps/src/main.rs").contains("lib::start()"), "{r}");
}

#[test]
fn an_item_moves_with_its_impls_and_everything_follows() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        (
            "src/lib.rs",
            "mod cart;\nmod sale;\nuse cart::{Cart, Pear};\nuse std::fmt::Write;\n\npub fn text(c: &Cart) -> String {\n    let mut s = String::new();\n    write!(s, \"{} {}\", c.sum(), Pear(2).0).unwrap();\n    s\n}\npub fn sale() -> u32 {\n    sale::half(&crate::cart::Cart::default())\n}\n",
        ),
        (
            "src/cart.rs",
            "use std::collections::HashMap;\nuse std::fmt;\n\npub struct Pear(pub u32);\n\n/// What is bought.\n#[derive(Default)]\npub struct Cart {\n    items: HashMap<String, u32>,\n}\n\nimpl Cart {\n    pub fn sum(&self) -> u32 {\n        self.items.values().sum::<u32>() + start()\n    }\n}\n\nimpl fmt::Debug for Cart {\n    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {\n        write!(f, \"{}\", self.items.len())\n    }\n}\n\nfn start() -> u32 {\n    0\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn empty() {\n        assert!(Cart::default().items.is_empty());\n    }\n}\n",
        ),
        ("src/sale.rs", "use crate::cart::Cart;\n\npub fn half(c: &Cart) -> u32 {\n    c.sum() / 2\n}\n"),
    ]);
    let at = e.at("src/cart.rs", "Cart {", 0);
    let a = e.actions("src/cart.rs", at.clone(), at, &[]);
    let a = titled(&a, "Move `Cart`").clone();
    let mut beside = a.clone();
    beside["data"]["newName"] = json!("crate::sale");
    let r = e.ask("codeAction/resolve", beside);
    let new = e.edited(&r["edit"], "src/sale.rs");
    assert!(new.starts_with("use crate::cart::start;\nuse std::collections::HashMap;\nuse std::fmt;\n\npub fn half"), "{new}");
    assert!(new.contains("/// What is bought.\n#[derive(Default)]\npub struct Cart {\n    pub(crate) items:"), "{new}");
    let old = e.edited(&r["edit"], "src/cart.rs");
    assert_eq!(
        old,
        "\npub struct Pear(pub u32);\n\npub(crate) fn start() -> u32 {\n    0\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use crate::sale::Cart;\n    #[test]\n    fn empty() {\n        assert!(Cart::default().items.is_empty());\n    }\n}\n"
    );
    let lib = e.edited(&r["edit"], "src/lib.rs");
    assert!(lib.contains("use crate::sale::Cart;\nuse cart::{Pear};") && lib.contains("half(&crate::sale::Cart::default())"), "{lib}");

    // The modules on the way are made. It compiles, or it would be refused.
    let mut deep = a.clone();
    deep["data"]["newName"] = json!("crate::a::b");
    let r = e.ask("codeAction/resolve", deep);
    let made: Vec<&Value> =
        r["edit"]["documentChanges"].as_array().unwrap().iter().filter(|c| c["kind"] == "create").map(|c| &c["uri"]).collect();
    assert_eq!(made, [&json!(e.uri("src/a.rs")), &json!(e.uri("src/a/b.rs"))], "{r}");
    let mut away = a;
    away["data"]["newName"] = json!("crate::a-b::c");
    let refused = e.answer("codeAction/resolve", away);
    assert!(refused["error"]["message"].as_str().unwrap().contains("is neither a file"), "{refused}");
}

#[test]
fn code_is_found_and_replaced_by_its_shape() {
    let other_cfg = if cfg!(windows) { "unix" } else { "windows" };
    let lib = format!(
        "pub mod new;\npub mod old;\n#[cfg({other_cfg})]\nmod win;\n\npub fn all(v: &[u32]) -> Option<u32> {{\n    // old::sum(1, 2)\n    if v.len() == 0 {{\n        return Some(old::sum(\n            1,\n            old::sum(2, 3),\n        ));\n    }}\n    None\n}}\n\n#[test]\nfn adds() {{\n    assert_eq!(2 * old::sum(1, 2), 6);\n    assert_eq!(new::sum(1, 2), 3);\n}}\n"
    );
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"shape\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        ("src/lib.rs", &lib),
        ("src/old.rs", "pub fn sum(a: u32, b: u32) -> u32 {\n    a + b\n}\n"),
        ("src/new.rs", "pub fn sum(a: u32, b: u32) -> u32 {\n    b + a\n}\n"),
        ("src/win.rs", "pub fn f() -> u32 {\n    crate::old::sum(1, \"\".trim().len() as u32)\n}\n"),
        (
            "tests/own.rs",
            "macro_rules! both {\n    ($a:pat = $b:expr => $c:block) => {{ let $a = $b; $c }};\n}\n\n#[test]\nfn t() {\n    \
            both!(x = shape::old::sum(1, 2) => { assert_eq!(x.max(shape::old::sum(3, 4)), 7); });\n}\n",
        ),
    ]);
    let cwd = e.root.clone();
    let run = |e: &mut Engine, task: &str, args: &[&str]| e.answer("semadex/task", json!({"task": task, "args": args, "cwd": cwd}));

    let found = run(&mut e, "find", &["old::sum($a, $b)"]);
    let lines: Vec<u64> = found["result"]["data"]["matches"].as_array().unwrap().iter().map(|m| m["line"].as_u64().unwrap()).collect();
    assert_eq!(lines, [9, 11, 19, 7, 7], "inside others and in `assert_eq!`, not the comment and not the other `sum`: {found}");
    assert_eq!(run(&mut e, "find", &["$a.len() == 0"])["result"]["data"]["count"], 1);
    assert_eq!(run(&mut e, "find", &["$a.pop()"])["result"]["ok"], false);
    assert_eq!(run(&mut e, "find", &["sum($a, $b)", "--at", "src/new.rs"])["result"]["data"]["count"], 1);
    assert!(run(&mut e, "find", &["sum($a, $b)"])["error"]["message"].as_str().unwrap().contains("--at src/old.rs: 5 places"));
    // Also where this build doesn't go, as long as no name has to be looked up.
    assert_eq!(run(&mut e, "find", &["$a.trim()"])["result"]["data"]["matches"][0]["file"], "src/win.rs");

    // By the type of a part, where a reference to it will do.
    let typed = |e: &mut Engine, of: &str| run(e, "find", &["$a.len()", "--where", of])["result"]["data"]["count"].take();
    assert_eq!((typed(&mut e, "a=[u32]"), typed(&mut e, "a=&[u32]"), typed(&mut e, "a=Vec")), (json!(1), json!(1), json!(0)));

    let before = e.text("src/lib.rs");
    let shown = run(&mut e, "replace", &["old::sum($a, $b)", "$b + $a"]);
    assert_eq!((shown["result"]["data"]["count"].as_u64(), e.text("src/lib.rs")), (Some(4), before), "only shown");
    let done = run(&mut e, "replace", &["old::sum($a, $b)", "$b + $a", "--apply"]);
    assert_eq!(done["result"]["data"]["new_errors"], json!([]), "{done}");
    let after = e.text("src/lib.rs");
    assert!(
        after.contains("Some(3 + 2 + 1)") && after.contains("assert_eq!(2 * (2 + 1), 6)") && after.contains("// old::sum(1, 2)"),
        "{after}"
    );

    let wrong = run(&mut e, "replace", &["Some($a)", "Option::Some($a + \"\")", "src", "--apply"]);
    assert_eq!(wrong["result"]["data"]["new_errors"].as_array().map(Vec::len), Some(1), "{wrong}");
    assert!(e.text("src/lib.rs").contains("Option::Some(3 + 2 + 1 + \"\")"), "{}", e.text("src/lib.rs"));
}

#[test]
fn lines_that_no_test_runs_are_told() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"runs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        // The one with the LLVM tools, which `build-engines.sh` adds.
        ("rust-toolchain.toml", &format!("[toolchain]\nchannel = \"{}\"\n", include_str!("../toolchain").trim())),
        ("src/lib.rs", "pub fn half(n: u32) -> Option<u32> {\n    if n % 2 == 1 {\n        return None;\n    }\n    Some(n / 2)\n}\n"),
        ("src/main.rs", "fn main() {\n    println!(\"{:?}\", runs::half(3));\n}\n"),
        ("tests/it.rs", "#[test]\nfn even() {\n    assert_eq!(runs::half(4), Some(2));\n}\n"),
    ]);
    let cwd = e.root.clone();
    let run = |e: &mut Engine, args: &[&str]| e.answer("semadex/task", json!({"task": "coverage", "args": args, "cwd": cwd}));
    let a = run(&mut e, &["src/lib.rs"]);
    assert_eq!(a["result"]["data"]["files"], json!([{"file": "src/lib.rs", "lines": 6, "ran": 5, "never_ran": [[3, 3]]}]), "{a}");
    let text = e.text("tests/it.rs")
        + "#[test]\nfn odd() {\n    let p = std::process::Command::new(env!(\"CARGO_BIN_EXE_runs\"));\n    assert!({ p }.status().unwrap().success());\n    panic!();\n}\n";
    e.write("tests/it.rs", &text);
    let a = run(&mut e, &[]);
    assert_eq!(
        (&a["result"]["ok"], &a["result"]["data"]["ran"], &a["result"]["data"]["lines"]),
        (&json!(false), &json!(9), &json!(9)),
        "a program that a test starts counts too: {a}"
    );
    assert_eq!(run(&mut e, &["--", "odd"])["result"]["data"]["failed"], json!(["test odd ... FAILED"]));
}

#[test]
fn methods_are_pulled_up() {
    let shapes = "use crate::area::Area;\n\npub struct Square {\n    side: u32,\n}\npub struct Dot;\n\nimpl Square {\n    \
                  /// Twice as wide.\n    #[inline]\n    pub fn grow(&mut self, mut by: Area) -> u32 {\n        by.0 += 1;\n        \
                  self.side *= by.0;\n        self.side\n    }\n}\n\nimpl crate::shape::Shape for Square {\n    \
                  fn area(&self) -> Area {\n        Area(self.side * self.side)\n    }\n    fn twice(&self) -> Area {\n        \
                  Area(self.area().0 * 2)\n    }\n}\n";
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"up\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n"),
        (
            "src/lib.rs",
            "mod area;\nmod shape;\nmod shapes;\npub fn go(s: &mut shapes::Square) -> u32 {\n    s.grow(area::Area(1))\n}\npub fn dot() -> shapes::Dot {\n    shapes::Dot\n}\n",
        ),
        ("src/area.rs", "pub struct Area(pub u32);\n"),
        ("src/shape.rs", "pub trait Shape {\n    fn area(&self) -> crate::area::Area;\n    fn twice(&self) -> crate::area::Area;\n}\n"),
        ("src/shapes.rs", shapes),
    ]);
    let pull = |e: &mut Engine, name: &str, files: &[&str]| {
        let at = e.at("src/shapes.rs", name, 0);
        let all = e.actions("src/shapes.rs", at.clone(), at, &["refactor.move"]);
        let one = all.iter().find(|a| a["title"].as_str().unwrap().starts_with("Pull ")).unwrap_or_else(|| panic!("{all:?}")).clone();
        let a = e.answer("codeAction/resolve", one);
        let new: Vec<String> = files.iter().map(|f| e.edited(&a["result"]["edit"], f)).collect();
        files.iter().zip(new).for_each(|(f, t)| e.write(f, &t));
        a["error"]["message"].as_str().unwrap_or("").to_owned()
    };
    pull(&mut e, "twice(&self) -> Area {", &["src/shapes.rs", "src/shape.rs"]);
    assert_eq!(
        e.text("src/shape.rs"),
        "use crate::area::Area;\n\npub trait Shape {\n    fn area(&self) -> crate::area::Area;\n    fn twice(&self) -> crate::area::Area {\n        \
         Area(self.area().0 * 2)\n    }\n}\n"
    );
    pull(&mut e, "grow(&mut self", &["src/shapes.rs", "src/shape.rs", "src/lib.rs"]);
    assert!(
        e.text("src/shape.rs").ends_with("    }\n\n    /// Twice as wide.\n    fn grow(&mut self, by: Area) -> u32;\n}\n"),
        "{}",
        e.text("src/shape.rs")
    );
    let now = e.text("src/shapes.rs");
    assert!(
        now.contains("    #[inline]\n    fn grow(&mut self, mut by: Area) -> u32 {\n        by.0 += 1;") && !now.contains("impl Square {"),
        "{now}"
    );
    assert!(e.text("src/lib.rs").contains("use crate::shape::Shape;\n"), "it is called there: {}", e.text("src/lib.rs"));
    // Another implementor has no `side`.
    e.write("src/shapes.rs", &(now + "impl crate::shape::Shape for Dot {\n    fn area(&self) -> Area {\n        Area(0)\n    }\n    fn grow(&mut self, _: Area) -> u32 {\n        0\n    }\n}\nimpl Square {\n    pub fn wide(&self) -> bool {\n        self.side > 9\n    }\n}\n"));
    let why = pull(&mut e, "wide(&self)", &[]);
    assert!(why.contains("uses `side`, which not every implementor of `Shape` has"), "{why}");
}

#[test]
fn a_build_script_keeps_its_main() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"built\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n"),
        ("build.rs", "fn main() {\n    helper();\n}\nfn helper() {}\n"),
        ("src/lib.rs", ""),
    ]);
    let mut p = e.place("build.rs", "main", 1);
    p["newName"] = json!("go");
    let a = e.answer("textDocument/rename", p);
    assert!(a["error"]["message"].as_str().unwrap_or("").starts_with("Cannot rename `main`"), "{a}");
    let mut p = e.place("build.rs", "helper", 1);
    p["newName"] = json!("help");
    let r = e.ask("textDocument/rename", p);
    assert_eq!(e.edited(&r, "build.rs"), "fn main() {\n    help();\n}\nfn help() {}\n");
}

/// The kernel has to allow it: `sysctl kernel.perf_event_paranoid=2`.
#[test]
fn a_profile_names_what_takes_the_time() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"slow\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n"),
        (
            "src/lib.rs",
            "#[inline(never)]\npub fn heavy<T: Copy + Into<u64>>(n: T) -> u64 {\n    let mut x = 1u64;\n    for i in 0..n.into() * 100_000_000 {\n        \
             x = std::hint::black_box(x.wrapping_mul(31) ^ i);\n    }\n    x\n}\n#[inline(always)]\npub fn both() {\n    heavy(1u8);\n    heavy(1u32);\n}\n\
             #[test]\nfn long() {\n    both();\n}\n",
        ),
        ("src/main.rs", "fn main() {\n    std::thread::spawn(slow::both).join().unwrap();\n    while std::env::args().count() > 1 {}\n}\n"),
    ]);
    let cwd = e.root.clone();
    let mut run = |args: &[&str]| e.answer("semadex/task", json!({"task": "profile", "args": args, "cwd": cwd}))["result"].clone();
    let a = run(&["run"]);
    let d = &a["data"];
    assert_eq!((&d["functions"][0]["name"], &d["functions"][0]["file"]), (&json!("slow::heavy"), &json!("src/lib.rs")), "{a}");
    assert!(matches!(d["lines"][0]["line"].as_u64(), Some(4 | 5)), "the loop or what is in it: {a}");
    assert!(d["functions"][0]["own"].as_f64() > Some(90.0), "both kinds of it are one function: {a}");
    let of = |name: &str| d["project"].as_array().unwrap().iter().find(|f| f["name"] == name).and_then(|f| f["all"].as_f64());
    assert!(of("slow::both") > Some(90.0), "an inlined function is seen: {a}");
    let a = run(&["test", "long"]);
    assert_eq!((&a["ok"], &a["data"]["functions"][0]["name"]), (&json!(true), &json!("slow::heavy")), "{a}");
    let a = run(&["--seconds", "1", "run", "--", "forever"]);
    assert_eq!((&a["data"]["stopped"], &a["data"]["seconds"].as_f64().map(|s| s < 3.0)), (&json!(true), &Some(true)), "{a}");
}

#[test]
fn packages_and_modules_that_use_each_other_are_listed() {
    let package = |name: &str, more: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{more}");
    let mut e = Engine::on(&[
        ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"base\"]\nresolver = \"3\"\n"),
        ("app/Cargo.toml", &package("app", "[dependencies]\nbase = { path = \"../base\" }\n")),
        ("app/src/main.rs", "fn main() {\n    println!(\"{}\", base::order::total());\n}\n"),
        ("base/Cargo.toml", &package("base", "")),
        ("base/src/lib.rs", "pub mod order;\npub mod price;\npub mod tax;\n"),
        (
            "base/src/order.rs",
            "mod line;\npub fn total() -> u32 {\n    line::one() + crate::price::of(1)\n}\npub fn count() -> u32 {\n    1\n}\n",
        ),
        ("base/src/order/line.rs", "pub fn one() -> u32 {\n    super::count()\n}\n"),
        ("base/src/price.rs", "pub fn of(n: u32) -> u32 {\n    n * crate::order::count() + crate::tax::RATE\n}\n"),
        ("base/src/tax.rs", "pub const RATE: u32 = 2;\n#[test]\nfn rate() {\n    assert!(crate::price::of(1) > RATE);\n}\n"),
    ]);
    let cwd = e.root.clone();
    let mut run =
        |args: &[&str]| e.answer("semadex/task", json!({"task": "dependencies", "args": args, "cwd": cwd}))["result"]["data"].take();
    let a = run(&[]);
    assert_eq!(
        a["packages"],
        json!([{"from": "app", "to": "base", "uses": 1, "file": "app/src/main.rs", "line": 2, "only_tests": false}]),
        "{a}"
    );
    // Neither a module with one inside of it, nor what only a test does.
    let circle =
        json!([{"in": "base", "members": ["base::order", "base::price"], "places": ["base/src/order.rs:3", "base/src/price.rs:2"]}]);
    assert_eq!(a["circles"], circle, "{a}");
    let a = run(&["base/src/tax.rs"]);
    assert_eq!((&a["uses"][0]["to"], &a["uses"][0]["only_tests"]), (&json!("base::price"), &json!(true)), "{a}");
    assert_eq!((&a["used_by"][0]["to"], &a["circles"]), (&json!("base::price"), &json!([])), "{a}");
}

#[test]
fn a_test_is_written_for_a_function() {
    let code = "use std::rc::Rc;\npub struct Odd;\npub fn odd(all: &[u8], of: impl AsRef<str>) -> Rc<Odd> {\n    let _ = (all, of.as_ref());\n    Rc::new(Odd)\n}\n\
                pub fn sum(a: u32, b: &u32) -> u32 {\n    a + b\n}\n#[cfg(test)]\nmod tests {\n    use super::odd;\n    #[test]\n    fn one() {\n        odd(&[], \"\");\n    }\n}\n";
    let mut e = Engine::on(&[("Cargo.toml", "[package]\nname = \"kit\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"), ("src/lib.rs", code)]);
    let mut written = |name: &str| {
        let at = e.at("src/lib.rs", &format!("{name}("), 0);
        let a = e.actions("src/lib.rs", at.clone(), at, &["refactor.rewrite.test"]);
        let done = e.ask("codeAction/resolve", a[0].clone());
        e.edited(&done["edit"], "src/lib.rs")
    };
    let end = |test: &str| code.strip_suffix("}\n").unwrap().to_owned() + test + "}\n";
    assert_eq!(
        written("sum"),
        end("\n    #[test]\n    fn test_sum() {\n        use super::*;\n\n        let a = 0;\n        let b = 0;\n        \
             assert_eq!(sum(a, &b), todo!(\"what `sum` gives here\"));\n    }\n")
    );
    // What can't be compared is only looked at.
    assert_eq!(
        written("odd"),
        end("\n    #[test]\n    fn test_odd() {\n        use super::*;\n\n        let all = &[];\n        let of = \"\";\n        \
             let _result = odd(all, of);\n        todo!(\"check what `odd` gives\");\n    }\n")
    );
}

#[test]
fn unused_code_and_affected_tests_are_found() {
    let mut e = Engine::on(&[
        (
            "Cargo.toml",
            "[package]\nname = \"used\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n[features]\nextra = []\n[dependencies]\nidle-one = { path = \"idle\" }\nbusy = { path = \"busy\", package = \"busy-one\" }\n",
        ),
        ("idle/Cargo.toml", "[package]\nname = \"idle-one\"\nversion = \"0.1.0\"\npublish = false\n"),
        ("idle/src/lib.rs", ""),
        ("busy/Cargo.toml", "[package]\nname = \"busy-one\"\nversion = \"0.1.0\"\npublish = false\n"),
        ("busy/src/lib.rs", ""),
        (
            "src/lib.rs",
            "mod shape;\n#[cfg(test)]\nmod helpers;\npub use shape::{Shape, Square as Tile};\n\npub fn total(all: &[&dyn Shape]) -> u32 {\n    \
             all.iter().map(|s| s.area()).sum()\n}\npub fn forgotten() {\n    inner();\n}\nfn inner() {}\npub fn for_tests() -> u32 {\n    1\n}\n\
             #[cfg(feature = \"extra\")]\npub fn elsewhere() {}\n#[test]\nfn one() {\n    assert_eq!(for_tests(), helpers::one());\n}\n",
        ),
        ("src/helpers.rs", "pub fn one() -> u32 {\n    1\n}\n"),
        (
            "src/shape.rs",
            "pub trait Shape {\n    fn area(&self) -> u32;\n    fn name(&self) -> String {\n        String::new()\n    }\n}\npub struct Square(pub u32);\n\
             impl Shape for Square {\n    fn area(&self) -> u32 {\n        self.0 * self.0\n    }\n}\n",
        ),
        ("src/main.rs", "fn main() {\n    use busy as _;\n    println!(\"{}\", used::total(&[&used::Tile(2)]));\n}\n"),
        (
            "tests/starts.rs",
            "#[test]\nfn starts() {\n    assert!(std::process::Command::new(env!(\"CARGO_BIN_EXE_used\")).status().unwrap().success());\n}\n",
        ),
        ("tests/other.rs", "#[test]\nfn other() {}\n"),
    ]);
    let cwd = e.root.clone();
    let run = |e: &mut Engine, task: &str, args: &[&str]| {
        e.answer("semadex/task", json!({"task": task, "args": args, "cwd": cwd}))["result"]["data"].take()
    };
    let names = |v: &Value| v.as_array().into_iter().flatten().map(|x| x["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    let a = run(&mut e, "unused", &[]);
    assert_eq!(
        (names(&a["unused"]), names(&a["only_tests"])),
        (vec!["forgotten".into(), "inner".into(), "Shape::name".into()], vec!["for_tests".into()]),
        "{a}"
    );
    assert_eq!(a["dependencies"], json!([{"file": "Cargo.toml", "line": 9, "name": "idle-one", "for_features": false}]), "{a}");
    assert_eq!(a["not_built"], 1, "nothing is said about a feature that is off: {a}");
    let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap().status.success());
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["-c", "user.name=t", "-c", "user.email=t@localhost", "-c", "commit.gpgsign=false", "commit", "-qm", "a"]);
    let changed = e.text("src/shape.rs").replace("self.0 * self.0", "self.0 + self.0");
    e.write("src/shape.rs", &changed);
    let a = run(&mut e, "affected-tests", &[]);
    assert_eq!(a["changed"], json!(["Square::area"]));
    assert_eq!(a["groups"][0]["command"], "cargo test -p used --test starts", "through a trait and a program that the test starts: {a}");
    assert_eq!((&a["count"], &a["tests"]), (&json!(1), &json!(3)), "{a}");
    assert_eq!(a["groups"][0]["arguments"].as_array().unwrap()[5], "--", "only the tests that can notice it: {a}");
    let ran = e.answer("semadex/task", json!({"task": "affected-tests", "args": ["--run"], "cwd": cwd}))["result"].take();
    assert_eq!((&ran["ok"], &ran["data"]["passed"]), (&json!(true), &json!(1)), "{ran}");
}

#[test]
fn a_module_moves_with_its_file() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"tree\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        (
            "src/lib.rs",
            "pub mod base;\nmod user;\nmod shop {\n    pub mod cart;\n    use std::fmt::Debug;\n    #[derive(Debug)]\n    struct Price(u32);\n    fn show(x: impl Debug) -> String {\n        format!(\"{x:?}\")\n    }\n}\n\
             pub use user::total;\n",
        ),
        ("src/base.rs", "pub mod inner;\n"),
        ("src/base/inner.rs", "pub struct Inner;\n"),
        (
            "src/shop/cart.rs",
            "use super::*;\nmod line;\n/// What is bought.\npub struct Cart {\n    line: line::Line,\n}\nimpl Cart {\n    pub(super) fn text(&self) -> String {\n        \
             show(self.line.0.0) + include_str!(\"../note.txt\")\n    }\n    pub fn new() -> Cart {\n        Cart { line: line::Line(Price(1)) }\n    }\n    \
             pub fn sum(&self) -> usize {\n        self.text().len()\n    }\n}\nimpl Debug for Cart {\n    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {\n        f.write_str(\"\")\n    }\n}\n",
        ),
        ("src/shop/cart/line.rs", "pub struct Line(pub super::super::Price);\n"),
        ("src/note.txt", "note"),
        (
            "src/user.rs",
            "use crate::{base::inner::Inner, shop::cart::{self, Cart}};\npub fn total(_: Inner) -> usize {\n    cart::Cart::new().sum() + Cart::new().sum()\n}\n",
        ),
    ]);
    let ask = |e: &Engine, a: &str, b: &str| json!({"files": [{"oldUri": e.uri(a), "newUri": e.uri(b)}]});
    let p = ask(&e, "src/shop/cart.rs", "src/base/inner/basket.rs");
    let r = e.ask("workspace/willRenameFiles", p);
    let all = r["documentChanges"].as_array().unwrap().clone();
    let along = all.last().unwrap();
    assert_eq!(
        (&along["kind"], &along["newUri"]),
        (&json!("rename"), &json!(e.uri("src/base/inner/basket"))),
        "its own modules go along: {r}"
    );
    for f in ["src/lib.rs", "src/user.rs", "src/base/inner.rs", "src/shop/cart.rs", "src/shop/cart/line.rs"] {
        let text = e.edited(&r, f);
        std::fs::write(e.root.join(f), text).unwrap();
    }
    std::fs::create_dir_all(e.root.join("src/base/inner")).unwrap();
    for (a, b) in [("src/shop/cart.rs", "src/base/inner/basket.rs"), ("src/shop/cart", "src/base/inner/basket")] {
        std::fs::rename(e.root.join(a), e.root.join(b)).unwrap();
    }
    let out = std::process::Command::new("cargo").args(["check", "--offline", "-q"]).current_dir(&e.root).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let user = e.text("src/user.rs");
    assert!(user.contains("basket::Cart::new()") && !user.contains("shop"), "{user}");
    let p = ask(&e, "src/base.rs", "src/base/base.rs");
    assert!(e.answer("workspace/willRenameFiles", p)["error"]["message"].as_str().unwrap().contains("into itself"));

    // Where no module is yet, the ones on the way are made.
    let r = e.ask("workspace/willRenameFiles", ask(&e, "src/user.rs", "src/people/all/user.rs"));
    let made: Vec<&Value> = r["documentChanges"].as_array().unwrap().iter().filter(|c| c["kind"] == "create").map(|c| &c["uri"]).collect();
    assert_eq!(made, [&json!(e.uri("src/people.rs")), &json!(e.uri("src/people/all.rs"))], "{r}");
    std::fs::create_dir_all(e.root.join("src/people/all")).unwrap();
    for f in ["src/people.rs", "src/people/all.rs"] {
        std::fs::write(e.root.join(f), "").unwrap();
    }
    for f in ["src/lib.rs", "src/people.rs", "src/people/all.rs"] {
        let text = e.edited(&r, f);
        std::fs::write(e.root.join(f), text).unwrap();
    }
    std::fs::rename(e.root.join("src/user.rs"), e.root.join("src/people/all/user.rs")).unwrap();
    let out = std::process::Command::new("cargo").args(["check", "--offline", "-q"]).current_dir(&e.root).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stderr), e.text("src/lib.rs"));
}

#[test]
fn what_a_change_breaks_for_users_is_told() {
    let manifest =
        |features: &str| format!("[package]\nname = \"offer\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\n{features}\n");
    let mut e = Engine::on(&[
        ("Cargo.toml", &manifest("a = []\nb = []")),
        (".gitignore", "target\n"),
        (
            "src/lib.rs",
            "mod inner;\npub use inner::{Kept, Open, Shut};\n\
             pub fn same<T: Clone>(a: &T) -> Vec<T> { vec![a.clone()] }\n\
             pub fn less(a: u8, b: u8) -> u8 { a + b }\n\
             pub fn text(a: &str) -> usize { a.len() }\n\
             pub fn gone() {}\n\
             pub const fn fixed() -> u8 { 1 }\n\
             pub fn bound<T>(_: T) {}\n\
             pub trait Shape { fn area(&self) -> u8; fn name(&self) -> String { String::new() } }\n\
             macro_rules! make { ($n:ident) => { pub struct $n; impl $n { pub fn hello(&self) {} } } }\nmake!(Made);\n\
             #[macro_export]\nmacro_rules! list { () => {} }\n",
        ),
        (
            "src/inner.rs",
            "#[derive(Debug, Clone, PartialEq)]\npub struct Kept { pub a: u8, pub b: u8 }\nimpl Kept { pub fn new() -> Self { Kept { a: 1, b: 2 } } pub fn turn(&mut self) {} }\n\
             pub enum Open { One, Two }\n#[non_exhaustive]\npub enum Shut { One }\n",
        ),
    ]);
    let git = |args: &[&str]| {
        let mut c = std::process::Command::new("git");
        c.args(["-c", "user.name=a", "-c", "user.email=a@b", "-c", "commit.gpgsign=false"]).args(args).current_dir(&e.root);
        assert!(c.output().unwrap().status.success(), "{args:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "first"]);
    git(&["-c", "tag.gpgsign=false", "tag", "v0.1.0"]);
    let write = |f: &str, t: &str| std::fs::write(e.root.join(f), t).unwrap();
    write("Cargo.toml", &manifest("a = []\nc = []"));
    write(
        "src/lib.rs",
        "mod other;\npub use other::{Kept, Open, Shut};\n\
         pub fn same<U>(b: &U) -> std::vec::Vec<U> where U: std::clone::Clone { vec![b.clone()] }\n\
         pub fn less(a: u8) -> u8 { a }\n\
         pub fn text(a: impl AsRef<str>) -> usize { a.as_ref().len() }\n\
         pub fn fixed() -> u8 { 1 }\n\
         pub fn bound<T: Send>(_: T) {}\n\
         pub trait Shape { fn area(&self) -> u8; fn name(&self) -> String; fn edges(&self) -> u8; }\n\
         macro_rules! make { ($n:ident) => { pub struct $n; impl $n { pub fn hello(&self, _: u8) {} } } }\nmake!(Made);\n",
    );
    write(
        "src/other.rs",
        "#[derive(Debug, PartialEq)]\npub struct Kept { pub a: u16, pub b: u8, pub c: u8 }\nimpl Kept { pub fn new() -> Kept { Kept { a: 1, b: 2, c: 3 } } #[deprecated] pub fn turn(&self) {} }\n\
         pub enum Open { One, Two, Three }\n#[non_exhaustive]\npub enum Shut { One, Two }\n",
    );
    let r = e.ask("semadex/task", json!({"task": "api-diff", "cwd": e.root, "args": ["--all"]}));
    let of = |k: &str| -> Vec<String> {
        r["data"][k]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| format!("{} {}", c["name"].as_str().unwrap(), c["what"].as_str().unwrap()).trim().to_owned())
            .collect()
    };
    let mut callers = of("breaks_callers");
    callers.sort();
    assert_eq!(
        callers,
        [
            "offer/b the feature is gone",
            "offer::Kept new: `c`, which code that writes or takes apart all of it lacks",
            "offer::Kept no longer has `Clone`",
            "offer::Kept.a is `u16`, was `u8`",
            "offer::Made::hello takes `(_: u8)`, was `()`",
            "offer::Open::Three new variant, which a `match` without `_` has to handle",
            "offer::bound needs `T: Send` now",
            "offer::fixed is no longer `const`",
            "offer::gone the function is gone",
            "offer::less takes `(a: u8)`, was `(a: u8, b: u8)`",
            "offer::list! the macro is gone",
        ],
        "{r}"
    );
    assert_eq!(
        of("breaks_implementors"),
        ["offer::Shape::name has no default any more", "offer::Shape::edges the method has to be defined"]
    );
    assert_eq!(
        of("maybe"),
        ["offer::text `a` takes `impl AsRef<str>`, was `&str`", "offer::Kept::turn takes `&self` now, was `&mut self`"]
    );
    assert_eq!(of("deprecated"), ["offer::Kept::turn"]);
    assert_eq!(of("added"), ["offer/c feature", "offer::Shut::Two variant"]);
    assert!(r["text"].as_str().unwrap().starts_with("v0.1.0 → the files here\n"), "{r}");
    let r = e.answer("semadex/task", json!({"task": "api-diff", "cwd": e.root, "args": ["nothing"]}));
    assert!(r["error"]["message"].as_str().unwrap().contains("is no commit"), "{r}");
}

#[test]
fn a_manifest_is_checked_and_its_features_renamed() {
    let good = "[package]\nname = \"kit\"\nversion = \"0.1.0\"\nedition = \"2024\"\nreadme = \"NONE.md\"\nlicence = \"MIT\"\n\n[dependencies]\npart = { path = \"part\", features = [\"fast\"] }\nonly = { path = \"only\" }\n\n[features]\nquick = [\"part/fast\"]\nidle = []\n\n[workspace]\n";
    let mut e = Engine::on(&[
        ("Cargo.toml", good),
        ("src/lib.rs", "#[cfg(feature = \"quick\")]\npub fn quick() {}\npub fn one() -> u32 {\n    part::one()\n}\n"),
        ("tests/it.rs", "#[test]\nfn it() {\n    only::one();\n}\n"),
        (
            "part/Cargo.toml",
            "[package]\nname = \"part\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\n# Without care.\nfast = []\n",
        ),
        ("part/src/lib.rs", "pub fn one() -> u32 {\n    if cfg!(feature = \"fast\") { 1 } else { 2 }\n}\n"),
        ("only/Cargo.toml", "[package]\nname = \"only\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        ("only/src/lib.rs", "pub fn one() {}\n"),
    ]);
    let of = |e: &mut Engine, f: &str| -> Vec<(String, String)> {
        let p = json!({"textDocument": {"uri": e.uri(f)}});
        let r = e.ask("textDocument/diagnostic", p);
        let text = e.text(f);
        let line = |d: &Value| text.lines().nth(d["range"]["start"]["line"].as_u64().unwrap() as usize).unwrap_or("").to_owned();
        r["items"].as_array().unwrap().iter().map(|d| (line(d), d["message"].as_str().unwrap().to_owned())).collect()
    };
    let has = |all: &[(String, String)], line: &str, message: &str| {
        assert!(all.iter().any(|(l, m)| l.starts_with(line) && m.replace('\\', "/").contains(message)), "{line}: {message}\n{all:#?}");
    };
    let all = of(&mut e, "Cargo.toml");
    has(&all, "readme", "there is no file `NONE.md`");
    has(&all, "licence", "did you mean `license`?");
    has(&all, "only", "dev-dependencies");
    has(&all, "idle", "turns nothing on");
    assert!(!all.iter().any(|(l, _)| l.starts_with("quick") || l.starts_with("part")), "{all:#?}");

    let at = e.place("Cargo.toml", "only =", 1);
    let p = json!({"textDocument": at["textDocument"], "range": {"start": at["position"], "end": at["position"]}, "context": {"diagnostics": []}});
    let fixes = e.ask("textDocument/codeAction", p);
    let to_tests = titled(fixes.as_array().unwrap(), "Move `only`");
    assert!(e.edited(&to_tests["edit"], "Cargo.toml").ends_with("[dev-dependencies]\nonly = { path = \"only\" }\n"));

    // From the code, and into the manifest of another package.
    let mut p = e.place("part/src/lib.rs", "fast", 1);
    let told = e.ask("textDocument/hover", p.clone());
    assert!(told["contents"]["value"].as_str().unwrap().contains("Without care."), "{told}");
    p["newName"] = json!("careless");
    let r = e.ask("textDocument/rename", p);
    let main = e.edited(&r, "Cargo.toml");
    assert!(main.contains("features = [\"careless\"]") && main.contains("quick = [\"part/careless\"]"), "{main}");
    assert!(e.edited(&r, "part/Cargo.toml").contains("\ncareless = []"));
    assert!(e.edited(&r, "part/src/lib.rs").contains("cfg!(feature = \"careless\")"));

    // What stops Cargo has a place, and no file looks clean.
    for (from, to, line, message) in [
        ("version = \"0.1.0\"", "version = 1", "version", "invalid type"),
        ("\"part\", ", "\"parts\", ", "part =", "parts/Cargo.toml"),
        ("\"part/fast\"", "\"nothing\"", "quick", "`nothing`"),
        ("idle = []", "idle = = []", "idle", "="),
    ] {
        e.write("Cargo.toml", &good.replace(from, to));
        has(&of(&mut e, "Cargo.toml"), line, message);
        has(&of(&mut e, "src/lib.rs"), "", "not checked: Cargo stops before it compiles it. Cargo.toml:");
    }
    e.write("Cargo.toml", good);
    assert!(of(&mut e, "src/lib.rs").is_empty());
}

#[test]
fn every_build_of_a_project_is_covered() {
    let manifest = "[package]\nname = \"port\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\nwin = []\n";
    let mut e = Engine::on(&[
        ("Cargo.toml", manifest),
        (
            "src/lib.rs",
            "#[cfg(feature = \"win\")]\n#[path = \"win.rs\"]\nmod sys;\n#[cfg(not(feature = \"win\"))]\n#[path = \"nix.rs\"]\nmod sys;\nuse std::fmt::Debug;\npub struct Handle {\n    pub raw: u32,\n}\nimpl Handle {\n    pub fn close(&self) -> u32 {\n        self.raw\n    }\n}\npub fn open() -> u32 {\n    sys::start(&Handle { raw: 1 })\n}\n#[cfg(feature = \"win\")]\npub fn more(h: &Handle) -> impl Debug {\n    h.close()\n}\n",
        ),
        ("src/nix.rs", "use crate::Handle;\npub fn start(h: &Handle) -> u32 {\n    h.close()\n}\n"),
        ("src/win.rs", "use crate::Handle;\n// close it\npub fn start(h: &Handle) -> u32 {\n    h.close() + 1\n}\n"),
    ]);
    // One build: what it leaves out is told.
    let mut close = e.place("src/lib.rs", "close(", 0);
    close["context"] = json!({"includeDeclaration": false});
    let id = e.next;
    e.next += 1;
    e.send(json!({"id": id, "method": "textDocument/references", "params": close}));
    let mut note = String::new();
    loop {
        let m = e.read();
        if m["method"] == json!("semadex/note") {
            note = m["params"]["message"].as_str().unwrap().to_owned();
        } else if m["id"] == json!(id) {
            assert_eq!(e.lines(&m["result"]), ["src/nix.rs:3"]);
            break;
        }
    }
    assert!(note.contains("not covered: src/lib.rs:21, src/win.rs:4. To"), "{note}");
    let all = e.problems("src/lib.rs");
    assert!(all.iter().any(|p| p.contains("unused import")), "{all:?}");

    // Two builds.
    e.write("Cargo.toml", &format!("{manifest}\n[package.metadata.semadex]\nbuilds = [{{ features = \"all\" }}]\n"));
    let found = e.ask("textDocument/references", close);
    assert_eq!(e.lines(&found), ["src/lib.rs:21", "src/nix.rs:3", "src/win.rs:4"]);
    let place = e.place("src/win.rs", "close() +", 0);
    let to = e.ask("textDocument/definition", place);
    assert_eq!(e.lines(&to), ["src/lib.rs:12"]);
    // The twin of a function is renamed with it, because the same call means both.
    let mut start = e.place("src/nix.rs", "start(", 0);
    start["newName"] = json!("begin");
    let edit = e.ask("textDocument/rename", start);
    for (f, new) in [("src/nix.rs", "fn begin("), ("src/win.rs", "fn begin("), ("src/lib.rs", "sys::begin(")] {
        assert!(e.edited(&edit, f).contains(new), "{f}: {edit}");
    }
    let win = e.text("src/win.rs").replace("+ 1", "+ h.gone");
    e.write("src/win.rs", &win);
    let all = e.problems("src/win.rs");
    assert!(
        all.len() == 1 && all[0].starts_with("4 1 no field `gone`") && all[0].contains("in the build with `--all-features`"),
        "{all:?}"
    );
    // What only one build needs is no unused import.
    e.write("src/win.rs", &win.replace("+ h.gone", "+ 1"));
    let all = e.problems("src/lib.rs");
    assert!(all.len() == 1 && all[0].contains("another build of the project does use it"), "{all:?}");
}

#[test]
fn some_questions_do_not_wait_for_the_index() {
    let mut e = Engine::loading(&[
        ("Cargo.toml", "[package]\nname = \"early\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        ("src/lib.rs", "pub mod shape;\npub fn area() -> u32 {\n    shape::Square::new().0\n}\n"),
        ("src/shape.rs", "pub struct Square(pub u32);\nimpl Square {\n    pub fn new() -> Square {\n        Square(1)\n    }\n}\n"),
    ]);
    // Whether the index is there by now or not, the answers are the same.
    for _ in 0..2 {
        let found = e.ask("workspace/symbol", json!({"query": "new"}));
        let own = found.as_array().unwrap().iter().find(|s| s["containerPath"] == json!("early::shape::Square"));
        let own = own.unwrap_or_else(|| panic!("{found}"));
        assert_eq!((&own["name"], &own["kind"], &own["location"]["range"]["start"]["line"]), (&json!("new"), &json!(12), &json!(2)));
        let place = e.place("src/shape.rs", "new(", 0);
        let mut ask = place.clone();
        ask["context"] = json!({"includeDeclaration": false});
        // This one waits.
        let uses = e.ask("textDocument/references", ask);
        assert_eq!(e.lines(&uses), ["src/lib.rs:3"]);
    }
}

#[test]
fn files_without_cargo_are_checked_and_changed_where_they_are() {
    let main = "mod util;\n\nfn main() {\n    println!(\"{}\", util::two());\n}\n";
    let mut e = Engine::on(&[
        ("main.rs", main),
        ("util.rs", "pub fn two() -> u32 {\n    2\n}\n"),
        (
            "tool.rs",
            "#!/usr/bin/env cargo\n---\n[package]\nedition = \"2021\"\n---\nfn help() -> u8 {\n    1\n}\nfn main() {\n    help();\n}\n",
        ),
    ]);
    assert!(e.problems("main.rs").is_empty());
    assert!(e.problems("tool.rs").is_empty());
    let mut p = e.place("util.rs", "two", 0);
    p["context"] = json!({"includeDeclaration": false});
    let r = e.ask("textDocument/references", p);
    assert_eq!(e.lines(&r), ["main.rs:4"]);
    let mut p = e.place("tool.rs", "help", 0);
    p["newName"] = json!("aid");
    let r = e.ask("textDocument/rename", p);
    let new = e.edited(&r, "tool.rs");
    assert!(new.contains("---\nfn aid()") && new.contains("    aid();"), "{new}");

    // A new module, and a mistake in it.
    e.write("util/more.rs", "pub fn three() -> u32 {\n    \"3\"\n}\n");
    e.write("util.rs", "mod more;\npub fn two() -> u32 {\n    more::three()\n}\n");
    let p = e.problems("util/more.rs");
    assert!(p.len() == 1 && p[0].starts_with("2 1 mismatched types"), "{p:?}");
}

#[test]
fn crates_of_another_build_tool_are_known_from_their_description() {
    let krate = |name: &str, file: &str, more: &str| {
        format!(
            "{{\"display_name\": \"{name}\", \"root_module\": \"{file}\", \"edition\": \"2021\", \"is_workspace_member\": true, {more}}}"
        )
    };
    let crates = [
        krate("shape", "lib/shape/lib.rs", r#""deps": [], "cfg": ["test", "feature=\"round\"", "special"], "env": {"SHAPE": "circle"}"#),
        krate("seven", "mac/lib.rs", r#""deps": [], "is_proc_macro": true"#),
        krate("app", "app/src/main.rs", r#""deps": [{"crate": 0, "name": "form"}, {"crate": 1, "name": "seven"}]"#),
    ];
    let mut e = Engine::on(&[
        ("MODULE.bazel", ""),
        ("rust-project.json", &format!("{{\"crates\": [{}]}}", crates.join(","))),
        ("lib/shape/lib.rs", "#[cfg(all(feature = \"round\", special))]\npub fn round() -> &'static str {\n    env!(\"SHAPE\")\n}\n"),
        (
            "mac/lib.rs",
            "use proc_macro::TokenStream;\n#[proc_macro]\npub fn seven(_: TokenStream) -> TokenStream {\n    \"7\".parse().unwrap()\n}\n",
        ),
        ("app/src/main.rs", "fn main() {\n    let n: u8 = seven::seven!();\n    println!(\"{} {n}\", form::round());\n}\n"),
    ]);
    for f in ["lib/shape/lib.rs", "mac/lib.rs", "app/src/main.rs"] {
        assert_eq!(e.problems(f), Vec::<String>::new());
    }
    let mut p = e.place("lib/shape/lib.rs", "round()", 0);
    p["context"] = json!({"includeDeclaration": false});
    let r = e.ask("textDocument/references", p);
    assert_eq!(e.lines(&r), ["app/src/main.rs:3"]);
}

/// Each extraction leaves code that compiles, though rust-analyzer's own result would not.
#[test]
fn an_extracted_function_gets_what_it_needs() {
    let code = r#"use std::collections::HashMap;
use std::fmt::Write;
use std::hash::Hash;

macro_rules! write {
    ($($t:tt)*) => { std::write!($($t)*).unwrap() }
}

pub fn told(out: &mut String, name: String) -> usize {
    write!(out, "{name}");
    name.len()
}

pub struct Seen<I, K> {
    pub items: I,
    pub known: HashMap<K, ()>,
}

impl<I: Iterator<Item = K>, K: Eq + Hash> Seen<I, K> {
    pub fn all(self) -> usize {
        let (mut known, items) = (self.known, self.items);
        known.extend(items.map(|k| (k, ())));
        known.len()
    }
}

pub fn parts(all: &str) -> Vec<&str> {
    let mut it = all.split(':');
    let (a, b) = (it.next(), it.next());
    it.chain(a).chain(b).collect()
}

pub fn long(all: Vec<String>) -> bool {
    use std::cmp::Ordering::*;
    fn limit() -> usize {
        10
    }
    let is = match all.len().cmp(&limit()) {
        Less | Equal => false,
        Greater => true,
    };
    is && !all.is_empty()
}

pub mod boxed {
    use std::error::Error as Failed;
    pub fn fails(all: &str) -> usize {
        let e = Box::<dyn Failed + Send + Sync>::from(all);
        e.to_string().len()
    }
}
"#;
    let mut e = Engine::on(&[("Cargo.toml", "[package]\nname = \"cut\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"), ("src/lib.rs", code)]);
    assert!(e.problems("src/lib.rs").is_empty());
    let mut cut = |piece: &str| {
        let (from, to) = (e.at("src/lib.rs", piece, 0), e.at("src/lib.rs", piece, piece.len()));
        let a = e.actions("src/lib.rs", from, to, &[]);
        let mut a = titled(&a, "Extract into function").clone();
        a["data"]["newName"] = json!("made");
        let r = e.answer("codeAction/resolve", a);
        assert!(r["error"].is_null(), "{piece}: {}", r["error"]["message"]);
        e.edited(&r["result"]["edit"], "src/lib.rs")
    };
    let new = cut("write!(out, \"{name}\");");
    assert!(new.contains("    made(out, &name);") && new.contains("fn made(out: &mut String, name: &"), "{new}");
    let new = cut("known.extend(items.map(|k| (k, ())));");
    assert!(new.contains("fn made<") && new.contains("I: Iterator<Item = K>"), "{new}");
    let new = cut("let (a, b) = (it.next(), it.next());");
    assert!(new.contains("-> (Option<&'b str>, Option<&'b str>)") && !new.contains("'a"), "{new}");
    let new = cut("let is = match all.len().cmp(&limit()) {\n        Less | Equal => false,\n        Greater => true,\n    };");
    let boxed = cut("let e = Box::<dyn Failed + Send + Sync>::from(all);");
    assert!(boxed.contains("-> Box<dyn Failed + Send + Sync>") || boxed.contains("-> Box<dyn std::error::Error + Send + Sync>"), "{boxed}");
    // It stands beside `limit`.
    assert!(new.find("fn made(").unwrap() < new.find("fn limit(").unwrap() && new.contains("let is = made("), "{new}");
}

#[test]
fn a_derive_that_names_variables_after_fields_hides_none() {
    let derive = r#"use proc_macro::{TokenStream, TokenTree};
#[proc_macro_derive(Parse)]
pub fn parse(item: TokenStream) -> TokenStream {
    let mut all = item.into_iter();
    let name = all.by_ref().find(|t| t.to_string() == "Opts").unwrap();
    let Some(TokenTree::Group(g)) = all.last() else { panic!() };
    let field = g.stream().into_iter().find(|t| t.to_string() == "count").unwrap();
    // The field's own span, as clap has it.
    let one = |t: &TokenTree| TokenStream::from(t.clone());
    let text = |t: &str| t.parse::<TokenStream>().unwrap();
    let body = [text("let"), one(&field), text("= 1; Self"), group([one(&field)].into_iter().collect())].into_iter().collect();
    [text("impl"), one(&name), group([text("pub fn parse() -> Self"), group(body)].into_iter().collect())].into_iter().collect()
}
fn group(t: TokenStream) -> TokenStream {
    TokenTree::from(proc_macro::Group::new(proc_macro::Delimiter::Brace, t)).into()
}
"#;
    let mut e = Engine::on(&[
        (
            "Cargo.toml",
            "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nderive = { path = \"derive\" }\n",
        ),
        ("derive/Cargo.toml", "[package]\nname = \"derive\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n"),
        ("derive/src/lib.rs", derive),
        (
            "src/main.rs",
            "#[derive(derive::Parse)]\nstruct Opts {\n    count: u32,\n}\nfn main() {\n    let o = Opts::parse();\n    println!(\"{}\", o.count);\n}\n",
        ),
    ]);
    assert_eq!(e.problems("src/main.rs"), Vec::<String>::new());
    let mut p = e.place("src/main.rs", "count: u32", 0);
    p["context"] = json!({"includeDeclaration": false});
    let r = e.ask("textDocument/references", p);
    assert_eq!(e.lines(&r), ["src/main.rs:7"]);
    let mut p = e.place("src/main.rs", "count: u32", 0);
    p["newName"] = json!("times");
    let r = e.ask("textDocument/rename", p);
    let new = e.edited(&r, "src/main.rs");
    assert!(new.contains("    times: u32") && new.contains("o.times"), "{new}");
}

#[test]
fn calls_through_a_trait_and_by_operators_are_listed() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"calls\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        (
            "src/lib.rs",
            "pub trait Run {\n    const ID: u8;\n    fn run(&self) -> u8;\n}\npub struct A(u8);\nimpl Run for A {\n    const ID: u8 = 1;\n    \
             fn run(&self) -> u8 { self.0 }\n}\npub struct B;\nimpl Run for B {\n    const ID: u8 = 2;\n    fn run(&self) -> u8 { 2 }\n}\n\
             pub fn through<T: Run>(t: T) -> u8 { t.run() + T::ID }\npub fn direct(a: &A) -> u8 { a.run() }\npub fn other(b: &B) -> u8 { b.run() }\n\
             impl std::ops::Add for A {\n    type Output = A;\n    fn add(self, o: A) -> A { A(self.0 + o.0) }\n}\n\
             impl PartialEq for A {\n    fn eq(&self, o: &A) -> bool { self.0 == o.0 }\n}\n\
             pub fn sum(a: A, b: A, c: &A) -> bool { &(a + b) != c }\n",
        ),
    ]);
    let refs = |e: &mut Engine, mark: &str, skip: usize| {
        let mut p = e.place("src/lib.rs", mark, skip);
        p["context"] = json!({"includeDeclaration": false});
        let found = e.ask("textDocument/references", p);
        e.lines(&found)
    };
    let a = refs(&mut e, "run(&self) -> u8 { self.0", 0);
    assert_eq!(a, ["src/lib.rs:15", "src/lib.rs:16"], "not the call that can only mean the other type");
    let a = refs(&mut e, "ID: u8 = 1", 0);
    assert_eq!(a, ["src/lib.rs:15"]);
    for mark in ["add(self", "eq(&self"] {
        let a = refs(&mut e, mark, 0);
        assert_eq!(a, ["src/lib.rs:25"], "{mark}");
    }
    let mut callers = |mark: &str| {
        let p = e.place("src/lib.rs", mark, 0);
        let item = e.ask("textDocument/prepareCallHierarchy", p)[0].take();
        let found = e.ask("callHierarchy/incomingCalls", json!({"item": item}));
        let mut names: Vec<String> = found.as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap().to_owned()).collect();
        names.sort();
        names
    };
    assert_eq!(callers("run(&self) -> u8 { self.0"), ["direct", "through"]);
    assert_eq!(callers("add(self"), ["sum"]);
    let p = e.place("src/lib.rs", "a + b", 2);
    let d = e.ask("textDocument/definition", p);
    assert_eq!(e.lines(&d), ["src/lib.rs:20"]);
}

#[test]
fn unreachable_code_and_tests_that_a_macro_writes_are_known() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"hidden\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        (
            "src/lib.rs",
            "mod inner {\n    pub struct Given;\n    impl Given {\n        pub fn api(&self) {}\n        fn own(&self) {}\n    }\n    pub struct Never;\n    \
             impl Never {\n        pub fn none(&self) {}\n    }\n    pub struct Passed;\n    pub trait Fold<P> {\n        fn fold(self, p: P);\n    }\n    \
             trait Part {\n        fn part(&self);\n    }\n    impl Part for char {\n        fn part(&self) {}\n    }\n    \
             impl<P: Part> Fold<P> for &str {\n        fn fold(self, p: P) {\n            p.part()\n        }\n    }\n}\nmod all;\n\
             pub use all::*;\npub use inner::Passed;\nconst LIMIT: u8 = 1;\npub fn make() -> inner::Given {\n    println!(\"{LIMIT}\");\n    \
             inner::Fold::fold(\"\", 'a');\n    inner::Given\n}\n\
             macro_rules! when {\n    ($i:item) => { #[cfg(windows)] #[cfg(unix)] $i };\n}\nwhen! {\n    fn elsewhere() {}\n}\n",
        ),
        (
            "src/all.rs",
            "pub fn given() -> u8 {\n    twice(1)\n}\nfn twice(n: u8) -> u8 {\n    n * 2\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    \
             macro_rules! cases {\n        ($($name:ident: $n:expr)+) => { $(#[test] fn $name() { assert_eq!(twice($n), $n * 2); })+ };\n    }\n    \
             cases! {\n        first: 1\n        second: 2\n        third: 3\n    }\n    #[test]\n    fn alone() {}\n}\n",
        ),
    ]);
    let cwd = e.root.clone();
    let mut run =
        |task: &str, args: &[&str]| e.answer("semadex/task", json!({"task": task, "args": args, "cwd": cwd}))["result"]["data"].take();
    let names = |v: &Value| v.as_array().into_iter().flatten().map(|x| x["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    let a = run("unused", &[]);
    assert_eq!(names(&a["unused"]), ["inner::Given::own", "inner::Never"], "{a}");
    let a = run("affected-tests", &["src/all.rs:5"]);
    assert_eq!(names(&a["groups"][0]["tests"]), ["tests::first", "tests::second", "tests::third"], "{a}");
    assert_eq!(a["tests"], 4, "{a}");
    let a = run("affected-tests", &["src/all.rs:15"]);
    assert_eq!(names(&a["groups"][0]["tests"]), ["tests::second"], "{a}");
}

#[test]
fn a_copy_of_a_project_gets_an_index_of_its_own() {
    let cargo = ("Cargo.toml", "[package]\nname = \"copied\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
    let first = Engine::on(&[cargo, ("src/lib.rs", "pub fn one() {}\n")]);
    let index = "target/ridx/ridx_manifest.json";
    let of_first = first.text(index);
    let mut e = Engine::on(&[cargo, ("src/lib.rs", "pub fn one() {}\npub fn two() {\n    one()\n}\n"), (index, &of_first)]);
    let mut p = e.place("src/lib.rs", "one()", 0);
    p["context"] = json!({"includeDeclaration": false});
    let found = e.ask("textDocument/references", p);
    assert_eq!(e.lines(&found).len(), 1, "{found}");
    assert!(found[0]["uri"].as_str().unwrap().starts_with(&e.uri("")), "{found}");
}

#[test]
fn a_crate_without_std_has_no_tests_and_std_adds_to_core() {
    let mut e = Engine::on(&[
        ("Cargo.toml", "[workspace]\nmembers = [\"bare\", \"full\"]\nresolver = \"3\"\n"),
        ("bare/Cargo.toml", "[package]\nname = \"bare\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        (
            "bare/src/lib.rs",
            "#![no_std]\n#[panic_handler]\nfn panic(_: &core::panic::PanicInfo) -> ! {\n    loop {}\n}\npub fn one() -> u8 {\n    1\n}\n",
        ),
        ("full/Cargo.toml", "[package]\nname = \"full\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        ("full/src/lib.rs", "use std::io;\npub fn fail() -> io::Error {\n    io::Error::other(\"x\")\n}\n"),
    ]);
    for file in ["bare/src/lib.rs", "bare/Cargo.toml", "Cargo.toml", "full/src/lib.rs"] {
        assert_eq!(e.problems(file), [""; 0], "{file}");
    }
    let mut p = e.place("full/src/lib.rs", "Error::other", 7);
    p["context"] = json!({"triggerKind": 1});
    let found = e.ask("textDocument/completion", p);
    let items = if found.is_array() { &found } else { &found["items"] };
    let names: Vec<_> = items.as_array().into_iter().flatten().filter_map(|i| i["label"].as_str()).collect();
    for name in ["new", "other", "last_os_error", "kind"] {
        assert!(names.iter().any(|n| n.split('(').next() == Some(name)), "{name}: {names:?}");
    }
}

#[test]
fn a_method_is_no_answer_for_a_type_or_a_field() {
    let file = "src/lib.rs";
    let mut e = Engine::on(&[
        ("Cargo.toml", "[package]\nname = \"own\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        (
            file,
            "pub struct O { pub went: bool }\npub struct I;\nimpl I {\n    pub fn go(&self) {}\n    pub fn usize(&self, start: usize) -> usize { start }\n}\n\
             pub fn made(n: usize) -> O { O { went: n > 3 } }\n",
        ),
    ]);
    let p = e.place(file, "start: usize", 7);
    let to = e.ask("textDocument/definition", p);
    assert!(to.to_string().contains("/primitive_docs.rs"), "{to}");
    // A draft that is not compiled yet.
    let text = e.text(file).replace("went", "go");
    e.write(file, &text);
    let p = e.place(file, "O { go: n", 4);
    let to = e.ask("textDocument/definition", p);
    assert_eq!(e.lines(&to), ["src/lib.rs:1"]);
}
