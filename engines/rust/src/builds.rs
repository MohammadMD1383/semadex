//! Further builds of the project, for other platforms or features. An index holds one build, so each has its own, with
//! a ridx of its own that answers from it. What they say is put together here.

use crate::cargo::{self, Settings};
use crate::child::{Answer, Server};
use crate::nested::{add, document_changes, first, merge_edits, start_of, uri_of, words};
use crate::{Engine, LIMIT, analyzer, failure, text};
use proc_macro2::{TokenStream, TokenTree};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};
use syn::visit::Visit;

/// Answers of all builds are one list.
const LISTS: [&str; 5] =
    ["textDocument/references", "textDocument/implementation", "callHierarchy/incomingCalls", "typeHierarchy/subtypes", "workspace/symbol"];

/// The build that compiles the place answers.
const PLACES: [&str; 10] = [
    "textDocument/definition",
    "textDocument/declaration",
    "textDocument/typeDefinition",
    "textDocument/hover",
    "textDocument/prepareRename",
    "textDocument/prepareCallHierarchy",
    "textDocument/prepareTypeHierarchy",
    "textDocument/signatureHelp",
    "callHierarchy/outgoingCalls",
    "typeHierarchy/supertypes",
];

/// A build that could not be indexed is not tried again before.
const RETRY: Duration = Duration::from_secs(20);

/// So many places that no build compiles are named.
const SHOWN: usize = 3;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
enum State {
    #[default]
    Asleep,
    Starting,
    Ready(Arc<Server>),
    Failed(String, Instant),
}

pub struct Build {
    settings: Settings,
    /// Of the folder with its index.
    name: String,
    state: Mutex<State>,
    changed: Condvar,
    asked: Mutex<Instant>,
}

impl Build {
    fn new(settings: Settings) -> Build {
        let flags = settings.flags().join("-");
        let words: Vec<&str> = flags.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let name = format!("ridx-{}", words.join("-"));
        Build { settings, name, state: Default::default(), changed: Condvar::new(), asked: Mutex::new(Instant::now()) }
    }

    fn running(&self) -> Option<Arc<Server>> {
        match &*lock(&self.state) {
            State::Ready(s) if s.alive() => Some(s.clone()),
            _ => None,
        }
    }

    fn become_(&self, s: State) {
        *lock(&self.state) = s;
        self.changed.notify_all();
    }
}

#[derive(Default)]
pub struct Builds {
    /// `None` until `Cargo.toml` is read.
    all: Mutex<Option<Vec<Arc<Build>>>>,
    stale: Mutex<bool>,
    /// The files each index leaves out, as of the time of its manifest.
    left_out: Mutex<HashMap<PathBuf, (SystemTime, Arc<Known>)>>,
}

/// What the manifest of an index tells.
#[derive(Default)]
struct Known {
    left_out: HashSet<PathBuf>,
    /// Crates that never compiled, by package and target, and whether they only lack a feature.
    unbuilt: Vec<(String, String, bool)>,
    features: HashSet<String>,
}

impl Builds {
    /// `Cargo.toml` changed. Builds that are still in it go on.
    pub fn forget(&self) {
        *lock(&self.stale) = true;
    }

    pub fn stop(&self, only_idle: bool) {
        for b in lock(&self.all).iter().flatten() {
            if only_idle && lock(&b.asked).elapsed() < analyzer::IDLE {
                continue;
            }
            let mut s = lock(&b.state);
            if let State::Ready(server) = &*s {
                server.stop();
                *s = State::Asleep;
            }
        }
    }

    pub fn notify(&self, method: &str, p: &Value) {
        for b in lock(&self.all).iter().flatten() {
            if let Some(s) = b.running() {
                s.notify(method, p.clone());
            }
        }
    }

