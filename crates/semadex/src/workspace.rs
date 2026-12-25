//! A project folder: which engines apply to it, and how names and positions are resolved.

use crate::error::{Error, Kind, Result};
use crate::plugin::{EngineSpec, Plugin, TaskSpec};
use crate::session::{self, Session};
use crate::text;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub struct Workspace {
    pub root: PathBuf,
    pub plugins: Vec<Plugin>,
    pub plugin_problems: Vec<String>,
    sessions: Mutex<Vec<Arc<Session>>>,
    /// Held while an engine starts, so two queries don't start it twice.
    starting: Mutex<()>,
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

impl Workspace {
    pub fn new(root: PathBuf, log: Option<PathBuf>) -> Workspace {
        let (plugins, plugin_problems) = crate::plugin::discover();
        Workspace { root, plugins, plugin_problems, sessions: Default::default(), starting: Default::default(), log, failures: Default::default(), drafts: Default::default() }
    }

    pub fn sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().clone()
    }

    /// Stops engines unused for `idle`, which gives their memory back.
    pub fn stop_idle(&self, idle: Duration) {
        let mut all = self.sessions.lock().unwrap();
        let (keep, stop): (Vec<_>, Vec<_>) = std::mem::take(&mut *all).into_iter().partition(|s| {
            // More than one owner means a query is running on it.
            s.client.alive() && (Arc::strong_count(s) > 1 || s.used.lock().unwrap().elapsed() < idle)
        });
        *all = keep;
        drop(all);
        drop(stop);
    }

    pub fn shown(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).display().to_string()
    }

    pub fn resolve_path(&self, given: &str, cwd: &Path) -> Result<PathBuf> {
        let g = Path::new(given);
        let tries = if g.is_absolute() { vec![g.to_owned()] } else { vec![cwd.join(g), self.root.join(g)] };
        tries
            .iter()
            .find_map(|t| t.canonicalize().ok().filter(|c| c.is_file()))
            .ok_or_else(|| Error::not_found(format!("no such file: {given}")))
    }

    fn engine_root(&self, spec: &EngineSpec, file: &Path) -> PathBuf {
        file.ancestors()
            .skip(1)
            .take_while(|d| d.starts_with(&self.root))
            .filter(|d| spec.roots.iter().any(|r| d.join(r).exists()))
            .last()
            .unwrap_or(&self.root)
            .to_owned()
    }

    pub(crate) fn specs(&self) -> impl Iterator<Item = &EngineSpec> {
        self.plugins.iter().flat_map(|p| &p.engines)
    }

    /// The engine for a file, started if needed and up to date with the disk.
    pub fn session_for(&self, file: &Path) -> Result<Arc<Session>> {
        let spec = self.specs().find(|e| e.language_of(file).is_some()).ok_or_else(|| {
            Error::new(
                Kind::NoEngine,
                format!("no installed plugin handles {}; `semadex status` lists what is installed", self.shown(file)),
            )
        })?;
        self.session(spec, &self.engine_root(spec, file))
    }

    /// Like `session_for`, for a loop over files: an engine synced by this query is not synced again.
    pub fn session_for_known(&self, file: &Path, synced: &mut Vec<Arc<Session>>) -> Result<Arc<Session>> {
        if let Some(s) = synced.iter().find(|s| s.spec.language_of(file).is_some() && self.engine_root(&s.spec, file) == s.root) {
            return Ok(s.clone());
        }
        let s = self.session_for(file)?;
        synced.push(s.clone());
        Ok(s)
    }

    pub(crate) fn running(&self, spec: &EngineSpec, root: &Path) -> Option<Arc<Session>> {
        let all = self.sessions.lock().unwrap();
        all.iter().find(|s| s.spec.id == spec.id && s.root == root && s.client.alive()).cloned()
    }

    pub(crate) fn session(&self, spec: &EngineSpec, root: &Path) -> Result<Arc<Session>> {
        let running = || self.running(spec, root);
        let s = match running() {
            Some(s) => s,
            None => {
                let _one = self.starting.lock().unwrap();
                match running() {
                    Some(s) => s,
                    None => {
                        let log = self
                            .log
                            .as_ref()
                            .and_then(|l| std::fs::OpenOptions::new().create(true).append(true).open(l).ok())
                            .map_or(std::process::Stdio::null(), Into::into);
                        let s = Arc::new(Session::start(spec, root, log)?);
                        let mut all = self.sessions.lock().unwrap();
                        all.retain(|s| s.client.alive());
                        all.push(s.clone());
                        s
                    }
                }
            }
        };
        // Started before its stubs are written, so the two engines load side by side.
        self.refresh_stubs(&s);
        s.sync()?;
        Ok(s)
    }

    /// Source files of the workspace that some plugin handles.
    pub fn source_files(&self) -> Vec<PathBuf> {
        let excluded: Vec<regex_lite::Regex> =
            self.specs().flat_map(|e| &e.exclude).filter_map(|r| regex_lite::Regex::new(r).ok()).collect();
        let mut files = session::walk(&self.root, |p| {
            let inner = || format!("/{}", self.shown(p));
            self.specs().any(|e| e.language_of(p).is_some()) && (excluded.is_empty() || !excluded.iter().any(|r| r.is_match(&inner())))
        });
        files.sort();
        files
    }

    /// Every engine this workspace has files for, on each of its roots. One that fails does not
    /// keep the others from answering; `failures` has the reason.
    pub fn all_sessions(&self) -> Result<Vec<Arc<Session>>> {
        let mut wanted: Vec<(&EngineSpec, PathBuf)> = Vec::new();
        for f in self.source_files() {
            if let Some(spec) = self.specs().find(|e| e.language_of(&f).is_some()) {
                let root = self.engine_root(spec, &f);
                if !wanted.iter().any(|(s, r)| s.id == spec.id && *r == root) {
                    wanted.push((spec, root));
                }
            }
        }
        if wanted.is_empty() {
            return Err(Error::new(Kind::NoEngine, "no file here belongs to an installed plugin"));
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

    pub fn tasks(&self) -> Vec<&TaskSpec> {
        let mut out: Vec<&TaskSpec> = Vec::new();
        for p in &self.plugins {
            let mut taken: Vec<&str> = Vec::new();
            for t in &p.tasks {
                let applies = t.when.as_ref().is_none_or(|w| self.root.join(w).exists());
                if applies && !taken.contains(&t.name.as_str()) {
                    taken.push(&t.name);
                    out.push(t);
                }
            }
        }
        out
    }

    /// Reads `file:line:column`, `file:line:name`, or a symbol such as `Type`, `Type#member` or `pkg.Type`.
    pub fn locate(&self, given: &str, cwd: &Path) -> Result<Place> {
        // Candidates carry their signature after two spaces; pasted back whole they still work.
        let given = given.split("  ").next().unwrap_or(given);
        if let Some((file, line, last)) = split_position(given) {
            let path = self.resolve_path(file, cwd)?;
            let content = session::read(&path)?;
            let l = text::line(&content, line.wrapping_sub(1))
                .ok_or_else(|| Error::usage(format!("{} has no line {line}", self.shown(&path))))?;
            let col = match last.parse::<usize>() {
                Ok(0) => return Err(Error::usage("columns count from 1")),
                Ok(c) => c,
                Err(_) => text::find_word(l, last)
                    .ok_or_else(|| Error::not_found(format!("`{last}` is not on {}:{line}", self.shown(&path))))?,
            };
            return Ok(Place { path, line: line - 1, character: text::to_utf16(l, col) });
        }
        // `src/a.ts#Foo.bar`: a symbol of one file, for languages without qualified names.
        let mut found = match given.split_once('#').map(|(f, n)| (self.resolve_path(f, cwd), n)) {
            Some((Ok(path), name)) => self.find_in_file(&path, name)?,
            _ => self.find_symbol(given)?,
        };
        match found.len() {
            0 => {
                let mut m = format!("no symbol `{given}`; `semadex search` finds partial names");
                self.failures().iter().for_each(|f| m += &format!("\nnote: {f}"));
                Err(Error::not_found(m))
            }
            1 => Ok(found.remove(0).place),
            n => {
                let mut e = Error::new(Kind::Ambiguous, format!("`{given}` matches {n} symbols; use one of these"));
                e.candidates = found.into_iter().map(|h| h.label).collect();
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
        let q = SymbolQuery::parse(name)?;
        let mut hits = Vec::new();
        let s = self.session_for(path)?;
        self.members(&s, path, &q, &mut hits)?;
        self.narrow(vec![(s, hits)], &q)
    }

    fn members(&self, s: &Session, path: &Path, q: &SymbolQuery, hits: &mut Vec<Hit>) -> Result<()> {
        s.open(path)?;
        let uri = text::uri(path);
        let tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": uri}}))?;
        let mut all = Vec::new();
        collect(&tree, "", &mut all);
        for m in all {
            if q.matches(&m.name, &m.container) {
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
        let mut hits: Vec<Hit> = Vec::new();
        let mut by_engine = Vec::new();
        for s in self.all_sessions()? {
            let ask = |name: &str| s.query("workspace/symbol", json!({"query": name}));
            for sym in ask(q.name())?.as_array().into_iter().flatten() {
                if q.matches(sym["name"].as_str().unwrap_or(""), sym["containerName"].as_str().unwrap_or("")) {
                    let (uri, start) = (sym["location"]["uri"].as_str(), &sym["location"]["range"]["start"]);
                    if !self.add_hit(&mut hits, uri, start, q.name())
                        && let Some(p) = uri.and_then(text::path_of).filter(|p| p.is_file())
                    {
                        // The engine knows the file and not yet the place in it.
                        self.members(&s, &p, q, &mut hits)?;
                    }
                }
            }
            // Engines may list only types; then look for the member inside its type.
            if hits.is_empty() && let Some(owner) = q.owner() {
                let mut files: Vec<PathBuf> = Vec::new();
                let outer = SymbolQuery { path: q.path[..q.path.len() - 1].to_vec(), params: None, gaps: q.gaps };
                for sym in ask(owner)?.as_array().into_iter().flatten() {
                    if outer.matches(sym["name"].as_str().unwrap_or(""), sym["containerName"].as_str().unwrap_or(""))
                        && let Some(p) = sym["location"]["uri"].as_str().and_then(text::path_of)
                        && !files.contains(&p)
                    {
                        files.push(p);
                    }
                }
                for p in files.iter().filter(|p| p.starts_with(&self.root)) {
                    self.members(&s, p, q, &mut hits)?;
                }
            }
            by_engine.push((s, std::mem::take(&mut hits)));
        }
        self.narrow(by_engine, q)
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
        for path in files.iter().filter(|p| p.starts_with(&self.root)) {
            s.open(path)?;
            let tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(path)}}))?;
            let mut all = Vec::new();
            collect(&tree, "", &mut all);
            for h in hits.iter_mut().filter(|h| h.place.path == *path) {
                let found = all.iter().find(|m| {
                    last_part(&m.name) == h.name && m.at["line"] == json!(h.place.line) && m.at["character"] == json!(h.place.character)
                });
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
        let Some(path) = uri.and_then(text::path_of) else { return false };
        // The other engine knows the declaration itself.
        if self.is_stub(&path) {
            return true;
        }
        let Ok(content) = session::read(&path) else { return false };
        let first = start["line"].as_u64().unwrap_or(0) as usize;
        let other = name.strip_prefix('$').map_or_else(|| format!("${name}"), str::to_owned);
        // Some engines give the start of the declaration, annotations included: move to the name.
        for n in first..first + 12 {
            let Some(l) = text::line(&content, n) else { break };
            let from = if n == first { start["character"].as_u64().unwrap_or(0) as usize } else { 0 };
            let skip = text::from_utf16(l, from) - 1;
            let rest: String = l.chars().skip(skip).collect();
            for name in [name, &other] {
                let Some(c) = text::find_word(&rest, name) else { continue };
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
fn split_position(s: &str) -> Option<(&str, usize, &str)> {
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

/// Number of the LSP symbol kind.
const CONSTRUCTOR: u64 = 9;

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
        let inner = full_path(name, container).join(".");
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
    let name = if name.contains(['\\']) || name.contains("::") { parts(name) } else { vec![bare(name).to_owned()] };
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
            return have.next().zip(want.next()).is_some_and(|(h, w)| same_name(h, w)) && want.all(|w| have.any(|h| h == w));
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
}
