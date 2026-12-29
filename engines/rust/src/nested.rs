//! Repositories with more than one Cargo workspace, such as a library and its fuzz tests. ridx
//! answers for one workspace at a time, so what is used across them is put together here.

use crate::{Engine, LIMIT, cargo, child::Server, failure, is_use, text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// More workspaces than this are not loaded for one question.
const MOST: usize = 8;
/// A workspace of more packages takes minutes to index. Questions go on without it until that is done.
const LARGE: usize = 200;
/// After a failure, so long nothing is tried again.
const RETRY: Duration = Duration::from_secs(60);
/// So many places with the right name are looked at in one workspace.
const PLACES: usize = 50;

pub const DECLARES: [&str; 11] = ["fn", "struct", "enum", "union", "trait", "const", "static", "type", "mod", "mut", "macro_rules!"];

/// A package that belongs to no workspace of the project's root.
struct Package {
    files: Vec<PathBuf>,
    /// It or its workspace may use code from outside its folder.
    outward: bool,
}

#[derive(Default)]
pub struct Nested {
    /// As of a generation of files.
    packages: Mutex<Option<(u64, Arc<Vec<Package>>)>>,
    /// Packages of the main workspace, and the manifests they were read from.
    members: Mutex<Option<(BTreeSet<PathBuf>, HashSet<PathBuf>)>>,
    /// Loaded workspaces, and whether code outside of them changed since they were indexed.
    loaded: Mutex<BTreeMap<PathBuf, bool>>,
    /// Large workspaces whose first index is being made, or why and when that failed.
    growing: Mutex<BTreeMap<PathBuf, Option<(String, Instant)>>>,
}

/// How an answer says that a workspace is not ready.
const FIRST: &str = "being indexed for the first time";

impl Nested {
    fn packages(&self, root: &Path, generation: u64) -> Arc<Vec<Package>> {
        let mut known = self.packages.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((g, p)) = &*known
            && *g == generation
        {
            return p.clone();
        }
        let found = Arc::new(self.find(root));
        *known = Some((generation, found.clone()));
        found
    }

    fn find(&self, root: &Path) -> Vec<Package> {
        let (mut manifests, mut sources) = (BTreeSet::new(), Vec::new());
        for f in text::files_below(root) {
            if f.file_name().is_some_and(|n| n == "Cargo.toml") {
                manifests.extend(f.parent().map(Path::to_owned));
            } else if f.extension().is_some_and(|e| e == "rs") {
                sources.push(f);
            }
        }
        let mut members = self.members.lock().unwrap_or_else(|e| e.into_inner());
        if members.as_ref().is_none_or(|(m, _)| *m != manifests) {
            let of = if manifests.contains(root) { cargo::members(root) } else { HashSet::new() };
            *members = Some((manifests.clone(), of));
        }
        let main = &members.as_ref().expect("just set").1;
        if manifests.iter().all(|m| m == root || main.contains(m)) {
            return Vec::new();
        }
        let mut packages: BTreeMap<&Path, Vec<PathBuf>> = BTreeMap::new();
        for f in sources {
            if let Some(dir) = f.ancestors().skip(1).find_map(|d| manifests.get(d))
                && dir != root
                && !main.contains(dir)
            {
                packages.entry(dir).or_default().push(f);
            }
        }
        let reaches_out =
            |dir: &Path| std::fs::read_to_string(dir.join("Cargo.toml")).is_ok_and(|t| t.contains("\"..") || t.contains("'.."));
        packages
            .into_iter()
            .map(|(dir, files)| {
                let outward = dir.ancestors().take_while(|d| *d != root).any(reaches_out);
                Package { files, outward }
            })
            .collect()
    }
}

/// Where `name` stands as a whole word.
pub fn words<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(name)
        .map(|(i, _)| i)
        .filter(move |i| !text[..*i].ends_with(text::is_name_char) && !text[i + name.len()..].starts_with(text::is_name_char))
}

/// Whether `text` declares something that `accept` takes.
fn declares(text: &str, accept: impl Fn(&str) -> bool) -> bool {
    let mut before = "";
    text.split(|c: char| c.is_whitespace() || "(){};,<".contains(c)).filter(|w| !w.is_empty()).any(|w| {
        let name = w.trim_end_matches(|c| !text::is_name_char(c));
        let yes = DECLARES.contains(&before) && accept(name);
        before = w;
        yes
    })
}