    /// Every build's index as it is on the disk.
    fn known(&self, root: &Path, name: &str) -> Arc<Known> {
        let index = root.join("target").join(name);
        let manifest = index.join("ridx_manifest.json");
        let Ok(made) = manifest.metadata().and_then(|m| m.modified()) else { return Default::default() };
        let mut all = lock(&self.left_out);
        if let Some((at, k)) = all.get(&index)
            && *at == made
        {
            return k.clone();
        }
        let m: Value = std::fs::read(&manifest).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let list = index.join("variants").join(m["active_variant_id"].as_str().unwrap_or("")).join("untracked_sources.txt");
        let features = m["crate_features"].as_object().into_iter().flatten();
        let k = Arc::new(Known {
            left_out: std::fs::read_to_string(list).unwrap_or_default().lines().map(PathBuf::from).collect(),
            unbuilt: m["not_indexed"]
                .as_array()
                .into_iter()
                .flatten()
                // The tests in a crate are one more way to compile it.
                .filter(|n| n["tests"] != json!(true) || matches!(n["kind"].as_str(), Some("test" | "bench" | "example")))
                .filter_map(|n| {
                    Some((n["package"].as_str()?.to_owned(), n["target"].as_str()?.to_owned(), n["reason"] == json!("leftOut")))
                })
                .collect(),
            features: features
                .flat_map(|(c, l)| l.as_array().into_iter().flatten().filter_map(move |f| Some(format!("{c}/{}", f.as_str()?))))
                .collect(),
        });
        all.insert(index, (made, k.clone()));
        k
    }
}

/// What to know about an answer that lacks something.
enum Way {
    Main,
    Other(Arc<Build>, Arc<Server>),
}

/// How code that `cfg` leaves out gets into the answers.
pub const COVER: &str = " To cover another platform or other features, add them to `builds` in Cargo.toml: \
    `[workspace.metadata.semadex]`, `builds = [{ target = \"…\" }, { features = \"all\" }]`";

impl Engine {
    pub fn builds(&self) -> Vec<Arc<Build>> {
        let mut all = lock(&self.builds.all);
        let stale = std::mem::take(&mut *lock(&self.builds.stale));
        if let Some(l) = all.as_ref().filter(|_| !stale) {
            return l.clone();
        }
        let main = self.root().join("Cargo.toml");
        let found = self.workspace(&main).filter(|_| main.is_file()).map(|w| w.builds()).unwrap_or_default();
        let old = all.take().unwrap_or_default();
        let same = |b: &Settings| old.iter().find(|o| o.settings == *b).cloned();
        let found: Vec<Arc<Build>> = found.into_iter().map(|b| same(&b).unwrap_or_else(|| Arc::new(Build::new(b)))).collect();
        *all = Some(found.clone());
        found
    }

    /// Makes the index of a build, or brings it up to date, and starts its server.
    fn wake(self: &Arc<Self>, b: &Arc<Build>) {
        {
            let mut s = lock(&b.state);
            match &*s {
                State::Starting => return,
                State::Ready(server) if server.alive() => return,
                State::Failed(_, at) if at.elapsed() < RETRY => return,
                _ => *s = State::Starting,
            }
        }
        let (e, b) = (self.clone(), b.clone());
        std::thread::spawn(move || {
            let made = e.start_build(&b);
            b.become_(match made {
                Ok(s) => State::Ready(Arc::new(s)),
                // Asked again later, it may work.
                Err(why) => State::Failed(why, Instant::now()),
            });
        });
    }

    fn start_build(&self, b: &Build) -> Result<Server, String> {
        // One after the other: each compiles the whole project the first time.
        let _turn = lock(&self.turn);
        let mut rustc = cargo::command("rustup");
        rustc.args(["run", crate::TOOLCHAIN, "rustc"]);
        if let Some(why) = analyzer::library().and_then(|_| b.settings.missing(self.root(), rustc)) {
            let target = b.settings.target.as_deref().unwrap_or("");
            return Err(format!("{why} for the index; `rustup target add {target} --toolchain {}` adds it", crate::TOOLCHAIN));
        }
        let token = format!("{}/{}", crate::LOADING, b.name);
        self.progress(&token, json!({"kind": "begin", "title": format!("Indexing {}", b.settings.shown())}));
        let done = self.index(self.root(), &b.settings.flags(), &b.name, &token);
        self.progress(&token, json!({"kind": "end"}));
        let done = done.map_err(|e| e.to_string())?;
        let log = || std::fs::read_to_string(self.root().join("target").join(&b.name).join("reindex.log")).unwrap_or_default();
        if !done.success() && !self.root().join("target").join(&b.name).join("ridx_manifest.json").is_file() {
            let reason = log().lines().find(|l| l.starts_with("error")).map(|l| format!(": {l}")).unwrap_or_default();
            return Err(format!("it could not be indexed{reason}"));
        }
        let words = |e: Value| e["message"].as_str().unwrap_or("").to_owned();
        let server = self.start_ridx(self.root(), &b.name, |_, _| {}).map_err(words)?;
        let params = self.params.get().cloned().unwrap_or_default();
        server.request("initialize", params, LIMIT).map_err(words)?;
        server.notify("initialized", json!({}));
        for (f, t) in lock(&self.docs).iter() {
            let doc = json!({"uri": text::uri(f), "languageId": "rust", "version": 1, "text": t});
            server.notify("textDocument/didOpen", json!({"textDocument": doc}));
        }
        self.wait_indexed(&server, self.root(), Duration::from_secs(3600))?;
        Ok(server)
    }

