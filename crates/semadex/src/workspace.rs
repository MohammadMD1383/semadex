//! A project folder: which engines apply to it, and how names and positions are resolved.

use crate::error::{Error, Kind, Result};
use crate::memory::{self, Use};
use crate::plugin::{EngineSpec, Plugin, TaskSpec};
use crate::session::{self, Session};
use crate::text;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub struct Workspace {
    pub root: PathBuf,
    pub plugins: Vec<Plugin>,
    pub plugin_problems: Vec<String>,
    sessions: Mutex<Vec<Arc<Session>>>,
    /// Held while an engine starts, so two queries don't start it twice.
    starting: Mutex<()>,
    /// By engine, for those that serve all roots of a project together.
    common_roots: Mutex<HashMap<String, PathBuf>>,
    /// `engines_below`, for the many questions of one command.
    below: Mutex<Option<(std::time::Instant, Vec<String>)>>,
    log: Option<PathBuf>,
    failures: Mutex<Vec<String>>,
    /// Written while an engine is shown text that is not on disk, read by every other query.
    pub drafts: RwLock<()>,
}

/// A place in a file. `line` is 0-based and `character` counts UTF-16 units.
#[derive(Debug, Clone)]
pub struct Place {
    pub path: PathBuf,
    pub line: usize,
    pub character: usize,
}

/// Two places in a file, as line and UTF-16 column.
#[derive(Debug)]
pub struct Range {
    pub path: PathBuf,
    pub start: (usize, usize),
    pub end: (usize, usize),
}

/// The folder a command works on: the git checkout, else the outermost folder with a root marker.
pub fn find_root(from: &Path, plugins: &[Plugin]) -> PathBuf {
    let marked = |d: &Path| plugins.iter().flat_map(|p| &p.engines).flat_map(|e| &e.roots).any(|r| d.join(r).exists());
    from.ancestors()
        .find(|d| d.join(".git").exists())
        .or_else(|| from.ancestors().filter(|d| marked(d)).last())
        .unwrap_or(from)
        .to_owned()
}

/// Whether a folder has a build that Gradle or Maven runs.
fn has_build(dir: &Path) -> bool {
    ["pom.xml", "settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"].iter().any(|f| dir.join(f).exists())
}

fn has_project(p: &Plugin, dir: &Path) -> bool {
    p.engines.iter().any(|e| e.roots.iter().any(|r| dir.join(r).exists()))
}

fn is_root_of(spec: &EngineSpec, f: &Path) -> bool {
    f.file_name().and_then(|n| n.to_str()).is_some_and(|n| spec.roots.iter().any(|r| r == n))
}

impl Workspace {
    pub fn new(root: PathBuf, log: Option<PathBuf>) -> Workspace {
        let (plugins, plugin_problems) = crate::plugin::discover();
        Workspace { root, plugins, plugin_problems, sessions: Default::default(), starting: Default::default(), common_roots: Default::default(), below: Default::default(), log, failures: Default::default(), drafts: Default::default() }
    }

