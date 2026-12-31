//! `semadex run api-diff`: what a change breaks for those who use a library, or what a new version of a library breaks
//! here.

use crate::api::{Api, Data, Docs, Function, Id, Item, Place, Shape, What};
use crate::{Answer, Engine, cargo, failure, nested, text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// So many changes of one level are printed; the data has all.
const PRINTED: usize = 60;
const PLACES: usize = 5;
const LOST: &str = "no longer has `";
/// What code asks for without writing the trait's name.
const UNSAID: [(&str, &[&str]); 5] = [
    ("From", &["from", "into"]),
    ("Into", &["into"]),
    ("TryFrom", &["try_from", "try_into"]),
    ("FromStr", &["parse", "from_str"]),
    ("AsRef", &["as_ref"]),
];
const ALWAYS: [&str; 24] = [
    "Clone",
    "Copy",
    "Debug",
    "Display",
    "Default",
    "Send",
    "Sync",
    "Unpin",
    "PartialEq",
    "Eq",
    "PartialOrd",
    "Ord",
    "Hash",
    "Iterator",
    "IntoIterator",
    "Deref",
    "DerefMut",
    "Index",
    "Error",
    "Read",
    "Write",
    "Fn",
    "Future",
    "Drop",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    /// Code that calls or names it doesn't compile.
    Callers,
    /// A type that implements it doesn't compile.
    Implementors,
    Maybe,
    Deprecated,
    Added,
}

const LEVELS: [(Level, &str, &str); 5] = [
    (Level::Callers, "breaks_callers", "breaks code that uses it"),
    (Level::Implementors, "breaks_implementors", "breaks types that implement it"),
    (Level::Maybe, "maybe", "may matter"),
    (Level::Deprecated, "deprecated", "deprecated now"),
    (Level::Added, "added", "added"),
];

#[derive(Clone, Debug)]
struct Change {
    level: Level,
    name: String,
    what: String,
    /// In the old version.
    place: Option<Place>,
}

struct Diff<'a> {
    old: &'a Api,
    found: Vec<Change>,
}

fn last(path: &str) -> &str {
    path.trim_end_matches('!').rsplit("::").next().unwrap_or(path)
}

fn parent(path: &str) -> &str {
    path.rsplit_once("::").map_or("", |p| p.0)
}