    /// Starts the first indexing of all builds, so that a question finds them done.
    pub fn wake_builds(self: &Arc<Self>) {
        for b in self.builds() {
            self.wake(&b);
        }
    }

    /// The server of a build once it knows all changes.
    fn awake(self: &Arc<Self>, b: &Arc<Build>) -> Result<Arc<Server>, String> {
        *lock(&b.asked) = Instant::now();
        self.wake(b);
        let end = Instant::now() + LIMIT;
        let mut s = lock(&b.state);
        let server = loop {
            match &*s {
                State::Ready(server) => break server.clone(),
                State::Failed(why, _) => return Err(why.clone()),
                _ if Instant::now() > end => return Err("it is still being indexed; ask again in a moment".into()),
                _ => s = b.changed.wait_timeout(s, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0,
            }
        };
        drop(s);
        match self.wait_indexed(&server, self.root(), LIMIT) {
            Err(m) if !m.contains("older index") => Err(m),
            _ => Ok(server),
        }
    }

    /// Whether a question is about code that the project's builds share.
    fn concerns_builds(&self, method: &str, p: &Value) -> bool {
        let known = LISTS.contains(&method) || PLACES.contains(&method) || method == "textDocument/rename";
        if !known || self.builds().is_empty() {
            return false;
        }
        let uri = p["textDocument"]["uri"].as_str().or(p["item"]["uri"].as_str());
        // A library is in all indexes, and a symbol in none in particular.
        uri.and_then(text::path_of).and_then(|f| self.workspace(&f)).is_none_or(|w| w.root == self.root())
    }

    /// Asks the main index and those of the other builds.
    pub fn ask_builds(self: &Arc<Self>, ridx: &Server, method: &str, p: &Value) -> Answer {
        if !self.concerns_builds(method, p) {
            return ridx.request(method, p.clone(), LIMIT);
        }
        if PLACES.contains(&method) {
            return self.ask_one(ridx, method, p);
        }
        let mut ways = vec![Way::Main];
        for b in self.builds() {
            match self.awake(&b) {
                Ok(s) => ways.push(Way::Other(b, s)),
                // A rename that misses places breaks them.
                Err(why) if method == "textDocument/rename" => {
                    return Err(failure(format!("{} can't be looked at: {why}", b.settings.shown())));
                }
                Err(why) => self.left_out(&format!("{} is not in this answer: {why}", b.settings.shown())),
            }
        }
        if method == "textDocument/rename" {
            return self.rename_in(ridx, &ways, p);
        }
        let mut all = ridx.request(method, p.clone(), LIMIT)?;
        for w in &ways[1..] {
            let more = w.server(ridx).request(method, p.clone(), LIMIT)?;
            match method {
                "callHierarchy/incomingCalls" => add_calls(&mut all, more),
                "workspace/symbol" => add(&mut all, more, |s| json!([s["name"], s["location"]["uri"], s["location"]["range"]["start"]])),
                "typeHierarchy/subtypes" => add(&mut all, more, |i| json!([i["uri"], i["selectionRange"]["start"]])),
                _ => add(&mut all, more, |l| json!([uri_of(l), start_of(l)])),
            }
        }
        Ok(all)
    }

    /// The first build that compiles the file and knows an answer.
    fn ask_one(self: &Arc<Self>, ridx: &Server, method: &str, p: &Value) -> Answer {
        let file = p["textDocument"]["uri"].as_str().or(p["item"]["uri"].as_str()).and_then(text::path_of);
        let compiles = |name: &str| file.as_ref().is_none_or(|f| !self.builds.known(self.root(), name).left_out.contains(f));
        let empty = |a: &Answer| match a {
            Ok(v) => v.is_null() || v.as_array().is_some_and(Vec::is_empty),
            Err(e) => is_nothing(e),
        };
        let main = compiles("ridx");
        let mut a = if main { ridx.request(method, p.clone(), LIMIT) } else { Ok(Value::Null) };
        if !empty(&a) {
            return a;
        }
        let mut others = self.builds();
        others.sort_by_key(|b| !compiles(&b.name));
        for b in others {
            // It is only missed if nobody else knows either.
            let Ok(s) = self.awake(&b) else { continue };
            if !compiles(&b.name) {
                continue;
            }
            a = s.request(method, p.clone(), LIMIT);
            if !empty(&a) {
                return a;
            }
        }
        // The main index guesses at code that is not compiled.
        if main { a } else { ridx.request(method, p.clone(), LIMIT) }
    }

    /// Renames in every build. A place that stands for something else in another build takes that along.
    fn rename_in(&self, ridx: &Server, ways: &[Way], p: &Value) -> Answer {
        let file = Self::file_of(p)?;
        let content = self.content(&file)?;
        let name = text::word_at(&content, text::offset(&content, &p["position"])).to_owned();
        let mut edit = Value::Null;
        let mut refused = None;
        let mut asked: BTreeSet<(String, u64, u64)> = BTreeSet::new();
        let mut todo = VecDeque::from([(p["textDocument"]["uri"].clone(), p["position"].clone())]);
        let mut seen: BTreeSet<(String, u64, u64)> = BTreeSet::new();
        while let Some((uri, at)) = todo.pop_front() {
            if !asked.insert(key(&uri, &at)) {
                continue;
            }
            for w in ways {
                let ask = json!({"textDocument": {"uri": uri}, "position": at, "newName": p["newName"]});
                match w.server(ridx).request("textDocument/rename", ask, LIMIT) {
                    Ok(more) if more.is_object() => {
                        if edit.is_null() {
                            edit = more
                        } else {
                            merge_edits(&mut edit, &more)
                        }
                    }
                    Ok(_) => {}
                    Err(e) if is_nothing(&e) => refused = refused.or(Some(e)),
                    Err(e) => return Err(e),
                }
            }
            let new: Vec<(Value, Value)> = places(&edit).into_iter().filter(|(u, at)| seen.insert(key(u, at))).collect();
            for w in ways {
                let left_out = &self.builds.known(self.root(), w.index()).left_out;
                for (u, at) in &new {
                    let path = u.as_str().and_then(text::path_of);
                    if path.is_none_or(|f| left_out.contains(&f)) || !self.stands(u, at, &name) {
                        continue;
                    }
                    let ask = json!({"textDocument": {"uri": u}, "position": at});
                    let Ok(d) = w.server(ridx).request("textDocument/definition", ask, LIMIT) else { continue };
                    let (to, start) = (uri_of(first(&d)).clone(), start_of(first(&d)).clone());
                    if seen.contains(&key(&to, &start)) || asked.contains(&key(&to, &start)) || !self.stands(&to, &start, &name) {
                        continue;
                    }
                    if to.as_str().and_then(text::path_of).is_none_or(|f| self.workspace(&f).is_none()) {
                        let at = at["line"].as_u64().unwrap_or(0) + 1;
                        let file = u.as_str().and_then(text::path_of).unwrap_or_default();
                        let file = file.strip_prefix(self.root()).unwrap_or(&file).display().to_string();
                        return Err(failure(format!("Cannot rename `{name}`: in {} it is a library's at {file}:{at}", w.shown())));
                    }
                    todo.push_back((to, start));
                }
            }
        }
        match refused {
            Some(e) if edit.is_null() => Err(e),
            _ => Ok(edit),
        }
    }

    fn stands(&self, uri: &Value, at: &Value, name: &str) -> bool {
        let content = uri.as_str().and_then(text::path_of).and_then(|f| self.content(&f).ok());
        content.is_some_and(|t| t.get(text::offset(&t, at)..).is_some_and(|rest| rest.trim_start_matches("r#").starts_with(name)))
    }

    /// Whether no build compiles what stands at a place of a file, or the whole file.
    pub fn is_switched_off(&self, file: &Path, p: &Value) -> bool {
        let Ok(t) = self.content(file) else { return false };
        if self.workspace(file).is_none_or(|w| w.root != self.root()) {
            return false;
        }
        let at = text::offset(&t, &p["position"]);
        let compiles = |name: &str, target: Option<&str>| {
            let k = self.builds.known(self.root(), name);
            let here = |(from, to): (usize, usize)| (from..to).contains(&at);
            !k.left_out.contains(file) && !switched_off(&t, &self.platform(target), &k.features).into_iter().any(here)
        };
        !compiles("ridx", None) && !self.builds().iter().any(|b| compiles(&b.name, b.settings.target.as_deref()))
    }

    /// Whether `rustc` opened a file for the index, also one that a macro such as `automod::dir!` includes.
    pub fn is_opened(&self, file: &Path) -> bool {
        let made = self.root().join("target/ridx/ridx_manifest.json").metadata().and_then(|m| m.modified());
        let written = file.metadata().and_then(|m| m.modified());
        matches!((made, written), (Ok(m), Ok(w)) if w < m) && !self.builds.known(self.root(), "ridx").left_out.contains(file)
    }

    /// Whether a file was opened but not compiled: `rustc` also reads modules that a `cfg` behind a macro then leaves out.
    /// Many names are answered from the text alone, but what a method call leads to needs types.
    pub fn is_only_text(self: &Arc<Self>, ridx: &Server, file: &Path, p: &Value) -> bool {
        #[derive(Default)]
        struct Calls(Vec<usize>);
        impl<'a> Visit<'a> for Calls {
            fn visit_expr_method_call(&mut self, m: &'a syn::ExprMethodCall) {
                self.0.push(m.method.span().byte_range().start);
                syn::visit::visit_expr_method_call(self, m);
            }
        }
        let Ok(t) = self.content(file) else { return false };
        let Ok(tree) = syn::parse_file(&t) else { return false };
        let mut calls = Calls::default();
        calls.visit_file(&tree);
        let some: Vec<usize> = calls.0.iter().copied().step_by(calls.0.len() / 12 + 1).collect();
        let is_known = |at: &&usize| {
            let ask = json!({"textDocument": p["textDocument"], "position": text::position(&t, **at)});
            let to = self.ask_builds(ridx, "textDocument/definition", &ask);
            to.is_ok_and(|a| a.is_object() || a.as_array().is_some_and(|l| !l.is_empty()))
        };
        // Some have the only method of that name.
        some.len() > 2 && some.iter().filter(is_known).count() * 2 < some.len()
    }

    /// Crates whose code is in no answer, because they never compiled: either features they need are off, or they are broken.
    pub fn never_built(&self, off: bool) -> Vec<String> {
        let known = self.builds.known(self.root(), "ridx");
        let mut all: Vec<String> = known.unbuilt.iter().filter(|(.., o)| *o == off).map(|(_, t, _)| format!("`{t}`")).collect();
        all.sort();
        all.dedup();
        all
    }

    /// Says where a name stands in crates that never compiled: because features they need are `off`, or because they or what
    /// they need are broken.
    fn note_unbuilt(&self, name: &str, unbuilt: &[(String, String, bool)], off: bool, told: &BTreeSet<(String, u64, u64)>) {
        if !unbuilt.iter().any(|(.., o)| *o == off) {
            return;
        }
        let targets = crate::cargo::targets(self.root());
        let is_broken = |t: &crate::cargo::Target| unbuilt.iter().any(|(p, n, o)| *o == off && *p == t.package_name && *n == t.written);
        let mut found = Vec::new();
        for f in text::files_below(self.root()).filter(|f| f.extension().is_some_and(|e| e == "rs")) {
            let Some(package) = targets.iter().filter(|t| f.starts_with(&t.package)).max_by_key(|t| t.package.as_os_str().len()) else {
                continue;
            };
            let mut of_file = targets.iter().filter(|t| t.package == package.package && t.kind != "custom-build").peekable();
            let own = targets.iter().find(|t| t.root == f);
            if !own.map_or_else(|| of_file.peek().is_some() && of_file.all(&is_broken), is_broken) {
                continue;
            }
            let Ok(t) = self.content(&f) else { continue };
            for i in names(&t, name) {
                let at = text::position(&t, i);
                if !told.contains(&key(&json!(text::uri(&f)), &at)) {
                    found.push(format!("{}:{}", f.strip_prefix(self.root()).unwrap_or(&f).display(), at["line"].as_u64().unwrap_or(0) + 1));
                }
            }
        }
        if !found.is_empty() {
            let more = if found.len() > SHOWN { format!(" and {} more", found.len() - SHOWN) } else { String::new() };
            let places = found[..found.len().min(SHOWN)].join(", ");
            let (why, how) = if off {
                ("features they need are off", COVER)
            } else {
                ("of errors in them or in what they need", " `check --all` tells the errors")
            };
            self.left_out(&format!("`{name}` also stands in crates that were never compiled, because {why}: {places}{more}.{how}"));
        }
    }

    /// Says where the name of an item also stands in code that no build compiles, so that nobody relies on an answer
    /// that can't know about it.
    pub fn note_uncompiled(&self, method: &str, p: &Value, answer: &Value) {
        let calls = method == "callHierarchy/incomingCalls";
        if !calls && !matches!(method, "textDocument/references" | "textDocument/rename") {
            return;
        }
        let (uri, at) =
            if calls { (&p["item"]["uri"], &p["item"]["selectionRange"]["start"]) } else { (&p["textDocument"]["uri"], &p["position"]) };
        let Some(file) = uri.as_str().and_then(text::path_of) else { return };
        let Ok(content) = self.content(&file) else { return };
        let name = text::word_at(&content, text::offset(&content, at));
        if name.is_empty() || name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return;
        }
        let mut told: BTreeSet<(String, u64, u64)> = places(answer).iter().map(|(u, at)| key(u, at)).collect();
        told.extend(answer.as_array().into_iter().flatten().map(|l| key(uri_of(l), start_of(l))));
        let builds = self.builds();
        let mut known = vec![(None, self.builds.known(self.root(), "ridx"))];
        known.extend(builds.iter().map(|b| (b.settings.target.clone(), self.builds.known(self.root(), &b.name))));
        for off in [false, true] {
            self.note_unbuilt(name, &known[0].1.unbuilt, off, &told);
        }
        if calls {
            return;
        }
        let mut found: BTreeMap<PathBuf, BTreeSet<usize>> = BTreeMap::new();
        for f in text::files_below(self.root()).filter(|f| f.extension().is_some_and(|e| e == "rs")) {
            let Ok(t) = self.content(&f) else { continue };
            if words(&t, name).next().is_none() || self.workspace(&f).is_none_or(|w| w.root != self.root()) {
                continue;
            }
            let with: Vec<_> = known.iter().filter(|(_, k)| !k.left_out.contains(&f)).collect();
            let mut off: Option<Vec<(usize, usize)>> = None;
            if t.contains("cfg") {
                for (target, k) in with.iter() {
                    let here = switched_off(&t, &self.platform(target.as_deref()), &k.features);
                    off = Some(match off {
                        None => here,
                        Some(o) => o.iter().flat_map(|a| here.iter().filter_map(|b| common(*a, *b))).collect(),
                    });
                }
            }
            for i in names(&t, name) {
                let is_off = with.is_empty() || off.as_ref().is_some_and(|o| o.iter().any(|(from, to)| (*from..*to).contains(&i)));
                let at = text::position(&t, i);
                if is_off && !told.contains(&key(&json!(text::uri(&f)), &at)) {
                    found.entry(f.clone()).or_default().insert(at["line"].as_u64().unwrap_or(0) as usize + 1);
                }
            }
        }
        let all: Vec<String> = found
            .iter()
            .flat_map(|(f, lines)| lines.iter().map(move |l| format!("{}:{l}", f.strip_prefix(self.root()).unwrap_or(f).display())))
            .collect();
        if all.is_empty() {
            return;
        }
        let more = if all.len() > SHOWN { format!(" and {} more", all.len() - SHOWN) } else { String::new() };
        let (what, hint) = match builds.is_empty() {
            true => ("this build leaves", COVER),
            false => ("all builds leave", ""),
        };
        let places = all[..all.len().min(SHOWN)].join(", ");
        self.left_out(&format!("`{name}` also stands in code that {what} out, which is not covered: {places}{more}.{hint}"));
    }