    pub fn sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().clone()
    }

    /// Stops engines that are stuck, and those unused for `idle`, which gives their memory back.
    pub fn stop_idle(&self, idle: Duration) {
        for s in self.sessions().iter().filter(|s| s.client.stuck()) {
            eprintln!("stopped the engine `{}`: it does not come back from a question that nobody waits for any more", s.spec.id);
            s.client.kill();
        }
        let mut all = self.sessions.lock().unwrap();
        let (keep, stop): (Vec<_>, Vec<_>) = std::mem::take(&mut *all).into_iter().partition(|s| {
            // More than one owner means a query is running on it.
            s.client.alive() && (Arc::strong_count(s) > 1 || s.used.lock().unwrap().elapsed() < idle)
        });
        *all = keep;
        drop(all);
        drop(stop);
    }

    /// Stops every engine, also one that is at work. It would go on alone when this process ends.
    pub fn stop_all(&self) {
        for s in std::mem::take(&mut *self.sessions.lock().unwrap()) {
            if Arc::strong_count(&s) > 1 {
                s.client.kill();
            }
        }
    }

    /// Stops engines while all of them together use more than `limit` MB, or those of all projects do. `note` is where
    /// this process tells the others what its engines use.
    pub fn save_memory(&self, limit: u64, note: &Path) {
        let mut all = self.sessions.lock().unwrap();
        let others = memory::other_notes(note);
        loop {
            let used: Vec<Use> = all
                .iter()
                .map(|s| {
                    // More than one owner means a query is running on it.
                    let busy = Arc::strong_count(s) > 1 || s.client.loading().is_some();
                    let mb = memory::of_tree(s.client.pid());
                    if !busy {
                        let _ = s.loaded_mb.compare_exchange(0, mb, Relaxed, Relaxed);
                    }
                    Use { mb, loaded_mb: s.loaded_mb.load(Relaxed), idle_secs: s.used.lock().unwrap().elapsed().as_secs(), busy }
                })
                .collect();
            let (own, shared) = (memory::to_stop(&used, limit), memory::to_yield(&used, &others, limit));
            let Some(i) = own.or(shared) else { return memory::write_note(note, &used) };
            let s = all.remove(i);
            let of = if own.is_some() { "for all" } else { "for the engines of all projects" };
            eprintln!("stopped the engine `{}`, which used {} MB: the limit {of} is {limit} MB", s.spec.id, used[i].mb);
        }
    }

    /// The file itself, where a project has another one of this repository as a link among its packages.
    pub fn real(&self, p: PathBuf) -> PathBuf {
        if !p.starts_with(&self.root) {
            return p;
        }
        crate::platform::canonical(&p).ok().filter(|r| r.starts_with(&self.root)).unwrap_or(p)
    }

    pub fn shown(&self, p: &Path) -> String {
        crate::platform::slash(p.strip_prefix(&self.root).unwrap_or(p))
    }

    pub fn resolve_path(&self, given: &str, cwd: &Path) -> Result<PathBuf> {
        let g = Path::new(given);
        let tries = if g.is_absolute() { vec![g.to_owned()] } else { vec![cwd.join(g), self.root.join(g)] };
        let found = tries.iter().find_map(|t| crate::platform::canonical(t).ok().filter(|c| c.is_file()));
        let path = found.ok_or_else(|| Error::not_found(format!("no such file: {given}")))?;
        // What is asked here would be answered for the files of this one.
        match crate::worktrees::inside(&self.root).into_iter().filter(|w| path.starts_with(w)).max() {
            Some(w) => Err(Error::usage(format!("{given} is in another worktree of this repository; ask in that one: `-C {}`, or `project` through MCP", w.display()))),
            None => Ok(path),
        }
    }

    fn engine_root(&self, spec: &EngineSpec, file: &Path) -> PathBuf {
        match self.marked_root(spec, file) {
            Some(root) if spec.together && root != self.root => self.common_root(spec, root),
            root => root.unwrap_or(&self.root).to_owned(),
        }
    }

    /// Where the engine that answers a task runs: the one that serves all roots of the project, if it has such a one.
    pub fn root_for_tasks(&self, spec: &EngineSpec) -> PathBuf {
        let has_mark = |d: &Path| spec.roots.iter().any(|r| d.join(r).exists());
        if !spec.together || has_mark(&self.root) {
            return self.root.clone();
        }
        let first = crate::session::walk(&self.root, |p| p.file_name().is_some_and(|n| spec.roots.iter().any(|r| n == r.as_str()))).into_iter().next();
        first.and_then(|f| Some(self.common_root(spec, f.parent()?))).unwrap_or_else(|| self.root.clone())
    }

    /// The innermost folder with all roots of the project for this engine, `root` among them.
    fn common_root(&self, spec: &EngineSpec, root: &Path) -> PathBuf {
        let mut known = self.common_roots.lock().unwrap();
        if let Some(c) = known.get(&spec.id).filter(|c| root.starts_with(c)) {
            return c.clone();
        }
        let mut common = root.to_owned();
        for marker in crate::session::walk(&self.root, |p| p.file_name().is_some_and(|n| spec.roots.iter().any(|r| n == r.as_str()))) {
            while !marker.starts_with(&common) {
                common.pop();
            }
        }
        known.insert(spec.id.clone(), common.clone());
        common
    }

    fn marked_root<'a>(&self, spec: &EngineSpec, file: &'a Path) -> Option<&'a Path> {
        file.ancestors()
            .skip(1)
            .take_while(|d| d.starts_with(&self.root))
            .filter(|d| spec.roots.iter().any(|r| d.join(r).exists()))
            .last()
    }

    /// The projects of this repository that have an engine of their own for this language, each with those among them
    /// that it depends on.
    fn projects(&self, spec: &EngineSpec) -> Vec<(PathBuf, Vec<PathBuf>)> {
        // One is known by its folder, as in `path = "../core"`, or by its name.
        let named = regex_lite::Regex::new(r#"(?m)^\s*"?name"?\s*[:=]\s*["']([^"'\s]+)["']"#).expect("valid");
        let mut all: Vec<(PathBuf, Vec<String>, String)> = Vec::new();
        for f in session::walk(&self.root, |f| is_root_of(spec, f)) {
            let root = self.engine_root(spec, &f);
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            let name = named.captures(&text).filter(|_| f.parent() == Some(&root)).map(|c| c[1].to_owned());
            if let Some((_, names, texts)) = all.iter_mut().find(|(r, ..)| *r == root) {
                names.extend(name);
                texts.push_str(&text);
            } else {
                let folder = root.file_name().and_then(|n| n.to_str()).map(str::to_owned);
                all.push((root, folder.into_iter().chain(name).collect(), text));
            }
        }
        let uses = |text: &str, names: &[String]| text.lines().any(|l| names.iter().any(|n| text::find_word(l, n).is_some()));
        let of = |root: &PathBuf, text: &str| all.iter().filter(|(r, names, _)| r != root && uses(text, names)).map(|(r, ..)| r.clone()).collect();
        all.iter().map(|(root, _, text)| (root.clone(), of(root, text))).collect()
    }

    /// The projects with engines of their own that the one at `root` depends on.
    fn dependencies(&self, spec: &EngineSpec, root: &Path) -> Vec<PathBuf> {
        if root == self.root || !root.starts_with(&self.root) {
            return Vec::new();
        }
        let projects = self.projects(spec);
        let mut found = vec![root.to_owned()];
        let mut at = 0;
        while at < found.len() {
            let more = projects.iter().filter(|(r, _)| *r == found[at]).flat_map(|(_, on)| on);
            let more: Vec<PathBuf> = more.filter(|r| !found.contains(r)).cloned().collect();
            found.extend(more);
            at += 1;
        }
        found.split_off(1)
    }

    /// The projects with engines of their own that depend on the one of `file`, each with its files in which `name`
    /// stands.
    pub fn dependents(&self, file: &Path, name: &str) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let Some(spec) = self.spec_for(file) else { return Vec::new() };
        let own = self.engine_root(spec, file);
        if own == self.root || !own.starts_with(&self.root) {
            return Vec::new();
        }
        let projects = self.projects(spec);
        let mut found = vec![own];
        let mut at = 0;
        while at < found.len() {
            let more: Vec<PathBuf> = projects.iter().filter(|(r, on)| on.contains(&found[at]) && !found.contains(r)).map(|(r, _)| r.clone()).collect();
            found.extend(more);
            at += 1;
        }
        let mut found: Vec<(PathBuf, Vec<PathBuf>)> = found.split_off(1).into_iter().map(|r| (r, Vec::new())).collect();
        if found.is_empty() {
            return found;
        }
        let has = |f: &Path| std::fs::read_to_string(f).is_ok_and(|t| t.lines().any(|l| text::find_word(l, name).is_some()));
        for f in self.files_where(|f| self.handles(spec, f) && !is_root_of(spec, f)) {
            let root = self.engine_root(spec, &f);
            if let Some((_, files)) = found.iter_mut().find(|(r, _)| *r == root)
                && has(&f)
            {
                files.push(f);
            }
        }
        found.retain(|(_, files)| !files.is_empty());
        found.iter_mut().for_each(|(_, files)| files.sort());
        // Those with the most to tell first.
        found.sort_by(|(a, m), (b, n)| (n.len(), a).cmp(&(m.len(), b)));
        found
    }

    /// The folder of the innermost project that a file of this workspace belongs to, such as a package of a
    /// monorepo or a module of Gradle; `.` for the root.
    pub fn project_of(&self, file: &Path) -> Option<String> {
        let marks: Vec<&String> = match self.spec_for(file) {
            Some(spec) => spec.roots.iter().collect(),
            None => self.specs().flat_map(|e| &e.roots).collect(),
        };
        let mut above = file.ancestors().skip(1).take_while(|d| d.starts_with(&self.root)).peekable();
        above.peek()?;
        let dir = above.find(|d| marks.iter().any(|m| d.join(m).exists())).filter(|d| *d != self.root);
        Some(dir.map_or_else(|| ".".to_owned(), |d| self.shown(d)))
    }

    pub(crate) fn handles(&self, spec: &EngineSpec, file: &Path) -> bool {
        let shared = || file.extension().is_some_and(|e| spec.shared.iter().any(|s| e == s.as_str()));
        spec.language_of(file).is_some() && (!shared() || self.marked_root(spec, file).is_some())
    }

    /// Whether an engine finds errors in a file, which it may know nothing else of.
    fn checks(&self, spec: &EngineSpec, file: &Path) -> bool {
        self.handles(spec, file) || spec.only_checks(file) && self.marked_root(spec, file).is_some()
    }

    fn spec_for(&self, file: &Path) -> Option<&EngineSpec> {
        self.specs().find(|e| self.handles(e, file))
    }

    /// Which engine finds the errors in a file: its id and its root.
    pub fn engine_of(&self, file: &Path) -> Option<(String, PathBuf)> {
        self.spec_for(file).or_else(|| self.specs().find(|e| self.checks(e, file))).map(|s| (s.id.clone(), self.engine_root(s, file)))
    }

    pub(crate) fn specs(&self) -> impl Iterator<Item = &EngineSpec> {
        self.plugins.iter().flat_map(|p| &p.engines)
    }

    /// The engine for a file, started if needed and up to date with the disk.
    pub fn session_for(&self, file: &Path) -> Result<Arc<Session>> {
        self.session_of(self.spec_for(file), file)
    }

    fn session_of(&self, spec: Option<&EngineSpec>, file: &Path) -> Result<Arc<Session>> {
        let spec = spec.ok_or_else(|| {
            // One that is there and can't be read may be the very one, such as after half an update.
            let broken = self.plugin_problems.iter().map(|p| format!("\nnote: {}", p.trim_end())).collect::<String>();
            let how = match crate::install::advice_for(file) {
                _ if !broken.is_empty() => "a plugin can't be read, which may need a newer or older `semadex`".to_owned(),
                Some(how) => how,
                None => "`semadex plugin list` lists them".to_owned(),
            };
            Error::new(Kind::NoEngine, format!("no installed plugin handles {}; {how}{broken}", self.shown(file)))
        })?;
        self.session(spec, &self.engine_root(spec, file))
    }

    /// Like `session_for`, for a loop over files: an engine synced by this query is not synced again.
    pub fn session_for_known(&self, file: &Path, synced: &mut Vec<Arc<Session>>) -> Result<Arc<Session>> {
        if let Some(s) = synced.iter().find(|s| self.handles(&s.spec, file) && self.engine_root(&s.spec, file) == s.root) {
            return Ok(s.clone());
        }
        let s = self.session_for(file)?;
        synced.push(s.clone());
        Ok(s)
    }

    /// Like `session_for_known`, but an engine that can format while it loads the project is not waited for.
    pub fn formatter_for(&self, file: &Path, synced: &mut Vec<Arc<Session>>) -> Result<Arc<Session>> {
        if let Some(spec) = self.spec_for(file) {
            let s = self.started(spec, &self.engine_root(spec, file))?;
            if s.client.capabilities["experimental"]["formatsWhileLoading"] == json!(true) {
                return Ok(s);
            }
        }
        self.session_for_known(file, synced)
    }

    /// Like `session_for_known`, for an engine that finds the errors in a file.
    pub fn checker_for(&self, file: &Path, synced: &mut Vec<Arc<Session>>) -> Result<Arc<Session>> {
        if self.spec_for(file).is_some() {
            return self.session_for_known(file, synced);
        }
        let spec = self.specs().find(|e| self.checks(e, file));
        if let Some(s) = spec.and_then(|e| synced.iter().find(|s| s.spec.id == e.id && self.engine_root(e, file) == s.root)) {
            return Ok(s.clone());
        }
        let s = self.session_of(spec, file)?;
        synced.push(s.clone());
        Ok(s)
    }

    pub(crate) fn running(&self, spec: &EngineSpec, root: &Path) -> Option<Arc<Session>> {
        let all = self.sessions.lock().unwrap();
        all.iter().find(|s| s.spec.id == spec.id && s.root == root && s.current()).cloned()
    }

    /// Tells an engine of all that changed on disk.
    pub(crate) fn catch_up(&self, s: &Session) -> Result<()> {
        // An engine is started before its stubs are written, so the two load side by side.
        self.refresh_stubs(s);
        s.sync()
    }

    pub(crate) fn session(&self, spec: &EngineSpec, root: &Path) -> Result<Arc<Session>> {
        let s = self.started(spec, root)?;
        self.catch_up(&s)?;
        if s.current() {
            return Ok(s);
        }
        // Too much changed for this one. A new one reads the project as it is now.
        let s = self.started(spec, root)?;
        self.catch_up(&s)?;
        Ok(s)
    }

    /// The engine, which may still be loading.
    pub(crate) fn started(&self, spec: &EngineSpec, root: &Path) -> Result<Arc<Session>> {
        let running = || self.running(spec, root);
        match running() {
            Some(s) => Ok(s),
            None => {
                let _one = self.starting.lock().unwrap();
                match running() {
                    Some(s) => Ok(s),
                    None => {
                        let log = self
                            .log
                            .as_ref()
                            .and_then(|l| std::fs::OpenOptions::new().create(true).append(true).open(l).ok())
                            .map_or(std::process::Stdio::null(), Into::into);
                        let s = Arc::new(Session::start(spec, root, self.dependencies(spec, root), log)?);
                        let mut all = self.sessions.lock().unwrap();
                        let (keep, old): (Vec<_>, Vec<_>) = std::mem::take(&mut *all).into_iter().partition(|s| s.current());
                        *all = keep;
                        all.push(s.clone());
                        drop(all);
                        // Ending one takes a moment.
                        drop(old);
                        s.open_first()?;
                        Ok(s)
                    }
                }
            }
        }
    }

    /// Source files of the workspace that some plugin handles.
    pub fn source_files(&self) -> Vec<PathBuf> {
        self.files_where(|p| self.spec_for(p).is_some())
    }

    /// The source files, and those that only `check` knows.
    pub fn checked_files(&self) -> Vec<PathBuf> {
        self.files_where(|p| self.specs().any(|e| self.checks(e, p)))
    }

    fn files_where(&self, wanted: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
        let excluded: Vec<regex_lite::Regex> =
            self.specs().flat_map(|e| &e.exclude).filter_map(|r| regex_lite::Regex::new(r).ok()).collect();
        let mut files = session::walk(&self.root, |p| {
            let inner = || format!("/{}", self.shown(p));
            wanted(p) && (excluded.is_empty() || !excluded.iter().any(|r| r.is_match(&inner())))
        });
        files.sort();
        files
    }

    /// Every engine this workspace has files for, on each of its roots. One that fails does not
    /// keep the others from answering; `failures` has the reason.
    pub fn all_sessions(&self) -> Result<Vec<Arc<Session>>> {
        let mut wanted: Vec<(&EngineSpec, PathBuf)> = Vec::new();
        for f in self.source_files() {
            if let Some(spec) = self.spec_for(&f) {
                let root = self.engine_root(spec, &f);
                if !wanted.iter().any(|(s, r)| s.id == spec.id && *r == root) {
                    wanted.push((spec, root));
                }
            }
        }
        if wanted.is_empty() {
            let known: Vec<&str> = self.plugins.iter().filter(|p| !p.engines.is_empty()).map(|p| p.name.as_str()).collect();
            let of = if known.is_empty() { "a language that is installed".to_owned() } else { known.join(", ") };
            return Err(Error::new(Kind::NoEngine, format!("there is no source file here of {of}; the folder is {}", self.root.display())));
        }
        let mut failures = Vec::new();
        let mut out = Vec::new();
        for (spec, root) in wanted {
            match self.session(spec, &root) {
                Ok(s) => out.push(s),
                Err(e) => failures.push(e),
            }
        }
        *self.failures.lock().unwrap() = failures.iter().map(|e| e.message.clone()).collect();
        match failures.into_iter().next() {
            Some(e) if out.is_empty() => Err(e),
            _ => Ok(out),
        }
    }

    /// Why engines were missing the last time all of them were asked for.
    pub fn failures(&self) -> Vec<String> {
        self.failures.lock().unwrap().clone()
    }

    /// The tasks of this project. The first of a plugin's tasks with one name wins, and the first plugin
    /// whose engine has a project here: that of a later one is called `plugin:task`.
    pub fn tasks(&self) -> Vec<TaskSpec> {
        let (mut out, others): (Vec<_>, Vec<_>) = self.tasks_in(&self.root).into_iter().partition(|t| self.is_here(t));
        let mut seen = std::collections::HashSet::new();
        for t in &mut out {
            if !seen.insert(t.name.clone()) {
                t.name = format!("{}:{}", t.plugin, t.name);
            }
        }
        out.extend(others);
        // Those of plugins go first.
        out.extend(crate::plugin::own_tasks().into_iter().filter(|t| !seen.contains(&t.name)));
        out
    }

    /// Whether a task's engine has a project in the root. Others can be run, but are not listed.
    pub fn is_here(&self, t: &TaskSpec) -> bool {
        let Some(engine) = &t.engine else { return true };
        // One engine for all projects below has them in folders.
        self.has_project_of(engine) || self.engines_below().contains(engine)
    }

    /// Engines that take all projects of the root together and have one in some folder.
    fn engines_below(&self) -> Vec<String> {
        let mut below = self.below.lock().unwrap();
        if let Some((_, all)) = below.as_ref().filter(|(at, _)| at.elapsed().as_secs() < 2) {
            return all.clone();
        }
        let shared: Vec<&EngineSpec> = self.specs().filter(|e| e.together && !self.has_project_of(&e.id)).collect();
        let is_of = |f: &Path, e: &EngineSpec| e.roots.iter().any(|r| f.ends_with(r));
        let marks = if shared.is_empty() { vec![] } else { session::walk(&self.root, |f| shared.iter().any(|e| is_of(f, e))) };
        let all: Vec<String> = shared.iter().filter(|e| marks.iter().any(|f| is_of(f, e))).map(|e| e.id.clone()).collect();
        *below = Some((std::time::Instant::now(), all.clone()));
        all
    }

    /// Engines that belong to a task. Tasks that semadex does itself work with every engine of their plugin.
    fn task_engines<'a>(&'a self, t: &'a TaskSpec) -> impl Iterator<Item = &'a EngineSpec> {
        self.specs().filter(move |e| {
            t.engine.as_deref() == Some(e.id.as_str())
                || (t.core.is_some()
                    && self.plugins.iter().any(|p| p.id == t.plugin && p.engines.iter().any(|o| o.id == e.id)))
        })
    }

    /// Whether there is anything here that a task's engine could look at.
    fn can_do(&self, t: &TaskSpec) -> bool {
        let Some(_) = &t.engine else { return true };
        let handled = |f: &Path| self.task_engines(t).any(|e| self.handles(e, f) || e.roots.iter().any(|r| f.ends_with(r)));
        t.anywhere || self.is_here(t) || !session::walk(&self.root, handled).is_empty()
    }

    fn tasks_in(&self, dir: &Path) -> Vec<TaskSpec> {
        let mut out: Vec<TaskSpec> = Vec::new();
        for p in &self.plugins {
            let from = out.len();
            for t in p.tasks.iter().flat_map(|t| t.in_project(&self.root, dir)) {
                if !out[from..].iter().any(|o| o.name == t.name) {
                    out.push(t);
                }
            }
        }
        out
    }

    /// Folders below the root with scripts of their own, such as the packages of a monorepo, or with a project
    /// that is no part of one above it, and the names of their tasks.
    pub fn folders_with_tasks(&self) -> Vec<(String, Vec<String>)> {
        let scripts: Vec<&TaskSpec> = self.plugins.iter().flat_map(|p| &p.tasks).filter(|t| t.scripts.is_some()).collect();
        let named = |f: &Path, name: &str| f.file_name().is_some_and(|n| n == name);
        let of_script = |f: &Path| scripts.iter().any(|t| t.scripts.as_deref().and_then(|s| s.split('#').next()).is_some_and(|s| named(f, s)));
        let of_project = |f: &Path| self.specs().any(|e| e.roots.iter().any(|r| named(f, r)));
        let mut dirs: Vec<PathBuf> = session::walk(&self.root, |f| of_script(f) || of_project(f)).iter().filter_map(|f| f.parent()).map(Path::to_owned).collect();
        dirs.sort();
        dirs.dedup();
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for dir in dirs.iter().filter(|d| **d != self.root) {
            let mut names: Vec<String> = scripts.iter().flat_map(|t| t.in_project(&self.root, dir)).map(|t| t.name).collect();
            for p in self.plugins.iter().filter(|p| self.is_own_project(p, dir)) {
                names.extend(self.own_tasks(p, dir).into_iter().map(|t| t.name));
            }
            let mut seen = std::collections::HashSet::new();
            names.retain(|n| seen.insert(n.clone()));
            if !names.is_empty() {
                out.push((self.shown(dir), names));
            }
        }
        out
    }

    /// The tasks of a plugin that run in a folder, and not in the whole project.
    fn own_tasks(&self, p: &Plugin, dir: &Path) -> Vec<TaskSpec> {
        // `./gradlew` is only where it lies.
        let is_there = |t: &TaskSpec| t.command.first().is_none_or(|c| !c.starts_with("./") || crate::platform::existing_program(&dir.join(c)).is_some());
        self.tasks_in(dir).into_iter().filter(|t| t.plugin == p.id && t.engine.is_none() && t.core.is_none() && is_there(t)).collect()
    }

    /// The folder of the Gradle or Maven build that is meant: the root, else the one around the asker, else the only one.
    pub fn build_root(&self, cwd: &Path) -> Result<PathBuf> {
        if has_build(&self.root) {
            return Ok(self.root.clone());
        }
        // The outermost, since the modules of a build have files of their own.
        let around = cwd.ancestors().take_while(|d| *d != self.root && d.starts_with(&self.root)).filter(|d| has_build(d)).last();
        if let Some(d) = around {
            return Ok(d.to_owned());
        }
        let mut all: Vec<PathBuf> = session::walk(&self.root, |f| f.parent().is_some_and(has_build)).iter().filter_map(|f| f.parent()).map(Path::to_owned).collect();
        all.sort();
        all.dedup();
        let mut outer: Vec<PathBuf> = Vec::new();
        for d in all {
            if !outer.iter().any(|o| d.starts_with(o)) {
                outer.push(d);
            }
        }
        match &outer[..] {
            [one] => Ok(one.clone()),
            [] => Err(Error::usage("this needs a Gradle or Maven build, and there is none here")),
            more => Err(Error::usage(format!("which build? Run it in one of these folders: {}", more.iter().take(10).map(|d| self.shown(d)).collect::<Vec<_>>().join(", ")))),
        }
    }

    /// Whether a folder has a project of this language that belongs to no other above it.
    fn is_own_project(&self, p: &Plugin, dir: &Path) -> bool {
        has_project(p, dir)
            && dir.ancestors().skip(1).take_while(|d| d.starts_with(&self.root)).filter(|d| has_project(p, d)).all(|above| {
                // A `docs/requirements.txt` below a `pyproject.toml` is none.
                let alike = p.engines.iter().any(|e| e.roots.iter().any(|r| above.join(r).exists() && dir.join(r).exists()));
                alike && !p.engines.iter().any(|e| e.is_whole(above))
            })
    }

    /// Where the asker is in a project of its own below the root, that one's task: `test` of the Go module in a
    /// folder, though the root is another module, or of another language.
    fn task_around(&self, name: &str, cwd: &Path) -> Option<TaskSpec> {
        let task = |dir: &Path, t: TaskSpec| TaskSpec { name: format!("{}:{name}", self.shown(dir)), dir: Some(dir.to_owned()), ..t };
        for dir in cwd.ancestors().take_while(|d| *d != self.root && d.starts_with(&self.root)) {
            let Some(p) = self.plugins.iter().find(|p| has_project(p, dir)) else { continue };
            let is_own = self.is_own_project(p, dir);
            // A package of a workspace has scripts of its own.
            let found = self.own_tasks(p, dir).into_iter().find(|t| t.name == name && (is_own || t.scripts.is_some()));
            if is_own || found.is_some() {
                return found.map(|t| task(dir, t));
            }
        }
        None
    }

    /// Whether the root holds a project of an engine.
    pub fn has_project_of(&self, engine: &str) -> bool {
        self.specs().any(|e| e.id == engine && e.roots.iter().any(|r| self.root.join(r).exists()))
    }

    /// `test`, `rust:test` for the one of a plugin, or `packages/a:test` for the one of a folder.
    /// Asked from a folder with a project of its own, it is that one's.
    pub fn task(&self, name: &str, cwd: &Path) -> Result<TaskSpec> {
        if let Some(t) = self.task_around(name, cwd) {
            return Ok(t);
        }
        let mut all = self.tasks();
        let mut same: Vec<usize> = (0..all.len()).filter(|&i| all[i].name == name).collect();
        if same.is_empty() {
            let of_plugin = |(p, n): (&str, &str)| all.iter().position(|t| t.plugin == p && t.name == n);
            same.extend(name.split_once(':').and_then(of_plugin));
        }
        let named = same.clone();
        same.retain(|&i| self.can_do(&all[i]));
        if same.is_empty() && !named.is_empty() {
            let of: Vec<&str> = self.plugins.iter().filter(|p| named.iter().any(|&i| all[i].plugin == p.id)).map(|p| p.name.as_str()).collect();
            let mut here: Vec<&str> = all.iter().filter(|t| t.name != name && self.is_here(t)).map(|t| t.name.as_str()).collect();
            here.dedup();
            let here = if here.is_empty() { String::new() } else { format!("; tasks here: {}", here.join(", ")) };
            return Err(Error::not_found(format!("`{name}` is for {}, and there is none of it here{here}", of.join("; "))));
        }
        let at = match same[..] {
            // None has a project in the root itself, but one may have it below. Of several, such as the
            // PHP and the themes of WordPress, the one with the most files.
            [first, _, ..] if !self.is_here(&all[first]) => {
                let counted = |i: usize| {
                    let specs: Vec<&EngineSpec> = self.task_engines(&all[i]).collect();
                    let root = |f: &Path| specs.iter().flat_map(|e| &e.roots).any(|r| f.file_name().is_some_and(|n| n == r.as_str()));
                    let found = session::walk(&self.root, |f| root(f) || specs.iter().any(|e| self.handles(e, f)));
                    (found.iter().any(|f| root(f)), found.len())
                };
                // `max_by_key` takes the last of equals.
                same.iter().rev().copied().max_by_key(|i| counted(*i))
            }
            _ => same.first().copied(),
        };
        // The one of the language whose project the asker is in goes before both.
        let around = cwd.ancestors().take_while(|d| *d != self.root && d.starts_with(&self.root)).find_map(|dir| {
            same.iter().copied().find(|&i| self.task_engines(&all[i]).any(|e| e.roots.iter().any(|r| dir.join(r).exists())))
        });
        let at = around.or(at);
        if let Some(i) = at {
            return Ok(all.swap_remove(i));
        }
        let inside = name.split_once(':').map(|(d, n)| (self.root.join(d), n)).filter(|(d, _)| d.is_dir());
        if let Some((dir, own)) = inside {
            all = self.tasks_in(&dir).into_iter().filter(|t| t.engine.is_none() && t.core.is_none()).collect();
            if let Some(t) = all.iter().find(|t| t.name == own) {
                return Ok(TaskSpec { name: name.to_owned(), dir: Some(dir), ..t.clone() });
            }
        }
        let below: Vec<String> = self.folders_with_tasks().into_iter().filter(|(_, tasks)| tasks.iter().any(|t| t == name)).map(|(dir, _)| format!("{dir}:{name}")).collect();
        if !below.is_empty() {
            const MOST: usize = 10;
            let more = if below.len() > MOST { format!(" and {} more, see `semadex tasks`", below.len() - MOST) } else { String::new() };
            return Err(Error::not_found(format!("the root has no task `{name}`; folders do: {}{more}", below[..below.len().min(MOST)].join(", "))));
        }
        // Those of languages that the project has, if it has any at its root.
        let mut names: Vec<&str> = all.iter().filter(|t| self.is_here(t)).map(|t| t.name.as_str()).collect();
        if names.is_empty() {
            names = all.iter().map(|t| t.name.as_str()).collect();
        }
        let mut met = std::collections::HashSet::new();
        names.retain(|n| met.insert(*n));
        let have = if names.is_empty() { "none apply here".into() } else { names.join(", ") };
        Err(Error::not_found(format!("no task `{name}`; tasks here: {have}")))
    }

    /// Reads `file:line:column`, `file:line:name`, or a symbol such as `Type`, `Type#member` or `pkg.Type`.
    pub fn locate(&self, given: &str, cwd: &Path) -> Result<Place> {
        self.locate_kind(given, cwd, |_| true)
    }

    /// The same for a question that only some kinds of symbols can have an answer to: they win over
    /// others of the same name, such as a type over the field that is called like it.
    pub fn locate_kind(&self, given: &str, cwd: &Path, fits: fn(u64) -> bool) -> Result<Place> {
        // Candidates carry their signature after two spaces; pasted back whole they still work.
        let given = given.split("  ").next().unwrap_or(given);
        // `src/cart.py:total` is meant as `src/cart.py#total`.
        let in_file = given.rsplit_once(':').filter(|(file, name)| !file.ends_with(':') && name.starts_with(|c: char| c.is_alphabetic() || c == '_') && self.resolve_path(file, cwd).map_or_else(|e| e.kind == Kind::Usage, |p| p.is_file()));
        let as_member = in_file.filter(|_| split_position(given).is_none()).map(|(file, name)| format!("{file}#{name}"));
        let given = as_member.as_deref().unwrap_or(given);
        // `package.json:9:test:unit` has a name with a colon.
        let position = split_position(given).or_else(|| match split_range(given) {
            Some((file, line, Last::Text(name))) => Some((file, line, name)),
            _ => None,
        });
        if let Some((file, line, last)) = position {
            let path = self.resolve_path(file, cwd)?;
            let content = session::read(&path)?;
            let l = text::line(&content, line.wrapping_sub(1))
                .ok_or_else(|| Error::usage(format!("{} has no line {line}", self.shown(&path))))?;
            let col = match last.parse::<usize>() {
                Ok(0) => return Err(Error::usage("columns count from 1")),
                Ok(c) => c,
                // A shell may have taken the `$` of a variable away.
                Err(_) => text::find_word(l, last)
                    .or_else(|| text::find_word(l, &format!("${last}")))
                    .ok_or_else(|| Error::not_found(format!("`{last}` is not on {}:{line}", self.shown(&path))))?,
            };
            return Ok(Place { path, line: line - 1, character: text::to_utf16(l, col) });
        }
        // `src/a.ts#Foo.bar`: a symbol of one file, for languages without qualified names.
        let (file, name) = match given.split_once('#').map(|(f, n)| (self.resolve_path(f, cwd), n)) {
            Some((Ok(path), name)) => (Some(path), name),
            Some((Err(e), _)) if e.kind == Kind::Usage => return Err(e),
            _ => (None, given),
        };
        let mut found = match &file {
            Some(path) => self.find_in_file(path, name)?,
            None => self.find_symbol(name)?,
        };
        if found.len() > 1 && found.iter().any(|h| fits(h.kind)) {
            found.retain(|h| fits(h.kind));
        }
        match found.len() {
            0 => {
                let alike = self.similar(file.as_deref(), name).unwrap_or_default();
                let hint = if alike.is_empty() { "`semadex search` finds partial names" } else { "did you mean one of these?" };
                let notes: String = self.failures().iter().map(|f| format!("\nnote: {f}\n")).collect();
                let m = format!("no symbol `{given}`; {notes}{hint}");
                let mut e = Error::not_found(m);
                e.candidates = alike;
                Err(e)
            }
            1 => Ok(found.remove(0).place),
            n => {
                let mut e = Error::new(Kind::Ambiguous, format!("`{given}` matches {n} symbols; use one of these"));
                e.candidates = found.into_iter().take(CANDIDATES).map(|h| h.label).collect();
                if n > CANDIDATES {
                    e.candidates.push(format!("and {} more; name its type or file too, as above", n - CANDIDATES));
                }
                Err(e)
            }
        }
    }

    /// `file:12`, `file:12-20`, `file:12:5-14:20`, `file:12:5-20` and `file:12:some text`. `None`
    /// for what is a single place, which [`Self::locate`] understands.
    pub fn locate_range(&self, given: &str, cwd: &Path) -> Result<Option<Range>> {
        let Some((file, first, last)) = split_range(given) else { return Ok(None) };
        let path = self.resolve_path(file, cwd)?;
        let content = session::read(&path)?;
        let line = |n: usize| {
            let l = text::line(&content, n.wrapping_sub(1));
            l.ok_or_else(|| Error::usage(format!("{} has no line {n}", self.shown(&path))))
        };
        let (start, end) = match last {
            Last::Line(n) => ((first, 1), (n, usize::MAX)),
            Last::Columns(from, n, to) => ((first, from), (n, to)),
            Last::Text(t) => {
                let mut found = line(first)?.match_indices(t);
                let at = found.next().ok_or_else(|| Error::not_found(format!("`{t}` is not on {}:{first}", self.shown(&path))))?.0;
                if found.next().is_some() {
                    return Err(Error::usage(format!("`{t}` is on {}:{first} more than once; give columns, {file}:{first}:5-20", self.shown(&path))));
                }
                let col = line(first)?[..at].chars().count() + 1;
                ((first, col), (first, col + t.chars().count()))
            }
        };
        if start >= end {
            return Err(Error::usage(format!("`{given}` ends before it starts")));
        }
        let place = |(n, col): (usize, usize)| Ok::<_, Error>((n - 1, text::to_utf16(line(n)?, col)));
        Ok(Some(Range { start: place(start)?, end: place(end)?, path }))
    }

    fn find_in_file(&self, path: &Path, name: &str) -> Result<Vec<Hit>> {
        let mut hits = Vec::new();
        let s = self.session_for(path)?;
        // Names in data can hold anything: `test:unit` and `@types/node` in a package.json.
        if !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.')) {
            let uri = text::uri(path);
            for m in self.symbols_of(&s, path)?.iter().filter(|m| m.name == name) {
                self.add_hit(&mut hits, Some(&uri), &m.at, name);
            }
            if !hits.is_empty() {
                return Ok(hits);
            }
        }
        let q = SymbolQuery::parse(name)?;
        self.members(&s, path, &q, &mut hits)?;
        self.narrow(vec![(s, hits)], &q)
    }

    /// Symbols of the project that somebody may have meant by a name that nothing has: those of the
    /// same name elsewhere, as for `res.redirect` where `res` is no type, else those spelled alike.
    fn similar(&self, file: Option<&Path>, given: &str) -> Result<Vec<String>> {
        const MOST: usize = 5;
        let q = SymbolQuery::parse(given)?;
        let want = q.name().to_lowercase();
        let far = (want.chars().count() / 4).clamp(1, 3);
        let mut found: Vec<(usize, String)> = Vec::new();
        // A member is looked for in its type, wherever that is.
        let mut files: Vec<PathBuf> = file.iter().map(|f| f.to_path_buf()).collect();
        if let (None, Some(outer)) = (file, q.outer()) {
            files = self.find_query(&outer)?.into_iter().map(|h| h.place.path).collect();
            files.dedup();
        }
        for path in &files {
            let s = self.session_for(path)?;
            s.open(path)?;
            let tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(path)}}))?;
            let mut all = Vec::new();
            collect(&tree, "", &mut all);
            for m in all {
                let name = last_part(&m.name);
                let d = text::distance(&want, &name.to_lowercase());
                if d <= far && let Some(line) = m.at["line"].as_u64() {
                    found.push((d, format!("{}:{}:{name}", self.shown(path), line + 1)));
                }
            }
        }
        if found.is_empty() {
            // Engines look for the letters in this order, so a wrong one near the end needs the shorter question.
            let start: String = q.name().chars().take(want.chars().count().div_ceil(2).max(3)).collect();
            for ask in [q.name(), &start] {
                for s in self.all_sessions()? {
                    let list = s.query("workspace/symbol", json!({"query": ask}))?;
                    for x in list.as_array().into_iter().flatten().filter(|x| self.is_own(x)) {
                        let name = last_part(name_of(x));
                        let d = text::distance(&want, &name.to_lowercase());
                        let mut hits = Vec::new();
                        if d <= far && self.add_hit(&mut hits, x["location"]["uri"].as_str(), &x["location"]["range"]["start"], &name) {
                            found.extend(hits.pop().map(|h| (d, h.label)));
                        }
                    }
                }
                if !found.is_empty() {
                    break;
                }
            }
        }
        found.sort();
        found.dedup();
        let best = found.first().map_or(0, |f| f.0);
        Ok(found.into_iter().filter(|f| f.0 == best).map(|f| f.1).take(MOST).collect())
    }

    fn symbols_of(&self, s: &Session, path: &Path) -> Result<Vec<Member>> {
        s.open(path)?;
        let tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(path)}}))?;
        let mut all = Vec::new();
        collect(&tree, "", &mut all);
        Ok(all)
    }

    fn members(&self, s: &Session, path: &Path, q: &SymbolQuery, hits: &mut Vec<Hit>) -> Result<()> {
        let uri = text::uri(path);
        let all = self.symbols_of(s, path)?;
        // The file is found, and its modules' names stand nowhere in it.
        let q = &SymbolQuery { gaps: false, ..q.clone() };
        // `test:unit` is no `test` if there is one.
        let exact = all.iter().any(|m| m.name == q.name());
        for m in all {
            if q.matches(&m.name, &m.container) && !(exact && m.name.contains(':')) {
                self.add_hit(hits, Some(&uri), &m.at, q.name());
            }
        }
        Ok(())
    }

    fn find_symbol(&self, given: &str) -> Result<Vec<Hit>> {
        let q = SymbolQuery::parse(given)?;
        let mut found = self.find_query(&q)?;
        for other in [q.binary_name(), q.reexported()].into_iter().flatten() {
            if found.is_empty() {
                found = self.find_query(&other)?;
            }
        }
        Ok(found)
    }

    fn find_query(&self, q: &SymbolQuery) -> Result<Vec<Hit>> {
        let mut by_engine = self.find_named(q)?;
        // Engines may list only types; then look for the member inside its type.
        if by_engine.iter().all(|(_, l)| l.is_empty())
            && let Some(outer) = q.outer()
        {
            for (s, types) in self.find_named(&outer)? {
                let hits = self.members_of(&s, types, q)?;
                by_engine.push((s, hits));
            }
        }
        self.narrow(by_engine, q)
    }

    /// What `workspace/symbol` knows by this name, by engine.
    fn find_named(&self, q: &SymbolQuery) -> Result<Vec<(Arc<Session>, Vec<Hit>)>> {
        let mut found = Vec::new();
        for s in self.all_sessions()? {
            let mut list = s.query("workspace/symbol", json!({"query": q.name()}))?;
            let list = list.as_array_mut().map(std::mem::take).unwrap_or_default();
            found.extend(list.into_iter().filter(|x| containers_of(x).any(|c| q.matches(name_of(x), c))).map(|x| (s.clone(), x)));
        }
        prefer_full(&mut found, &q.path, Arc::ptr_eq);
        // A name such as `Builder` can be in every library, and placing them all takes long.
        let far = |x: &Value| x["location"]["range"].is_null();
        let mut names: Vec<String> = found.iter().filter(|(_, x)| far(x)).map(|(_, x)| full_path(name_of(x), container_of(x)).join(".")).collect();
        names.sort();
        names.dedup();
        if names.len() > 1 && !found.iter().any(|(_, x)| self.is_own(x)) {
            let mut e = Error::new(Kind::Ambiguous, format!("{} libraries have a `{}`; use the full name", names.len(), q.name()));
            e.candidates = names;
            return Err(e);
        }
        let mut out: Vec<(Arc<Session>, Vec<Hit>)> = Vec::new();
        for (s, x) in self.place_symbols(found)? {
            if out.last().is_none_or(|(l, _)| !Arc::ptr_eq(l, &s)) {
                out.push((s.clone(), Vec::new()));
            }
            let hits = &mut out.last_mut().expect("just added").1;
            let (uri, start) = (x["location"]["uri"].as_str(), &x["location"]["range"]["start"]);
            if !self.add_hit(hits, uri, start, q.name())
                && let Some(p) = uri.and_then(text::path_of).filter(|p| p.is_file())
            {
                // The engine knows the file and not yet the place in it.
                self.members(&s, &p, q, hits)?;
            }
        }
        Ok(out)
    }

    /// Leaves the project's own symbols where there are any. Else asks for the places engines hold
    /// back, since finding one may mean decompiling the class, and leaves each file to its own engine.
    fn place_symbols(&self, mut found: Vec<(Arc<Session>, Value)>) -> Result<Vec<(Arc<Session>, Value)>> {
        if found.iter().any(|(_, x)| self.is_own(x)) {
            found.retain(|(_, x)| self.is_own(x));
            return Ok(found);
        }
        for (s, x) in &mut found {
            self.ask_place(s, x)?;
        }
        found.retain(|(_, x)| !x["location"]["range"].is_null());
        if found.iter().any(|(s, x)| self.is_natural(s, x)) {
            found.retain(|(s, x)| self.is_natural(s, x));
        }
        Ok(found)
    }

    /// Places one symbol that several engines may know, by the engine that has a file of its own for it.
    pub fn place_one(&self, by: Vec<(Arc<Session>, Value)>) -> Result<Option<Value>> {
        let mut first = None;
        for (s, mut x) in by {
            self.ask_place(&s, &mut x)?;
            if x["location"]["range"].is_null() {
                continue;
            }
            if self.is_natural(&s, &x) {
                return Ok(Some(x));
            }
            first.get_or_insert(x);
        }
        Ok(first)
    }

    /// The declaration at a place of a library file, in the file another engine shows of the same class.
    pub fn same_in_other_engine(&self, s: &Session, content: &str, tree: &Value, place: &Place) -> Result<Option<Place>> {
        let chain = declarations_at(tree, (place.line as u64, place.character as u64));
        let (Some(own), false) = (chain.last(), place.path.starts_with(&self.root)) else { return Ok(None) };
        let package = content.lines().find_map(|l| l.strip_prefix("package ")).unwrap_or("").trim_end_matches(';');
        let mut path: Vec<String> = package.split('.').filter(|p| !p.is_empty()).map(str::to_owned).collect();
        path.extend(chain.iter().map(|x| bare(name_of(x)).to_owned()));
        if chain.len() == 1 {
            // A function outside any class is a member of a class named after its file.
            let file = place.path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            path.insert(path.len() - 1, file);
        }
        let signature = if name_of(own).contains('(') { name_of(own) } else { own["detail"].as_str().unwrap_or("") };
        let want = parameters(signature);
        let outer = SymbolQuery { path: path[..path.len() - 1].to_vec(), params: None, gaps: false };
        for other in self.sessions().into_iter().filter(|o| o.spec.id != s.spec.id && o.client.supports("workspaceSymbolProvider")) {
            let list = other.query("workspace/symbol", json!({"query": outer.name()}))?;
            let same = |x: &&Value| full_path(name_of(x), container_of(x)) == outer.path;
            let Some(mut found) = list.as_array().and_then(|l| l.iter().find(same)).cloned() else { continue };
            self.ask_place(&other, &mut found)?;
            let Some(file) = found["location"]["uri"].as_str().and_then(text::path_of).filter(|_| self.is_natural(&other, &found)) else {
                continue;
            };
            let name = path.last().map_or("", String::as_str);
            let mut letters = name.chars();
            let accessor: String = letters.next().into_iter().flat_map(char::to_uppercase).chain(letters).collect();
            for name in [name.to_owned(), format!("get{accessor}")] {
                let q = SymbolQuery { path: vec![outer.name().to_owned(), name], params: None, gaps: false };
                let mut hits = Vec::new();
                self.members(&other, &file, &q, &mut hits)?;
                self.describe(&other, &mut hits)?;
                let alike = |h: &Hit| match (&want, h.signature.as_deref().and_then(parameters)) {
                    (Some(w), Some(h)) if w.len() == h.len() => w.iter().zip(&h).filter(|(w, h)| like_types(w, h)).count() + 1,
                    (None, Some(h)) if h.is_empty() => 1,
                    _ => 0,
                };
                let best = hits.iter().map(alike).max().unwrap_or(0);
                hits.retain(|h| best > 0 && alike(h) == best);
                if hits.len() == 1 {
                    return Ok(hits.pop().map(|h| h.place));
                }
            }
        }
        Ok(None)
    }

    fn ask_place(&self, s: &Session, symbol: &mut Value) -> Result<()> {
        if symbol["location"]["range"].is_null()
            && s.client.capabilities["workspaceSymbolProvider"]["resolveProvider"] == json!(true)
        {
            *symbol = s.query("workspaceSymbol/resolve", symbol.clone())?;
        }
        Ok(())
    }

    /// The Kotlin engine can show a Java class; the Java engine does it better.
    fn is_natural(&self, s: &Session, symbol: &Value) -> bool {
        let path = symbol["location"]["uri"].as_str().and_then(text::path_of);
        path.is_some_and(|p| self.spec_for(&p).is_some_and(|e| e.id == s.spec.id))
    }

    /// Whether a symbol is of the project and not of a library, which may lie in the project's folder.
    pub fn is_own(&self, symbol: &Value) -> bool {
        let at = &symbol["location"];
        let library = |c: std::path::Component| c.as_os_str().to_str().is_some_and(|c| crate::trace::LIBRARIES.contains(&c));
        !at["range"].is_null()
            && at["uri"].as_str().and_then(text::path_of).is_some_and(|p| p.strip_prefix(&self.root).is_ok_and(|p| !p.components().any(library)))
    }

    /// Finds a member in the files of its type, else in those of the supertypes it is inherited from.
    fn members_of(&self, s: &Session, types: Vec<Hit>, q: &SymbolQuery) -> Result<Vec<Hit>> {
        let mut hits = Vec::new();
        let mut files: Vec<&Path> = types.iter().map(|t| t.place.path.as_path()).collect();
        files.dedup();
        for f in files {
            self.members(s, f, q, &mut hits)?;
        }
        for t in &types {
            if !hits.is_empty() {
                break;
            }
            for (name, place) in self.supertypes(s, &t.place)? {
                let inherited = SymbolQuery { path: vec![name, q.name().to_owned()], params: q.params.clone(), gaps: false };
                self.members(s, &place.path, &inherited, &mut hits)?;
                if !hits.is_empty() {
                    break;
                }
            }
        }
        Ok(hits)
    }

    /// Every supertype of the type at a place, nearest first.
    pub fn supertypes(&self, s: &Session, place: &Place) -> Result<Vec<(String, Place)>> {
        let mut out: Vec<(String, Place)> = Vec::new();
        if !s.client.supports("typeHierarchyProvider") {
            return Ok(out);
        }
        s.open(&place.path)?;
        let at =
            json!({"textDocument": {"uri": text::uri(&place.path)}, "position": text::position(place.line, place.character)});
        let start = s.query("textDocument/prepareTypeHierarchy", at)?;
        let mut queue: std::collections::VecDeque<Value> = start.as_array().into_iter().flatten().take(1).cloned().collect();
        while let Some(item) = queue.pop_front() {
            for up in s.query("typeHierarchy/supertypes", json!({"item": item}))?.as_array().into_iter().flatten() {
                let Some(path) = up["uri"].as_str().and_then(text::path_of) else {
                    continue;
                };
                let number = |k: &str| up["selectionRange"]["start"][k].as_u64().unwrap_or(0) as usize;
                let (line, character) = (number("line"), number("character"));
                if out.iter().any(|(_, p)| p.path == path && p.line == line) {
                    continue;
                }
                let name = up["name"].as_str().unwrap_or("");
                out.push((last_part(name), Place { path, line, character }));
                queue.push_back(up.clone());
            }
        }
        // Everything has `Object`; what comes from it is the least telling.
        let (last, mut out): (Vec<_>, Vec<_>) = out.into_iter().partition(|(n, _)| matches!(n.as_str(), "Object" | "Any"));
        out.extend(last);
        Ok(out)
    }

    /// Places of the symbols a full or short name can mean.
    pub fn places(&self, given: &str) -> Result<Vec<Place>> {
        Ok(self.find_symbol(given)?.into_iter().map(|h| h.place).collect())
    }

    /// Settles between symbols of one name: the project's own win over a library's, a type wins
    /// over its constructors, and parameter types, where given, pick the overload.
    fn narrow(&self, by_engine: Vec<(Arc<Session>, Vec<Hit>)>, q: &SymbolQuery) -> Result<Vec<Hit>> {
        let own = by_engine.iter().any(|(_, l)| l.iter().any(|h| h.place.path.starts_with(&self.root)));
        let count = by_engine.iter().map(|(_, l)| l.len()).sum::<usize>();
        let mut out = Vec::new();
        for (s, mut hits) in by_engine {
            if own {
                hits.retain(|h| h.place.path.starts_with(&self.root));
            } else if !out.is_empty() {
                // Java and Kotlin both know the JDK; one of them is enough.
                break;
            }
            if count > 1 || q.params.is_some() {
                self.describe(&s, &mut hits)?;
            }
            out.extend(hits);
        }
        if q.owner() != Some(q.name()) && out.iter().any(|h| h.kind != CONSTRUCTOR) {
            out.retain(|h| h.kind != CONSTRUCTOR);
        }
        if let Some(want) = &q.params {
            out.retain(|h| h.signature.as_deref().and_then(parameters).is_none_or(|have| same_types(want, &have)));
        }
        out.sort_by(|a, b| (&a.place.path, a.place.line, a.place.character).cmp(&(&b.place.path, b.place.line, b.place.character)));
        out.dedup_by(|a, b| a.place.path == b.place.path && a.place.line == b.place.line && a.place.character == b.place.character);
        Ok(out)
    }

    /// Fills in kind and signature from the outline of each hit's file.
    fn describe(&self, s: &Session, hits: &mut [Hit]) -> Result<()> {
        let files: std::collections::BTreeSet<PathBuf> = hits.iter().map(|h| h.place.path.clone()).collect();
        for path in files.iter().take(20) {
            s.open(path)?;
            let tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(path)}}))?;
            let mut all = Vec::new();
            collect(&tree, "", &mut all);
            let mut at: HashMap<(u64, u64), Vec<&_>> = HashMap::new();
            for m in &all {
                at.entry((m.at["line"].as_u64().unwrap_or(0), m.at["character"].as_u64().unwrap_or(0))).or_default().push(m);
            }
            for h in hits.iter_mut().filter(|h| h.place.path == *path) {
                let here = at.get(&(h.place.line as u64, h.place.character as u64)).into_iter().flatten();
                let found = here.copied().find(|m| last_part(&m.name) == h.name);
                let Some(m) = found else { continue };
                h.kind = m.kind;
                // The parameters are in the name or in the detail, by engine.
                let sig = if let Some(i) = m.name.find('(') { m.name[i..].to_owned() } else { m.detail.clone() };
                if !sig.trim().is_empty() {
                    h.label += &format!("  {}", sig.trim());
                    h.signature = Some(sig);
                }
            }
        }
        Ok(())
    }

    /// False when the name is not where the engine says.
    fn add_hit(&self, hits: &mut Vec<Hit>, uri: Option<&str>, start: &Value, name: &str) -> bool {
        let Some(path) = uri.and_then(text::path_of) else {
            return false;
        };
        // The other engine knows the declaration itself.
        if self.is_stub(&path) {
            return true;
        }
        let Ok(content) = session::read(&path) else {
            return false;
        };
        let first = start["line"].as_u64().unwrap_or(0) as usize;
        let other = name.strip_prefix('$').map_or_else(|| format!("${name}"), str::to_owned);
        // Some engines give the start of the declaration, annotations included: move to the name.
        for n in first..first + 12 {
            let Some(l) = text::line(&content, n) else {
                break;
            };
            let from = if n == first { start["character"].as_u64().unwrap_or(0) as usize } else { 0 };
            let skip = text::from_utf16(l, from) - 1;
            let rest: String = l.chars().skip(skip).collect();
            for name in [name, &other] {
                let Some(c) = text::find_word(&rest, name) else {
                    continue;
                };
                hits.push(Hit {
                    label: format!("{}:{}:{name}", self.shown(&path), n + 1),
                    place: Place { path, line: n, character: text::to_utf16(l, skip + c) },
                    name: name.to_owned(),
                    kind: 0,
                    signature: None,
                });
                return true;
            }
        }
        false
    }
}

