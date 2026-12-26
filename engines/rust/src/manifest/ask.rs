//! Questions at a place in `Cargo.toml`: what a crate is and where, who asks for a feature.

use super::{Entry, NAME, entries, feature_places, is_manifest, range};
use crate::Engine;
use crate::cargo::{self, Workspace};
use crate::child::{Answer, failure};
use crate::text;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// What a place means.
#[derive(Debug, PartialEq)]
enum Thing {
    /// By the name that the manifest gives it.
    Crate(String),
    /// A feature of the package itself, or of the crate with this name.
    Feature {
        of: Option<String>,
        name: String,
    },
    File(PathBuf),
    /// A key without more to it.
    Other,
}

/// Where the feature of a Rust file's `feature = "x"` stands, if the position is in one.
pub fn feature_at(code: &str, at: usize) -> Option<String> {
    let start = code[..at].rfind(['"', '\n']).filter(|i| code[*i..].starts_with('"'))?;
    let end = at + code[at..].find(['"', '\n']).filter(|i| code[at + i..].starts_with('"'))?;
    super::asks_feature(&code[..start]).then(|| code[start + 1..end].to_owned())
}

fn thing_at(all: &[Entry], at: usize, folder: &Path) -> Thing {
    let holds = |r: &Range<usize>| r.start <= at && at <= r.end;
    // The innermost entry at the place; a table with a header only when the place is its name.
    let Some(e) = all.iter().filter(|e| holds(e.whole.as_ref().unwrap_or(&e.at))).min_by_key(|e| e.whole.as_ref().unwrap_or(&e.at).len())
    else {
        return Thing::Other;
    };
    let on_value = holds(&e.text_at) && e.text.is_some();
    let t = e.text.clone().unwrap_or_default();
    // `[dependencies.serde]` and `serde = { features = [..] }` say of which crate the rest speaks.
    let above =
        (2..=e.path.len()).find(|n| e.path[n - 2].ends_with("dependencies") && e.path[0] != "package").map(|n| e.path[n - 1].clone());
    if let Some(name) = above {
        return match e.name() {
            "features" if e.element => Thing::Feature { of: Some(name), name: t },
            "path" if on_value => Thing::File(folder.join(t)),
            _ => Thing::Crate(name),
        };
    }
    if e.path[0] == "features" || e.name() == "required-features" {
        let name = if e.element { t.as_str() } else { e.name() };
        return match name.split_once('/') {
            Some((of, f)) => Thing::Feature { of: Some(of.trim_end_matches('?').to_owned()), name: f.to_owned() },
            None => match name.strip_prefix("dep:") {
                Some(c) => Thing::Crate(c.to_owned()),
                None => Thing::Feature { of: None, name: name.to_owned() },
            },
        };
    }
    let names_file = on_value && ["path", "readme", "license-file", "build"].contains(&e.name()) || e.element && e.path[0] == "workspace";
    if names_file && folder.join(&t).exists() { Thing::File(folder.join(t)) } else { Thing::Other }
}

/// The packages of a workspace and all it needs, as far as they are on disk.
struct Known(Value);

impl Known {
    fn new(root: &Path) -> Known {
        let o = cargo::command("cargo")
            .args(["metadata", "--all-features", "--offline", "--format-version=1", "--manifest-path"])
            .arg(root.join(NAME))
            .stderr(Stdio::null())
            .output();
        Known(o.ok().and_then(|o| serde_json::from_slice(&o.stdout).ok()).unwrap_or_default())
    }

    fn packages(&self) -> &[Value] {
        self.0["packages"].as_array().map_or(&[], Vec::as_slice)
    }

    fn by_manifest(&self, m: &Path) -> Option<&Value> {
        self.packages().iter().find(|p| p["manifest_path"].as_str().is_some_and(|p| Path::new(p) == m))
    }