impl Diff<'_> {
    fn all(old: &Api, new: &Api) -> Vec<Change> {
        let mut d = Diff { old, found: Vec::new() };
        // One item can be reached by several paths. It is told once, by the shortest.
        let mut told: HashSet<(&Id, &Id)> = HashSet::new();
        let mut gone: Vec<&str> = Vec::new();
        let mut gone_items: HashSet<&Id> = HashSet::new();
        let mut ways: HashMap<&Id, Vec<&str>> = HashMap::new();
        old.iter().for_each(|(p, i)| ways.entry(&i.id).or_default().push(p));
        for (path, a) in by_length(old) {
            match new.get(path) {
                Some(b) => {
                    if told.insert((&a.id, &b.id)) {
                        d.item(path, a, b);
                    }
                }
                None => {
                    // What stood in it is gone too.
                    if gone.iter().any(|g| path.strip_prefix(g).is_some_and(|r| r.starts_with("::"))) {
                        continue;
                    }
                    gone.push(path);
                    if let Some(p) = ways[&a.id].iter().filter(|p| new.contains_key(**p)).min_by_key(|p| p.len()) {
                        d.add(Level::Callers, path, a, format!("is not there any more; `{p}` still is"));
                        continue;
                    }
                    if !gone_items.insert(&a.id) {
                        continue;
                    }
                    let in_kind = old.get(parent(path)).map(|p| &p.what);
                    if let (Some(What::Trait(_)), What::Associated(..)) = (in_kind, &a.what) {
                        d.add(Level::Implementors, path, a, format!("the {} is gone", a.what.title()));
                        continue;
                    }
                    // Methods can come from a trait, or by `Deref`, which this doesn't see.
                    let same =
                        new.iter().filter(|(p, b)| last(p) == last(path) && b.what.title() == a.what.title() && !old.contains_key(*p));
                    let hint = same.min_by_key(|(p, _)| p.len()).map_or(String::new(), |(p, _)| format!("; there is `{p}`"));
                    d.add(Level::Callers, path, a, format!("the {} is gone{hint}", a.what.title()));
                }
            }
        }
        let mut fresh: Vec<&str> = Vec::new();
        let mut fresh_items: HashSet<&Id> = HashSet::new();
        for (path, b) in by_length(new).into_iter().filter(|(p, _)| !old.contains_key(*p)) {
            if fresh.iter().any(|g| path.strip_prefix(g).is_some_and(|r| r.starts_with("::"))) {
                continue;
            }
            fresh.push(path);
            if !fresh_items.insert(&b.id) {
                continue;
            }
            let level = match (new.get(parent(path)).map(|p| &p.what), &b.what) {
                (Some(What::Trait(t)), What::Function(f)) if !f.has_body && !t.sealed => Level::Implementors,
                (Some(What::Trait(t)), What::Associated(_, _, false)) if !t.sealed => Level::Implementors,
                _ => Level::Added,
            };
            let what = if level == Level::Added { b.what.title().to_owned() } else { format!("the {} has to be defined", b.what.title()) };
            // Who implements the trait has to act.
            let place = old.get(parent(path)).and_then(|i| i.place.clone());
            d.found.push(Change { level, name: path.to_owned(), what, place });
        }
        d.found
    }

    fn add(&mut self, level: Level, name: &str, old: &Item, what: impl Into<String>) {
        self.found.push(Change { level, name: name.to_owned(), what: what.into(), place: old.place.clone() });
    }

    fn item(&mut self, path: &str, a: &Item, b: &Item) {
        if b.deprecated && !a.deprecated {
            self.add(Level::Deprecated, path, a, "");
        }
        match (&a.what, &b.what) {
            (What::Function(x), What::Function(y)) => {
                let within = self.old.get(parent(path)).map(|p| &p.what);
                let of_trait = matches!(within, Some(What::Trait(t)) if !t.sealed);
                self.function(path, a, x, y, of_trait);
            }
            (What::Data(x), What::Data(y)) => self.data(path, a, x, y),
            (What::Trait(x), What::Trait(y)) => {
                for k in y.above.keys().filter(|k| !x.above.contains_key(*k) && !y.sealed) {
                    self.add(Level::Implementors, path, a, format!("needs `{}` too", y.above[k]));
                }
                for k in x.above.keys().filter(|k| !y.above.contains_key(*k)) {
                    self.add(Level::Callers, path, a, format!("no longer means `{}` too", x.above[k]));
                }
                if x.for_objects && !y.for_objects {
                    self.add(Level::Callers, path, a, "`dyn` is no longer possible with it");
                }
                if x.is_unsafe != y.is_unsafe {
                    self.add(
                        Level::Implementors,
                        path,
                        a,
                        if y.is_unsafe { "is `unsafe` to implement now" } else { "is no longer `unsafe` to implement" },
                    );
                }
            }
            (What::Value(j, s, v), What::Value(k, t, w)) if j == k => {
                if s != t {
                    self.add(Level::Callers, path, a, format!("is `{}`, was `{}`", t.shown, s.shown));
                } else if v != w && !v.is_empty() && !w.is_empty() {
                    self.add(Level::Maybe, path, a, format!("is `{w}`, was `{v}`"));
                }
            }
            (What::Associated(j, s, was), What::Associated(k, t, is)) if j == k => {
                for x in t.keys().filter(|x| !s.contains_key(*x)) {
                    self.add(Level::Implementors, path, a, format!("needs `{}` now", t[x]));
                }
                for x in s.keys().filter(|x| !t.contains_key(*x)) {
                    self.add(Level::Callers, path, a, format!("no longer means `{}`", s[x]));
                }
                if *was && !*is {
                    self.add(Level::Implementors, path, a, "has no default any more");
                }
            }
            (What::Passed, _) | (_, What::Passed) | (What::Module, What::Module) | (What::Macro(_), What::Macro(_)) => {}
            (What::Other(x), What::Other(y)) if x == y => {}
            (x, y) => self.add(Level::Callers, path, a, format!("is a {} now, was a {}", y.title(), x.title())),
        }
    }

    fn function(&mut self, path: &str, at: &Item, a: &Function, b: &Function, of_trait: bool) {
        let mut said: Vec<(Level, String)> = Vec::new();
        if a.receiver != b.receiver {
            let word = |r: &Option<String>| r.as_ref().map_or("no `self`".to_owned(), |r| format!("`{r}`"));
            let same = |x: &str, y: &str| a.receiver.as_deref() == Some(x) && b.receiver.as_deref() == Some(y);
            // A place that can be changed can also be looked at.
            let level = if same("&mut self", "&self") { Level::Maybe } else { Level::Callers };
            said.push((level, format!("takes {} now, was {}", word(&b.receiver), word(&a.receiver))));
        }
        let (n, m) = (a.parameters.len(), b.parameters.len());
        if n == m {
            for ((name, x), (_, y)) in a.parameters.iter().zip(&b.parameters).filter(|(x, y)| x.1 != y.1) {
                let level = if y.is_open() { Level::Maybe } else { Level::Callers };
                said.push((level, format!("`{name}` takes `{}`, was `{}`", y.shown, x.shown)));
            }
        } else {
            let list = |f: &Function| f.parameters.iter().map(|(n, t)| format!("{n}: {}", t.shown)).collect::<Vec<_>>().join(", ");
            said.push((Level::Callers, format!("takes `({})`, was `({})`", list(b), list(a))));
        }
        if a.gives != b.gives {
            let level = if a.gives.is_open() && !a.gives.key.starts_with('#') { Level::Maybe } else { Level::Callers };
            said.push((level, format!("gives `{}`, was `{}`", b.gives.shown, a.gives.shown)));
        }
        if a.is_const && !b.is_const {
            said.push((Level::Callers, "is no longer `const`".into()));
        }
        if a.is_unsafe != b.is_unsafe {
            let (level, what) = if b.is_unsafe { (Level::Callers, "is `unsafe` now") } else { (Level::Maybe, "is no longer `unsafe`") };
            said.push((level, what.into()));
        }
        if a.is_async != b.is_async {
            said.push((Level::Callers, if b.is_async { "is `async` now" } else { "is no longer `async`" }.into()));
        }
        if a.generics.len() != b.generics.len() {
            let list = |f: &Function| if f.generics.is_empty() { "none".to_owned() } else { format!("`<{}>`", f.generics.join(", ")) };
            // Only calls with `::<..>` notice.
            said.push((Level::Maybe, format!("generics are {}, were {}", list(b), list(a))));
        } else {
            said.extend(bounds(&a.bounds, &b.bounds));
        }
        if of_trait && a.has_body && !b.has_body {
            said.push((Level::Implementors, "has no default any more".into()));
        }
        said.into_iter().for_each(|(l, w)| self.add(l, path, at, w));
    }

    fn data(&mut self, path: &str, at: &Item, a: &Data, b: &Data) {
        if a.kind != b.kind {
            self.add(Level::Callers, path, at, format!("is a {} now, was a {}", b.kind, a.kind));
            return;
        }
        self.fields(path, at, a, b);
        for (name, x) in &a.variants {
            match b.variants.iter().find(|v| v.0 == *name) {
                Some((_, y)) => self.fields(&format!("{path}::{name}"), at, x, y),
                None => self.add(Level::Callers, &format!("{path}::{name}"), at, "the variant is gone"),
            }
        }
        for (name, _) in b.variants.iter().filter(|v| !a.variants.iter().any(|x| x.0 == v.0)) {
            let full = format!("{path}::{name}");
            if a.non_exhaustive {
                self.found.push(Change { level: Level::Added, name: full, what: "variant".into(), place: None });
            } else {
                self.add(Level::Callers, &full, at, "new variant, which a `match` without `_` has to handle");
            }
        }
        if a.generics != b.generics {
            self.add(Level::Callers, path, at, format!("needs {} generics, was {}", b.generics, a.generics));
        } else {
            bounds(&a.bounds, &b.bounds).into_iter().for_each(|(l, w)| self.add(l, path, at, w));
        }
        for (k, t) in a.traits.iter().filter(|(k, _)| !b.traits.contains_key(*k)) {
            let rare = matches!(k.as_str(), "UnwindSafe" | "RefUnwindSafe" | "Freeze" | "StructuralPartialEq" | "UnsafeUnpin");
            // `PartialEq<str>` for one type can have become one for many.
            let wider = b.traits.keys().any(|n| n.split('<').next() == k.split('<').next() && n.contains('#'));
            if !rare {
                self.add(if wider { Level::Maybe } else { Level::Callers }, path, at, format!("{LOST}{t}`"));
            }
        }
    }

    /// Of a struct or a variant.
    fn fields(&mut self, path: &str, at: &Item, a: &Data, b: &Data) {
        if b.non_exhaustive && !a.non_exhaustive {
            let what = if a.kind == "enum" {
                "a `match` needs `_` now (`#[non_exhaustive]`)"
            } else {
                "can't be written or taken apart whole any more (`#[non_exhaustive]`)"
            };
            self.add(Level::Callers, path, at, what);
        }
        let could_write = !a.hides && !a.non_exhaustive && a.kind != "enum";
        if a.shape != b.shape && (could_write || !a.fields.is_empty()) {
            let word = |s| match s {
                Shape::Unit => "no fields",
                Shape::Tuple => "fields without names",
                Shape::Plain => "fields with names",
            };
            self.add(Level::Callers, path, at, format!("has {} now, had {}", word(b.shape), word(a.shape)));
            return;
        }
        for (name, x) in &a.fields {
            match b.fields.iter().find(|f| f.0 == *name) {
                Some((_, y)) if x != y => {
                    self.add(Level::Callers, &format!("{path}.{name}"), at, format!("is `{}`, was `{}`", y.shown, x.shown))
                }
                Some(_) => {}
                None => self.add(Level::Callers, &format!("{path}.{name}"), at, "the field is gone or private now"),
            }
        }
        let new: Vec<&(String, _)> = b.fields.iter().filter(|f| !a.fields.iter().any(|x| x.0 == f.0)).collect();
        if could_write && (b.hides || !new.is_empty()) {
            let what = new.iter().map(|f| format!("`{}`", f.0)).collect::<Vec<_>>().join(", ");
            let what = if what.is_empty() { "private fields".to_owned() } else { what };
            self.add(Level::Callers, path, at, format!("new: {what}, which code that writes or takes apart all of it lacks"));
        } else {
            for f in new {
                self.found.push(Change { level: Level::Added, name: format!("{path}.{}", f.0), what: "field".into(), place: None });
            }
        }
    }
}