/// `file:line:rest`, where `file` may itself contain colons.
pub fn split_position(s: &str) -> Option<(&str, usize, &str)> {
    let (head, last) = s.rsplit_once(':')?;
    let (file, line) = head.rsplit_once(':')?;
    Some((file, line.parse().ok()?, last))
}

#[derive(Debug, PartialEq)]
enum Last<'a> {
    Line(usize),
    /// Column of the first line, line, column.
    Columns(usize, usize, usize),
    Text(&'a str),
}

fn split_range(s: &str) -> Option<(&str, usize, Last<'_>)> {
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (at, n) = s.match_indices(':').map(|(i, _)| (i, digits(&s[i + 1..]))).find(|&(i, n)| {
        n > 0 && matches!(s[i + 1 + n..].chars().next(), None | Some(':' | '-'))
    })?;
    let (file, line, rest) = (&s[..at], s[at + 1..at + 1 + n].parse().ok()?, &s[at + 1 + n..]);
    let last = match rest.split_at_checked(1) {
        None => Last::Line(line),
        Some(("-", to)) => Last::Line(to.parse().ok()?),
        Some((_, rest)) => {
            let columns = rest.split_once('-').and_then(|(from, to)| {
                let (l, c) = to.split_once(':').map_or(Some((line, to)), |(l, c)| Some((l.parse().ok()?, c)))?;
                Some(Last::Columns(from.parse().ok()?, l, c.parse().ok()?))
            });
            let name = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
            // A column or a name is one place, and so is a name with a signature after it.
            if columns.is_none() && rest.split("  ").next()?.chars().all(name) {
                return None;
            }
            columns.unwrap_or(Last::Text(rest))
        }
    };
    Some((file, line, last))
}

