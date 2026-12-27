//! One running engine on one project root, and what it has been told about the files.
//!
//! Agents edit files with their own tools, so the disk is the truth. Before every query
//! `sync` looks for changes and tells the engine about them.

use crate::error::{Error, Result};
use crate::lsp::Client;
use crate::plugin::EngineSpec;
use crate::text;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

/// Documents kept open in an engine. Older ones are closed to free its memory.
const MAX_OPEN: usize = 32;

type Stamp = (i64, i64, u64, u64);

struct Doc {
    version: i64,
    text: String,
    used: Instant,
}

#[derive(Default)]
struct Files {
    seen: HashMap<PathBuf, Stamp>,
    open: HashMap<PathBuf, Doc>,
}

pub struct Session {
    pub spec: EngineSpec,
    pub root: PathBuf,
    /// Other projects of the repository whose code this one uses.
    uses: Vec<PathBuf>,
    pub client: Client,
    files: Mutex<Files>,
    pub used: Mutex<Instant>,
    /// Memory it took to load the project, in MB; 0 until that is known.
    pub loaded_mb: std::sync::atomic::AtomicU64,
    /// The files of `restart`, as they were when the engine started.
    started_with: Vec<Option<Stamp>>,
    /// What changed is more than the engine can be told, see `open_changed`.
    behind: std::sync::atomic::AtomicBool,
    /// Where the stubs this engine reads are, if it reads any.
    pub stubs_dir: Option<PathBuf>,
    pub stubs: Mutex<crate::stubs::State>,
    /// What the last check of the whole project gave by URI, with the engine's name for it: asked
    /// again, the engine says which of it still holds and works out only the rest.
    pub reports: Mutex<HashMap<String, (Value, Vec<Value>)>>,
}

/// Every file under `root` that git would show and `keep` accepts. Like git, it leaves other worktrees out.
pub fn walk(root: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let others = crate::worktrees::inside(root);
    ignore::WalkBuilder::new(root)
        .require_git(false)
        .filter_entry(move |e| {
            let is_output = e.file_type().is_some_and(|t| t.is_dir())
                && matches!(e.file_name().to_str(), Some("node_modules" | "target" | "build" | "out" | ".gradle"))
                && e.depth() > 0
                && !is_source_dir(e.path());
            !is_output && !others.iter().any(|w| w == e.path())
        })
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()) && keep(e.path()))
        .map(ignore::DirEntry::into_path)
        .collect()
}

/// The files whose changes an engine hears about: those that git would show, and what a build writes as source.
pub fn followed(root: &Path, spec: &EngineSpec) -> Vec<PathBuf> {
    let mut all = walk(root, |p| spec.watches(p));
    if !spec.generated.is_empty() {
        let written: std::collections::BTreeSet<PathBuf> = all.iter().filter(|p| spec.is_marker(p)).filter_map(|p| p.parent()).flat_map(|m| spec.generated.iter().map(|g| m.join(g))).collect();
        for dir in written.iter().filter(|d| d.is_dir()) {
            all.extend(walk_all(dir, |p| spec.watches(p)));
        }
        // Git may have it.
        all.sort();
        all.dedup();
    }
    all
}

/// `src/main/java/com/acme/build` is a package, not build output.
fn is_source_dir(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == "src")
}

/// Every file under `dir`, whatever git thinks of it.
pub fn walk_all(dir: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let files = ignore::WalkBuilder::new(dir).standard_filters(false).build().flatten();
    files.filter(|e| e.file_type().is_some_and(|t| t.is_file()) && keep(e.path())).map(ignore::DirEntry::into_path).collect()
}

pub fn stamp(p: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.mtime(), m.mtime_nsec(), m.len(), m.ino()))
}

fn read_at_start(spec: &EngineSpec, root: &Path) -> Vec<Option<Stamp>> {
    spec.restart.iter().map(|f| stamp(&root.join(f))).collect()
}

pub fn read(p: &Path) -> Result<String> {
    std::fs::read(p).map(text::decode).map_err(|e| Error::io(p.display(), e))
}

/// Problems by file.
pub type Reports = HashMap<PathBuf, Vec<Value>>;

