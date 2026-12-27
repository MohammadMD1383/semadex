//! A complete engine for a made-up language, as small as one can be. semadex's own tests run
//! against it, and it shows what a language plugin has to speak: LSP over stdin and stdout.
//!
//! In a `.toy` file `def name` declares a name, `use name` uses one, and names are global.
//! `def Child < Parent` is a type with a supertype and `def Type::name` a member. Files in the
//! folder `lib` next to the project are a library.
//!
//! Started with an argument it serves files of that extension instead, a second language whose
//! names the first can use: it answers `toy/stubs` with its files written down as `.toy` files.
//!
//! With `TOY_LATE` it behaves like clangd: it finds nothing by name before a file was opened, and reads
//! `made/words.toy`, which a build would write, only when it starts. Of other changes it hears in open files.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

fn send(m: Value) {
    let body = m.to_string();
    let mut out = std::io::stdout().lock();
    write!(out, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    out.flush().unwrap();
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

struct Word {
    uri: String,
    line: usize,
    name: String,
    declares: bool,
}

impl Word {
    fn range(&self) -> Value {
        json!({"start": {"line": self.line, "character": 4}, "end": {"line": self.line, "character": 4 + self.name.len()}})
    }
    fn location(&self) -> Value {
        json!({"uri": self.uri, "range": self.range()})
    }
}

/// Text of every file by URI. Open documents replace what is on disk.
#[derive(Default)]
struct Files(BTreeMap<String, String>);

impl Files {
    fn load(&mut self, uri: &str) {
        match std::fs::read_to_string(uri.trim_start_matches("file://")) {
            Ok(t) => self.0.insert(uri.to_owned(), t),
            Err(_) => self.0.remove(uri),
        };
    }

    fn words(&self) -> Vec<Word> {
        let of = |(uri, text): (&String, &String)| {
            let word = |(line, l): (usize, &str)| {
                let (verb, name) = l.split_once(' ')?;
                // A stub's line says after the name where it comes from.
                let name = name.split(' ').next()?;
                let (uri, name) = (uri.clone(), name.to_owned());
                matches!(verb, "def" | "use").then_some(Word { uri, line, name, declares: verb == "def" })
            };
            text.lines().enumerate().filter_map(word).collect::<Vec<_>>()
        };
        self.0.iter().flat_map(of).collect()
    }
}

/// The declarations after `<` in the line of this one.
fn parents<'a>(files: &Files, words: &'a [Word], w: &Word) -> Vec<&'a Word> {
    let line = files.0[&w.uri].lines().nth(w.line).unwrap_or("");
    let parent = line.split_once(" < ").map_or("", |(_, p)| p.trim());
    words.iter().filter(|w| w.declares && w.name == parent).collect()
}

/// What is wrong with `toy.settings`, which must be empty.
fn settings() -> Value {
    let path = std::env::current_dir().unwrap_or_default().join("toy.settings");
    if std::fs::read_to_string(&path).unwrap_or_default().is_empty() {
        return json!({});
    }
    let start = json!({"line": 0, "character": 0});
    let item = json!({"range": {"start": start, "end": start}, "severity": 1, "message": "this must be empty"});
    json!({format!("file://{}", path.display()): {"kind": "full", "items": [item]}})
}

/// Names of one file that nothing declares. In files called `soft…` it is only a warning.
fn problems(words: &[Word], uri: &str) -> Vec<Value> {
    let severity = if uri.contains("/soft") { 2 } else { 1 };
    let known = |n: &str| words.iter().any(|w| w.declares && w.name == n);
    words
        .iter()
        .filter(|w| w.uri == uri && !w.declares && !known(&w.name))
        .map(|w| json!({"range": w.range(), "severity": severity, "code": "unknown", "message": format!("`{}` is not declared", w.name)}))
        .collect()
}