    /// What `cfg` is true of a platform.
    fn platform(&self, target: Option<&str>) -> Arc<HashSet<String>> {
        let mut all = lock(&self.platforms);
        let k = target.unwrap_or("").to_owned();
        if let Some(p) = all.get(&k) {
            return p.clone();
        }
        let mut c = cargo::command("rustc");
        c.args(["--print", "cfg"]).current_dir(self.root());
        if let Some(t) = target {
            c.args(["--target", t]);
        }
        let out = c.output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let p = Arc::new(out.lines().map(str::to_owned).collect::<HashSet<_>>());
        all.insert(k, p.clone());
        p
    }
}

impl Way {
    fn server<'a>(&'a self, ridx: &'a Server) -> &'a Server {
        match self {
            Way::Main => ridx,
            Way::Other(_, s) => s,
        }
    }

    fn index(&self) -> &str {
        match self {
            Way::Main => "ridx",
            Way::Other(b, _) => &b.name,
        }
    }

    fn shown(&self) -> String {
        match self {
            Way::Main => "the main build".into(),
            Way::Other(b, _) => b.settings.shown(),
        }
    }
}

/// There is no item at the place, as far as this index knows.
pub fn is_nothing(e: &Value) -> bool {
    e["message"].as_str().is_some_and(|m| m.contains("No renameable symbol") || m.contains("no identifier found"))
}

