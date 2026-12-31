//! Questions about a place in a `package.json`: what a dependency is, where a script is used.

use super::{Item, Of, Repository, SECTIONS, is_manifest, json_of, place, read, script};
use crate::{Answer, Engine, failure, text};
use serde_json::{Value, json};
use std::ops::Range;
use std::path::{Path, PathBuf};

/// `None` for anything that isn't about a `package.json`.
pub fn answer(e: &Engine, method: &str, p: &Value) -> Option<Answer> {
    let uri = p["textDocument"]["uri"].as_str()?;
    let file = text::path_of(uri).filter(|f| is_manifest(f))?;
    let source = e.text(uri)?;
    let r = Repository::new(e.root());
    if method == "textDocument/diagnostic" {
        return Some(Ok(json!({"kind": "full", "items": r.problems(&file, &source)})));
    }
    let nothing = |list: bool| Some(Ok(if list { json!([]) } else { Value::Null }));
    let Some(all) = read(&source) else { return nothing(method == "textDocument/documentSymbol") };
    let m = Manifest { r: &r, dir: file.parent()?, file: &file, source: &source, all: &all };
    if method == "textDocument/documentSymbol" {
        return Some(Ok(all.items().iter().map(|i| m.symbol(i, None)).collect()));
    }
    let at = m.at(text::offset(&source, &p["position"]));
    match (method, at) {
        ("textDocument/definition", Some(at)) => Some(Ok(m.definition(&at).unwrap_or(json!([])))),
        ("textDocument/hover", Some(at)) => Some(Ok(m.hover(&at).map_or(Value::Null, |t| json!({"contents": {"kind": "markdown", "value": t}})))),
        ("textDocument/references", Some(at)) => {
            let mut found: Vec<Place> = m.references(e, &at);
            if p["context"]["includeDeclaration"] == true && let Thing::Script(s) = at {
                found.insert(0, (file.clone(), text::range(&source, s.key_at.start + 1, s.key_at.end - 1)));
            }
            Some(Ok(found.into_iter().map(|(f, range)| json!({"uri": text::uri(&f), "range": range})).collect()))
        }
        ("textDocument/rename", Some(at)) => Some(m.rename(e, &at, p["newName"].as_str().unwrap_or(""))),
        ("textDocument/prepareRename", Some(Thing::Script(s))) => Some(Ok(text::range(&source, s.key_at.start + 1, s.key_at.end - 1))),
        ("textDocument/rename", None) => Some(Err(failure("only the scripts of a package.json can be renamed"))),
        ("textDocument/definition" | "textDocument/references" | "textDocument/codeAction" | "textDocument/implementation", _) => nothing(true),
        _ => nothing(false),
    }
}

type Place = (PathBuf, Value);

struct Manifest<'a> {
    r: &'a Repository,
    dir: &'a Path,
    file: &'a Path,
    source: &'a str,
    all: &'a Item,
}