/// A symbol's name without parameters or type arguments.
fn bare(name: &str) -> &str {
    let end = name.find(['(', '<', ':', ' ']).unwrap_or(name.len());
    &name[..end]
}

/// How many of the symbols that share a name are listed when one of them has to be chosen.
const CANDIDATES: usize = 50;

/// Number of the LSP symbol kind.
const CONSTRUCTOR: u64 = 9;

/// Class, enum, interface, struct or type parameter, by the numbers of the protocol.
pub fn is_type(kind: u64) -> bool {
    matches!(kind, 5 | 10 | 11 | 23 | 26)
}

struct Hit {
    /// What to type to mean this one, then two spaces and its signature.
    label: String,
    place: Place,
    name: String,
    kind: u64,
    signature: Option<String>,
}

struct Member {
    name: String,
    container: String,
    detail: String,
    kind: u64,
    /// Where the name starts.
    at: Value,
}

pub fn name_of(symbol: &Value) -> &str {
    symbol["name"].as_str().unwrap_or("")
}

fn container_of(symbol: &Value) -> &str {
    symbol["containerName"].as_str().unwrap_or("")
}

/// The container of a symbol, and those from which it can be reached, too.
fn containers_of(symbol: &Value) -> impl Iterator<Item = &str> {
    let more = symbol["data"]["alsoIn"].as_array().into_iter().flatten().filter_map(Value::as_str);
    std::iter::once(container_of(symbol)).chain(more)
}