/// What an answer tells of other files than the one asked for, such as the settings it is under.
fn related(answer: &mut Value) -> Reports {
    let Value::Object(all) = answer["relatedDocuments"].take() else { return Reports::new() };
    all.into_iter().filter_map(|(uri, mut r)| Some((text::path_of(&uri)?, serde_json::from_value(r["items"].take()).ok()?))).collect()
}

thread_local! {
    /// The engines that were told about the disk since a `OneLook` began.
    static LOOKED: std::cell::RefCell<Option<std::collections::HashSet<usize>>> = const { std::cell::RefCell::new(None) };
}

/// While it lives, this thread looks for changes on disk once. A large project takes a while to
/// look through, and one answer can take hundreds of questions.
pub struct OneLook(());

impl OneLook {
    pub fn begin() -> OneLook {
        LOOKED.set(Some(std::collections::HashSet::new()));
        OneLook(())
    }
}

impl Drop for OneLook {
    fn drop(&mut self) {
        LOOKED.set(None);
    }
}

impl Session {
    pub fn start(spec: &EngineSpec, root: &Path, uses: Vec<PathBuf>, log: std::process::Stdio) -> Result<Session> {
        // Stamped first: a change made while the engine loads is then reported to it.
        let folders = || uses.iter().map(PathBuf::as_path).chain([root]);
        let seen = folders().flat_map(|d| followed(d, spec)).filter_map(|p| stamp(&p).map(|s| (p, s))).collect();
        let started_with = read_at_start(spec, root);
        let stubs_dir = spec.stubs.is_some().then(|| crate::stubs::folder(root));
        let spec = &stubs_dir.as_ref().map_or_else(|| spec.clone(), |d| spec.with_stubs(d));
        let client = Client::start(spec, root, log)?;
        Ok(Session {
            spec: spec.clone(),
            root: root.to_owned(),
            uses,
            client,
            files: Mutex::new(Files { seen, open: HashMap::new() }),
            used: Mutex::new(Instant::now()),
            loaded_mb: Default::default(),
            started_with,
            behind: Default::default(),
            stubs_dir,
            stubs: Default::default(),
            reports: Default::default(),
        })
    }

    /// Whether the engine runs, and what it read when it started is still so.
    pub fn current(&self) -> bool {
        self.client.alive() && !self.behind.load(Relaxed) && self.started_with == read_at_start(&self.spec, &self.root)
    }

    /// Opens a file for an engine that reads the project only then, and lets it get that far.
    pub fn open_first(&self) -> Result<()> {
        if self.spec.open_first
            && let Some(p) = walk(&self.root, |p| self.spec.language_of(p).is_some()).into_iter().min()
        {
            self.open_and_wait(&p)?;
        }
        Ok(())
    }