fn key(uri: &Value, at: &Value) -> (String, u64, u64) {
    let n = |k: &str| at[k].as_u64().unwrap_or(0);
    (uri.as_str().unwrap_or("").to_owned(), n("line"), n("character"))
}

/// Where an edit changes something.
fn places(edit: &Value) -> Vec<(Value, Value)> {
    let of = |d: &Value| {
        let uri = d["textDocument"]["uri"].clone();
        d["edits"].as_array().into_iter().flatten().map(|e| (uri.clone(), e["range"]["start"].clone())).collect::<Vec<_>>()
    };
    if edit.is_object() { document_changes(edit).iter().flat_map(of).collect() } else { Vec::new() }
}

fn common(a: (usize, usize), b: (usize, usize)) -> Option<(usize, usize)> {
    let c = (a.0.max(b.0), a.1.min(b.1));
    (c.0 < c.1).then_some(c)
}

pub fn add_calls(all: &mut Value, more: Value) {
    let more = more.as_array().cloned().unwrap_or_default();
    let place = |c: &Value| json!([c["from"]["uri"], c["from"]["selectionRange"]["start"]]);
    for m in more {
        match all.as_array_mut().and_then(|l| l.iter_mut().find(|c| place(c) == place(&m))) {
            Some(c) => add(&mut c["fromRanges"], m["fromRanges"].clone(), |r| r["start"].clone()),
            None => add(all, m, place),
        }
    }
}