pub fn uri_of(l: &Value) -> &Value {
    if l["targetUri"].is_string() { &l["targetUri"] } else { &l["uri"] }
}

pub fn start_of(l: &Value) -> &Value {
    let r = if l["targetSelectionRange"].is_object() { &l["targetSelectionRange"] } else { &l["range"] };
    &r["start"]
}

pub fn first(v: &Value) -> &Value {
    if v.is_array() { &v[0] } else { v }
}

/// How many packages a workspace builds with, if Cargo has worked that out.
fn packages_locked(workspace: &Path) -> Option<usize> {
    let lock = std::fs::read_to_string(workspace.join("Cargo.lock")).ok()?;
    Some(lock.matches("[[package]]").count())
}

/// One place to ask about the same item, in the index of another workspace.
struct Site {
    workspace: PathBuf,
    ask: Value,
}

impl Engine {
    pub fn needs_loading(&self, ridx: &Server, w: &Path) -> Result<bool, Value> {
        if let Some(stale) = self.nested.loaded.lock().unwrap_or_else(|e| e.into_inner()).get(w) {
            return Ok(*stale);
        }
        let known = ridx.request("ridx/status", json!({}), LIMIT)?;
        Ok(!known["roots"].as_array().into_iter().flatten().any(|r| r["root"].as_str().is_some_and(|p| text::same_path(Path::new(p), w))))
    }

    /// Makes the first index of a large workspace on the side, and says so until it is there.
    fn grow(&self, ridx: &Server, w: &Path) -> Result<(), String> {
        let shown = w.strip_prefix(self.root()).unwrap_or(w).display().to_string();
        let mut growing = self.nested.growing.lock().unwrap_or_else(|e| e.into_inner());
        let size = match growing.get(w) {
            Some(Some((why, at))) if at.elapsed() < RETRY => return Err(why.clone()),
            // Being made, whatever is on the disk already.
            Some(None) => packages_locked(w).unwrap_or(0),
            _ => {
                let size = packages_locked(w).or_else(|| packages_locked(self.root())).unwrap_or(0);
                let there = w.join("target/ridx/ridx_manifest.json").is_file();
                if size <= LARGE || there || !self.needs_loading(ridx, w).unwrap_or(false) {
                    return Ok(());
                }
                let Some(e) = self.me.get().and_then(Weak::upgrade) else { return Ok(()) };
                let (w, shown) = (w.to_owned(), shown.clone());
                growing.insert(w.clone(), None);
                std::thread::spawn(move || {
                    let _turn = e.turn.lock().unwrap_or_else(|e| e.into_inner());
                    let token = format!("{}/{shown}", crate::LOADING);
                    e.progress(&token, json!({"kind": "begin", "title": format!("Indexing {shown}")}));
                    let flags = e.workspace(&w.join("Cargo.toml")).map(|o| o.settings().flags()).unwrap_or_default();
                    let made = e.index(&w, &flags, "ridx", &token);
                    e.progress(&token, json!({"kind": "end"}));
                    let mut growing = e.nested.growing.lock().unwrap_or_else(|e| e.into_inner());
                    growing.remove(&w);
                    if !w.join("target/ridx/ridx_manifest.json").is_file() {
                        let why = made.err().map(|e| format!(": {e}")).unwrap_or_default();
                        growing.insert(w, Some((format!("{shown} could not be indexed{why}"), Instant::now())));
                    }
                });
                size
            }
        };
        Err(format!("{shown} is a workspace of its own with {size} packages, and is {FIRST}; ask again when that is done"))
    }

    /// The same for a question that can't be answered without it.
    pub fn load_patiently(&self, ridx: &Server, w: &Path) -> Result<(), String> {
        let end = Instant::now() + LIMIT;
        loop {
            match self.load_workspace(ridx, w) {
                Err(m) if m.contains(FIRST) && Instant::now() < end => std::thread::sleep(Duration::from_millis(200)),
                other => return other,
            }
        }
    }