    /// Packages that a manifest means by a name: more than one if they differ by platform.
    /// The main manifest of a workspace names them for its members.
    fn meant(&self, manifest: &Path, name: &str) -> Vec<&Value> {
        let named = |d: &&Value| d["rename"].as_str().or(d["name"].as_str()) == Some(name);
        let nodes = self.0["resolve"]["nodes"].as_array().map_or(&[][..], Vec::as_slice);
        let members = self.0["workspace_members"].as_array().map_or(&[][..], Vec::as_slice);
        let askers: Vec<&Value> = match self.by_manifest(manifest) {
            Some(p) if p["dependencies"].as_array().is_some_and(|d| d.iter().any(|d| named(&d))) => vec![p],
            _ => self.packages().iter().filter(|p| members.contains(&p["id"])).collect(),
        };
        let mut out: Vec<&Value> = Vec::new();
        for p in askers {
            for d in p["dependencies"].as_array().into_iter().flatten().filter(named) {
                let node = nodes.iter().find(|n| n["id"] == p["id"]);
                for r in node.and_then(|n| n["deps"].as_array()).into_iter().flatten() {
                    let found = self.packages().iter().find(|q| q["id"] == r["pkg"] && q["name"] == d["name"]);
                    out.extend(found.filter(|f| !out.iter().any(|o| o["id"] == f["id"])));
                }
            }
        }
        out
    }

    fn features_on(&self, id: &Value) -> Vec<&str> {
        let nodes = self.0["resolve"]["nodes"].as_array();
        let node = nodes.into_iter().flatten().find(|n| n["id"] == *id);
        node.and_then(|n| n["features"].as_array()).into_iter().flatten().filter_map(Value::as_str).collect()
    }
}

/// `None` when the question is not about a manifest or a feature.
pub fn asked(e: &Engine, method: &str, p: &Value) -> Option<Answer> {
    let file = Engine::file_of(p).ok()?;
    let here =
        ["textDocument/definition", "textDocument/references", "textDocument/hover", "textDocument/prepareRename", "textDocument/rename"];
    if !is_manifest(&file) {
        if !here.contains(&method) {
            return None;
        }
        let code = e.content(&file).ok()?;
        let at = text::offset(&code, &p["position"]);
        let name = feature_at(&code, at)?;
        let folder = file.ancestors().skip(1).find(|d| d.join(NAME).is_file())?;
        let w = e.workspace(&file)?;
        let manifest = folder.join(NAME);
        let start = code[..at].rfind('"').map_or(at, |i| i + 1);
        let place = range(&code, &(start..start + name.len()));
        return Some(answer(&w, &manifest, Thing::Feature { of: None, name }, place, method, p));
    }
    let answer = || -> Answer {
        let toml = e.content(&file)?;
        let all = entries(&toml);
        if method == "textDocument/documentSymbol" {
            return Ok(json!(symbols(&toml, &all)));
        }
        if !here.contains(&method) {
            return Err(failure("this works in Rust code, not in Cargo.toml"));
        }
        let at = text::offset(&toml, &p["position"]);
        let w = e.workspace(&file).ok_or_else(|| failure("this Cargo.toml is not part of the project"))?;
        let thing = thing_at(&all, at, file.parent().unwrap_or(Path::new("/")));
        let word = all.iter().filter(|e| e.at.start <= at && at <= e.at.end).min_by_key(|e| e.at.len()).map(|e| e.at.clone());
        answer(&w, &file, thing, range(&toml, &word.unwrap_or(at..at)), method, p)
    };
    Some(answer())
}