/// What callers have to fulfil now.
fn bounds(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> Vec<(Level, String)> {
    let new = b.iter().filter(|(k, _)| !a.contains_key(*k) && !k.contains(": ?")).map(|(_, s)| format!("needs `{s}` now"));
    let gone = a.iter().filter(|(k, _)| !b.contains_key(*k) && k.contains(": ?")).map(|(_, s)| format!("no longer allows `{s}`"));
    new.chain(gone).map(|w| (Level::Callers, w)).collect()
}

fn by_length(api: &Api) -> Vec<(&str, &Item)> {
    let mut all: Vec<(&str, &Item)> = api.iter().map(|(p, i)| (p.as_str(), i)).collect();
    all.sort_by_key(|(p, _)| (p.matches("::").count(), *p));
    all
}

struct Side {
    title: String,
    /// By the crate's name.
    apis: BTreeMap<String, Api>,
    features: BTreeMap<String, BTreeSet<String>>,
    /// Version of Rust that is needed.
    rust: Option<String>,
    installed: bool,
}

/// Where what is compared is kept: `target/semadex/api`.
struct Room<'a> {
    e: &'a Engine,
    root: PathBuf,
    at: PathBuf,
}

/// The packages in what `cargo metadata` says.
fn packages(meta: &Value) -> &[Value] {
    meta["packages"].as_array().map_or(&[], Vec::as_slice)
}