    pub fn load_workspace(&self, ridx: &Server, w: &Path) -> Result<(), String> {
        if !self.nested.loaded.lock().unwrap_or_else(|e| e.into_inner()).contains_key(w) && self.needs_loading(ridx, w).unwrap_or(false) {
            crate::drop_copied_indexes(w);
        }
        self.grow(ridx, w)?;
        let mut loaded = self.nested.loaded.lock().unwrap_or_else(|e| e.into_inner());
        match loaded.insert(w.to_owned(), false) {
            None if w != self.root() => {
                let folder = json!({"uri": text::uri(w), "name": w.file_name().map_or("root".into(), |n| n.to_string_lossy())});
                ridx.notify("workspace/didChangeWorkspaceFolders", json!({"event": {"added": [folder], "removed": []}}));
            }
            Some(true) => {
                // ridx follows the files of a workspace only. A file that never was makes it look again.
                let never = w.join("src").join(format!(".semadex-{}.rs", self.generation()));
                let change = json!({"changes": [{"uri": text::uri(&never), "type": 3}]});
                ridx.notify("workspace/didChangeWatchedFiles", change);
            }
            _ => {}
        }
        drop(loaded);
        self.wait_indexed(ridx, w, LIMIT)
    }

    /// Notes which indexes are out of date because of code in another workspace.
    pub fn note_changes(&self, files: &[PathBuf]) {
        if self.nested.loaded.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return;
        }
        let owners: BTreeSet<PathBuf> = files.iter().filter_map(|f| self.workspace(f)).map(|w| w.root.clone()).collect();
        for (w, stale) in self.nested.loaded.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
            *stale |= owners.iter().any(|o| o != w);
        }
    }

    /// Loads the workspaces that declare what is searched for.
    pub fn load_declaring(&self, ridx: &Server, accept: impl Fn(&str) -> bool) {
        let mut found = BTreeSet::new();
        for p in self.packages().iter() {
            let hit = p.files.iter().find(|f| self.content(f).is_ok_and(|t| declares(&t, &accept)));
            found.extend(hit.and_then(|f| self.workspace(f)).map(|w| w.root.clone()));
        }
        for w in found.iter().take(MOST) {
            if let Err(m) = self.load_workspace(ridx, w) {
                self.left_out(&m);
            }
        }
    }

    fn packages(&self) -> Arc<Vec<Package>> {
        self.nested.packages(self.root(), self.generation())
    }

    /// The same item in the other workspaces of the project that use it. `whole` refuses an answer
    /// that would miss a workspace only because its index is not there yet.
    fn sites(&self, ridx: &Server, uri: &Value, at: &Value, whole: bool) -> Result<Vec<Site>, Value> {
        let packages = self.packages();
        if packages.is_empty() {
            return Ok(Vec::new());
        }
        let Some(file) = uri.as_str().and_then(text::path_of) else {
            return Ok(Vec::new());
        };
        let content = self.content(&file)?;
        let name = text::word_at(&content, text::offset(&content, at));
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let define = |uri: &Value, at: &Value| {
            let ask = json!({"textDocument": {"uri": uri}, "position": at});
            ridx.request("textDocument/definition", ask, LIMIT).ok().filter(|d| uri_of(first(d)).is_string())
        };
        let declared = define(uri, at).unwrap_or_else(|| json!({"uri": uri, "range": {"start": at}}));
        let (home, line) = (uri_of(first(&declared)).clone(), start_of(first(&declared)).clone());
        let owner = |f: &Path| self.workspace(f).map(|w| w.root.clone());
        let (asked, home_root) = (owner(&file), home.as_str().and_then(text::path_of).and_then(|f| owner(&f)));
        let Some(home_root) = home_root else {
            return Ok(Vec::new());
        };

        let mut out = Vec::new();
        if asked.as_ref() != Some(&home_root) {
            self.load_patiently(ridx, &home_root).map_err(failure)?;
            out.push(Site { workspace: home_root.clone(), ask: json!({"textDocument": {"uri": home}, "position": line}) });
        }
        let mut mentions: BTreeMap<PathBuf, Vec<(PathBuf, String)>> = BTreeMap::new();
        for f in packages.iter().filter(|p| p.outward).flat_map(|p| &p.files) {
            let Ok(t) = self.content(f) else { continue };
            if words(&t, name).next().is_some()
                && let Some(w) = owner(f).filter(|w| *w != home_root && Some(w) != asked.as_ref())
            {
                mentions.entry(w).or_default().push((f.clone(), t));
            }
        }
        // The main workspace can use a package that it leaves out of its members.
        let main = self.root();
        if home_root != main && asked.as_deref() != Some(main) && main.join("Cargo.toml").is_file() {
            let files = text::files_below(main);
            for f in files.filter(|f| f.extension().is_some_and(|e| e == "rs")) {
                if let Ok(t) = self.content(&f)
                    && words(&t, name).next().is_some()
                    && owner(&f).as_deref() == Some(main)
                {
                    mentions.entry(main.to_owned()).or_default().push((f, t));
                }
            }
        }
        for (i, (w, files)) in mentions.into_iter().enumerate() {
            let shown = w.strip_prefix(main).unwrap_or(&w).display();
            let loaded = if i < MOST { self.load_workspace(ridx, &w) } else { Err(format!("{shown} was not looked at")) };
            if let Err(m) = loaded {
                if whole && (m.contains(FIRST) || m.contains("still being indexed")) {
                    return Err(failure(format!("{m}. `{name}` is mentioned there")));
                }
                self.left_out(&format!(
                    "{m}. `{name}` is mentioned there, in {}",
                    files[0].0.strip_prefix(main).unwrap_or(&files[0].0).display()
                ));
                continue;
            }
            let places = files.iter().flat_map(|(f, t)| words(t, name).map(move |i| (json!(text::uri(f)), text::position(t, i))));
            let same = places.take(PLACES).find(|(u, at)| {
                let found = define(u, at);
                found.as_ref().map(first).is_some_and(|d| *uri_of(d) == home && start_of(d)["line"] == line["line"])
            });
            if let Some((u, at)) = same {
                out.push(Site { workspace: w, ask: json!({"textDocument": {"uri": u}, "position": at}) });
            }
        }
        Ok(out)
    }

    /// Adds to the answer of one workspace what the others know.
    pub fn complete(&self, ridx: &Server, method: &str, p: &Value, answer: &mut Value) -> Result<(), Value> {
        let item = &p["item"];
        let (uri, at) = match method {
            "textDocument/references" | "textDocument/rename" | "textDocument/implementation" => {
                (&p["textDocument"]["uri"], &p["position"])
            }
            "callHierarchy/incomingCalls" | "typeHierarchy/subtypes" => (&item["uri"], &item["selectionRange"]["start"]),
            _ => return Ok(()),
        };
        if method == "textDocument/rename" && !answer.is_object() {
            return Ok(());
        }
        for s in self.sites(ridx, uri, at, method == "textDocument/rename")? {
            match method {
                "textDocument/rename" => {
                    let mut ask = s.ask.clone();
                    ask["newName"] = p["newName"].clone();
                    let more = ridx.request(method, ask, LIMIT)?;
                    merge_edits(answer, &more);
                }
                "textDocument/references" | "textDocument/implementation" => {
                    let mut ask = s.ask.clone();
                    ask["context"] = p["context"].clone();
                    add(answer, ridx.request(method, ask, LIMIT)?, |l| json!([uri_of(l), start_of(l)]));
                }
                _ => {
                    let calls = method == "callHierarchy/incomingCalls";
                    let mut ask = s.ask.clone();
                    ask["context"] = json!({"includeDeclaration": false});
                    let of = if calls { "textDocument/references" } else { "textDocument/implementation" };
                    let found = ridx.request(of, ask, LIMIT)?;
                    let more = self.holders(ridx, &s.workspace, &found, calls);
                    add(answer, more, |i| {
                        let i = if calls { &i["from"] } else { i };
                        json!([i["uri"], i["selectionRange"]["start"]])
                    });
                }
            }
        }
        Ok(())
    }

    /// The functions that hold these places, or the types that they are.
    pub fn holders(&self, ridx: &Server, workspace: &Path, places: &Value, calls: bool) -> Value {
        let mut out: Vec<Value> = Vec::new();
        let mut lines = Default::default();
        for l in places.as_array().into_iter().flatten() {
            let Some(file) = uri_of(l).as_str().and_then(text::path_of) else {
                continue;
            };
            if self.workspace(&file).is_none_or(|w| w.root != workspace) {
                continue;
            }
            let Ok(content) = self.content(&file) else {
                continue;
            };
            let start = text::offset(&content, start_of(l));
            let rest = content[text::name_end(&content, start)..].trim_start();
            if calls && (!(rest.starts_with('(') || rest.starts_with("::<")) || is_use(&json!({"location": l}), &mut lines)) {
                continue;
            }
            let tree = ridx.request("textDocument/documentSymbol", json!({"textDocument": {"uri": uri_of(l)}}), LIMIT).unwrap_or_default();
            let Some(mut item) = innermost(&tree, start_of(l)).cloned() else {
                continue;
            };
            if let Some(o) = item.as_object_mut() {
                o.remove("children");
            }
            item["uri"] = uri_of(l).clone();
            if !calls {
                out.push(item);
            } else if let Some(o) = out.iter_mut().find(|o| o["from"] == item) {
                o["fromRanges"].as_array_mut().expect("made below").push(l["range"].clone());
            } else {
                out.push(json!({"from": item, "fromRanges": [l["range"]]}));
            }
        }
        json!(out)
    }

    /// The usages of an item in other workspaces.
    pub fn uses_elsewhere(&self, ridx: &Server, ask: &Value) -> Result<Vec<Value>, Value> {
        let mut out = json!([]);
        for s in self.sites(ridx, &ask["textDocument"]["uri"], &ask["position"], true)? {
            let mut ask = s.ask.clone();
            ask["context"] = json!({"includeDeclaration": false});
            let mut found = ridx.request("textDocument/references", ask, LIMIT)?;
            let here = |l: &Value| {
                uri_of(l).as_str().and_then(text::path_of).and_then(|f| self.workspace(&f)).is_some_and(|w| w.root == s.workspace)
            };
            found.as_array_mut().into_iter().for_each(|l| l.retain(here));
            add(&mut out, found, |l| json!([uri_of(l), start_of(l)]));
        }
        Ok(out.as_array().cloned().unwrap_or_default())
    }
}