fn is_called(symbol: &Value, path: &[String]) -> bool {
    containers_of(symbol).any(|c| full_path(name_of(symbol), c) == path)
}

/// Leaves the symbols that are called `path` in full, where there are any: `okio.Buffer` is not the end
/// of `com.android.okhttp.okio.Buffer`. Only another language keeps such an end, since a `Cart.total` in
/// TypeScript doesn't mean that the one of `shop.Cart` in Java isn't meant.
fn prefer_full<S: Clone>(found: &mut Vec<(S, Value)>, path: &[String], same: impl Fn(&S, &S) -> bool) {
    let full: Vec<S> = found.iter().filter(|(_, x)| is_called(x, path)).map(|(s, _)| s.clone()).collect();
    if path.len() > 1 && !full.is_empty() {
        let ends = |x: &Value| containers_of(x).any(|c| full_path(name_of(x), c).ends_with(path));
        found.retain(|(s, x)| is_called(x, path) || (ends(x) && !full.iter().any(|f| same(f, s))));
    }
}

/// The smallest symbol of a document symbol tree around a place.
pub fn declaration_at(tree: &Value, at: (u64, u64)) -> Option<&Value> {
    declarations_at(tree, at).pop()
}

/// The symbols around a place, outermost first.
pub fn declarations_at(tree: &Value, at: (u64, u64)) -> Vec<&Value> {
    let pos = |p: &Value| (p["line"].as_u64().unwrap_or(0), p["character"].as_u64().unwrap_or(0));
    let around = |s: &&Value| {
        let r = s.get("range").unwrap_or(&s["location"]["range"]);
        pos(&r["start"]) <= at && at <= pos(&r["end"])
    };
    let mut out = Vec::new();
    let mut level = tree;
    while let Some(s) = level.as_array().and_then(|l| l.iter().find(around)) {
        out.push(s);
        level = &s["children"];
    }
    out
}