/// Where a name stands in the code of a file, and not in its comments or strings.
pub fn names(t: &str, name: &str) -> Vec<usize> {
    fn look(tokens: TokenStream, name: &str, out: &mut Vec<usize>) {
        for t in tokens {
            match t {
                TokenTree::Group(g) => look(g.stream(), name, out),
                TokenTree::Ident(i) if i == name => out.push(i.span().byte_range().start),
                _ => {}
            }
        }
    }
    let Ok(tokens) = t.parse() else { return words(t, name).collect() };
    let mut out = Vec::new();
    look(tokens, name, &mut out);
    out
}

/// The parts of a file that `#[cfg(…)]` takes out.
fn switched_off(t: &str, platform: &HashSet<String>, features: &HashSet<String>) -> Vec<(usize, usize)> {
    struct Find<'a> {
        platform: &'a HashSet<String>,
        features: &'a HashSet<String>,
        out: Vec<(usize, usize)>,
    }
    impl Find<'_> {
        fn look(&mut self, attrs: &[syn::Attribute], all: std::ops::Range<usize>) -> bool {
            let off = attrs.iter().filter(|a| a.path().is_ident("cfg")).any(|a| {
                let inside = a.parse_args::<syn::Meta>();
                inside.is_ok_and(|m| holds(&m, self.platform, self.features) == Some(false))
            });
            if off {
                self.out.push((all.start, all.end));
            }
            off
        }
    }
    macro_rules! nodes {
        ($($visit:ident $node:ident $attrs:expr;)*) => {
            impl<'a> Visit<'a> for Find<'_> {
                $(fn $visit(&mut self, n: &'a syn::$node) {
                    let of: fn(&syn::$node) -> &[syn::Attribute] = $attrs;
                    if !self.look(of(n), syn::spanned::Spanned::span(n).byte_range()) {
                        syn::visit::$visit(self, n);
                    }
                })*
            }
        };
    }
    nodes! {
        visit_file File |n| &n.attrs;
        visit_item Item |n| crate::moving::attributes(n);
        visit_impl_item ImplItem |n| match n {
            syn::ImplItem::Const(i) => &i.attrs,
            syn::ImplItem::Fn(i) => &i.attrs,
            syn::ImplItem::Type(i) => &i.attrs,
            syn::ImplItem::Macro(i) => &i.attrs,
            _ => &[],
        };
        visit_trait_item TraitItem |n| match n {
            syn::TraitItem::Const(i) => &i.attrs,
            syn::TraitItem::Fn(i) => &i.attrs,
            syn::TraitItem::Type(i) => &i.attrs,
            syn::TraitItem::Macro(i) => &i.attrs,
            _ => &[],
        };
        visit_local Local |n| &n.attrs;
        visit_expr_block ExprBlock |n| &n.attrs;
        visit_expr_call ExprCall |n| &n.attrs;
        visit_expr_method_call ExprMethodCall |n| &n.attrs;
        visit_expr_if ExprIf |n| &n.attrs;
        visit_expr_match ExprMatch |n| &n.attrs;
        visit_expr_return ExprReturn |n| &n.attrs;
        visit_arm Arm |n| &n.attrs;
        visit_field Field |n| &n.attrs;
        visit_field_value FieldValue |n| &n.attrs;
        visit_variant Variant |n| &n.attrs;
    }
    let Ok(file) = syn::parse_file(t) else { return Vec::new() };
    let mut f = Find { platform, features, out: Vec::new() };
    f.visit_file(&file);
    f.out
}