/// Adds what is not there yet, told apart by `key`.
pub fn add(to: &mut Value, more: Value, key: impl Fn(&Value) -> Value) {
    if !to.is_array() {
        *to = if to.is_object() { json!([to.take()]) } else { json!([]) };
    }
    let list = to.as_array_mut().expect("just made");
    let more = if more.is_object() { vec![more] } else { more.as_array().cloned().unwrap_or_default() };
    for m in more {
        if !list.iter().any(|l| key(l) == key(&m)) {
            list.push(m);
        }
    }
}

fn innermost<'a>(symbols: &'a Value, at: &Value) -> Option<&'a Value> {
    let place = |p: &Value| (p["line"].as_u64(), p["character"].as_u64());
    let s = symbols.as_array()?.iter().find(|s| place(&s["range"]["start"]) <= place(at) && place(at) <= place(&s["range"]["end"]))?;
    innermost(&s["children"], at).or(Some(s))
}

/// Both ways to write down edits as the one that can also move files.
pub fn document_changes(edit: &Value) -> Vec<Value> {
    if let Some(l) = edit["documentChanges"].as_array() {
        return l.clone();
    }
    let all = edit["changes"].as_object().into_iter().flatten();
    all.map(|(uri, edits)| json!({"textDocument": {"uri": uri, "version": null}, "edits": edits})).collect()
}