/// Flattens a document symbol tree.
fn collect(tree: &Value, container: &str, out: &mut Vec<Member>) {
    for s in tree.as_array().into_iter().flatten() {
        let name = s["name"].as_str().unwrap_or("");
        out.push(Member {
            name: name.to_owned(),
            container: container.to_owned(),
            detail: s["detail"].as_str().unwrap_or("").to_owned(),
            kind: s["kind"].as_u64().unwrap_or(0),
            at: s.get("selectionRange").unwrap_or(&s["location"]["range"])["start"].clone(),
        });
        // Rust's `impl Cart` and the like hold members of a type that is declared elsewhere.
        let inner = full_path(s["extends"].as_str().unwrap_or(name), container).join(".");
        collect(&s["children"], &inner, out);
    }
}

/// The parameters in `(final Map<K, V> m, int n): String` or `fun f(a: Int)`.
fn parameters(signature: &str) -> Option<Vec<String>> {
    let from = signature.find('(')? + 1;
    let mut depth = 1;
    let to = signature[from..].char_indices().find_map(|(i, c)| {
        depth += match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        (depth == 0).then_some(from + i)
    })?;
    Some(split_types(&signature[from..to]).into_iter().map(str::to_owned).collect())
}

/// Whether `i: Int?` of one language can be `int i` of another.
fn like_types(a: &str, b: &str) -> bool {
    let plain = |t: &str| {
        let words = |t: &str| -> Vec<String> {
            let t = t.replace(['?', '[', ']'], " ").replace("Array<", " ").to_lowercase();
            t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_owned).collect()
        };
        words(t)
    };
    let same = |x: &str, y: &str| x == y || matches!((x, y), ("any", "object") | ("object", "any") | ("int", "integer") | ("integer", "int"));
    let (a, b) = (plain(a), plain(b));
    a.iter().any(|x| b.iter().any(|y| same(x, y)))
}