/// Writes every file down for the other language, see "Stubs" in docs/plugins.md.
fn write_stubs(files: &Files, dir: &Path) -> Value {
    let mut changed = Vec::new();
    for uri in files.0.keys() {
        let mut text = format!("//@ {uri}\n");
        for w in files.words().iter().filter(|w| w.uri == *uri && w.declares) {
            text += &format!("def {} //@ {}:4\n", w.name, w.line);
        }
        let stub = dir.join(Path::new(uri).with_extension("toy").file_name().unwrap());
        std::fs::write(&stub, text).unwrap();
        changed.push(stub);
    }
    json!({"loaded": true, "created": [], "changed": changed, "deleted": []})
}

fn main() {
    let extension = std::env::args().nth(1).unwrap_or("toy".to_owned());
    let mut files = Files::default();
    let mut library = String::new();
    let like_clangd = std::env::var_os("TOY_LATE").is_some();
    let mut late = like_clangd;
    // What is being loaded again, and until when.
    let mut loading: Option<(std::time::Instant, String)> = None;
    while let Some(m) = receive() {
        if let Some((_, uri)) = loading.take_if(|(until, _)| *until <= std::time::Instant::now()) {
            files.load(&uri);
        }
        let p = &m["params"];
        let uri = p["textDocument"]["uri"].as_str().unwrap_or("").to_owned();
        if m["method"] == "textDocument/diagnostic" && !files.0.contains_key(&uri) {
            files.load(&uri); // one of those it only checks
        }
        let words = files.words();
        let here = words.iter().find(|w| w.uri == uri && json!(w.line) == p["position"]["line"]);
        let named = |declares: bool| words.iter().filter(move |w| here.is_some_and(|h| h.name == w.name) && w.declares == declares);
        let symbol = |w: &Word| json!({"name": w.name, "kind": if w.name.starts_with("method") { 6 } else { 12 }, "range": w.range(), "selectionRange": w.range(), "location": w.location()});
        let item = |w: &Word| json!({"name": w.name, "kind": 5, "uri": w.uri, "range": w.range(), "selectionRange": w.range()});
        let result = match m["method"].as_str().unwrap_or("") {
            "initialize" => {
                let root = PathBuf::from(p["rootUri"].as_str().unwrap().trim_start_matches("file://"));
                let stubs = p["initializationOptions"]["stubs"].as_str().map(PathBuf::from);
                let lib = root.parent().unwrap().join("lib");
                library = format!("file://{}/", lib.display());
                let vendor = root.join("vendor");
                for f in [Some(root), stubs, Some(lib).filter(|l| l.is_dir()), Some(vendor).filter(|v| v.is_dir())].into_iter().flatten().flat_map(|d| std::fs::read_dir(d).unwrap()).flatten() {
                    if f.path().extension().is_some_and(|e| *e == *extension) {
                        files.load(&format!("file://{}", f.path().display()));
                    }
                }
                if late {
                    files.load(&format!("{}/made/words.toy", p["rootUri"].as_str().unwrap()));
                }
                json!({"capabilities": {
                    "textDocumentSync": 1, "documentSymbolProvider": true, "workspaceSymbolProvider": {"resolveProvider": true}, "typeHierarchyProvider": true,
                    "codeActionProvider": true, "definitionProvider": true, "referencesProvider": true, "renameProvider": true, "documentFormattingProvider": true, "documentRangeFormattingProvider": true,
                    "completionProvider": {}, "diagnosticProvider": {"interFileDependencies": true, "workspaceDiagnostics": true},
                    "workspace": {"fileOperations": {"willRename": {"filters": []}}},
                    "experimental": {"expandMacro": true, "newErrors": std::env::var_os("TOY_PLAIN").is_none()}}})
            }
            "textDocument/didOpen" => {
                late = false;
                files.0.insert(uri, p["textDocument"]["text"].as_str().unwrap().to_owned());
                continue;
            }
            "textDocument/didChange" => {
                files.0.insert(uri, p["contentChanges"][0]["text"].as_str().unwrap().to_owned());
                continue;
            }
            "workspace/didChangeWatchedFiles" if like_clangd => continue,
            "workspace/didChangeWatchedFiles" => {
                for c in p["changes"].as_array().unwrap() {
                    let uri = c["uri"].as_str().unwrap();
                    if !uri.ends_with("/slow.toy") {
                        files.load(uri);
                        continue;
                    }
                    // Answers without it until it is loaded, as engines do that read a build again.
                    let tell = |kind: &str| {
                        send(json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "load", "value": {"kind": kind, "title": "Loading"}}}));
                    };
                    let takes = std::time::Duration::from_millis(400);
                    loading = Some((std::time::Instant::now() + takes, uri.to_owned()));
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    tell("begin");
                    std::thread::spawn(move || {
                        std::thread::sleep(takes);
                        tell("end");
                    });
                }
                continue;
            }
            "toy/stubs" => write_stubs(&files, Path::new(p["dir"].as_str().unwrap())),
            // `def big` has everything after it inside.
            "textDocument/documentSymbol" => {
                let own = || words.iter().filter(|w| w.uri == uri && w.declares);
                let whole = |w: &Word| {
                    let mut s = symbol(w);
                    if w.name == "big" {
                        s["children"] = own().skip(1).map(symbol).collect();
                    }
                    s
                };
                own().map(whole).collect()
            }
            "workspace/symbol" if late => json!([]),
            "workspace/symbol" => {
                let q = p["query"].as_str().unwrap();
                // Of a library only the file is told, as by engines that would have to unpack it first.
                let found = words.iter().filter(|w| w.declares && w.name.contains(q));
                let far = |w: &Word| json!({"name": w.name, "kind": 12, "location": {"uri": library}, "data": [w.uri, w.line]});
                found.map(|w| if w.uri.starts_with(&library) { far(w) } else { symbol(w) }).collect()
            }
            "workspaceSymbol/resolve" => {
                let w = words.iter().find(|w| json!([w.uri, w.line]) == p["data"]).unwrap();
                symbol(w)
            }
            "textDocument/prepareTypeHierarchy" => here.map(|w| json!([item(w)])).unwrap_or_default(),
            "typeHierarchy/supertypes" => {
                let of = words.iter().find(|w| w.declares && json!(w.name) == p["item"]["name"]).unwrap();
                parents(&files, &words, of).into_iter().map(item).collect()
            }
            // One of two declarations leads to the other.
            "textDocument/definition" if here.is_some_and(|h| h.declares && h.name.starts_with("pair")) => {
                named(true).filter(|w| w.uri != uri).map(Word::location).collect()
            }
            "textDocument/definition" => named(true).map(Word::location).collect(),
            "textDocument/references" => {
                if here.is_some_and(|w| w.name.starts_with("far")) {
                    send(json!({"jsonrpc": "2.0", "method": "semadex/note", "params": {"message": "the moon was not searched"}}));
                }
                // Known only once everything is loaded.
                if here.is_some_and(|w| w.name.starts_with("late")) {
                    let tell = |value: Value| {
                        send(json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "toy/index", "value": value}}));
                    };
                    tell(json!({"kind": "begin", "title": "Indexing"}));
                    tell(json!({"kind": "report", "message": "1 of 2"}));
                    std::thread::sleep(std::time::Duration::from_millis(2500));
                    tell(json!({"kind": "end"}));
                }
                named(false).map(Word::location).collect()
            }
            "textDocument/rename" => {
                let mut changes: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
                for w in named(true).chain(named(false)) {
                    changes.entry(&w.uri).or_default().push(json!({"range": w.range(), "newText": p["newName"]}));
                }
                json!({"changes": changes})
            }
            // Extracts the lines of a range, whatever that may mean here.
            // What isn't declared gets declared where it is used.
            "textDocument/codeAction" if p["context"]["only"] == json!(["quickfix"]) => {
                let declare = |d: &Value| json!({"title": "Declare it", "kind": "quickfix", "data": {"uri": uri, "range": d["range"], "newName": "it"}});
                p["context"]["diagnostics"].as_array().into_iter().flatten().map(declare).collect()
            }
            "textDocument/codeAction" if p["range"]["start"] != p["range"]["end"] && p["context"]["only"].is_null() => json!([
                {"title": "Extract", "kind": "refactor.extract", "data": {"uri": uri, "range": p["range"], "newName": "part"}},
                {"title": "Inline", "kind": "refactor.inline", "disabled": {"reason": "nothing is declared here"}},
            ]),
            "codeAction/resolve" => {
                let (mut action, d) = (p.clone(), &p["data"]);
                let edit = json!([{"range": d["range"], "newText": format!("def {}", d["newName"].as_str().unwrap())}]);
                action["edit"] = json!({"changes": {d["uri"].as_str().unwrap(): edit}});
                action
            }
            "textDocument/completion" => words.iter().filter(|w| w.declares).map(|w| json!({"label": w.name, "kind": 3})).collect(),
            "textDocument/diagnostic" => json!({"kind": "full", "items": problems(&words, &uri), "relatedDocuments": settings()}),
            "workspace/diagnostic" => {
                let report = |uri: &String| {
                    let items = problems(&words, uri);
                    let id = json!(items).to_string();
                    let known = json!({"uri": uri, "value": id});
                    if p["previousResultIds"].as_array().is_some_and(|all| all.contains(&known)) {
                        return json!({"uri": uri, "version": null, "kind": "unchanged", "resultId": id});
                    }
                    json!({"uri": uri, "version": null, "kind": "full", "resultId": id, "items": items})
                };
                // The core has to ask about this file by itself.
                let listed = |uri: &&String| !uri.ends_with("/unlisted.toy");
                json!({"items": files.0.keys().filter(listed).map(report).collect::<Vec<_>>(), "relatedDocuments": settings()})
            }
            "semadex/expandMacro" => here.map(|w| json!({"name": w.name, "expansion": format!("{0} {0}\n", w.name)})).unwrap_or_default(),
            // Everything that is wrong now counts as new.
            "semadex/newErrors" => {
                let of_file = |uri: &String| json!({"uri": uri, "items": problems(&words, uri)});
                json!({"items": files.0.keys().map(of_file).collect::<Vec<_>>()})
            }
            "semadex/task" => {
                let words: Vec<&str> = p["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                if words == ["slowly"] {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
                if words == ["for", "ever"] {
                    std::thread::sleep(std::time::Duration::from_secs(600));
                }
                let mut answer = json!({"ok": !words.is_empty(), "text": words.join(" "), "data": {"words": words}});
                // `write FILE TEXT` puts the text at the start of the file.
                if let ["write", file, text] = words[..] {
                    let uri = format!("file://{}/{file}", p["cwd"].as_str().unwrap_or(""));
                    let start = json!({"line": 0, "character": 0});
                    answer["edit"] = json!({"changes": {uri: [{"range": {"start": start, "end": start}, "newText": format!("{text}\n")}]}});
                }
                answer
            }
            // One space after the first line's words, unless the file is broken.
            "textDocument/formatting" if files.0[&uri].contains("broken") => json!("refused"),
            "textDocument/formatting" => {
                let line = files.0[&uri].lines().next().unwrap_or("").to_owned();
                let neat = line.split_whitespace().collect::<Vec<_>>().join(" ");
                json!([{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": line.len()}}, "newText": neat}])
            }
            "textDocument/rangeFormatting" => {
                let at = |end: &str| m["params"]["range"][end]["line"].as_u64().unwrap_or(0) as usize;
                let lines = files.0[&uri].lines().enumerate().skip(at("start")).take(at("end") + 1 - at("start"));
                let neat = |(n, line): (usize, &str)| json!({"range": {"start": {"line": n, "character": 0}, "end": {"line": n, "character": line.len()}}, "newText": line.split_whitespace().collect::<Vec<_>>().join(" ")});
                lines.map(neat).collect()
            }
            "exit" => return,
            _ => Value::Null,
        };
        if let Some(id) = m.get("id") {
            if result == "refused" {
                send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32803, "message": "it is broken"}}));
                continue;
            }
            send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
        }
    }
}