pub fn merge_edits(to: &mut Value, more: &Value) {
    let mut all = document_changes(to);
    for m in document_changes(more) {
        if all.contains(&m) {
            continue;
        }
        let same = all.iter_mut().find(|a| a["edits"].is_array() && a["textDocument"]["uri"] == m["textDocument"]["uri"]);
        match (same, m["edits"].as_array()) {
            (Some(a), Some(edits)) => {
                let have = a["edits"].as_array_mut().expect("checked");
                for e in edits {
                    if !have.iter().any(|h| h["range"] == e["range"]) {
                        have.push(e.clone());
                    }
                }
            }
            _ => all.push(m),
        }
    }
    *to = json!({"documentChanges": all});
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_are_seen_in_plain_text() {
        let t = "pub(crate) fn run<T>(x: T) {}\nmacro_rules! twice { () => {} }\nstruct Fuzz;\n// see walk";
        for n in ["run", "twice", "Fuzz"] {
            assert!(declares(t, |d| d == n), "{n}");
        }
        assert!(!declares(t, |d| d == "walk" || d == "T"));
    }

    #[test]
    fn edits_of_two_workspaces_become_one() {
        let edit =
            |line: u64| json!({"newText": "b", "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 1}}});
        let mut a = json!({"changes": {"file:///a": [edit(1)]}});
        merge_edits(&mut a, &json!({"changes": {"file:///a": [edit(1), edit(2)], "file:///b": [edit(1)]}}));
        let all = a["documentChanges"].as_array().unwrap();
        assert_eq!(all.iter().map(|d| d["edits"].as_array().unwrap().len()).collect::<Vec<_>>(), [2, 1]);
    }
}