    /// Opens a file and lets the engine read it. It has when it answers about it.
    fn open_and_wait(&self, p: &Path) -> Result<()> {
        self.open(p)?;
        if self.client.supports("documentSymbolProvider") {
            let _ = self.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(p)}}));
        }
        Ok(())
    }

    /// What went wrong and may make this engine's answers wrong.
    pub fn notices(&self) -> Vec<String> {
        let mut all = self.client.notices();
        all.extend(self.stubs.lock().unwrap().problem.clone());
        all
    }

    /// Reports files that changed, with the LSP number of the kind of change.
    pub fn tell_changed(&self, changes: &[(PathBuf, u8)]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let list: Vec<Value> = changes.iter().map(|(p, k)| json!({"uri": text::uri(p), "type": k})).collect();
        self.client.notify("workspace/didChangeWatchedFiles", json!({"changes": list}))
    }

    /// Tells the engine what changed on disk, then waits until it has caught up.
    pub fn sync(&self) -> Result<()> {
        let looked = LOOKED.with_borrow_mut(|l| l.as_mut().is_some_and(|l| !l.insert(std::ptr::from_ref(self) as usize)));
        if looked {
            return Ok(());
        }
        *self.used.lock().unwrap() = Instant::now();
        let mut f = self.files.lock().unwrap();
        let folders = self.uses.iter().chain([&self.root]);
        let now: HashMap<PathBuf, Stamp> =
            folders.flat_map(|d| followed(d, &self.spec)).filter_map(|p| stamp(&p).map(|s| (p, s))).collect();
        let mut changes = Vec::new();
        for (p, s) in &now {
            match f.seen.get(p) {
                None => changes.push((p.clone(), 1)),
                Some(old) if old != s => changes.push((p.clone(), 2)),
                _ => {}
            }
        }
        changes.extend(f.seen.keys().filter(|p| !now.contains_key(*p)).map(|p| (p.clone(), 3)));
        changes.sort();
        let folders = folders_changed(&f.seen, &now);
        f.seen = now;
        for (p, kind) in &changes {
            if *kind == 3 && f.open.remove(p).is_some() {
                self.client.notify("textDocument/didClose", json!({"textDocument": {"uri": text::uri(p)}}))?;
            } else if f.open.contains_key(p) {
                self.refresh(&mut f, p)?;
            }
        }
        self.tell_changed(&folders.into_iter().chain(changes.iter().cloned()).collect::<Vec<_>>())?;
        drop(f);
        if self.spec.open_changed {
            changes.retain(|(p, _)| self.spec.language_of(p).is_some());
            // A file that is gone can't be opened, and of many only the last would stay open.
            if changes.len() > MAX_OPEN / 2 || changes.iter().any(|(_, kind)| *kind == 3) {
                self.behind.store(true, Relaxed);
                return Ok(());
            }
            // What is open may include a file that changed, and an engine can answer about it from before
            // the change. Opened anew when it is needed, it is read anew.
            if !changes.is_empty() {
                let mut f = self.files.lock().unwrap();
                let others: Vec<PathBuf> = f.open.keys().filter(|o| !changes.iter().any(|(p, _)| p == *o)).cloned().collect();
                for p in others {
                    self.close(&mut f, &p)?;
                }
            }
            for (p, _) in &changes {
                self.open_and_wait(p)?;
            }
        }
        if !changes.is_empty() {
            self.client.catch_up();
        }
        self.client.wait_ready(Duration::from_secs(self.spec.load_timeout))
    }

    fn refresh(&self, f: &mut Files, p: &Path) -> Result<()> {
        let new = read(p)?;
        let doc = f.open.get_mut(p).expect("only called for open files");
        doc.used = Instant::now();
        if doc.text == new {
            return Ok(());
        }
        doc.version += 1;
        doc.text = new;
        self.client.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri": text::uri(p), "version": doc.version}, "contentChanges": [{"text": doc.text}]}),
        )
    }

    /// Opens a file in the engine and returns its text.
    pub fn open(&self, p: &Path) -> Result<String> {
        let mut f = self.files.lock().unwrap();
        if f.open.contains_key(p) {
            self.refresh(&mut f, p)?;
            return Ok(f.open[p].text.clone());
        }
        let content = read(p)?;
        let lang = self.spec.language_of(p).unwrap_or("plaintext");
        self.client.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": text::uri(p), "languageId": lang, "version": 1, "text": content}}),
        )?;
        f.open.insert(p.to_owned(), Doc { version: 1, text: content.clone(), used: Instant::now() });
        while f.open.len() > MAX_OPEN {
            let oldest = f.open.iter().min_by_key(|(_, d)| d.used).map(|(p, _)| p.clone()).unwrap();
            self.close(&mut f, &oldest)?;
        }
        Ok(content)
    }

    fn close(&self, f: &mut Files, p: &Path) -> Result<()> {
        f.open.remove(p);
        self.client.notify("textDocument/didClose", json!({"textDocument": {"uri": text::uri(p)}}))
    }

    /// Runs `ask` while the engine sees `draft` in place of the file on disk.
    pub fn with_draft<T>(&self, p: &Path, draft: &str, ask: impl FnOnce() -> Result<T>) -> Result<T> {
        self.with_drafts(&[(p, draft)], ask)
    }

    /// The same for several files, of which each is named once.
    pub fn with_drafts<T>(&self, drafts: &[(&Path, &str)], ask: impl FnOnce() -> Result<T>) -> Result<T> {
        for (p, _) in drafts {
            self.open(p)?;
        }
        // Held throughout, so no other query sees the drafts.
        let mut f = self.files.lock().unwrap();
        if !drafts.iter().all(|(p, _)| f.open.contains_key(*p)) {
            return Err(Error::internal("a file was closed meanwhile"));
        }
        let mut show = |p: &Path, t: &str| {
            let doc = f.open.get_mut(p).expect("looked at above");
            doc.version += 1;
            t.clone_into(&mut doc.text);
            self.client.notify(
                "textDocument/didChange",
                json!({"textDocument": {"uri": text::uri(p), "version": doc.version}, "contentChanges": [{"text": t}]}),
            )
        };
        let shown = drafts.iter().try_for_each(|(p, t)| show(p, t));
        let answer = shown.and_then(|()| ask());
        // Every file is put back, also if one can't be read any more.
        let back: Vec<Result<()>> = drafts.iter().map(|(p, _)| show(p, &read(p)?)).collect();
        back.into_iter().collect::<Result<()>>()?;
        answer
    }

    /// The change that a code action makes. An engine may compile it first.
    pub fn resolve_action(&self, action: Value) -> Result<Value> {
        self.client.request_within("codeAction/resolve", action, Duration::from_secs(self.spec.load_timeout))
    }

    pub fn query(&self, method: &str, params: Value) -> Result<Value> {
        self.client.request(method, params)
    }

    /// For a question about many files, which takes longer than others.
    pub fn query_within(&self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        self.client.request_within(method, params, limit)
    }

    /// Diagnostics of the whole project in one request, by URI. `None` if the engine can't.
    /// `files` are the ones that matter; an engine may tell about others as well. `None` stands for a
    /// file that the language's own tools ignore. `more` gets what is said about other files.
    pub fn all_diagnostics(&self, files: &[PathBuf], more: &mut Reports) -> Result<Option<HashMap<String, Option<Vec<Value>>>>> {
        if self.client.capabilities["diagnosticProvider"]["workspaceDiagnostics"] != json!(true) {
            return Ok(None);
        }
        let limit = Duration::from_secs(self.spec.load_timeout);
        let files: Vec<String> = files.iter().map(|f| text::uri(f)).collect();
        let mut reports = std::mem::take(&mut *self.reports.lock().unwrap());
        let previous: Vec<Value> = reports.iter().map(|(uri, (id, _))| json!({"uri": uri, "value": id})).collect();
        let params = json!({"previousResultIds": previous, "files": files});
        let mut r = self.client.request_within("workspace/diagnostic", params, limit)?;
        more.extend(related(&mut r));
        let mut kept = HashMap::new();
        let mut out: HashMap<String, Option<Vec<Value>>> = HashMap::new();
        for f in r["items"].as_array_mut().into_iter().flatten() {
            let Some(theirs) = f["uri"].as_str().map(str::to_owned) else { continue };
            let uri = text::own_uri(&theirs);
            let id = f["resultId"].take();
            let known = reports.remove(&theirs).filter(|_| f["kind"] == "unchanged");
            if let Some((_, items)) = known {
                out.entry(uri).or_default().get_or_insert_default().extend(items.iter().cloned());
                kept.insert(theirs, (id, items));
            } else if let Value::Array(items) = f["items"].take() {
                // A file told of twice has no single name for what was found.
                if !id.is_string() || kept.remove(&theirs).is_some() {
                    out.entry(uri).or_default().get_or_insert_default().extend(items);
                    continue;
                }
                kept.insert(theirs, (id, items.clone()));
                out.entry(uri).or_default().get_or_insert_default().extend(items);
            } else if f["kind"] == "unchanged" {
                out.entry(uri).or_default();
            }
        }
        *self.reports.lock().unwrap() = kept;
        Ok(Some(out))
    }

    /// Errors that the changes since the last check brought, by file. `None` if the engine can't tell.
    pub fn new_errors(&self, near: &Path) -> Option<Vec<(PathBuf, Vec<Value>)>> {
        if self.client.capabilities["experimental"]["newErrors"] != json!(true) || self.sync().is_err() {
            return None;
        }
        let limit = Duration::from_secs(self.spec.load_timeout);
        let r = self.client.request_within("semadex/newErrors", json!({"textDocument": {"uri": text::uri(near)}}), limit).ok()?;
        let of_file = |f: &Value| Some((text::path_of(f["uri"].as_str()?)?, f["items"].as_array()?.clone()));
        Some(r["items"].as_array()?.iter().filter_map(of_file).collect())
    }

    pub fn diagnostics(&self, p: &Path) -> Result<Vec<Value>> {
        self.diagnostics_and_more(p, &mut Reports::new())
    }

    /// `more` gets what is said about other files.
    pub fn diagnostics_and_more(&self, p: &Path, more: &mut Reports) -> Result<Vec<Value>> {
        let uri = text::uri(p);
        let list = if self.client.supports("diagnosticProvider") {
            if !self.spec.only_checks(p) {
                self.open(p)?;
            }
            // A compiler may have to build the project first.
            let limit = Duration::from_secs(self.spec.load_timeout);
            let mut r = self.client.request_within("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}), limit)?;
            more.extend(related(&mut r));
            r["items"].take()
        } else {
            // Close and open again: the push that follows is about the text we just sent.
            let seen = self.client.push_count(&uri);
            if self.files.lock().unwrap().open.remove(p).is_some() {
                self.client.notify("textDocument/didClose", json!({"textDocument": {"uri": uri}}))?;
                let _ = self.client.wait_pushed(&uri, seen, Duration::from_millis(300));
            }
            let seen = self.client.push_count(&uri);
            self.open(p)?;
            self.client.wait_pushed(&uri, seen, Duration::from_secs(30))?
        };
        Ok(match list {
            Value::Array(a) => a,
            _ => Vec::new(),
        })
    }
}