fn answer(w: &Workspace, manifest: &Path, thing: Thing, place: Value, method: &str, p: &Value) -> Answer {
    let location = |f: &Path, r: Value| json!({"uri": text::uri(f), "range": r});
    let start = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}});
    match (method, thing) {
        ("textDocument/hover", Thing::Crate(name)) => {
            let known = Known::new(&w.root);
            let all: Vec<String> = known.meant(manifest, &name).iter().map(|p| about_crate(&known, p, w)).collect();
            if all.is_empty() {
                return Err(failure(format!("Cargo has no crate for `{name}` on this machine; `cargo fetch` gets it")));
            }
            Ok(json!({"contents": {"kind": "markdown", "value": all.join("\n\n---\n\n")}, "range": place}))
        }
        ("textDocument/hover", Thing::Feature { of, name }) => {
            let known = Known::new(&w.root);
            let owners: Vec<&Value> = match &of {
                Some(c) => known.meant(manifest, c),
                None => known.by_manifest(manifest).into_iter().collect(),
            };
            let told: Vec<String> = owners.iter().filter_map(|p| about_feature(&known, p, &name)).collect();
            if told.is_empty() {
                return Ok(Value::Null);
            }
            Ok(json!({"contents": {"kind": "markdown", "value": told.join("\n\n")}, "range": place}))
        }
        ("textDocument/definition", Thing::File(f)) => Ok(json!([location(&if f.is_dir() { f.join(NAME) } else { f }, start)])),
        ("textDocument/definition", Thing::Crate(name)) => {
            let known = Known::new(&w.root);
            let mut out = Vec::new();
            let main = w.root.join(NAME);
            // `workspace = true` has its version there.
            if manifest != main
                && let Some((toml, e)) = inherited(manifest, &main, &name)
            {
                out.push(location(&main, range(&toml, &e.at)));
            }
            for p in known.meant(manifest, &name) {
                let is_lib = |t: &&Value| {
                    t["kind"]
                        .as_array()
                        .is_some_and(|k| k.iter().any(|k| k.as_str().is_some_and(|k| k.contains("lib") || k == "proc-macro")))
                };
                let lib = p["targets"].as_array().into_iter().flatten().find(is_lib).and_then(|t| t["src_path"].as_str());
                if let Some(f) = lib.or(p["manifest_path"].as_str()) {
                    out.push(location(Path::new(f), start.clone()));
                }
            }
            Ok(json!(out))
        }
        ("textDocument/definition", Thing::Feature { of, name }) => {
            let known = of.as_ref().map(|_| Known::new(&w.root));
            let manifests: Vec<PathBuf> = match (&of, &known) {
                (Some(c), Some(k)) => k.meant(manifest, c).iter().filter_map(|p| p["manifest_path"].as_str()).map(PathBuf::from).collect(),
                _ => vec![manifest.to_owned()],
            };
            let found = manifests.iter().filter_map(|m| {
                let toml = std::fs::read_to_string(m).ok()?;
                let all = entries(&toml);
                // An optional dependency is a feature too.
                let own = all.iter().find(|e| e.is_feature() && e.name() == name);
                let e = own.or_else(|| all.iter().find(|e| e.is_dependency() && e.name() == name))?;
                Some(location(m, range(&toml, &e.at)))
            });
            Ok(json!(found.collect::<Vec<_>>()))
        }
        ("textDocument/references", Thing::Feature { of, name }) => {
            let (home, places) = feature(w, manifest, of.as_deref(), &name)?;
            let declared = p["context"]["includeDeclaration"] == true;
            let all = places.iter().filter(|p| declared || !(p.declares && p.file == home));
            Ok(json!(all.map(|p| location(&p.file, p.range.clone())).collect::<Vec<_>>()))
        }
        ("textDocument/references", Thing::Crate(name)) => Ok(json!(crate_places(w, manifest, &name))),
        ("textDocument/prepareRename", Thing::Feature { name, .. }) => Ok(json!({"range": place, "placeholder": name})),
        ("textDocument/rename", Thing::Feature { of, name }) => {
            let new = p["newName"].as_str().unwrap_or("");
            let fits = |c: char| c.is_alphanumeric() || "_-+.".contains(c);
            if new.is_empty() || !new.chars().all(fits) || new.starts_with(['-', '.', '+']) {
                return Err(failure(format!("`{new}` can't be the name of a feature")));
            }
            let (home, places) = feature(w, manifest, of.as_deref(), &name)?;
            let own = std::fs::read_to_string(&home).unwrap_or_default();
            let all = entries(&own);
            if !all.iter().any(|e| e.is_feature() && e.name() == name) {
                return Err(failure(format!("`{name}` is the feature of an optional dependency and has its name")));
            }
            if name == "default" {
                return Err(failure("Cargo turns the feature `default` on by its name"));
            }
            if all.iter().any(|e| e.name() == new && (e.is_feature() || e.is_dependency())) {
                return Err(failure(format!("there is a feature or dependency `{new}` already")));
            }
            let mut changes: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for p in &places {
                let text = if p.bare_key && new.contains(['.', '+']) { format!("\"{new}\"") } else { new.to_owned() };
                changes.entry(text::uri(&p.file)).or_default().push(json!({"range": p.range, "newText": text}));
            }
            Ok(json!({"changes": changes}))
        }
        ("textDocument/prepareRename" | "textDocument/rename", Thing::Crate(_)) => {
            Err(failure("a dependency has the name of its package; `package = \"…\"` in its line gives it another one"))
        }
        ("textDocument/prepareRename" | "textDocument/rename", _) => Err(failure("only features can be renamed in Cargo.toml")),
        ("textDocument/hover", _) => Ok(Value::Null),
        _ => Ok(json!([])),
    }
}

/// The line of the workspace's manifest that a member's `workspace = true` stands for.
fn inherited(manifest: &Path, main: &Path, name: &str) -> Option<(String, Entry)> {
    let own = entries(&std::fs::read_to_string(manifest).ok()?);
    own.iter().find(|e| e.name() == "workspace" && e.path.len() > 2 && e.path[e.path.len() - 2] == name)?;
    let toml = std::fs::read_to_string(main).ok()?;
    let e = entries(&toml).into_iter().find(|e| e.path == ["workspace", "dependencies", name])?;
    Some((toml, e))
}