/// Compares parameter types by simple name, in the `Type name` and the `name: Type` order.
fn same_types(want: &[String], have: &[String]) -> bool {
    let simple = |t: &str| {
        let t = bare(t.trim()).trim_end_matches(['?', '[', ']', '.']);
        t.rsplit('.').next().unwrap_or("").to_owned()
    };
    want.len() == have.len()
        && want.iter().zip(have).all(|(w, h)| {
            let typed = match h.split_once(':') {
                Some((_, t)) => simple(t),
                None => {
                    let mut words = h.split_whitespace().skip_while(|w| w.starts_with('@') || *w == "final");
                    simple(words.next().unwrap_or(""))
                }
            };
            simple(w) == typed
        })
}

/// The parts of an engine's symbol, outermost first. PHP engines put the whole name into `name`,
/// as in `App\User::find`, and repeat `App\User` as the container.
fn full_path(name: &str, container: &str) -> Vec<String> {
    let parts = |s: &str| -> Vec<String> {
        let s = s.replace("::", ".");
        bare(&s).split(['.', '\\', '#', '/']).filter(|p| !p.is_empty()).map(str::to_owned).collect()
    };
    // Go's engine names a method `Type.Method`, as it can be in another file than the type.
    let dotted = || bare(name).split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || c == '_'));
    let name = if name.contains(['\\']) || name.contains("::") || dotted() { parts(name) } else { vec![bare(name).to_owned()] };
    // Containers may hold type arguments anywhere, so they are cut part by part.
    let mut path: Vec<String> = container
        .replace("::", ".")
        .split(['.', '\\', '$', '#', '/'])
        .filter(|p| !p.is_empty())
        .map(|p| bare(p).to_owned())
        .collect();
    let repeats = name.len() > 1 && name.starts_with(&path);
    if repeats {
        path.clear();
    }
    path.extend(name);
    path
}

/// The last part of an engine's symbol name.
pub fn last_part(name: &str) -> String {
    full_path(name, "").pop().unwrap_or_default()
}

/// Whether `container` only says again what `name` starts with.
pub fn repeats(name: &str, container: &str) -> bool {
    !container.is_empty() && full_path(name, container) == full_path(name, "")
}

/// PHP writes `$name` where it declares a property and `name` where it uses one.
fn same_name(a: &str, b: &str) -> bool {
    a == b || a.strip_prefix('$') == Some(b) || b.strip_prefix('$') == Some(a)
}

#[derive(Clone)]
struct SymbolQuery {
    /// Name segments, outermost first. Never empty.
    path: Vec<String>,
    /// Parameter types as typed, when given.
    params: Option<Vec<String>>,
    /// Modules between the segments may be left out.
    gaps: bool,
}