/// The outermost folders that came or went with their files, with the LSP number of the kind of change.
/// Engines may remember what is in a folder, and the files in a new one don't tell that it is there.
fn folders_changed(before: &HashMap<PathBuf, Stamp>, now: &HashMap<PathBuf, Stamp>) -> Vec<(PathBuf, u8)> {
    fn all(files: &HashMap<PathBuf, Stamp>) -> HashSet<&Path> {
        let mut folders = HashSet::new();
        for f in files.keys() {
            // What is above a known folder is known, too.
            f.ancestors().skip(1).take_while(|d| folders.insert(*d)).for_each(drop);
        }
        folders
    }
    let (before, now) = (all(before), all(now));
    let outermost = |some: &HashSet<&Path>, others: &HashSet<&Path>, kind: u8| -> Vec<(PathBuf, u8)> {
        let new = |d: &Path| some.contains(d) && !others.contains(d);
        some.iter().filter(|d| new(d) && !d.parent().is_some_and(new)).map(|d| (d.to_path_buf(), kind)).collect()
    };
    // The first files of a project don't make its own folder new.
    if before.is_empty() || now.is_empty() {
        return Vec::new();
    }
    let mut gone = outermost(&before, &now, 3);
    gone.retain(|(d, _)| !d.exists());
    gone.extend(outermost(&now, &before, 1));
    gone.sort();
    gone
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_that_come_and_go_are_told_once() {
        let files = |l: &[&str]| l.iter().map(|p| (PathBuf::from(p), (0, 0, 0, 0))).collect::<HashMap<_, _>>();
        let before = files(&["/no/app/a.py", "/no/app/parts/b.py", "/no/app/parts/deep/c.py"]);
        let now = files(&["/no/app/a.py", "/no/app/pieces/b.py", "/no/app/pieces/deep/c.py", "/no/app/pieces/d.py"]);
        assert_eq!(folders_changed(&before, &now), [("/no/app/parts".into(), 3), ("/no/app/pieces".into(), 1)]);
        assert_eq!(folders_changed(&now, &now), []);
        assert_eq!(folders_changed(&files(&[]), &now), []);
    }

    #[test]
    fn what_a_build_writes_is_followed() {
        let manifest = "schema=1\nid='x'\nname='X'\nversion='1'\n[[engine]]\nid='e'\ncommand=['e']\nlanguages={ kt='kotlin' }\nroots=['pom.xml']\nwatch=['*.java']\ngenerated=['build/generated']\n";
        let spec = crate::plugin::parse(manifest, Path::new("/p")).unwrap().engines.remove(0);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in [".gitignore", "a/pom.xml", "a/A.kt", "a/build/generated/x/B.java", "a/build/generated/x/C.kt", "a/build/generated/x/D.txt", "a/build/tmp/E.kt", "b/build/generated/F.kt"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "build\n").unwrap();
        }
        let shown: Vec<String> = followed(root, &spec).iter().map(|p| p.strip_prefix(root).unwrap().display().to_string()).collect();
        assert_eq!(shown, ["a/A.kt", "a/build/generated/x/B.java", "a/build/generated/x/C.kt", "a/pom.xml"]);
    }
}