fn list(v: &[&str]) -> String {
    v.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")
}

fn about_crate(known: &Known, p: &Value, w: &Workspace) -> String {
    let get = |k: &str| p[k].as_str().unwrap_or("");
    let mut out = format!("**{} {}**", get("name"), get("version"));
    if !get("description").is_empty() {
        out.push_str(&format!("\n\n{}", get("description").split_whitespace().collect::<Vec<_>>().join(" ")));
    }
    let on = known.features_on(&p["id"]);
    let all: Vec<&str> = p["features"].as_object().into_iter().flatten().map(|(k, _)| k.as_str()).collect();
    let (used, idle): (Vec<&str>, Vec<&str>) = all.iter().filter(|f| **f != "default").partition(|f| on.contains(f));
    let default: Vec<&str> = p["features"]["default"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut say = |what: &str, value: String| {
        if !value.is_empty() {
            out.push_str(&format!("\n\n{what}: {value}"));
        }
    };
    say("Features on", list(&used));
    say("Features off", list(&idle));
    say("Default features", list(&default));
    say("License", get("license").to_owned());
    say("Needs Rust", get("rust_version").to_owned());
    say("Repository", get("repository").to_owned());
    say(
        "Documentation",
        if get("documentation").is_empty() && p["source"].is_string() {
            format!("https://docs.rs/{}/{}", get("name"), get("version"))
        } else {
            get("documentation").to_owned()
        },
    );
    let folder = Path::new(get("manifest_path")).parent().unwrap_or(Path::new(""));
    say("Folder", folder.strip_prefix(&w.root).map_or(folder, |f| f).display().to_string());
    out
}

fn about_feature(known: &Known, p: &Value, name: &str) -> Option<String> {
    let brings: Vec<&str> = p["features"][name].as_array()?.iter().filter_map(Value::as_str).collect();
    let is_default = p["features"]["default"].as_array().is_some_and(|d| d.iter().any(|d| d == name));
    let mut out = format!("**feature `{name}`** of {} {}", p["name"].as_str()?, p["version"].as_str()?);
    out.push_str(&if brings.is_empty() { "\n\nTurns nothing else on.".into() } else { format!("\n\nTurns on: {}", list(&brings)) });
    if is_default {
        out.push_str("\n\nOn by default.");
    }
    // The comment above it is all the documentation a feature has.
    let toml = std::fs::read_to_string(p["manifest_path"].as_str()?).ok()?;
    let e = entries(&toml).into_iter().find(|e| e.is_feature() && e.name() == name);
    let above: Vec<&str> = e
        .map(|e| toml[..e.at.start].lines().rev().take_while(|l| l.starts_with('#')).map(|l| l.trim_start_matches('#').trim()).collect())
        .unwrap_or_default();
    if !above.is_empty() {
        out.push_str(&format!("\n\n{}", above.into_iter().rev().collect::<Vec<_>>().join("\n")));
    }
    if known.features_on(&p["id"]).contains(&name) && p["source"].is_string() {
        out.push_str("\n\nIt is on here.");
    }
    Some(out)
}

struct Place {
    file: PathBuf,
    range: Value,
    declares: bool,
    bare_key: bool,
}

/// All places in the workspace that name a feature, and the manifest that has it.
fn feature(w: &Workspace, manifest: &Path, of: Option<&str>, name: &str) -> Result<(PathBuf, Vec<Place>), Value> {
    let known = Known::new(&w.root);
    let owner = match of {
        Some(c) => known.meant(manifest, c).first().copied(),
        None => known.by_manifest(manifest),
    };
    let owner = owner.ok_or_else(|| failure("Cargo can't say whose feature this is; `check` tells what is wrong"))?;
    let home = PathBuf::from(owner["manifest_path"].as_str().unwrap_or(""));
    let folder = home.parent().unwrap_or(Path::new("/")).to_owned();
    let mut out = Vec::new();
    let mut manifests: Vec<PathBuf> =
        cargo::packages(&w.root).iter().filter_map(|p| p["manifest_path"].as_str()).map(PathBuf::from).collect();
    let main = w.root.join(NAME);
    if !manifests.contains(&main) {
        manifests.push(main);
    }
    if !manifests.contains(&home) {
        manifests.insert(0, home.clone());
    }
    for m in &manifests {
        let Ok(toml) = std::fs::read_to_string(m) else { continue };
        for e in entries(&toml) {
            // `on` ends where the name does, so the last one is it.
            let (declares, t) = match (e.is_feature(), &e.text) {
                (true, _) => (true, e.name().to_owned()),
                (_, Some(t)) if e.element => (false, t.clone()),
                _ => continue,
            };
            let means = match thing_at(std::slice::from_ref(&e), e.at.start, &folder) {
                Thing::Feature { of: None, name: n } => n == name && *m == home,
                Thing::Feature { of: Some(c), name: n } => n == name && known.meant(m, &c).iter().any(|p| p["id"] == owner["id"]),
                _ => false,
            };
            if !means {
                continue;
            }
            let written = &toml[e.at.clone()];
            let quotes = usize::from(written.starts_with(['"', '\'']));
            // Escapes in a name would be odd.
            if written.len() != t.len() + 2 * quotes {
                continue;
            }
            let end = e.at.end - quotes;
            out.push(Place { file: m.clone(), range: range(&toml, &(end - name.len()..end)), declares, bare_key: declares && quotes == 0 });
        }
    }
    if folder.starts_with(&w.root) {
        out.extend(feature_places(&folder, name).into_iter().map(|(file, code, at)| Place {
            file,
            range: range(&code, &at),
            declares: false,
            bare_key: false,
        }));
    }
    Ok((home, out))
}

/// Where a workspace names a crate: in manifests, and in the paths of the packages that need it.
fn crate_places(w: &Workspace, manifest: &Path, name: &str) -> Vec<Value> {
    let known = Known::new(&w.root);
    let ids: Vec<&Value> = known.meant(manifest, name).iter().map(|p| &p["id"]).collect();
    let mut out = Vec::new();
    let main = w.root.join(NAME);
    let mut manifests: Vec<PathBuf> =
        cargo::packages(&w.root).iter().filter_map(|p| p["manifest_path"].as_str()).map(PathBuf::from).collect();
    if !manifests.contains(&main) {
        manifests.push(main);
    }
    for m in &manifests {
        let Ok(toml) = std::fs::read_to_string(m) else { continue };
        let mut names: Vec<String> = Vec::new();
        for e in entries(&toml).iter().filter(|e| e.is_dependency()) {
            let means = if ids.is_empty() { e.name() == name } else { known.meant(m, e.name()).iter().any(|p| ids.contains(&&p["id"])) };
            if means {
                out.push(json!({"uri": text::uri(m), "range": range(&toml, &e.at)}));
                let in_code = e.name().replace('-', "_");
                if !names.contains(&in_code) {
                    names.push(in_code);
                }
            }
        }
        let Some(folder) = m.parent().filter(|_| !names.is_empty()) else { continue };
        for f in text::files_below(folder).filter(|f| f.extension().is_some_and(|e| e == "rs")) {
            if f.ancestors().skip(1).find(|d| d.join(NAME).is_file()) != Some(folder) {
                continue;
            }
            let Ok(code) = std::fs::read_to_string(&f) else { continue };
            for n in &names {
                for (i, _) in code.match_indices(n.as_str()).filter(|(i, _)| is_crate(&code, *i, n)) {
                    out.push(json!({"uri": text::uri(&f), "range": range(&code, &(i..i + n.len()))}));
                }
            }
        }
    }
    out
}

/// Whether a word in Rust code starts a path or is imported whole, outside comments.
fn is_crate(code: &str, at: usize, name: &str) -> bool {
    let (before, after) = (&code[..at], &code[at + name.len()..]);
    let line = &before[before.rfind('\n').map_or(0, |i| i + 1)..];
    if before.ends_with(text::is_name_char) || after.starts_with(text::is_name_char) || line.contains("//") {
        return false;
    }
    let inner = before.strip_suffix("::");
    if let Some(b) = inner {
        // `::serde::x` yes, `a::serde::x` no.
        return after.starts_with("::") && !b.ends_with(|c: char| text::is_name_char(c) || c == '>');
    }
    let import = line.trim_start().trim_start_matches("pub ");
    after.starts_with("::") || ["use ", "extern crate "].contains(&import) && after.trim_start().starts_with([';', ' ', 'a'])
}

/// Tables and their keys, for an outline.
fn symbols(toml: &str, all: &[Entry]) -> Vec<Value> {
    let mut out: Vec<(Vec<String>, Value)> = Vec::new();
    let heads: Vec<usize> = all.iter().filter(|e| e.whole.is_none()).map(|e| e.at.start).collect();
    for e in all.iter().filter(|e| !e.element) {
        let at = range(toml, &e.at);
        match &e.whole {
            // Nested values are in the detail.
            Some(whole) => {
                let Some((_, parent)) = out.iter_mut().rev().find(|(p, _)| e.path.starts_with(p)) else {
                    continue;
                };
                let depth = parent["depth"].as_u64().unwrap_or(0) as usize;
                if e.path.len() != depth + 1 {
                    continue;
                }
                let value = toml[e.at.end..whole.end].split_once('=').map_or("", |(_, v)| v);
                let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
                let short: String = value.chars().take(100).collect();
                let kind = if e.is_dependency() {
                    4
                } else if e.is_feature() {
                    17
                } else {
                    20
                };
                let item = json!({"name": e.name(), "kind": kind, "detail": if short.len() < value.len() { short + "…" } else { short }, "range": range(toml, whole), "selectionRange": at});
                parent["children"].as_array_mut().expect("made below").push(item);
            }
            None => {
                // `[target.'cfg(unix)'.dependencies]` has three names on one line.
                let line = |i: usize| toml[..i].rfind('\n');
                out.retain(|(p, v)| {
                    !(e.path.starts_with(p) && line(text::offset(toml, &v["selectionRange"]["start"])) == line(e.at.start))
                });
                let next = heads.iter().find(|h| line(**h) > line(e.at.start)).map_or(toml.len(), |h| line(*h).unwrap_or(0));
                let whole = range(toml, &(line(e.at.start).map_or(0, |i| i + 1)..next.max(e.at.end)));
                let v = json!({"name": e.path.join("."), "kind": 2, "range": whole, "selectionRange": at, "children": [], "depth": e.path.len()});
                out.push((e.path.clone(), v));
            }
        }
    }
    out.into_iter()
        .map(|(_, mut v)| {
            v.as_object_mut().expect("made above").shift_remove("depth");
            v
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOML: &str = "[package]\nname = \"a\"\n\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n\n[features]\nfast = [\"serde/rc\", \"dep:serde\", \"small\"]\nsmall = []\n";

    #[test]
    fn places_have_a_meaning() {
        let all = entries(TOML);
        let at = |w: &str| thing_at(&all, TOML.find(w).unwrap() + 1, Path::new("/nowhere"));
        let feature = |of: Option<&str>, name: &str| Thing::Feature { of: of.map(str::to_owned), name: name.into() };
        assert_eq!(at("serde ="), Thing::Crate("serde".into()));
        assert_eq!(at("version"), Thing::Crate("serde".into()));
        assert_eq!(at("\"derive"), feature(Some("serde"), "derive"));
        assert_eq!(at("\"serde/rc"), feature(Some("serde"), "rc"));
        assert_eq!(at("\"dep:serde"), Thing::Crate("serde".into()));
        assert_eq!(at("\"small"), feature(None, "small"));
        assert_eq!(at("fast"), feature(None, "fast"));
        assert_eq!(at("name"), Thing::Other);
    }

    #[test]
    fn features_are_found_in_code() {
        let code = "#[cfg(all(feature = \"fast\", unix))]\nlet feature_x = \"fast\";";
        assert_eq!(feature_at(code, code.find("fast").unwrap() + 2).as_deref(), Some("fast"));
        assert_eq!(feature_at(code, code.rfind("fast").unwrap() + 2), None);
        assert_eq!(feature_at(code, 3), None);
    }

    #[test]
    fn crates_start_paths() {
        for (code, yes) in [
            ("serde::x", true),
            ("a::serde::x", false),
            ("::serde::x", true),
            ("use serde;", true),
            ("let serde = 1", false),
            ("// serde::x", false),
            ("my_serde::x", false),
        ] {
            assert_eq!(is_crate(code, code.find("serde").unwrap(), "serde"), yes, "{code}");
        }
    }

    #[test]
    fn the_outline_has_tables_and_keys() {
        let s = symbols(TOML, &entries(TOML));
        let names: Vec<(&str, usize)> = s.iter().map(|s| (s["name"].as_str().unwrap(), s["children"].as_array().unwrap().len())).collect();
        assert_eq!(names, [("package", 1), ("dependencies", 1), ("features", 2)]);
        assert_eq!(s[1]["children"][0]["detail"], "{ version = \"1\", features = [\"derive\"] }");
    }
}