/// What a place names.
enum Thing<'a> {
    Script(&'a Item),
    Dependency(&'a Item),
    File(PathBuf),
}

impl<'a> Manifest<'a> {
    fn symbol(&self, i: &Item, section: Option<&str>) -> Value {
        // Functions, packages, properties.
        let kind = match section {
            Some("scripts") => 12,
            Some(s) if SECTIONS.contains(&s) => 4,
            _ => 7,
        };
        let deeper = section.is_none() && matches!(i.value, Of::Object(_));
        let children: Vec<Value> = if deeper { i.items().iter().map(|c| self.symbol(c, Some(&i.key))).collect() } else { Vec::new() };
        let range = |r: Range<usize>| text::range(self.source, r.start, r.end);
        json!({"name": i.key, "kind": kind, "detail": i.text().unwrap_or(""), "range": range(i.key_at.start..i.at.end), "selectionRange": range(i.key_at.start + 1..i.key_at.end - 1), "children": children})
    }

    fn at(&self, at: usize) -> Option<Thing<'a>> {
        let on = |r: &Range<usize>| r.start <= at && at < r.end;
        let top = self.all.items().iter().find(|i| i.key_at.start <= at && at < i.at.end)?;
        let inner = top.items().iter().find(|i| i.key_at.start <= at && at < i.at.end);
        if let Some(i) = inner {
            if SECTIONS.contains(&top.key.as_str()) {
                return Some(Thing::Dependency(i));
            }
            if top.key == "scripts" {
                if on(&i.key_at) {
                    return Some(Thing::Script(i));
                }
                let u = script::uses(i.text()?, self.dir).into_iter().find(|u| on(&place(self.source, i, &u.at)))?;
                return match u.what {
                    script::What::Script(name) if u.dir == self.dir => top.items().iter().find(|s| s.key == name).map(Thing::Script),
                    script::What::Script(_) => Some(Thing::File(u.dir.join("package.json"))),
                    script::What::File(name) => Repository::file(&u.dir, &name).map(Thing::File),
                };
            }
        }
        let named = top.texts().into_iter().find(|t| on(&t.at))?.text()?;
        let source = || {
            let all = crate::graph::sources(self.dir, named);
            all.into_iter().flat_map(|s| ["ts", "tsx", "mts", "cts", "js"].map(|x| s.with_extension(x))).find(|f| f.is_file())
        };
        Repository::file(self.dir, named).filter(|f| f.is_file()).or_else(source).map(Thing::File)
    }

    fn definition(&self, at: &Thing) -> Option<Value> {
        let (file, range) = match at {
            Thing::Script(s) => (self.file.to_owned(), text::range(self.source, s.key_at.start + 1, s.key_at.end - 1)),
            Thing::Dependency(d) => {
                let there = self.r.installed(self.dir, &d.key).or_else(|| self.r.named(&d.key).cloned())?;
                // One of the repository is a link in `node_modules`.
                let real = crate::platform::canonical(&there).ok().filter(|p| p.starts_with(self.r.root.as_path()) && !p.components().any(|c| c.as_os_str() == "node_modules"));
                (real.unwrap_or(there).join("package.json"), text::range("", 0, 0))
            }
            Thing::File(f) => (f.clone(), text::range("", 0, 0)),
        };
        Some(json!([{"uri": text::uri(&file), "range": range}]))
    }

    fn hover(&self, at: &Thing) -> Option<String> {
        let d = match at {
            Thing::Script(s) => return Some(format!("**script `{}`**\n\n```sh\n{}\n```", s.key, s.text()?)),
            Thing::File(f) => return Some(format!("`{}`", f.strip_prefix(&self.r.root).unwrap_or(f).display())),
            Thing::Dependency(d) => d,
        };
        let wanted = d.text().unwrap_or("");
        let Some(at) = self.r.installed(self.dir, &d.key).or_else(|| self.r.named(&d.key).cloned()) else {
            return Some(format!("**{}** `{wanted}`, not installed", d.key));
        };
        let json = json_of(&at.join("package.json"))?;
        let get = |k: &str| json[k].as_str().unwrap_or("");
        let mut out = format!("**{} {}**, asked for as `{wanted}`", get("name"), get("version"));
        if !get("description").is_empty() {
            out += &format!("\n\n{}", get("description"));
        }
        let repository = json["repository"].as_str().or(json["repository"]["url"].as_str()).unwrap_or("");
        let link = |s: &str| s.trim_start_matches("git+").trim_end_matches(".git").replace("git://", "https://");
        for (what, value) in [("Homepage", get("homepage").to_owned()), ("Repository", link(repository)), ("License", get("license").to_owned()), ("Deprecated", get("deprecated").to_owned())] {
            if !value.is_empty() {
                out += &format!("\n\n{what}: {value}");
            }
        }
        if let Some(node) = json["engines"]["node"].as_str() {
            out += &format!("\n\nNeeds Node {node}");
        }
        let types = json["types"].is_string() || json["typings"].is_string() || at.join("index.d.ts").is_file() || json["exports"].to_string().contains(".d.");
        if !types {
            let name = format!("@types/{}", d.key.trim_start_matches('@').replace('/', "__"));
            let has = self.r.installed(self.dir, &name).is_some();
            out += &format!("\n\nBrings no types{}", if has { format!("; {name} has them") } else { String::new() });
        }
        Some(out)
    }

    fn references(&self, e: &Engine, at: &Thing) -> Vec<Place> {
        match at {
            Thing::Script(s) => self.callers(&s.key),
            Thing::Dependency(d) => {
                let g = e.graph();
                let mut out = Vec::new();
                for f in g.files.iter().filter(|f| f.path.starts_with(self.dir)) {
                    let lines: Vec<usize> = f.outside.iter().filter(|(n, _, _)| *n == d.key).map(|(_, l, _)| *l).collect();
                    if lines.is_empty() {
                        continue;
                    }
                    let t = std::fs::read_to_string(&f.path).unwrap_or_default();
                    for line in lines {
                        let start = t.split_inclusive('\n').take(line - 1).map(str::len).sum::<usize>();
                        let from = t[start..].find(&d.key).map_or(start, |i| start + i);
                        out.push((f.path.clone(), text::range(&t, from, from + d.key.len())));
                    }
                }
                out
            }
            Thing::File(_) => Vec::new(),
        }
    }

    /// Who runs a script: other scripts here, scripts of other folders that go here first, and the
    /// files that tell a machine what to run.
    fn callers(&self, name: &str) -> Vec<Place> {
        let mut out = Vec::new();
        for dir in self.r.packages().keys() {
            let f = dir.join("package.json");
            let source = if f == self.file { self.source.to_owned() } else { std::fs::read_to_string(&f).unwrap_or_default() };
            let Some(all) = read(&source) else { continue };
            for s in all.get("scripts").map(Item::items).unwrap_or_default() {
                for u in script::uses(s.text().unwrap_or(""), dir) {
                    if u.dir == self.dir && u.what == script::What::Script(name.to_owned()) {
                        let at = place(&source, s, &u.at);
                        out.push((f.clone(), text::range(&source, at.start, at.end)));
                    }
                }
            }
        }
        out.sort_by_key(|(f, r)| (f.clone(), r["start"]["line"].as_u64(), r["start"]["character"].as_u64()));
        let walk = ignore::WalkBuilder::new(self.dir).hidden(false).require_git(false).filter_entry(|e| e.file_name() != "node_modules" && e.file_name() != ".git").build();
        let runs = |p: &Path| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            matches!(name, "Dockerfile" | "Makefile" | "Procfile" | "justfile") || matches!(p.extension().and_then(|x| x.to_str()), Some("yml" | "yaml" | "sh" | "bash" | "md"))
        };
        // What stands in a folder is about the innermost package around it.
        let is_own = |p: &Path| p.ancestors().skip(1).find(|d| self.r.packages().contains_key(*d)) == Some(self.dir);
        let mut files: Vec<PathBuf> = walk.flatten().map(ignore::DirEntry::into_path).filter(|p| runs(p) && p.is_file() && is_own(p)).collect();
        files.sort();
        for f in files {
            let t = std::fs::read_to_string(&f).unwrap_or_default();
            for at in text::mentions(&t, name) {
                let line = t[..at].rsplit('\n').next().unwrap_or("");
                let mut before = line.split_whitespace().rev().peekable();
                before.next_if(|w| matches!(*w, "run" | "-s" | "--silent"));
                before.next_if(|w| *w == "run");
                let tool = before.next().map(|w| w.trim_start_matches(['`', '"', '\'', '(', '$']));
                // `build:all` is another one than `build`.
                let ends = !t[at + name.len()..].starts_with([':', '-', '.', '/']);
                if ends && line.ends_with(' ') && tool.is_some_and(|w| matches!(w, "npm" | "pnpm" | "yarn" | "bun")) && (line.contains("run ") || !line.contains("npm ") || matches!(name, "test" | "start")) {
                    out.push((f.clone(), text::range(&t, at, at + name.len())));
                }
            }
        }
        out
    }

    fn rename(&self, e: &Engine, at: &Thing, new: &str) -> Answer {
        let Thing::Script(s) = at else { return Err(failure("only the scripts of a package.json can be renamed")) };
        if new.is_empty() || new.contains(|c: char| c.is_whitespace() || c == '"' || c == '\\') {
            return Err(failure(format!("`{new}` can't be the name of a script")));
        }
        let scripts = self.all.get("scripts").map(Item::items).unwrap_or_default();
        if scripts.iter().any(|o| o.key == new) {
            return Err(failure(format!("there is a script `{new}` already")));
        }
        let mut places = self.references(e, at);
        places.push((self.file.to_owned(), text::range(self.source, s.key_at.start + 1, s.key_at.end - 1)));
        // Those that npm runs before and after it.
        for (before, o) in ["pre", "post"].iter().filter_map(|b| Some((b, scripts.iter().find(|o| o.key == format!("{b}{}", s.key))?))) {
            places.push((self.file.to_owned(), text::range(self.source, o.key_at.start + 1 + before.len(), o.key_at.end - 1)));
        }
        let mut changes = serde_json::Map::new();
        for (f, range) in places {
            let of = changes.entry(text::uri(&f)).or_insert_with(|| json!([]));
            of.as_array_mut().expect("it is a list").push(json!({"range": range, "newText": new}));
        }
        Ok(json!({"changes": changes}))
    }
}