fn library(p: &Value) -> Option<&str> {
    let is = |t: &&Value| {
        t["kind"].as_array().is_some_and(|k| k.iter().any(|k| k.as_str().is_some_and(|k| k.ends_with("lib") || k == "proc-macro")))
    };
    p["targets"].as_array()?.iter().find(is)?["name"].as_str()
}

fn features_of(p: &Value) -> BTreeSet<String> {
    p["features"].as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect()
}

impl Room<'_> {
    fn cargo(&self, at: &Path) -> Command {
        let mut c = cargo::command("rustup");
        c.args(["run", crate::TOOLCHAIN, "cargo"]).current_dir(at).env("CARGO_TARGET_DIR", self.at.join("target"));
        c
    }

    fn metadata(&self, at: &Path, more: &[&str]) -> Result<Value, Value> {
        let o = self.cargo(at).args(["metadata", "--format-version=1"]).args(more).output();
        let o = o.map_err(|e| failure(format!("cargo can't be started: {e}")))?;
        if !o.status.success() {
            return Err(failure(first_error(&String::from_utf8_lossy(&o.stderr))));
        }
        serde_json::from_slice(&o.stdout).map_err(|e| failure(e.to_string()))
    }

    /// What rustdoc says about packages, given as cargo names them, with the crate's name for each.
    fn docs(&self, at: &Path, wanted: &[(String, String)], flags: &[String]) -> Result<Vec<(String, Value)>, Value> {
        for (_, krate) in wanted {
            let _ = std::fs::remove_file(self.at.join(format!("target/doc/{krate}.json")));
        }
        let mut c = self.cargo(at);
        c.args(["doc", "--no-deps", "--lib", "--color=never"]).args(flags);
        wanted.iter().for_each(|(p, _)| {
            c.args(["-p", p]);
        });
        // The JSON is for tools and may change with each version, so rustdoc asks for a nightly compiler. This one is pinned.
        // By name: with it on for all, build scripts take the compiler for a nightly one.
        let named: Vec<&str> = wanted.iter().map(|w| w.1.as_str()).collect();
        c.env("RUSTC_BOOTSTRAP", named.join(",")).env("RUSTDOCFLAGS", "-Zunstable-options --output-format=json --cap-lints=allow");
        let o = c.stdout(Stdio::null()).output().map_err(|e| failure(format!("cargo can't be started: {e}")))?;
        if !o.status.success() {
            return Err(failure(first_error(&String::from_utf8_lossy(&o.stderr))));
        }
        let read = |(_, krate): &(String, String)| {
            let f = self.at.join(format!("target/doc/{krate}.json"));
            let t = std::fs::read(&f).map_err(|e| failure(format!("rustdoc wrote nothing about `{krate}`: {e}")))?;
            Ok((krate.clone(), serde_json::from_slice(&t).map_err(|e| failure(format!("{}: {e}", f.display())))?))
        };
        wanted.iter().map(read).collect()
    }

    /// The API of some packages, with what they pass on from other crates.
    fn apis(&self, at: &Path, wanted: Vec<(String, String)>, meta: &Value, flags: &[String]) -> Result<BTreeMap<String, Api>, Value> {
        let names: Vec<String> = wanted.iter().map(|w| w.1.clone()).collect();
        let mut all = self.docs(at, &wanted, flags)?;
        let mut asked: BTreeSet<String> = names.iter().cloned().collect();
        for _ in 0..3 {
            let d = Docs::new(std::mem::take(&mut all));
            let found: Vec<(String, (Api, BTreeSet<String>))> = names.iter().map(|n| (n.clone(), d.api(n))).collect();
            let missing: BTreeSet<&String> = found.iter().flat_map(|(_, (_, m))| m).filter(|m| !asked.contains(*m)).collect();
            let more: Vec<(String, String)> = missing
                .iter()
                .filter_map(|m| {
                    let p = packages(meta).iter().find(|p| library(p).is_some_and(|l| l.replace('-', "_") == **m))?;
                    Some((format!("{}@{}", p["name"].as_str()?, p["version"].as_str()?), (*m).clone()))
                })
                .collect();
            asked.extend(missing.into_iter().cloned());
            // Without them those names are only known to be passed on.
            let docs = if more.is_empty() { None } else { self.docs(at, &more, &[]).ok() };
            let Some(docs) = docs else { return Ok(found.into_iter().map(|(n, (a, _))| (n, a)).collect()) };
            all = d.into_all();
            all.extend(docs);
        }
        let d = Docs::new(all);
        Ok(names.iter().map(|n| (n.clone(), d.api(n).0)).collect())
    }

    /// A version from the registry, with the features that the project uses.
    fn version(&self, name: &str, version: &str, features: Option<&BTreeSet<String>>) -> Result<Side, Value> {
        let at = self.at.join(format!("{name}-{}", version.replace(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-', "_")));
        let write = |features: &[String]| -> std::io::Result<()> {
            std::fs::create_dir_all(at.join("src"))?;
            std::fs::write(at.join("src/lib.rs"), "")?;
            let list = features.iter().map(|f| format!("{f:?}")).collect::<Vec<_>>().join(", ");
            let default = if self::is_default(features) { "true" } else { "false" };
            let text = format!(
                "[package]\nname = \"semadex-compares\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[workspace]\n\n[dependencies.x]\npackage = {name:?}\nversion = \"={version}\"\ndefault-features = {default}\nfeatures = [{list}]\n"
            );
            std::fs::write(at.join("Cargo.toml"), text)
        };
        let failed = |e: std::io::Error| failure(format!("{}: {e}", at.display()));
        write(&[]).map_err(failed)?;
        let meta = self.metadata(&at, &[]).map_err(|e| failure(format!("{name} {version}: {}", e["message"].as_str().unwrap_or(""))))?;
        let find = |meta: &Value| packages(meta).iter().find(|p| p["name"] == name && p["version"] == version).cloned();
        let p = find(&meta).ok_or_else(|| failure(format!("there is no version {version} of `{name}`; write it whole, such as 1.2.3")))?;
        let has = features_of(&p);
        let mut on: Vec<String> =
            features.map_or_else(|| has.iter().filter(|f| *f == "default").cloned().collect(), |f| f.intersection(&has).cloned().collect());
        // Features that a dependency turns on by its own name can't be asked for when they are hidden.
        on.retain(|f| !f.contains('/'));
        write(&on).map_err(failed)?;
        let meta = self.metadata(&at, &[])?;
        let krate = library(&p).ok_or_else(|| failure(format!("`{name}` is a program without a library")))?.replace('-', "_");
        let apis = self.apis(&at, vec![(format!("{name}@{version}"), krate)], &meta, &[])?;
        let rust = p["rust_version"].as_str().map(str::to_owned);
        Ok(Side { title: format!("{name} {version}"), apis, features: BTreeMap::from([(name.to_owned(), has)]), rust, installed: false })
    }

    /// The libraries of the project itself, as they stand in a folder.
    fn own(&self, at: &Path, title: String) -> Result<Side, Value> {
        let meta = self.metadata(at, &[])?;
        let members: HashSet<&str> = meta["workspace_members"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let of: Vec<&Value> = packages(&meta)
            .iter()
            .filter(|p| {
                p["id"].as_str().is_some_and(|i| members.contains(i))
                    && p["publish"].as_array().is_none_or(|l| !l.is_empty())
                    && library(p).is_some()
            })
            .collect();
        let wanted: Vec<(String, String)> = of
            .iter()
            .filter_map(|p| Some((format!("{}@{}", p["name"].as_str()?, p["version"].as_str()?), library(p)?.replace('-', "_"))))
            .collect();
        if wanted.is_empty() {
            return Err(failure(format!("{title}: there is no library that others could use")));
        }
        let flags = self.e.workspace(&self.root.join("Cargo.toml")).map(|w| w.settings().flags()).unwrap_or_default();
        let flags: Vec<String> = flags.into_iter().filter(|f| !f.starts_with("--target")).collect();
        let apis =
            self.apis(at, wanted, &meta, &flags).map_err(|e| failure(format!("{title}: {}", e["message"].as_str().unwrap_or(""))))?;
        let features = of.iter().filter_map(|p| Some((p["name"].as_str()?.to_owned(), features_of(p)))).collect();
        let rust = of.iter().filter_map(|p| p["rust_version"].as_str()).max_by_key(|v| numbers(v)).map(str::to_owned);
        Ok(Side { title, apis, features, rust, installed: false })
    }

    fn commit(&self, commit: &str) -> Result<Side, Value> {
        let at = self.at.join("commit");
        let _ = std::fs::remove_dir_all(&at);
        std::fs::create_dir_all(&at).map_err(|e| failure(format!("{}: {e}", at.display())))?;
        let tar = at.with_extension("tar");
        let top = git(&self.root, &["rev-parse", "--show-toplevel"])?;
        git(Path::new(&top), &["archive", "--format=tar", "-o", &tar.display().to_string(), commit])?;
        let o = Command::new("tar").arg("-xf").arg(&tar).arg("-C").arg(&at).stdin(Stdio::null()).output();
        let _ = std::fs::remove_file(&tar);
        if !o.is_ok_and(|o| o.status.success()) {
            return Err(failure(format!("the files of {commit} can't be written to {}", at.display())));
        }
        let top_canon = crate::text::canonical(Path::new(&top)).unwrap_or_else(|_| PathBuf::from(&top));
        let below = crate::text::canonical(&self.root).ok().and_then(|r| r.strip_prefix(&top_canon).map(Path::to_owned).ok()).unwrap_or_default();
        let own = at.join(below);
        let lock = own.join("Cargo.lock");
        if !lock.exists() {
            let _ = std::fs::copy(self.root.join("Cargo.lock"), &lock);
        }
        self.own(&own, commit.to_owned())
    }
}

fn is_default(features: &[String]) -> bool {
    features.iter().any(|f| f == "default")
}

/// `1.70` before `1.101`.
fn numbers(v: &str) -> Vec<u32> {
    v.split('.').map_while(|n| n.parse().ok()).collect()
}

fn first_error(said: &str) -> String {
    let from = if said.starts_with("error") { 0 } else { said.find("\nerror").unwrap_or(0) };
    said[from..].trim().lines().take(12).collect::<Vec<_>>().join("\n").trim_start_matches("error: ").to_owned()
}

fn git(at: &Path, args: &[&str]) -> Result<String, Value> {
    let o = Command::new("git").arg("-C").arg(at).args(args).stdin(Stdio::null()).output();
    let o = o.map_err(|e| failure(format!("git can't be started: {e}")))?;
    if !o.status.success() {
        return Err(failure(format!("git: {}", String::from_utf8_lossy(&o.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_owned())
}

/// `semadex run api-diff [NAME@VERSION [NAME@VERSION] | COMMIT] [--used] [--all] [--fail-on breaking]`.
pub fn run(e: &Arc<Engine>, p: &Value) -> Answer {
    let args: Vec<&str> = p["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let cwd = Path::new(p["cwd"].as_str().unwrap_or("/"));
    let (mut names, mut only_used, mut everything, mut fails) = (Vec::new(), false, false, false);
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        match *a {
            "--used" => only_used = true,
            "--all" => everything = true,
            "--fail-on" if rest.next() == Some(&"breaking") => fails = true,
            "--fail-on" => return Err(failure("`--fail-on` takes only `breaking`")),
            "--json" | "--yaml" => return Err(failure(format!("`{a}` goes before the task: `semadex {a} run ..`"))),
            a if a.starts_with('-') => return Err(failure(format!("no option `{a}`; there are --used, --all and --fail-on breaking"))),
            a => names.push(a),
        }
    }
    let w = e
        .workspace(&cwd.join("Cargo.toml"))
        .or_else(|| e.workspace(&e.root().join("Cargo.toml")))
        .ok_or_else(|| failure("there is no Cargo project here"))?;
    let room = Room { e, root: w.root.clone(), at: w.root.join("target/semadex/api") };
    std::fs::create_dir_all(&room.at).map_err(|x| failure(format!("{}: {x}", room.at.display())))?;
    let version = |a: &str| a.split_once('@').map(|(n, v)| (n.trim().to_owned(), v.trim().trim_start_matches('=').to_owned()));
    let (old, new) = match names[..] {
        [] => {
            let tag = git(&w.root, &["describe", "--tags", "--abbrev=0"]).unwrap_or_else(|_| "HEAD".into());
            (room.commit(&tag)?, room.own(&w.root, "the files here".into())?)
        }
        [one] => match version(one) {
            Some((name, to)) => {
                let (from, on) = installed(&w.root, &name)?;
                if from == to {
                    return Err(failure(format!("{name} {to} is the version that is installed here")));
                }
                let mut old = room.version(&name, &from, Some(&on))?;
                old.installed = true;
                (old, room.version(&name, &to, Some(&on))?)
            }
            None => {
                git(&w.root, &["rev-parse", "--verify", "--quiet", &format!("{one}^{{commit}}")])
                    .map_err(|_| failure(format!("`{one}` is no commit; write `name@1.2.3` for another version of a crate")))?;
                (room.commit(one)?, room.own(&w.root, "the files here".into())?)
            }
        },
        [a, b] => match (version(a), version(b)) {
            (Some((n, v)), Some((m, u))) => (room.version(&n, &v, None)?, room.version(&m, &u, None)?),
            (None, None) => (room.commit(a)?, room.commit(b)?),
            _ => return Err(failure("compare two versions of a crate, or two commits")),
        },
        _ => return Err(failure("compare what? At most two versions")),
    };

    let mut changes = around(&old, &new);
    for (krate, a) in &old.apis {
        match new.apis.get(krate) {
            Some(b) => changes.extend(Diff::all(a, b)),
            None => changes.push(Change { level: Level::Callers, name: krate.clone(), what: "the library is gone".into(), place: None }),
        }
    }
    for krate in new.apis.keys().filter(|k| !old.apis.contains_key(*k)) {
        changes.push(Change { level: Level::Added, name: krate.clone(), what: "library".into(), place: None });
    }
    let mut uses = if old.installed { used_places(e, &changes)? } else { HashMap::new() };
    if old.installed {
        uses.extend(
            changes
                .iter()
                .filter_map(|c| Some((c.name.clone(), asked_features(&w.root, c.name.split_once('/')?))))
                .filter(|u| !u.1.is_empty()),
        );
    }
    let breaks = changes.iter().any(|c| c.level <= Level::Implementors && (!only_used || uses.contains_key(&c.name)));
    let (text, data) = told(&old, &new, &changes, &uses, only_used, everything);
    Ok(json!({"ok": !(fails && breaks), "text": text, "data": data}))
}

/// Version and features of a crate as the project has it.
fn installed(root: &Path, name: &str) -> Result<(String, BTreeSet<String>), Value> {
    let o = cargo::command("cargo").args(["metadata", "--format-version=1"]).current_dir(root).output();
    let meta: Value = o.ok().and_then(|o| serde_json::from_slice(&o.stdout).ok()).unwrap_or_default();
    let all: Vec<&Value> = packages(&meta).iter().filter(|p| p["name"] == name).collect();
    if all.is_empty() {
        return Err(failure(format!(
            "`{name}` is not among the crates of this project; name two versions, as in `{name}@1.0.0 {name}@2.0.0`"
        )));
    }
    // The one that the project itself asks for, if several are there.
    let nodes = meta["resolve"]["nodes"].as_array().cloned().unwrap_or_default();
    let members = meta["workspace_members"].as_array().cloned().unwrap_or_default();
    let direct = |p: &&&Value| {
        nodes.iter().any(|n| members.contains(&n["id"]) && n["dependencies"].as_array().is_some_and(|d| d.contains(&p["id"])))
    };
    let p = all.iter().find(direct).unwrap_or(&all[0]);
    if !p["source"].as_str().is_some_and(|s| s.starts_with("registry+") || s.starts_with("sparse+")) {
        return Err(failure(format!(
            "`{name}` comes from a folder or from git here; name two versions, as in `{name}@1.0.0 {name}@2.0.0`"
        )));
    }
    let features = nodes.iter().find(|n| n["id"] == p["id"]).map(|n| n["features"].clone()).unwrap_or_default();
    let features = features.as_array().into_iter().flatten().filter_map(|f| f.as_str().map(str::to_owned)).collect();
    Ok((p["version"].as_str().unwrap_or("").to_owned(), features))
}

/// The manifests that turn a feature of a crate on.
fn asked_features(root: &Path, (name, feature): (&str, &str)) -> Vec<String> {
    let asks = |p: &Value| {
        let of = p["dependencies"].as_array().into_iter().flatten().filter(|d| d["name"] == name);
        of.flat_map(|d| d["features"].as_array().into_iter().flatten()).any(|f| f == feature)
    };
    let file = |p: &Value| Some(Path::new(p["manifest_path"].as_str()?).strip_prefix(root).ok()?.display().to_string());
    cargo::packages(root).iter().filter(|p| asks(p)).filter_map(file).collect()
}

/// What `Cargo.toml` tells users.
fn around(old: &Side, new: &Side) -> Vec<Change> {
    let mut out = Vec::new();
    let mut add = |level, name: String, what: String| out.push(Change { level, name, what, place: None });
    let version = |r: &Option<String>| r.as_deref().map(numbers).unwrap_or_default();
    if version(&new.rust) > version(&old.rust) {
        let was = old.rust.as_ref().map_or("not said before".to_owned(), |r| format!("was {r}"));
        add(Level::Maybe, "Rust".into(), format!("{} is needed now, {was}", new.rust.as_deref().unwrap_or("")));
    }
    for (package, a) in &old.features {
        let Some(b) = new.features.get(package) else { continue };
        a.difference(b).for_each(|f| add(Level::Callers, format!("{package}/{f}"), "the feature is gone".into()));
        b.difference(a).for_each(|f| add(Level::Added, format!("{package}/{f}"), "feature".into()));
    }
    out
}

/// Where the project uses what changed, by the name of the change.
fn used_places(e: &Arc<Engine>, changes: &[Change]) -> Result<HashMap<String, Vec<String>>, Value> {
    let mut words: HashSet<String> = HashSet::new();
    for f in text::files_below(e.root()).filter(|f| f.extension().is_some_and(|x| x == "rs")) {
        if let Ok(t) = e.content(&f) {
            words.extend(t.split(|c: char| !text::is_name_char(c)).filter(|w| !w.is_empty()).map(str::to_owned));
        }
    }
    let ask = json!({"textDocument": {"uri": text::uri(&e.root().join("Cargo.toml"))}});
    e.prepare(e.ridx()?, "textDocument/references", &ask)?;
    let mut known: HashMap<(Place, String), Vec<String>> = HashMap::new();
    let mut out = HashMap::new();
    for c in changes.iter().filter(|c| c.level != Level::Added) {
        let Some(place) = &c.place else { continue };
        // A new method of a trait concerns who implements the trait, a field or variant who uses the type.
        let own = c.name.rsplit(['.', ':']).next().unwrap_or("").trim_end_matches('!');
        let Ok(content) = std::fs::read_to_string(&place.0) else { continue };
        let start = text::offset(&content, &json!({"line": place.1 - 1, "character": place.2 - 1}));
        let is_word = |i: usize, w: &str| {
            let after = content[i + w.len()..].chars().next();
            !content[..i].ends_with(text::is_name_char) && !after.is_some_and(text::is_name_char)
        };
        let find = |w: &str| content[start..].match_indices(w).map(|(i, _)| start + i).find(|i| is_word(*i, w));
        let above = parent(&c.name.replace('.', "::")).rsplit("::").next().unwrap_or("").to_owned();
        let head = content[start..].find(['{', ';']).map_or(content.len(), |i| start + i);
        // The place is that of the item itself, or of what it is in.
        let is_own = find(own).is_some_and(|i| i < head);
        let name = if is_own { own } else { above.as_str() };
        if !words.contains(name) || !words.contains(own) && c.level == Level::Callers && !c.what.starts_with("new") {
            continue;
        }
        if let Some(t) = c.what.strip_prefix(LOST) {
            let t = t.split(['<', '`']).next().unwrap_or("");
            let by = UNSAID.iter().find(|u| u.0 == t).map_or(&[][..], |u| u.1);
            if !ALWAYS.contains(&t) && !words.contains(t) && !by.iter().any(|w| words.contains(*w)) {
                continue;
            }
        }
        let Some(at) = find(name) else { continue };
        let found = known.entry((place.clone(), own.to_owned())).or_insert_with(|| {
            // A field or a variant, by its own declaration below.
            let at = if is_own { at } else { find(own).filter(|_| !c.what.starts_with("new")).unwrap_or(at) };
            let implements = c.level == Level::Implementors;
            let method = if implements { "textDocument/implementation" } else { "textDocument/references" };
            let ask = json!({"textDocument": {"uri": text::uri(&place.0)}, "position": text::position(&content, at), "context": {"includeDeclaration": false}});
            let r = e.asked(method, ask).unwrap_or_default();
            let mut all: BTreeSet<(String, u64)> = BTreeSet::new();
            for l in r.as_array().into_iter().flatten() {
                let Some(f) = nested::uri_of(l).as_str().and_then(text::path_of) else { continue };
                if let Ok(rel) = f.strip_prefix(e.root()) {
                    all.insert((rel.display().to_string(), nested::start_of(l)["line"].as_u64().unwrap_or(0) + 1));
                }
            }
            all.into_iter().map(|(f, l)| format!("{f}:{l}")).collect()
        });
        if !found.is_empty() {
            out.insert(c.name.clone(), found.clone());
        }
    }
    Ok(out)
}

fn told(
    old: &Side,
    new: &Side,
    changes: &[Change],
    uses: &HashMap<String, Vec<String>>,
    only_used: bool,
    everything: bool,
) -> (String, Value) {
    let none = Vec::new();
    let used = |c: &Change| uses.get(&c.name).unwrap_or(&none);
    let looked = old.installed;
    let mut text = vec![format!("{} → {}", old.title, new.title)];
    let mut data = serde_json::Map::new();
    data.insert("old".into(), json!(old.title));
    data.insert("new".into(), json!(new.title));
    for (level, id, title) in LEVELS {
        let mut list: Vec<&Change> = changes.iter().filter(|c| c.level == level && (!only_used || !used(c).is_empty())).collect();
        let row = |c: &&Change| {
            let mut v = json!({"name": c.name, "what": c.what});
            if looked && level != Level::Added {
                v["used_in"] = json!(used(c));
            }
            v
        };
        data.insert(id.into(), list.iter().map(row).collect());
        if list.is_empty() {
            continue;
        }
        if level == Level::Added && !everything {
            text.push(format!("\n{title}: {}; --all lists them", list.len()));
            continue;
        }
        list.sort_by_key(|c| (used(c).is_empty(), c.name.contains('/')));
        let in_use = list.iter().filter(|c| !used(c).is_empty()).count();
        let of = if looked && level != Level::Added && !only_used { format!(", {in_use} used here") } else { String::new() };
        text.push(format!("\n{title}: {}{of}", list.len()));
        let most = if everything { usize::MAX } else { PRINTED.max(in_use) };
        for c in list.iter().take(most) {
            text.push(format!("  {}  {}", c.name, c.what).trim_end().to_owned());
            let at = used(c);
            if !at.is_empty() {
                let more = if at.len() > PLACES { format!(" and {} more", at.len() - PLACES) } else { String::new() };
                let what = if c.what.starts_with(LOST) { "the type is used in" } else { "used in" };
                text.push(format!("      {what} {}{more}", at[..at.len().min(PLACES)].join(", ")));
            }
        }
        if list.len() > most {
            text.push(format!("  … and {} more; --all lists them", list.len() - most));
        }
    }
    if text.len() == 1 {
        text.push(if only_used && looked { "nothing that changed is used here" } else { "nothing changed for those who use it" }.into());
    }
    if only_used && !looked {
        text.push("only for `name@version` it is known what your code uses of it".into());
    }
    (text.join("\n"), data.into())
}