impl SymbolQuery {
    fn parse(given: &str) -> Result<SymbolQuery> {
        let (head, params) = match given.split_once('(') {
            Some((h, p)) => {
                let p = p.strip_suffix(')').ok_or_else(|| Error::usage(format!("`{given}` has no closing `)`")))?;
                (h, Some(p.split(',').map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect()))
            }
            None => (given, None),
        };
        // A leading `\\` is how PHP writes a full name.
        if crate::platform::has_drive_prefix(head) {
            return Err(Error::usage(format!(
                "`{given}` is not a position or a symbol; write file:line:column, file:line:name, Type or Type#member"
            )));
        }
        let head = head.strip_prefix('\\').unwrap_or(head).replace("::", ".");
        let path: Vec<String> = head.split(['.', '\\', '#']).map(|s| s.trim().to_owned()).collect();
        if path.iter().any(|s| s.is_empty() || s.contains(['/', ' '])) {
            return Err(Error::usage(format!(
                "`{given}` is not a position or a symbol; write file:line:column, file:line:name, Type or Type#member"
            )));
        }
        Ok(SymbolQuery { path, params, gaps: false })
    }

    fn name(&self) -> &str {
        self.path.last().expect("never empty")
    }

    fn owner(&self) -> Option<&str> {
        self.path.iter().rev().nth(1).map(String::as_str)
    }

    /// What the member is asked for in.
    fn outer(&self) -> Option<SymbolQuery> {
        self.owner()?;
        Some(SymbolQuery { path: self.path[..self.path.len() - 1].to_vec(), params: None, gaps: self.gaps })
    }

    /// `Outer$Inner` read as Java's binary name for `Outer.Inner`. In other languages `$` is a letter.
    fn binary_name(&self) -> Option<SymbolQuery> {
        let split = |p: &String| p.split('$').map(str::to_owned).collect::<Vec<_>>();
        let path: Vec<String> = self.path.iter().flat_map(split).collect();
        let changed = path.len() > self.path.len() && path.iter().all(|p| !p.is_empty());
        changed.then(|| SymbolQuery { path, params: self.params.clone(), gaps: false })
    }

    /// The name read as one that a re-export shortened: Rust's `tokio::sync::Mutex` is declared
    /// as `tokio::sync::mutex::Mutex`.
    fn reexported(&self) -> Option<SymbolQuery> {
        let path = self.path.strip_prefix(&["crate".to_owned()]).unwrap_or(&self.path);
        (self.path.len() > 1 && !path.is_empty()).then(|| SymbolQuery { path: path.to_vec(), params: self.params.clone(), gaps: true })
    }

    fn matches(&self, name: &str, container: &str) -> bool {
        let path = full_path(name, container);
        let mut have = path.iter().rev();
        if self.gaps {
            let mut want = self.path.iter().rev();
            // Only modules are left out: `shop::Pear` is not `shop::Fruit::Pear`.
            let is_type = |h: &str| h.starts_with(char::is_uppercase);
            return have.next().zip(want.next()).is_some_and(|(h, w)| same_name(h, w))
                && want.all(|w| have.by_ref().take_while(|h| *h == w || !is_type(h)).any(|h| h == w));
        }
        for (i, want) in self.path.iter().rev().enumerate() {
            match have.next() {
                Some(h) if same_name(h, want) => {}
                // An engine may name only the innermost container, so a missing outer part is no
                // mismatch, but the owner itself has to be there.
                None if i > 1 => return true,
                _ => return false,
            }
        }
        true
    }
}

/// Splits `Map<K, V>, int` at the commas that separate parameters.
fn split_types(s: &str) -> Vec<&str> {
    let (mut out, mut depth, mut start) = (Vec::new(), 0, 0);
    for (i, c) in s.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            ',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out.retain(|t| !t.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_name_wins_in_its_own_language() {
        let left = |given: &str| {
            let symbol = |s: &'static str, c: &str| (s, json!({"name": "total", "containerName": c}));
            let mut found = vec![symbol("ts", "Cart"), symbol("java", "shop.Cart"), symbol("java", "old.shop.Cart")];
            prefer_full(&mut found, &SymbolQuery::parse(given).unwrap().path, |a, b| a == b);
            found.iter().map(|(_, x)| container_of(x).to_owned()).collect::<Vec<_>>()
        };
        assert_eq!(left("Cart#total"), ["Cart", "shop.Cart", "old.shop.Cart"]);
        assert_eq!(left("shop.Cart#total"), ["shop.Cart"]);
        assert_eq!(left("old.shop.Cart#total"), ["old.shop.Cart"]);
    }

    #[test]
    fn reexports_leave_modules_out() {
        let matches = |given: &str| {
            let q = SymbolQuery::parse(given).unwrap();
            assert!(!q.matches("lock", "tokio::sync::mutex::Mutex"), "{given}");
            q.reexported().is_some_and(|q| q.matches("lock", "tokio::sync::mutex::Mutex"))
        };
        assert!(matches("tokio::sync::Mutex#lock"));
        assert!(matches("crate::sync::Mutex::lock"));
        assert!(!matches("sync::tokio::Mutex#lock"));
        assert!(!matches("tokio::sync::lock::Mutex"));
        let value = SymbolQuery::parse("nu::Value").unwrap().reexported().unwrap();
        assert!(value.matches("Value", "nu::value") && !value.matches("Value", "nu::ast::Expr"));
    }

    #[test]
    fn positions_and_symbols_are_told_apart() {
        assert_eq!(split_position("a/B.java:12:foo"), Some(("a/B.java", 12, "foo")));
        assert_eq!(split_position("c:/x.kt:3:4"), Some(("c:/x.kt", 3, "4")));
        assert_eq!(split_position("com.acme::Foo"), None);
        assert_eq!(split_range("a.ts:12"), Some(("a.ts", 12, Last::Line(12))));
        assert_eq!(split_range("a.ts:12-20"), Some(("a.ts", 12, Last::Line(20))));
        assert_eq!(split_range("c:/a.ts:12:5-14:20"), Some(("c:/a.ts", 12, Last::Columns(5, 14, 20))));
        assert_eq!(split_range("a.ts:12:5-9"), Some(("a.ts", 12, Last::Columns(5, 12, 9))));
        assert_eq!(split_range("a.ts:12:x ? a : b:3"), Some(("a.ts", 12, Last::Text("x ? a : b:3"))));
        for place in ["a.ts:12:5", "a.ts:12:foo", "a.ts#Foo.bar", "Foo#bar(int)", "a.ts:12:foo  (x: a-b)"] {
            assert_eq!(split_range(place), None, "{place}");
        }
        assert!(SymbolQuery::parse("a/b.kt").is_err());
        assert!(SymbolQuery::parse("f(int").is_err());
    }

    #[test]
    fn php_names_are_found_however_they_are_written() {
        let (class, method) = (("Composer\\Factory", "Composer"), ("Composer\\Factory::create", "Composer\\Factory"));
        let m = |q: &str, (n, c): (&str, &str)| SymbolQuery::parse(q).unwrap().matches(n, c);
        for q in ["Factory", "Composer\\Factory", "\\Composer\\Factory"] {
            assert!(m(q, class) && !m(q, method), "{q}");
        }
        for q in ["create", "Factory::create", "Factory#create", "Composer\\Factory::create"] {
            assert!(m(q, method) && !m(q, class), "{q}");
        }
        assert!(!m("Other\\Factory", class));
        assert!(m("Factory::$io", ("Composer\\Factory::$io", "Composer\\Factory")));
        assert_eq!(last_part("Composer\\Factory::create"), "create");
        assert!(repeats("Composer\\Factory", "Composer") && !repeats("Factory", "Composer"));
    }

    #[test]
    fn symbols_match_by_name_container_and_parameters() {
        let m = |q: &str, n: &str, c: &str| SymbolQuery::parse(q).unwrap().matches(n, c);
        assert!(m("Gson", "Gson", "com.google.gson"));
        assert!(m("com.google.gson.Gson#toJson", "toJson(Object)", "com.google.gson.Gson"));
        assert!(m("com.google.gson.Gson#toJson", "toJson", "Gson"));
        assert!(!m("Gson#toJson", "toJson", "GsonBuilder"));
        assert!(!m("Gson#toJson", "toJson", ""));
        assert!(m("a.Outer#run", "run", "a.Outer<T>"));
        assert!(m("prop", "$prop", "Foo") && m("Foo::$prop", "prop", "Foo"));
        let binary = SymbolQuery::parse("a.Outer$Inner").unwrap().binary_name().unwrap();
        assert!(binary.matches("Inner", "a.Outer"));
        assert!(SymbolQuery::parse("$store").unwrap().binary_name().is_none());
        let p = |w: &str, sig: &str| {
            let q = SymbolQuery::parse(w).unwrap();
            same_types(&q.params.unwrap(), &parameters(sig).unwrap())
        };
        assert!(p("Gson#toJson(java.lang.Object)", "(final Object src): String"));
        assert!(p("f(Map, int)", "(Map<K, V> m, int n)"));
        assert!(p("f(Int, String)", "fun f(x: Int, y: kotlin.String?): Unit"));
        assert!(p("f(String, int[])", "(@Nullable final String s, int... n)"));
        assert!(p("f()", "(): void"));
        assert!(!p("f(int)", "(int a, int b)"));
        assert!(!p("f(CharRange)", "(final char ch): boolean"));
    }

    #[test]
    fn core_tasks_find_files_of_every_engine_of_their_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        std::fs::write(root.join("A.kt"), "fun main() {}\n").unwrap();
        let mut ws = Workspace::new(root.clone(), None);
        let plugins_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        ws.plugins = ["jvm", "python"]
            .into_iter()
            .map(|id| {
                let d = plugins_dir.join(id);
                let text = std::fs::read_to_string(d.join("plugin.toml")).unwrap();
                crate::plugin::parse(&text, &d).unwrap()
            })
            .collect();
        assert_eq!(ws.task("unused", &root).unwrap().plugin, "jvm");

        // When no root build file exists, Kotlin files also count for the jvm plugin's core tasks.
        std::fs::write(root.join("B.kt"), "fun helper() {}\n").unwrap();
        std::fs::write(root.join("c.py"), "def f(): pass\n").unwrap();
        assert_eq!(ws.task("unused", &root).unwrap().plugin, "jvm");
    }
}