/// Whether a condition holds, if that is known.
fn holds(m: &syn::Meta, platform: &HashSet<String>, features: &HashSet<String>) -> Option<bool> {
    match m {
        syn::Meta::Path(p) => {
            let name = p.get_ident()?.to_string();
            match name.as_str() {
                "test" | "debug_assertions" => Some(true),
                "unix" | "windows" => Some(platform.contains(&name)),
                "miri" | "doc" | "doctest" | "loom" => Some(false),
                _ => platform.contains(&name).then_some(true),
            }
        }
        syn::Meta::NameValue(v) => {
            let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(value), .. }) = &v.value else { return None };
            let (name, value) = (v.path.get_ident()?.to_string(), value.value());
            if name == "feature" {
                // Of any crate: a file is not asked whose it is.
                return Some(features.iter().any(|f| f.split_once('/').is_some_and(|(_, f)| f == value)));
            }
            let known = platform.contains(&format!("{name}=\"{value}\""));
            (known || name.starts_with("target_")).then_some(known)
        }
        syn::Meta::List(l) => {
            let inner = l.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated).ok()?;
            let each: Vec<Option<bool>> = inner.iter().map(|m| holds(m, platform, features)).collect();
            let decided = |by: bool| if each.contains(&Some(by)) { Some(by) } else { each.iter().all(Option::is_some).then_some(!by) };
            match l.path.get_ident()?.to_string().as_str() {
                "any" => decided(true),
                "all" => decided(false),
                "not" => each.first().copied().flatten().map(|b| !b),
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_for_other_builds_is_told_apart() {
        let platform = HashSet::from(["unix".to_owned(), "target_os=\"linux\"".to_owned()]);
        let features = HashSet::from(["shop/net".to_owned()]);
        let t = "#[cfg(windows)]\nfn a() {}\n#[cfg(all(unix, not(feature = \"net\")))]\nmod b { fn c() {} }\n\
                 #[cfg(tokio_unstable)]\nfn d() {}\nfn e() {\n    #[cfg(target_os = \"macos\")]\n    f();\n    #[cfg(any(windows, feature = \"net\"))]\n    g();\n}\n";
        let off = switched_off(t, &platform, &features);
        let is_off = |w: &str| off.iter().any(|(a, b)| (*a..*b).contains(&t.find(w).unwrap()));
        let all: Vec<&str> = ["a()", "c()", "d()", "e()", "f()", "g()"].into_iter().filter(|w| is_off(w)).collect();
        assert_eq!(all, ["a()", "c()", "f()"]);
    }
}
