//! What semadex can do. Every operation takes JSON and returns JSON; the CLI and the MCP
//! server are two ways to call them.

use crate::affected;
use crate::coverage;
use crate::dependencies;
use crate::duplicates;
use crate::edits::{Merged, Plan, text_edits};
use crate::error::{Error, Kind, Result};
use crate::generate;
use crate::flow::{Flow, Knows, Spot};
use crate::history;
use crate::memory;
use crate::missed;
use crate::taken;
use crate::libraries::{self, Question};
use crate::new_test;
use crate::plugin::{CoreTask, Coverage};
use crate::profile;
use crate::session::{self, Reports, Session};
use crate::settings::{Level, Settings};
use crate::shape;
use crate::stubs;
use crate::text;
use crate::unused;
use crate::workspace::{self, Place, Workspace, last_part, repeats};
use serde_json::{Map, Value, json};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_LIMIT: usize = 50;
/// From this many files on, an engine that can is asked about the whole project at once.
const WHOLE_PROJECT: usize = 20;
/// `check` names the quick fixes of this many problems, if this is time enough for it.
const FIXES_NAMED: usize = 20;
const FIXES_EACH: usize = 3;
const FIXES_TIME: Duration = Duration::from_millis(1500);

/// A symbol as one engine knows it: where to ask that engine about it, and its name there.
struct View {
    session: Arc<Session>,
    params: Value,
    name: Option<String>,
    /// Files in which the name stands, if the engine is of a project that only depends on the symbol's.
    files: Vec<PathBuf>,
}

/// Some engines have an error for the callers of what is no function, or the subtypes of what is no
/// type, where others find nothing.
fn nothing_if_unfit(answer: Result<Value>) -> Result<Value> {
    const UNFIT: [&str; 6] = ["is not a function", "not a type", "not a method", "not an interface", "no identifier found", "identifier not found"];
    match answer {
        Err(e) if UNFIT.iter().any(|u| e.message.contains(u)) => Ok(Value::Null),
        other => other,
    }
}

/// The place and message of a problem, and its quick fixes.
type Fixable = (Value, Vec<Value>);

pub struct Call<'a> {
    pub ws: &'a Workspace,
    pub params: &'a Value,
    settings: OnceCell<Settings>,
    /// Whether a name can only mean a type.
    types: Cell<bool>,
    /// Files of other projects in which the name stands, and of which no engine could tell more.
    uncovered: RefCell<Vec<PathBuf>>,
    /// Notes on usages that no engine is sure of.
    unsure: RefCell<Vec<String>>,
}

pub fn run(ws: &Workspace, op: &str, params: &Value) -> Result<Value> {
    let c = Call { ws, params, settings: OnceCell::new(), types: Cell::new(false), uncovered: RefCell::default(), unsure: RefCell::default() };
    // A draft is visible to the whole engine, so nothing else may run while one is shown.
    let drafting = op == "complete" && params["expr"].is_string();
    let _alone = drafting.then(|| ws.drafts.write().unwrap_or_else(|e| e.into_inner()));
    let _shared = (!drafting).then(|| ws.drafts.read().unwrap_or_else(|e| e.into_inner()));
    let mut answer = c.answer(op);
    match &mut answer {
        Ok(v) => name_projects(ws, v),
        // A refusal names files as well.
        Err(e) => {
            let from = ws.sessions().iter().map(|s| from_root(&ws.root, &s.root, &e.message)).find(|m| *m != e.message);
            e.message = from.unwrap_or_else(|| std::mem::take(&mut e.message));
        }
    }
    let mut notes: Vec<String> = c.note_uncovered().into_iter().collect();
    for s in ws.sessions() {
        for note in s.client.take_notes() {
            let note = from_root(&ws.root, &s.root, &note);
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
    }
    // Some engines say it themselves, and know more of it.
    if !notes.iter().any(|n| n.contains("is unknown there")) {
        notes.append(&mut c.unsure.borrow_mut());
    }
    match &mut answer {
        _ if notes.is_empty() => {}
        Ok(Value::Object(o)) => {
            if let Value::Array(all) = o.entry("notices").or_insert_with(|| json!([])) {
                all.extend(notes.into_iter().map(Value::String));
            }
        }
        // `nothing uses it` is only true for what was searched.
        Err(e) => notes.iter().for_each(|n| e.message += &format!("\nnote: {n}")),
        _ => {}
    }
    answer
}

/// An engine names files from the root of its own project, and who reads it stands in the one around it.
fn from_root(root: &Path, project: &Path, said: &str) -> String {
    let Ok(inside) = project.strip_prefix(root) else { return said.to_owned() };
    if inside.as_os_str().is_empty() {
        return said.to_owned();
    }
    let inside = crate::platform::slash(inside);
    let around = |c: char| c.is_whitespace() || "`'\"(),;".contains(c);
    let whole = |word: &str| {
        let file = if crate::platform::has_drive_prefix(word) { word } else { word.split(':').next().unwrap_or("") };
        let there = file.contains(['/', '\\', '.'])
            && !crate::platform::is_absolute_any(file)
            && !file.starts_with('.')
            && project.join(file).exists()
            && !root.join(file).exists();
        if there { format!("{inside}/{word}") } else { word.to_owned() }
    };
    said.split_inclusive(around)
        .map(|part| {
            let word = part.trim_end_matches(around);
            whole(word) + &part[word.len()..]
        })
        .collect()
}

/// The same for the data of a task.
fn paths_from_root(root: &Path, project: &Path, data: &mut Value) {
    match data {
        Value::Array(all) => all.iter_mut().for_each(|v| paths_from_root(root, project, v)),
        Value::Object(all) => {
            for (k, v) in all {
                match v {
                    Value::String(file) if k == "path" || k == "file" => *file = from_root(root, project, file),
                    _ => paths_from_root(root, project, v),
                }
            }
        }
        _ => {}
    }
}

/// Says of every result which project it is in, if not all are in the root's.
fn name_projects(ws: &Workspace, answer: &mut Value) {
    let mut known: HashMap<(PathBuf, Option<OsString>), Option<String>> = HashMap::new();
    let mut found = Vec::new();
    let mut each = |v: &Value| {
        let path = ws.root.join(v["path"].as_str().unwrap_or(""));
        // Files side by side may still be of different languages.
        let place = (path.with_file_name(""), path.extension().map(ToOwned::to_owned));
        found.push(v["path"].is_string().then(|| known.entry(place).or_insert_with(|| ws.project_of(&path)).clone()).flatten());
    };
    let single = !answer["items"].is_array();
    if single {
        each(answer);
    } else {
        answer["items"].as_array().into_iter().flatten().for_each(each);
    }
    if found.iter().flatten().all(|p| p == ".") {
        return;
    }
    let results = if single { std::slice::from_mut(answer) } else { answer["items"].as_array_mut().map_or(&mut [][..], Vec::as_mut_slice) };
    for (v, project) in results.iter_mut().zip(found) {
        if let (Some(p), Value::Object(o)) = (project, v) {
            o.insert("project".into(), json!(p));
        }
    }
}

impl Call<'_> {
    fn answer(&self, op: &str) -> Result<Value> {
        match op {
            "outline" => self.outline(),
            "search" => self.search(),
            "def" => self.definition(),
            "typedef" => self.locations("textDocument/typeDefinition", "typeDefinitionProvider"),
            "impl" => self.implementations(),
            "refs" => self.refs(),
            "doc" => self.doc(),
            "body" => self.body().map(|b| self.readable(b)),
            "complete" => self.complete(),
            "signature" => self.signature(),
            "expand" => self.expand(),
            "callers" => self.hierarchy("callHierarchy", "incomingCalls", "from"),
            "callees" => self.hierarchy("callHierarchy", "outgoingCalls", "to"),
            "supers" => self.hierarchy("typeHierarchy", "supertypes", ""),
            "subs" => self.hierarchy("typeHierarchy", "subtypes", ""),
            "check" => self.check(),
            "fixes" => self.fixes(),
            "rename" => self.rename(),
            "flow" => self.flow(),
            "history" => self.history(),
            "trace" => crate::trace::find(self.ws, self.need("text")?, self.cwd(), self.limit()),
            "format" => self.format(),
            "imports" => self.imports(),
            "tasks" => Ok(self.tasks()),
            "run" => self.run_task(),
            "status" => Ok(self.status()),
            "loading" => Ok(json!(self.loading())),
            _ => Err(Error::usage(format!("unknown operation `{op}`"))),
        }
    }
}

/// The problems that touch a line from `first` to `last`, both counted from 1.
fn on_lines(found: &[Value], first: u64, last: u64) -> impl Iterator<Item = &Value> {
    found.iter().filter(move |d| line_of(&d["range"]["start"]) <= last && line_of(&d["range"]["end"]) >= first)
}

fn actions_for(s: &Session, path: &Path, range: &Value, context: Value) -> Result<Vec<Value>> {
    let r = s.query("textDocument/codeAction", json!({"textDocument": {"uri": text::uri(path)}, "range": range, "context": context}))?;
    Ok(if let Value::Array(a) = r { a } else { Vec::new() })
}

fn is_quick(action: &Value) -> bool {
    action["kind"].as_str().unwrap_or("").starts_with("quickfix")
}

/// Whether an action only makes a tool say nothing.
fn suppresses(action: &Value) -> bool {
    action["title"].as_str().unwrap_or("").starts_with("Suppress ")
}

/// 1-based line of an LSP position.
fn line_of(pos: &Value) -> u64 {
    pos["line"].as_u64().unwrap_or(0) + 1
}

/// From here on an outline leaves out what functions have inside.
const OUTLINE_LIMIT: usize = 100;

/// How many files that still say a changed name are looked at for new errors.
const LEFT_ALONE: usize = 12;

/// More than this is only shown when asked for.
const OUTLINE_MOST: usize = 300;

/// Members are left out as long as this many declarations stay.
const OUTLINE_LEAST: usize = 20;

const KINDS: [&str; 26] = [
    "file", "module", "namespace", "package", "class", "method", "property", "field", "constructor", "enum",
    "interface", "function", "variable", "constant", "string", "number", "boolean", "array", "object", "key",
    "null", "enum-member", "struct", "event", "operator", "type-parameter",
];

const COMPLETION_KINDS: [&str; 25] = [
    "text", "method", "function", "constructor", "field", "variable", "class", "interface", "module", "property",
    "unit", "value", "enum", "keyword", "snippet", "color", "file", "reference", "folder", "enum-member",
    "constant", "struct", "event", "operator", "type-parameter",
];

fn kind_name(names: &[&'static str], v: &Value) -> &'static str {
    v.as_u64().and_then(|k| names.get((k as usize).wrapping_sub(1))).copied().unwrap_or("symbol")
}

fn symbol_kind(v: &Value) -> &'static str {
    // LSP has no number for `type A = B`; this one is ours.
    if *v == 101 { "type" } else { kind_name(&KINDS, v) }
}

/// Text of the forms LSP allows for documentation.
fn markup(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(markup).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n"),
        Value::Object(o) => o.get("value").and_then(Value::as_str).unwrap_or("").to_owned(),
        _ => String::new(),
    }
}

/// Leaves out the rules and blank lines engines put between the parts of a hover.
fn plain(t: &str) -> String {
    let mut out: Vec<&str> = t.lines().map(str::trim_end).filter(|l| *l != "---").collect();
    out.dedup_by(|a, b| a.is_empty() && b.is_empty());
    out.join("\n").trim().to_owned()
}

/// Drops nulls and empty strings, so answers carry only what is known.
fn tidy(v: Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.into_iter().filter(|(_, v)| !v.is_null() && v.as_str() != Some("")).collect::<Map<_, _>>(),
        ),
        v => v,
    }
}

/// Source lines of files, read once.
#[derive(Default)]
struct Lines(BTreeMap<PathBuf, Option<String>>);

impl Lines {
    fn get(&mut self, p: &Path, line0: usize) -> Option<&str> {
        self.0.entry(p.to_owned()).or_insert_with(|| session::read(p).ok()).as_deref().and_then(|t| text::line(t, line0))
    }
}

/// How many classes of libraries a search opens to give their line.
const PLACED: usize = 5;

/// One symbol a search found, as every engine that knows it tells it.
struct Found {
    own: bool,
    by: Vec<(Arc<Session>, Value)>,
}

impl Call<'_> {
    fn str(&self, key: &str) -> Option<&str> {
        self.params[key].as_str()
    }

    fn need(&self, key: &str) -> Result<&str> {
        self.str(key).filter(|s| !s.is_empty()).ok_or_else(|| Error::usage(format!("`{key}` is missing")))
    }

    fn flag(&self, key: &str) -> bool {
        self.params[key].as_bool().unwrap_or(false)
    }

    fn cwd(&self) -> &Path {
        self.str("cwd").map_or(&self.ws.root, Path::new)
    }

    /// How many results to give; 0 as asked for means all.
    fn limit(&self) -> usize {
        match self.params["limit"].as_u64() {
            Some(0) => usize::MAX,
            n => n.map_or(DEFAULT_LIMIT, |n| n as usize),
        }
    }

    /// Cuts a list to the limit and says how many there were.
    fn page(&self, mut items: Vec<Value>) -> Result<Value> {
        let total = items.len();
        items.truncate(self.limit());
        Ok(json!({"items": items, "total": total}))
    }

    fn paths(&self, all: fn(&Workspace) -> Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let given = self.params["paths"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let mut out = Vec::new();
        for g in given {
            let dir = [self.cwd().join(g), self.ws.root.join(g)].into_iter().find_map(|d| crate::platform::canonical(&d).ok().filter(|d| d.is_dir()));
            match dir {
                Some(d) => out.extend(all(self.ws).into_iter().filter(|f| f.starts_with(&d))),
                None => out.push(self.ws.resolve_path(g, self.cwd())?),
            }
        }
        Ok(out)
    }

    /// Resolves `at` and opens its file in the right engine.
    fn at(&self) -> Result<(Arc<Session>, Place, Value)> {
        let place = self.ws.locate_kind(self.need("at")?, self.cwd(), if self.types.get() { workspace::is_type } else { |_| true })?;
        let s = self.ws.session_for(&place.path)?;
        s.open(&place.path)?;
        let p = json!({"textDocument": {"uri": text::uri(&place.path)}, "position": text::position(place.line, place.character)});
        Ok((s, place, p))
    }

    fn require(&self, s: &Session, provider: &str) -> Result<()> {
        if s.client.supports(provider) {
            return Ok(());
        }
        Err(Error::new(Kind::NoEngine, format!("the {} engine does not offer this yet", s.spec.id)))
    }

    fn location(&self, uri: &Value, range: &Value, lines: &mut Lines) -> Value {
        let start = &range["start"];
        let (line, ch) = (line_of(start), start["character"].as_u64().unwrap_or(0) as usize);
        let uri = uri.as_str().unwrap_or("");
        let Some(p) = text::path_of(uri) else {
            return json!({"path": uri, "line": line, "col": ch + 1});
        };
        let p = self.ws.real(p);
        let (p, line, ch) = self.ws.unstub(p, line as usize - 1, ch);
        let line = line as u64 + 1;
        let l = lines.get(&p, line as usize - 1).unwrap_or("");
        let col = text::from_utf16(l, ch);
        json!({"path": self.ws.shown(&p), "line": line, "col": col, "text": text::around(l, col)})
    }

    fn location_list(&self, answer: &Value) -> Vec<Value> {
        let mut lines = Lines::default();
        let one = [answer.clone()];
        let list = match answer {
            Value::Array(a) => a.as_slice(),
            Value::Null => &[],
            _ => &one,
        };
        let mut out: Vec<Value> = list
            .iter()
            .map(|l| match l.get("targetUri") {
                Some(u) => self.location(u, &l["targetSelectionRange"], &mut lines),
                None => self.location(&l["uri"], &l["range"], &mut lines),
            })
            .collect();
        sort_locations(&mut out);
        out
    }

    /// Declarations of a file, or of a type given by name, wherever it comes from.
    fn outline(&self) -> Result<Value> {
        let given = self.need("path")?;
        let (path, at) = match self.ws.resolve_path(given, self.cwd()) {
            Ok(p) => (p, None),
            Err(e) if (given.contains('/') || crate::platform::has_drive_prefix(given) || given.starts_with(".\\") || given.starts_with("..\\")) && !given.contains('#') => return Err(e),
            Err(e) => {
                let place = self.ws.locate(given, self.cwd()).map_err(|l| if l.kind == Kind::NotFound { e } else { l })?;
                (place.path.clone(), Some(place))
            }
        };
        let s = self.ws.session_for(&path)?;
        self.require(&s, "documentSymbolProvider")?;
        let mut out = self.outline_of(&s, &path, at.as_ref())?;
        if self.flag("inherited") {
            let place = at.ok_or_else(|| Error::usage("inherited members are for a type; give its name"))?;
            self.require(&s, "typeHierarchyProvider")?;
            let mut all = Vec::new();
            for (name, place) in self.ws.supertypes(&s, &place)? {
                let mut o = self.outline_of(&s, &place.path, Some(&place))?;
                o["type"] = json!(name);
                all.push(o);
            }
            out["inherited"] = json!(all);
        }
        Ok(out)
    }

    /// The outline of a file, or of the declaration at a place in it.
    fn outline_of(&self, s: &Session, path: &Path, at: Option<&Place>) -> Result<Value> {
        s.open(path)?;
        let mut tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(path)}}))?;
        if let Some(own) = at.and_then(|p| workspace::declaration_at(&tree, (p.line as u64, p.character as u64))) {
            // Members can stand outside the type, as in Rust.
            let more = tree.as_array().into_iter().flatten().filter(|s| s["extends"].is_string() && s["extends"] == own["name"]);
            tree = std::iter::once(own).chain(more).cloned().collect();
        }
        fn convert(v: &Value) -> Vec<Value> {
            let mut out: Vec<Value> = v
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| {
                    let range = s.get("range").unwrap_or(&s["location"]["range"]);
                    let start = s.get("selectionRange").unwrap_or(range);
                    let mut o = tidy(json!({
                        "name": s["name"], "kind": symbol_kind(&s["kind"]), "detail": s["detail"],
                        "line": line_of(&start["start"]), "end": line_of(&range["end"]),
                    }));
                    let inner = convert(&s["children"]);
                    if !inner.is_empty() {
                        o["children"] = json!(inner);
                    }
                    o
                })
                .collect();
            out.sort_by_key(|o| o["line"].as_u64());
            out
        }
        let mut symbols = convert(&tree);
        if symbols.is_empty() {
            return Err(Error::not_found(format!("{} declares nothing", self.ws.shown(path))));
        }
        // What functions and values have inside is the first to go. Members of types always stay.
        fn count(v: &[Value]) -> usize {
            v.iter().map(|s| 1 + s["children"].as_array().map_or(0, |c| count(c))).sum()
        }
        fn depth(v: &[Value]) -> usize {
            v.iter().map(|s| 1 + s["children"].as_array().map_or(0, |c| depth(c))).max().unwrap_or(0)
        }
        /// How many there are down to a depth.
        fn at_depth(v: &[Value], to: usize) -> usize {
            if to == 0 { 0 } else { v.iter().map(|s| 1 + s["children"].as_array().map_or(0, |c| at_depth(c, to - 1))).sum() }
        }
        /// Leaves only the number of what is deeper.
        fn close(v: &mut [Value], to: usize) {
            for s in v {
                let Some(inner) = s.get_mut("children").and_then(Value::as_array_mut) else { continue };
                if to > 1 {
                    close(inner, to - 1);
                } else {
                    s["inside"] = json!(count(inner));
                    s.as_object_mut().map(|o| o.remove("children"));
                }
            }
        }
        /// Keeps the first `left`.
        fn cut(v: &mut Vec<Value>, left: &mut usize) {
            let mut kept = 0;
            for s in v.iter_mut() {
                if *left == 0 {
                    break;
                }
                (*left, kept) = (*left - 1, kept + 1);
                if let Some(inner) = s.get_mut("children").and_then(Value::as_array_mut) {
                    let all = count(inner);
                    cut(inner, left);
                    let gone = all - count(inner);
                    if gone > 0 {
                        s["inside"] = json!(gone);
                    }
                }
            }
            v.truncate(kept);
        }
        fn fold(v: &mut Value) {
            let holds_members =
                ["class", "interface", "enum", "struct", "object", "module", "namespace", "package", "type", "file"];
            let open = holds_members.contains(&v["kind"].as_str().unwrap_or(""));
            if let Some(inner) = v.get_mut("children").and_then(Value::as_array_mut) {
                if open {
                    inner.iter_mut().for_each(fold);
                } else {
                    v["inside"] = json!(count(inner));
                    v.as_object_mut().map(|o| o.remove("children"));
                }
            }
        }
        if count(&symbols) > self.limit().max(OUTLINE_LIMIT) {
            match (at, &mut symbols[..]) {
                // Asked for by name, so what it has inside is the answer.
                (Some(_), [one]) => one["children"].as_array_mut().into_iter().flatten().for_each(fold),
                (_, all) => all.iter_mut().for_each(fold),
            }
        }
        // Of a file as long as a book, members go too.
        let most = self.limit().max(OUTLINE_MOST);
        let total = count(&symbols);
        while count(&symbols) > most {
            let deepest = depth(&symbols);
            if deepest < 2 || at_depth(&symbols, deepest - 1) < OUTLINE_LEAST {
                break;
            }
            close(&mut symbols, deepest - 1);
        }
        // Or one type has nearly all of them.
        let mut left = most;
        cut(&mut symbols, &mut left);
        let mut answer = json!({"path": self.ws.shown(path), "symbols": symbols});
        if count(answer["symbols"].as_array().map_or(&[], Vec::as_slice)) < total {
            answer["declarations"] = json!(total);
        }
        Ok(answer)
    }

    fn search(&self) -> Result<Value> {
        let query = self.need("query")?;
        let kind = self.str("kind");
        if let Some(k) = kind.filter(|k| *k != "type" && !KINDS.contains(k)) {
            return Err(Error::usage(format!("unknown kind `{k}`; use one of {}, type", KINDS.join(", "))));
        }
        // Engines know short names; the rest of a full one is checked here.
        let last = query.rsplit(['.', '#', '\\', '$', ':', '/']).find(|p| !p.is_empty()).unwrap_or(query);
        let full = last.len() < query.len();
        let mut found: Vec<Found> = Vec::new();
        for s in self.ws.all_sessions()? {
            if !s.client.supports("workspaceSymbolProvider") {
                continue;
            }
            let mut list = s.query("workspace/symbol", json!({"query": last}))?;
            for sym in list.as_array_mut().map(std::mem::take).unwrap_or_default() {
                let other = kind.is_some_and(|want| want != symbol_kind(&sym["kind"]));
                if other || self.ws.is_stub_uri(&sym["location"]["uri"]) || (full && !names_match(query, &sym)) {
                    continue;
                }
                let own = self.ws.is_own(&sym);
                // Two engines may know one library class; the first that can place it will do.
                // One of the project is at one place, whatever they call what is around it.
                let same = |f: &&mut Found| {
                    let other = &f.by[0].1;
                    let place = |s: &Value| (s["location"]["uri"].clone(), s["location"]["range"]["start"].clone());
                    own == f.own && if own { place(other) == place(&sym) && last_part(workspace::name_of(other)) == last_part(workspace::name_of(&sym)) } else { ["name", "containerName"].iter().all(|k| other[*k] == sym[*k]) }
                };
                match found.iter_mut().find(same) {
                    Some(f) => f.by.push((s.clone(), sym)),
                    None => found.push(Found { own, by: vec![(s.clone(), sym)] }),
                }
            }
        }
        let name = |f: &Found| last_part(f.by[0].1["name"].as_str().unwrap_or(""));
        // Libraries answer only when the project has nothing by this name, or when asked for.
        if !self.flag("libraries") && found.iter().any(|f| f.own) {
            let known = found.iter().any(|f| f.own && name(f) == last);
            found.retain(|f| f.own || (!known && name(f) == last));
        }
        // Exact names first, then prefixes, then the rest; among those, types and functions before
        // members, which often share one name.
        let is_member = |s: &Value| {
            matches!(symbol_kind(&s["kind"]), "method" | "property" | "field" | "constructor" | "enum-member" | "key")
        };
        found.sort_by_cached_key(|f| {
            let n = name(f);
            let prefix = n.to_lowercase().starts_with(&last.to_lowercase());
            let at = &f.by[0].1["location"];
            let number = |k: &str| at["range"]["start"][k].as_u64();
            let place = (at["uri"].as_str().unwrap_or("").to_owned(), number("line"), number("character"));
            (n != last, !prefix, !f.own, n == last && is_member(&f.by[0].1), f.by[0].1["name"].as_str().unwrap_or("").len(), place)
        });
        let total = found.len();
        found.truncate(self.limit());
        let mut lines = Lines::default();
        let mut items = Vec::new();
        for (i, mut f) in found.into_iter().enumerate() {
            // Placing a library class can mean decompiling it. The later ones are given by archive
            // and full name, which is enough to ask for them.
            let far = i >= PLACED && f.by[0].1["location"]["range"].is_null();
            let sym = if far { f.by.remove(0).1 } else { self.ws.place_one(f.by)?.unwrap_or_default() };
            let mut o = match sym["location"]["uri"].as_str().and_then(text::path_of) {
                Some(p) if far => json!({"path": self.ws.shown(&p)}),
                Some(_) => self.location(&sym["location"]["uri"], &sym["location"]["range"], &mut lines),
                None => continue,
            };
            o["name"] = sym["name"].clone();
            o["kind"] = json!(symbol_kind(&sym["kind"]));
            let container = sym["containerName"].as_str().unwrap_or("");
            if !repeats(sym["name"].as_str().unwrap_or(""), container) {
                o["container"] = json!(container);
            }
            items.push(tidy(o));
        }
        // A member of a type, for engines that list only types.
        if full && items.is_empty() {
            for p in self.ws.places(query).unwrap_or_default() {
                let at = json!({"start": text::position(p.line, p.character)});
                let mut o = self.location(&json!(text::uri(&p.path)), &at, &mut lines);
                o["name"] = json!(last);
                items.push(o);
            }
        }
        let failures = self.ws.failures();
        let none = || {
            let notes: String = failures.iter().map(|f| format!("\nnote: {f}")).collect();
            format!("nothing matches `{query}`{notes}")
        };
        let items = some(items, none)?;
        let mut v = json!({"total": total.max(items.len()), "items": items});
        if !failures.is_empty() {
            v["notices"] = json!(failures);
        }
        Ok(v)
    }

    fn locations(&self, method: &str, provider: &str) -> Result<Value> {
        let (s, _, p) = self.at()?;
        self.require(&s, provider)?;
        let items = self.location_list(&s.query(method, p)?);
        some(items, || format!("no result for `{}`", self.str("at").unwrap_or(""))).and_then(|i| self.page(i))
    }

    fn definition(&self) -> Result<Value> {
        let (s, _, p) = self.at()?;
        self.require(&s, "definitionProvider")?;
        let items = self.location_list(&self.defined(&s, &p)?);
        some(items, || format!("no result for `{}`", self.str("at").unwrap_or(""))).and_then(|i| self.page(i))
    }

    /// The engine's answer to where the symbol at `p` is defined. Asked at the definition itself, engines of
    /// languages with separate declarations lead back to the declaration, for people who jump between
    /// the two. The definition is still the answer then.
    fn defined(&self, s: &Session, p: &Value) -> Result<Value> {
        let answer = s.query("textDocument/definition", p.clone())?;
        let list = if answer.is_array() { answer.clone() } else { json!([answer]) };
        let [one] = list.as_array().map_or(&[][..], Vec::as_slice) else { return Ok(answer) };
        let (uri, range) = target(one);
        let of_project = |uri: &Value| uri.as_str().and_then(text::path_of).is_some_and(|f| f.starts_with(&self.ws.root));
        if !of_project(uri) || holds(uri, range, p) {
            return Ok(answer);
        }
        let there = json!({"textDocument": {"uri": uri}, "position": range["start"]});
        let back = s.query("textDocument/definition", there).unwrap_or_default();
        let back = if back.is_array() { back } else { json!([back]) };
        let own = back.as_array().into_iter().flatten().find(|b| {
            let (uri, range) = target(b);
            holds(uri, range, p)
        });
        Ok(own.map_or(answer, |own| json!([own])))
    }

    /// Where the symbol at a place is declared, as its own engine sees it.
    fn declaration(&self, s: &Session, p: &Value) -> Result<Option<(PathBuf, Value)>> {
        if !s.client.supports("definitionProvider") {
            return Ok(None);
        }
        let d = self.defined(s, p)?;
        let first = if d.is_array() { d[0].clone() } else { d };
        let (uri, range) = target(&first);
        Ok(uri.as_str().and_then(text::path_of).map(|path| (path, range["start"].clone())))
    }

    /// The symbol at a place, in its own engine and in those of the projects of this repository that depend on its
    /// project.
    fn views_of_projects(&self, s: Arc<Session>, place: Place, p: Value) -> Result<Vec<View>> {
        /// Engines take memory, and time to start.
        const MOST: usize = 6;
        let (path, start) = self.declaration(&s, &p)?.unwrap_or((place.path, p["position"].clone()));
        let path = crate::platform::canonical(&path).unwrap_or(path);
        let as_asked = |s, params| Ok(vec![View { session: s, params, name: None, files: Vec::new() }]);
        if !path.starts_with(&self.ws.root) || !self.ws.handles(&s.spec, &path) {
            return as_asked(s, p);
        }
        let content = session::read(&path)?;
        let (line, character) = (line_of(&start) as usize - 1, start["character"].as_u64().unwrap_or(0) as usize);
        let Some(name) = text::word_at(&content, line, character).filter(|n| !n.is_empty()) else { return as_asked(s, p) };
        let mut dependents = self.ws.dependents(&path, name);
        if dependents.is_empty() {
            return as_asked(s, p);
        }
        let home = self.ws.session_for(&path)?;
        home.open(&path)?;
        // Nobody else sees what is local to a function.
        let tree = home.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(&path)}}))?;
        fn has(tree: &Value, name: &str) -> bool {
            tree.as_array().into_iter().flatten().any(|t| last_part(workspace::name_of(t)) == name || has(&t["children"], name))
        }
        if !has(&tree, name) {
            return as_asked(s, p);
        }
        let left = dependents.split_off(dependents.len().min(MOST));
        self.uncovered.borrow_mut().extend(left.into_iter().flat_map(|(_, files)| files));
        let here = json!({"textDocument": {"uri": text::uri(&path)}, "position": start});
        let mut views = vec![View { session: home.clone(), params: here.clone(), name: None, files: Vec::new() }];
        for (root, files) in dependents {
            let session = self.ws.session(&home.spec, &root)?;
            session.open(&path)?;
            views.push(View { session, params: here.clone(), name: None, files });
        }
        Ok(views)
    }

    /// The symbol at the place asked about, in every engine that knows uses of it. The first is
    /// the engine of the language it is declared in.
    fn views(&self) -> Result<Vec<View>> {
        let (s, place, p) = self.at()?;
        let alone = |s, params| Ok(vec![View { session: s, params, name: None, files: Vec::new() }]);
        let Some((reader, writer)) = self.ws.pair(&s)? else {
            return self.views_of_projects(s, place, p);
        };
        let (path, start) = self.declaration(&s, &p)?.unwrap_or((place.path, p["position"].clone()));
        let number = |k: &str| start[k].as_u64().unwrap_or(0) as usize;
        let (path, line, character) = self.ws.unstub(path, number("line"), number("character"));
        if !path.starts_with(&self.ws.root) {
            return alone(s, p);
        }
        let here = json!({"textDocument": {"uri": text::uri(&path)}, "position": text::position(line, character)});
        let view = |s: &Arc<Session>, params: Value, name| View { session: s.clone(), params, name, files: Vec::new() };
        if reader.spec.language_of(&path).is_some() {
            reader.open(&path)?;
            return Ok(vec![view(&reader, here.clone(), None), view(&writer, here, None)]);
        }
        writer.open(&path)?;
        let mut views = vec![view(&writer, here, None)];
        let dir = reader.stubs_dir.as_deref().unwrap_or(Path::new("/"));
        views.extend(stubs::names_for(dir, &path, line, character).into_iter().map(|n| {
            let p = json!({"textDocument": {"uri": text::uri(&n.path)}, "position": text::position(n.line, n.character)});
            view(&reader, p, Some(n.name))
        }));
        Ok(views)
    }

    fn note_uncovered(&self) -> Option<String> {
        const NAMED: usize = 5;
        let files = self.uncovered.take();
        let shown: Vec<String> = files.iter().take(NAMED).map(|f| self.ws.shown(f)).collect();
        let more = if files.len() > NAMED { format!(" and {} more", files.len() - NAMED) } else { String::new() };
        let count = if files.len() == 1 { "a file".to_owned() } else { format!("{} files", files.len()) };
        (!files.is_empty()).then(|| format!("the name also stands in {count} of other projects here that depend on this one, which this doesn't cover: {}{more}", shown.join(", ")))
    }

    /// Asks every view that can answer, and puts the lists together.
    fn ask_views(&self, method: &str, provider: &str, more: Value) -> Result<Vec<Value>> {
        let views = self.views()?;
        self.require(&views[0].session, provider)?;
        let mut all = Vec::new();
        for v in views.into_iter().filter(|v| v.session.client.supports(provider)) {
            let mut p = v.params;
            more.as_object().into_iter().flatten().for_each(|(k, x)| p[k] = x.clone());
            let answer = nothing_if_unfit(v.session.query(method, p))?;
            // The packages of that project may not be installed.
            let known = |l: &Value| target(l).0.as_str().and_then(text::path_of).is_some_and(|f| v.files.contains(&self.ws.real(f)));
            if !answer.as_array().is_some_and(|a| a.iter().any(known)) {
                self.uncovered.borrow_mut().extend(v.files);
            }
            match answer {
                Value::Array(a) => all.extend(a),
                Value::Null => {}
                one => all.push(one),
            }
        }
        Ok(all)
    }

    /// What to say of a symbol with an empty answer, or that there is no symbol: a place that is off by a line would
    /// else look like code that nobody uses.
    fn nothing(&self, about: String) -> String {
        // A name that was found is one.
        if self.str("at").and_then(|a| a.rsplit(':').next()).is_none_or(|last| last.parse::<usize>().is_err()) {
            return about;
        }
        let Ok((s, place, p)) = self.at() else { return about };
        let asked = |provider: &str, method: &str| s.client.supports(provider) && s.query(method, p.clone()).is_ok_and(|v| !empty(&v));
        if !s.client.supports("definitionProvider") || asked("definitionProvider", "textDocument/definition") || asked("hoverProvider", "textDocument/hover") {
            return about;
        }
        let content = session::read(&place.path).unwrap_or_default();
        let line = text::line(&content, place.line).unwrap_or("").trim();
        let line = if line.is_empty() { "an empty line".to_owned() } else { format!("where the line is `{line}`") };
        format!("the engine knows no symbol at `{}`, {line}", self.str("at").unwrap_or(""))
    }

    fn implementations(&self) -> Result<Value> {
        let mut all = self.ask_views("textDocument/implementation", "implementationProvider", json!({}))?;
        // Some engines count what was asked about as well.
        let own = self.at().and_then(|(s, _, p)| self.declaration(&s, &p)).ok().flatten();
        let own = own.map(|(path, start)| (self.ws.real(path), line_of(&start)));
        all.retain(|l| {
            let (uri, range) = target(l);
            uri.as_str().and_then(text::path_of).map(|p| (self.ws.real(p), line_of(&range["start"]))) != own
        });
        let items = self.location_list(&json!(all));
        some(items, || self.nothing(format!("nothing implements or overrides `{}`", self.str("at").unwrap_or("")))).and_then(|i| self.page(i))
    }

    fn refs(&self) -> Result<Value> {
        let more = json!({"context": {"includeDeclaration": self.flag("declaration")}});
        let mut all = self.ask_views("textDocument/references", "referencesProvider", more)?;
        // What the stubs mention, the engine that wrote them has found in the source.
        all.retain(|l| !self.ws.is_stub_uri(&l["uri"]));
        all.extend(self.missed(self.lines_of(&all), "counted"));
        let items = self.location_list(&json!(all));
        some(items, || self.nothing(format!("`{}` is not used", self.str("at").unwrap_or("")))).and_then(|i| self.page(i))
    }

    /// The lines of locations, for `missed`.
    fn lines_of(&self, locations: &[Value]) -> HashSet<missed::Line> {
        let line = |l: &Value| Some((self.ws.real(text::path_of(target(l).0.as_str()?)?), line_of(&target(l).1["start"])));
        locations.iter().filter_map(line).collect()
    }

    /// The lines that the edits of a workspace edit touch, for `missed`.
    fn lines_changed(&self, edits: &Value) -> HashSet<missed::Line> {
        let line = |(uri, edits): (Value, &Value)| {
            let path = uri.as_str().and_then(text::path_of).map(|p| self.ws.real(p));
            // One edit may change several lines.
            let lines = |e: &Value| line_of(&e["range"]["start"])..=line_of(&e["range"]["end"]);
            edits.as_array().into_iter().flatten().flat_map(lines).filter_map(|l| Some((path.clone()?, l))).collect::<Vec<_>>()
        };
        text_edits(edits).flat_map(line).collect()
    }

    /// The usages of the symbol asked about that the engine left out of `known`, and a note on those that no engine
    /// is sure of. `done` is what didn't happen to them.
    fn missed(&self, known: HashSet<missed::Line>, done: &str) -> Vec<Value> {
        let look = || -> Result<Vec<Value>> {
            let (s, place, p) = self.at()?;
            let (path, start) = self.declaration(&s, &p)?.unwrap_or((place.path, p["position"].clone()));
            let number = |k: &str| start[k].as_u64().unwrap_or(0) as usize;
            let (path, line, character) = self.ws.unstub(path, number("line"), number("character"));
            let path = self.ws.real(path);
            if !path.starts_with(&self.ws.root) {
                return Ok(Vec::new());
            }
            let content = session::read(&path)?;
            let Some(name) = text::word_at(&content, line, character) else { return Ok(Vec::new()) };
            let missed = missed::look(self.ws, &path, (line as u64, character as u64), name, &known)?;
            self.unsure.borrow_mut().extend(missed.notes(self.ws, name, done));
            Ok(missed.used)
        };
        // It is a second look: without it the answer is what the engine says.
        look().unwrap_or_default()
    }

    /// Says where a symbol is used as well, though the engine left it out.
    fn note_left_out(&self, used: &[Value], how: &str) {
        let shown: Vec<String> = used.iter().filter_map(|l| Some(format!("{}:{}", self.ws.shown(&text::path_of(l["uri"].as_str()?)?), line_of(&l["range"]["start"])))).collect();
        if !shown.is_empty() {
            self.unsure.borrow_mut().push(format!("{how}: {}", shown.join(", ")));
        }
    }

    fn doc(&self) -> Result<Value> {
        let (mut s, place, mut p) = self.at()?;
        // Of a declaration known by its stub, the source has the documentation.
        if s.spec.stubs.is_some()
            && let Some((path, start)) = self.declaration(&s, &p)?
            && self.ws.is_stub(&path)
        {
            let number = |k: &str| start[k].as_u64().unwrap_or(0) as usize;
            let (path, line, character) = self.ws.unstub(path, number("line"), number("character"));
            if !self.ws.is_stub(&path) {
                s = self.ws.session_for(&path)?;
                s.open(&path)?;
                p = json!({"textDocument": {"uri": text::uri(&path)}, "position": text::position(line, character)});
            }
        }
        self.require(&s, "hoverProvider")?;
        let mut t = markup(&s.query("textDocument/hover", p.clone())?["contents"]);
        if t.trim().is_empty() {
            return Err(Error::not_found("there is no symbol at this place"));
        }
        // Another engine may know the text of what this one only knows compiled.
        let has_text = |t: &str| {
            let mut in_code = false;
            plain(t).lines().any(|l| {
                let fence = l.starts_with("```");
                in_code ^= fence;
                !in_code && !fence && !l.trim().is_empty() && !l.starts_with("in `") && !l.starts_with("Returns here: ") && !l.starts_with("---") && !(l.starts_with('*') && l.ends_with('*'))
            })
        };
        if !has_text(&t)
            && let Some((path, start)) = self.declaration(&s, &p)?
            && !path.starts_with(&self.ws.root)
        {
            let writer = self.ws.session_for(&path)?;
            if writer.spec.id != s.spec.id {
                writer.open(&path)?;
                let more = markup(&writer.query("textDocument/hover", json!({"textDocument": {"uri": text::uri(&path)}, "position": start}))?["contents"]);
                if has_text(&more) {
                    t = more;
                }
            }
        }
        Ok(json!({"path": self.ws.shown(&place.path), "line": place.line + 1, "doc": plain(&t)}))
    }

    /// The source of the declaration at a place, or of the one its name refers to.
    fn body(&self) -> Result<Value> {
        let (s, mut place, p) = self.at()?;
        if let Some((path, start)) = self.declaration(&s, &p)? {
            let (path, line, character) =
                self.ws.unstub(path, line_of(&start) as usize - 1, start["character"].as_u64().unwrap_or(0) as usize);
            place = Place { path, line, character };
        }
        let (s, content, tree) = self.read(&place.path)?;
        let own = self.source(&place, &content, &tree).ok_or_else(|| Error::not_found("no declaration at this place"))?;
        // Another engine may be able to decompile what this one could not.
        let empty = |v: &Value| v["code"].as_str().is_some_and(|c| c.contains("/* compiled code */"));
        if empty(&own)
            && let Some(other) = self.ws.same_in_other_engine(&s, &content, &tree, &place)?
        {
            let (_, content, tree) = self.read(&other.path)?;
            if let Some(better) = self.source(&other, &content, &tree).filter(|v| !empty(v)) {
                return Ok(better);
            }
        }
        Ok(own)
    }

    fn history(&self) -> Result<Value> {
        let own = self.body()?;
        let (Some(shown), Some(first), Some(last)) = (own["path"].as_str(), own["line"].as_u64(), own["end"].as_u64()) else {
            return Err(Error::internal("a declaration without a place"));
        };
        let path = self.ws.root.join(shown);
        if !path.starts_with(&self.ws.root) {
            return Err(Error::usage(format!("{shown} is not part of this project")));
        }
        let v = history::of(&self.ws.root, &path, &session::read(&path)?, first as usize - 1..last as usize, self.limit(), self.flag("patch"))?;
        history::or_none(v, self.need("at")?)
    }

    fn flow(&self) -> Result<Value> {
        let (_, place, _) = self.at()?;
        let content = session::read(&place.path)?;
        let line = text::line(&content, place.line).unwrap_or("");
        let at = (place.path.clone(), place.line + 1, text::from_utf16(line, place.character));
        let _look = session::OneLook::begin();
        // Each way gets its share.
        let one = self.flag("from") != self.flag("to");
        let mut flow = Flow::new(self, if one { self.limit() } else { self.limit().div_ceil(2) });
        let mut v = json!({"path": self.ws.shown(&at.0), "line": at.1, "col": at.2});
        let mut any = false;
        for (key, back) in [("from", true), ("to", false)] {
            if one && !self.flag(key) {
                continue;
            }
            let way = flow.follow(&at, back)?.unwrap_or_default();
            any |= way["steps"].as_array().is_some_and(|s| !s.is_empty());
            v[key] = way["steps"].clone();
            if way["more"] == json!(true) {
                v["more"] = json!(true);
            }
        }
        if !any {
            return Err(Error::not_found(format!("nothing gives `{}` a value that can be followed, or takes it", self.need("at")?)));
        }
        Ok(v)
    }

    /// Asks one operation about one place.
    fn ask(&self, op: &str, at: &Spot) -> Result<Vec<Spot>> {
        let params = json!({"at": format!("{}:{}:{}", at.0.display(), at.1, at.2), "cwd": self.ws.root, "limit": 0});
        let answer = Call { ws: self.ws, params: &params, settings: OnceCell::new(), types: Cell::new(false), uncovered: RefCell::default(), unsure: RefCell::default() }.answer(op);
        let all = match answer {
            Ok(v) => v["items"].as_array().cloned().unwrap_or_default(),
            Err(e) if e.kind == Kind::NotFound || e.kind == Kind::NoEngine => Vec::new(),
            Err(e) => return Err(e),
        };
        let spot = |i: &Value| Some((self.ws.root.join(i["path"].as_str()?), i["line"].as_u64()? as usize, i["col"].as_u64()? as usize));
        Ok(all.iter().filter_map(spot).filter(|s| s.0.starts_with(&self.ws.root)).collect())
    }

    /// A file as its engine has it, with its symbols.
    fn read(&self, path: &Path) -> Result<(Arc<Session>, String, Value)> {
        let s = self.ws.session_for(path)?;
        let content = s.open(path)?;
        let tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(path)}}))?;
        Ok((s, content, tree))
    }

    /// What fits into a head: lines of a normal length, and not a whole book of them.
    fn readable(&self, mut body: Value) -> Value {
        const MOST: usize = 40_000;
        if self.params["limit"] == json!(0) {
            return body;
        }
        let code = text::narrow(body["code"].as_str().unwrap_or(""));
        let mut end = code.len();
        if end > MOST {
            end = code.char_indices().map(|(i, _)| i).take_while(|i| *i <= MOST).last().unwrap_or(0);
            end = code[..end].rfind('\n').unwrap_or(end);
            let shown = code[..end].lines().count() as u64;
            let from = body["line"].as_u64().unwrap_or(1);
            body["notices"] = json!([format!("this ends at line {} of {}; --limit 0 shows all", from + shown - 1, body["end"])]);
        }
        body["code"] = json!(code[..end]);
        body
    }

    fn source(&self, place: &Place, content: &str, tree: &Value) -> Option<Value> {
        let range = innermost(tree, (place.line as u64, place.character as u64))?;
        let (from, to) = (line_of(&range["start"]) as usize, line_of(&range["end"]) as usize);
        let code: Vec<&str> = content.lines().skip(from - 1).take(to + 1 - from).collect();
        Some(json!({"path": self.ws.shown(&place.path), "line": from, "end": to, "code": code.join("\n")}))
    }

    fn complete(&self) -> Result<Value> {
        let mut place = self.ws.locate(self.need("at")?, self.cwd());
        // Text on a line of its own needs no column.
        let line = if place.is_err() && self.str("expr").is_some() { self.ws.locate_range(self.need("at")?, self.cwd()).ok().flatten() } else { None };
        let is_line = line.is_some();
        if let Some(r) = line {
            place = Ok(Place { path: r.path, line: r.start.0, character: r.start.1 });
        }
        let mut place = place?;
        // In a function given by its name, what counts is what its code can see. One of a single line is split for it.
        let mut split = None;
        if self.str("expr").is_some()
            && !is_line
            && workspace::split_position(self.need("at")?).is_none()
            && let Ok(body) = self.body()
            && let (Some(line), Some(code)) = (body["line"].as_u64(), body["code"].as_str())
            && let Some(inside) = crate::debug::first_statement(code, place.path.extension().and_then(|e| e.to_str()).unwrap_or(""))
        {
            place = Place { line: line as usize - 1 + inside.0, character: 0, ..place };
            split = inside.1;
        }
        let s = self.ws.session_for(&place.path)?;
        self.require(&s, "completionProvider")?;
        let uri = text::uri(&place.path);
        // The answer, and what is wrong with the name before the dot if there is none.
        let ask = |line: usize, character: usize, before: &str| {
            let answer = s.query("textDocument/completion", json!({"textDocument": {"uri": uri}, "position": text::position(line, character), "context": {"triggerKind": 1}}))?;
            let is_empty = [&answer, &answer["items"]].iter().all(|l| l.as_array().is_none_or(Vec::is_empty));
            let owner = before.strip_suffix(&trailing_word(before)).and_then(|b| b.strip_suffix('.')).map(trailing_word).unwrap_or_default();
            if !is_empty || owner.is_empty() || !owner.starts_with(|c: char| c.is_alphabetic() || c == '_') {
                return Ok((answer, None));
            }
            let at = character.saturating_sub(trailing_word(before).encode_utf16().count() + 2);
            let hover = s.query("textDocument/hover", json!({"textDocument": {"uri": uri}, "position": text::position(line, at)})).unwrap_or_default();
            let known = !hover["contents"].is_null();
            Ok((answer, Some(match trailing_word(before).as_str() {
                _ if !known => format!("`{owner}` is not known here"),
                "" => format!("nothing to complete: the type of `{owner}` has no members, or was not found"),
                typed => format!("`{owner}` has nothing that starts with `{typed}`, or its type was not found"),
            })))
        };
        let ((answer, wrong), typed, member) = match self.str("expr") {
            // Completes text that is not in the file, as if typed on a line of its own.
            Some(expr) => {
                let content = s.open(&place.path)?;
                let at = text::offset(&content, &text::position(place.line, 0));
                let indent = text::indent_at(&content, at);
                let expr = &format!("{indent}{}", expr.replace('\n', &format!("\n{indent}")));
                let (draft, before) = match split {
                    None => (format!("{}{expr}\n{}", &content[..at], &content[at..]), 0),
                    // Python wants what follows to be as far in.
                    Some(byte) => (format!("{}\n    {expr}\n    {indent}{}", &content[..at + byte], content[at + byte..].trim_start_matches(' ')), 1),
                };
                let expr = &if split.is_some() { format!("    {expr}") } else { expr.clone() };
                let row = place.line + before + expr.matches('\n').count();
                let col = expr.rsplit('\n').next().unwrap_or("").encode_utf16().count();
                let typed = trailing_word(expr);
                let member = expr[..expr.len() - typed.len()].ends_with('.');
                (s.with_draft(&place.path, &draft, || ask(row, col, expr))?, typed, member)
            }
            None => {
                let content = s.open(&place.path)?;
                let l = text::line(&content, place.line).unwrap_or("");
                let col = text::from_utf16(l, place.character) - 1;
                let before: String = l.chars().take(col).collect();
                let typed = trailing_word(&before);
                let member = before[..before.len() - typed.len()].ends_with('.');
                (ask(place.line, place.character, &before)?, typed, member)
            }
        };
        let list = if answer.is_array() { &answer } else { &answer["items"] };
        let mut list: Vec<&Value> = list.as_array().into_iter().flatten().collect();
        // Kind 1 is a word of the file, which an engine offers when it doesn't know the type.
        list.retain(|i| i["kind"] != json!(1));
        list.retain(|i| {
            let f = i["filterText"].as_str().or(i["label"].as_str()).unwrap_or("");
            typed.is_empty() || f.to_lowercase().starts_with(&typed.to_lowercase())
        });
        list.sort_by_key(|i| i["sortText"].as_str().or(i["label"].as_str()).unwrap_or("").to_owned());
        let items = list
            .into_iter()
            .map(|i| {
                let more = [&i["labelDetails"]["detail"], &i["labelDetails"]["description"]];
                let more: Vec<&str> = more.iter().filter_map(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).collect();
                let detail = i["detail"].as_str().map(str::to_owned).unwrap_or_else(|| more.join(" "));
                tidy(json!({"name": i["label"], "kind": kind_name(&COMPLETION_KINDS, &i["kind"]), "detail": detail,
                    "deprecated": (i["deprecated"] == json!(true)).then_some(true)}))
            })
            .collect();
        let nothing = || if member { "nothing to complete here: the type of what is before the dot isn't known, or it has no such member" } else { "nothing to complete here" };
        some(items, || wrong.unwrap_or_else(|| nothing().into())).and_then(|i| self.page(i))
    }

    fn signature(&self) -> Result<Value> {
        let (s, _, p) = self.at()?;
        self.require(&s, "signatureHelpProvider")?;
        let r = s.query("textDocument/signatureHelp", p)?;
        let active = r["activeSignature"].as_u64();
        let param = r["activeParameter"].as_u64();
        let items: Vec<Value> = r["signatures"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, g)| {
                tidy(json!({"signature": g["label"], "doc": markup(&g["documentation"]),
                    "active": (active == Some(i as u64)).then_some(true)}))
            })
            .collect();
        let items = some(items, || "this place is not inside a call's arguments".into())?;
        let mut v = self.page(items)?;
        if let Some(p) = param {
            v["parameter"] = json!(p + 1);
        }
        Ok(v)
    }

    fn expand(&self) -> Result<Value> {
        let (s, _, p) = self.at()?;
        if s.client.capabilities["experimental"]["expandMacro"] != json!(true) {
            return Err(Error::new(Kind::NoEngine, format!("the {} engine does not expand macros", s.spec.id)));
        }
        let r = s.query("semadex/expandMacro", p)?;
        let code = r["expansion"].as_str().ok_or_else(|| Error::not_found("no macro is used at this place"))?;
        Ok(json!({"name": r["name"], "expansion": code.trim_end()}))
    }

    fn hierarchy(&self, family: &str, step: &str, side: &str) -> Result<Value> {
        self.types.set(family == "typeHierarchy");
        let views = self.views()?;
        let provider = format!("{family}Provider");
        self.require(&views[0].session, &provider)?;
        let prepare = format!("textDocument/prepare{}{}", family[..1].to_uppercase(), &family[1..]);
        let mut start = Vec::new();
        for v in views.into_iter().filter(|v| v.session.client.supports(&provider)) {
            let found = nothing_if_unfit(v.session.query(&prepare, v.params))?;
            if found.as_array().is_none_or(Vec::is_empty) {
                self.uncovered.borrow_mut().extend(v.files);
            }
            start.extend(found.as_array().into_iter().flatten().map(|i| (v.session.clone(), i.clone())));
        }
        let mut lines = Lines::default();
        let mut items: Vec<Value> = Vec::new();
        for (s, item) in &start {
            for r in s.query(&format!("{family}/{step}"), json!({"item": item}))?.as_array().into_iter().flatten() {
                let it = if side.is_empty() { r } else { &r[side] };
                let mut o = self.location(&it["uri"], &it["selectionRange"], &mut lines);
                o["name"] = it["name"].clone();
                o["kind"] = json!(symbol_kind(&it["kind"]));
                o["detail"] = it["detail"].clone();
                let mut sites: Vec<u64> = r["fromRanges"].as_array().into_iter().flatten().map(|f| line_of(&f["start"])).collect();
                sites.sort_unstable();
                sites.dedup();
                if !sites.is_empty() {
                    o["calls"] = json!(sites);
                }
                // Two engines may both have found it.
                if !items.iter().any(|i| ["path", "line", "col"].iter().all(|k| i[*k] == o[*k])) {
                    items.push(tidy(o));
                }
            }
        }
        sort_locations(&mut items);
        if step == "incomingCalls" {
            let calls = |i: &Value| i["calls"].as_array().into_iter().flatten().filter_map(Value::as_u64).map(|l| (self.ws.root.join(i["path"].as_str().unwrap_or("")), l)).collect::<Vec<_>>();
            let used = self.missed(items.iter().flat_map(calls).collect(), "counted");
            self.note_left_out(&used, "it is also used here, which the engine did not count");
        }
        let hint = if step == "incomingCalls" { "; `refs` lists all usages" } else { "" };
        some(items, || self.nothing(format!("no {} of `{}`{hint}", step_name(step), self.str("at").unwrap_or("")))).and_then(|i| self.page(i))
    }

    /// Files named by the call, those git says changed, or all of them.
    /// The files a query is about; `all` lists those it can be about.
    fn chosen_files(&self, all: fn(&Workspace) -> Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        if self.flag("changed") {
            return self.changed_files(all);
        }
        let named = self.paths(all)?;
        if !named.is_empty() {
            return Ok(named);
        }
        if self.flag("all") {
            return Ok(all(self.ws));
        }
        Err(Error::usage("name files or folders, or pass --changed or --all"))
    }

    fn changed_files(&self, all: fn(&Workspace) -> Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let changed = history::changed(&self.ws.root, self.str("base").unwrap_or("HEAD"))?;
        let ours = all(self.ws);
        Ok(changed.into_iter().filter(|p| ours.contains(p)).collect())
    }

    fn check(&self) -> Result<Value> {
        let files = self.chosen_files(Workspace::checked_files)?;
        // Elsewhere a mistake in the settings only means that there are none.
        let _ = self.settings.set(Settings::of(&self.ws.root)?);
        let floor = severity_rank(self.str("severity").unwrap_or("warning"))?;
        let at_least = |p: &Value| severity_rank(p["severity"].as_str().unwrap_or("")).is_ok_and(|r| r <= floor);
        let mut synced = Vec::new();
        let mut items = Vec::new();
        let mut unchecked = Vec::new();
        let mut missing = Vec::new();
        let mut whole = Vec::new();
        let mut reports = HashMap::new();
        let mut others: Vec<(Arc<Session>, Reports)> = Vec::new();
        let (mut checked, mut ignored, mut off) = (0, 0, 0);
        let mut complete = true;
        for f in &files {
            // Trying again takes a walk through the whole project, for each file.
            let engine = self.ws.engine_of(f);
            let known = if missing.contains(&engine) { None } else { Some(self.ws.checker_for(f, &mut synced)) };
            let s = match known {
                Some(Ok(s)) => s,
                None => {
                    unchecked.push(json!(self.ws.shown(f)));
                    continue;
                }
                Some(Err(e)) if e.kind == Kind::NoEngine => {
                    missing.push(engine);
                    unchecked.push(json!(self.ws.shown(f)));
                    continue;
                }
                Some(Err(e)) => return Err(e),
            };
            complete &= s.spec.check == Coverage::Complete;
            checked += 1;
            let at = others.iter().position(|(o, _)| Arc::ptr_eq(o, &s)).unwrap_or_else(|| {
                others.push((s.clone(), Reports::new()));
                others.len() - 1
            });
            let more = &mut others[at].1;
            if files.len() >= WHOLE_PROJECT && !whole.iter().any(|(w, _)| Arc::ptr_eq(w, &s)) {
                whole.push((s.clone(), s.all_diagnostics(&files, more)?));
            }
            let report = whole.iter_mut().find(|(w, _)| Arc::ptr_eq(w, &s)).and_then(|(_, all)| all.as_mut()?.remove(&text::uri(f)));
            // A file the report leaves out was not checked, which is not the same as clean.
            let found = match report {
                Some(Some(found)) => found,
                Some(None) => {
                    checked -= 1;
                    ignored += 1;
                    continue;
                }
                None => s.diagnostics_and_more(f, more)?,
            };
            off += self.switched_off(&s, f, &found);
            items.extend(self.problems(&s, f, &found).into_iter().filter(at_least));
            if !found.is_empty() {
                reports.insert(self.ws.shown(f), (s, found));
            }
        }
        let ours: HashSet<&PathBuf> = files.iter().collect();
        for (s, more) in &others {
            for (f, found) in more.iter().filter(|(f, _)| !ours.contains(f)) {
                off += self.switched_off(s, f, found);
                // First, since much of the rest can come from it.
                items.splice(0..0, self.problems(s, f, found).into_iter().filter(at_least));
            }
        }
        items.sort_by_key(|p| severity_rank(p["severity"].as_str().unwrap_or("")).unwrap_or(9));
        let errors = items.iter().filter(|p| p["severity"] == "error").count();
        // Sorted by severity, so the first is the worst. 0 is an error.
        let worst = items.first().and_then(|p| severity_rank(p["severity"].as_str()?).ok());
        let mut v = self.page(items)?;
        self.add_fixes(&mut v["items"], &reports);
        v["worst"] = json!(worst);
        v["errors"] = json!(errors);
        v["files"] = json!(checked);
        if ignored > 0 {
            v["ignored"] = json!(ignored);
        }
        if off > 0 {
            v["off"] = json!(off);
        }
        v["complete"] = json!(complete);
        v["verify"] = json!(self.ws.tasks().iter().any(|t| t.name == "verify"));
        // A half-read project makes for wrong errors, so say it here.
        let notices: Vec<String> = synced.iter().flat_map(|s| s.notices()).collect();
        if !notices.is_empty() {
            v["notices"] = json!(notices);
        }
        if !unchecked.is_empty() {
            v["unchecked"] = json!(unchecked);
        }
        Ok(v)
    }

    /// What the project's settings say of a problem.
    fn level(&self, s: &Session, f: &Path, d: &Value) -> Option<Level> {
        let settings = self.settings.get_or_init(|| Settings::of(&self.ws.root).unwrap_or_default());
        settings.level(f, &s.spec.id, &code_of(d))
    }

    fn switched_off(&self, s: &Session, f: &Path, found: &[Value]) -> usize {
        found.iter().filter(|d| self.level(s, f, d) == Some(Level::Off)).count()
    }

    fn problems(&self, s: &Session, f: &Path, found: &[Value]) -> Vec<Value> {
        let mut lines = Lines::default();
        let uri = json!(text::uri(f));
        let mut out: Vec<Value> = found
            .iter()
            .filter_map(|d| {
                let own = match d["severity"].as_u64() {
                    Some(2) => Level::Warning,
                    Some(3) => Level::Info,
                    Some(4) => Level::Hint,
                    _ => Level::Error,
                };
                let severity = self.level(s, f, d).unwrap_or(own).name()?;
                let mut o = self.location(&uri, &d["range"], &mut lines);
                o["severity"] = json!(severity);
                o["code"] = json!(code_of(d));
                o["message"] = d["message"].clone();
                o["source"] = d["source"].clone();
                let related: Vec<Value> = d["relatedInformation"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|r| {
                        let mut l = self.location(&r["location"]["uri"], &r["location"]["range"], &mut Lines::default());
                        l["message"] = r["message"].clone();
                        l
                    })
                    .collect();
                if !related.is_empty() {
                    o["related"] = json!(related);
                }
                Some(tidy(o))
            })
            .collect();
        sort_locations(&mut out);
        out
    }

    /// Names the quick fixes of the first problems, under the numbers `fixes` gives them at the
    /// problem's place. Extra help, so it takes little time and never fails.
    fn add_fixes(&self, problems: &mut Value, reports: &HashMap<String, (Arc<Session>, Vec<Value>)>) {
        let began = Instant::now();
        let mut lines: HashMap<(String, u64), Vec<Fixable>> = HashMap::new();
        for p in problems.as_array_mut().into_iter().flatten().take(FIXES_NAMED) {
            let (Some(shown), Some(line)) = (p["path"].as_str(), p["line"].as_u64()) else { continue };
            let Some((s, found)) = reports.get(shown) else { continue };
            let key = (shown.to_owned(), line);
            if !lines.contains_key(&key) {
                if began.elapsed() > FIXES_TIME {
                    return;
                }
                lines.insert(key.clone(), self.numbered_fixes(s, &self.ws.root.join(shown), found, line).unwrap_or_default());
            }
            let own = lines[&key].iter().find(|(d, _)| ["line", "col", "message"].iter().all(|k| d[k] == p[k]));
            if let Some((_, fixes)) = own.filter(|(_, f)| !f.is_empty()) {
                p["fixes"] = json!(fixes[..fixes.len().min(FIXES_EACH)]);
                if fixes.len() > FIXES_EACH {
                    p["more_fixes"] = json!(fixes.len() - FIXES_EACH);
                }
            }
        }
    }

    /// The problems of a line, each with its quick fixes and their numbers in the list of `fixes`.
    fn numbered_fixes(&self, s: &Session, path: &Path, found: &[Value], line: u64) -> Result<Vec<Fixable>> {
        if s.client.capabilities.get("codeActionProvider").is_none_or(|c| *c == json!(false)) {
            return Ok(Vec::new());
        }
        s.open(path)?;
        let uri = json!(text::uri(path));
        let mut titles: Vec<Value> = Vec::new();
        let mut out = Vec::new();
        for d in on_lines(found, line, line) {
            let mut own: Vec<Value> = Vec::new();
            for a in actions_for(s, path, &d["range"], json!({"diagnostics": [d], "only": ["quickfix"]}))? {
                // To say nothing any more is no repair; `fixes` has it last.
                if a.get("disabled").is_some() || !is_quick(&a) || suppresses(&a) {
                    continue;
                }
                // What is offered again is about the line, or the problem before.
                if !titles.contains(&a["title"]) {
                    titles.push(a["title"].clone());
                    own.push(json!({"n": titles.len(), "title": a["title"]}));
                }
            }
            let mut place = self.location(&uri, &d["range"], &mut Lines::default());
            place["message"] = d["message"].clone();
            out.push((place, own));
        }
        Ok(out)
    }

    /// Code actions offered for a line, or one of them applied.
    fn fixes(&self) -> Result<Value> {
        let given = self.need("at")?;
        let (path, start, end) = match self.ws.locate_range(given, self.cwd())? {
            Some(r) => (r.path, r.start, r.end),
            None => {
                let p = self.ws.locate(given, self.cwd())?;
                (p.path, (p.line, p.character), (p.line, p.character))
            }
        };
        let s = self.ws.session_for(&path)?;
        self.require(&s, "codeActionProvider")?;
        s.open(&path)?;
        let found = s.diagnostics(&path)?;
        let near: Vec<&Value> = on_lines(&found, start.0 as u64 + 1, end.0 as u64 + 1).collect();
        // Asked per problem at its own range, for fixes only, plus once for the place itself.
        let mut asks: Vec<(Value, Value)> =
            near.iter().map(|d| (d["range"].clone(), json!({"diagnostics": [d], "only": ["quickfix"]}))).collect();
        let range = json!({"start": text::position(start.0, start.1), "end": text::position(end.0, end.1)});
        asks.push((range, json!({"diagnostics": near})));
        let (mut actions, mut refused): (Vec<Value>, Vec<Value>) = Default::default();
        for (range, context) in asks {
            for a in actions_for(&s, &path, &range, context)? {
                let list = if a.get("disabled").is_none() { &mut actions } else { &mut refused };
                if !list.iter().any(|b| b["title"] == a["title"]) {
                    list.push(a);
                }
            }
        }
        // Whoever selects code wants to move it.
        let extracts = |a: &Value| start != end && a["kind"].as_str().unwrap_or("").starts_with("refactor.extract");
        actions.sort_by_key(|a| match () {
            () if extracts(a) => 0,
            () if is_quick(a) => 1 + usize::from(suppresses(a)),
            () => 3,
        });
        let at = (start.0 as u64, start.1 as u64);
        let test = match path.extension().and_then(|e| e.to_str()) {
            Some("java" | "kt") if start.0 == end.0 => {
                let (_, content, tree) = self.read(&path)?;
                new_test::wanted(&self.ws.root, &path, &content, &tree, at).map(|w| (w, content))
            }
            _ => None,
        };
        actions.extend(test.as_ref().map(|(w, _)| new_test::action(w)));
        let actions = some(actions, || {
            let reasons = refused.iter().map(|a| format!("\n{}: {}", a["title"].as_str().unwrap_or(""), a["disabled"]["reason"].as_str().unwrap_or("")));
            format!("no fixes offered here{}", reasons.collect::<String>())
        })?;
        let Some(n) = self.params["pick"].as_u64() else {
            let mut items: Vec<Value> = actions
                .iter()
                .enumerate()
                .map(|(i, a)| tidy(json!({"n": i + 1, "title": a["title"], "kind": a["kind"], "new_name": a["data"]["newName"]})))
                .collect();
            if start != end {
                items.extend(refused.iter().map(|a| tidy(json!({"title": a["title"], "kind": a["kind"], "refused": a["disabled"]["reason"]}))));
            }
            let mut v = self.page(items)?;
            if start == end && !refused.is_empty() {
                v["refused"] = json!(refused.len());
            }
            return Ok(v);
        };
        let mut a = actions
            .get((n as usize).wrapping_sub(1))
            .cloned()
            .ok_or_else(|| Error::usage(format!("there is no fix {n}; {} are offered", actions.len())))?;
        if let Some(name) = self.params["name"].as_str() {
            if a["data"].get("newName").is_none() {
                return Err(Error::usage(format!("{} makes nothing that could be named", a["title"])));
            }
            a["data"]["newName"] = json!(name);
        }
        if let (Some((w, content)), true) = (&test, a["data"]["newTest"] == json!(true)) {
            a["edit"] = new_test::change(w, content, a["data"]["newName"].as_str().unwrap_or(""))?;
        }
        let declaration = a["data"]["declaration"].clone();
        if a.get("edit").is_none() {
            a = s.resolve_action(a)?;
        }
        if let Some(why) = a["disabled"]["reason"].as_str() {
            return Err(Error::usage(why));
        }
        if a.get("edit").is_none() {
            return Err(Error::usage(format!("{} needs an editor and can't be applied here", a["title"])));
        }
        if let (elsewhere @ Value::Object(_), Some((reader, writer))) = (&a["data"]["elsewhere"], self.ws.pair(&s)?) {
            let mut edit = Merged::default();
            edit.add(&a["edit"], |u| !self.ws.is_stub_uri(u))?;
            let data = json!({"textDocument": {"uri": text::uri(&path)}, "position": declaration, "fromJava": elsewhere});
            let rest = writer.query("codeAction/resolve", json!({"title": a["title"], "data": data}))?;
            if let Some(why) = rest["disabled"]["reason"].as_str() {
                return Err(Error::usage(format!("Kotlin code that uses it can't be changed along: {why}")));
            }
            if rest.get("edit").is_some() {
                edit.add(&rest["edit"], |_| true)?;
            }
            return self.finish_checked(Plan::from_workspace_edit(&edit.into_workspace_edit())?, &[reader, writer], &path, &[]);
        }
        if !declaration.is_null() {
            self.refuse_foreign_uses(&s, &path, &declaration)?;
        }
        // Usages that no engine knows for sure stay as they are when a declaration changes or goes. Those that it does
        // know may be right as they are.
        let changes_usages = |title: &str| {
            let title = title.to_lowercase();
            const WORDS: [&str; 10] = ["signature", "parameters", "delete", "inline", "static", "into a", "push ", "pull ", "private", "protected"];
            !title.starts_with("extract") && WORDS.iter().any(|w| title.contains(w))
        };
        if start == end && a["kind"].as_str().is_some_and(|k| k.starts_with("refactor")) && a["title"].as_str().is_some_and(changes_usages) {
            self.missed(self.lines_changed(&a["edit"]), "changed");
        }
        let parts = a["data"]["java"].as_array().cloned().unwrap_or_default();
        if let (false, Some((reader, writer))) = (parts.is_empty(), self.ws.pair(&s)?) {
            let mut edit = Merged::default();
            edit.add(&a["edit"], |_| true)?;
            for part in &parts {
                self.change_reader(&reader, part, &mut edit)?;
            }
            return self.finish_checked(Plan::from_workspace_edit(&edit.into_workspace_edit())?, &[reader, writer], &path, &[]);
        }
        let mut plan = Plan::from_workspace_edit(&a["edit"])?;
        plan.drop_unchanged();
        if plan.is_empty() && self.params["name"].is_null() && a["data"].get("newName").is_some() {
            return Err(Error::usage(format!("without a new name this changes nothing; say in `name` what you want ({})", a["title"].as_str().unwrap_or(""))));
        }
        // What it makes may get a name that is taken.
        if let Some(name) = self.str("name").filter(|n| n.chars().all(|c| c.is_alphanumeric() || c == '_')) {
            taken::refuse(self.ws, &s, &a["edit"], name, false)?;
        }
        self.finish_checked(plan, std::slice::from_ref(&s), &path, &[])
    }

    /// Changes the code of the language that reads the stubs along with a declaration that they are
    /// made of. The engine of the declaration says how in `part`.
    fn change_reader(&self, reader: &Arc<Session>, part: &Value, edit: &mut Merged) -> Result<()> {
        // The first that finds code to change does it for all that override each other.
        for place in part["places"].as_array().into_iter().flatten() {
            if self.change_reader_at(reader, place, &part["change"], edit)? {
                return Ok(());
            }
        }
        Ok(())
    }

    fn change_reader_at(&self, reader: &Arc<Session>, place: &Value, change: &Value, edit: &mut Merged) -> Result<bool> {
        let number = |k: &str| place["position"][k].as_u64().unwrap_or(0) as usize;
        let source = place["uri"].as_str().and_then(text::path_of).ok_or_else(|| Error::internal("a part of the change has no file"))?;
        let dir = reader.stubs_dir.as_deref().unwrap_or(Path::new("/"));
        let mut changed = false;
        for n in stubs::names_for(dir, &source, number("line"), number("character")) {
            let uri = text::uri(&n.path);
            let at = text::position(n.line, n.character);
            let asked = json!({"textDocument": {"uri": uri}, "position": at, "context": {"includeDeclaration": false}});
            let uses = reader.query("textDocument/references", asked)?;
            let first = uses.as_array().into_iter().flatten().find(|u| !self.ws.is_stub_uri(&u["uri"]));
            let refuse = |why: &str| match first {
                None => Ok(()),
                Some(u) => {
                    let place = self.location(&u["uri"], &u["range"], &mut Lines::default());
                    let (file, line) = (place["path"].as_str().unwrap_or(""), &place["line"]);
                    Err(Error::usage(format!("{file}:{line} uses `{}`; {why}", n.name)))
                }
            };
            let content = session::read(&n.path)?;
            let line = content.lines().nth(n.line).unwrap_or("");
            // A class is at the place of its constructor too.
            let is_method = line.split_once(n.name.as_str()).is_some_and(|(_, rest)| rest.starts_with('('));
            let (named, name) = if let Some(all) = change["parameters"].as_object() {
                let list = |k: &str| all[k].as_array().cloned().unwrap_or_default();
                let (old, new) = (list("old"), list("new"));
                let old: Vec<&str> = old.iter().filter_map(Value::as_str).collect();
                let new: Vec<_> = new.iter().map(|p| (p["name"].as_str().unwrap_or(""), p["declared"].as_str())).collect();
                // Without parameters is what a constructor has whose parameters all have default values.
                if all["overloads"] != json!(true) && !old.is_empty() && line.contains(&format!("{}()", n.name)) {
                    refuse("the call leaves out what has a default value now, and has to give all of it then")?;
                    continue;
                }
                match stubs::parameters(line, &old, &new) {
                    Some(text) if is_method && (first.is_some() || all["overridden"] == json!(true)) => ("signature", text),
                    _ => continue,
                }
            } else if let (Some(from), Some(to)) = (change["invert"]["from"].as_str(), change["invert"]["to"].as_str()) {
                match stubs::renamed(&n.name, from, to) {
                    // What it is set to would have to change as well.
                    Some(new) if n.name == from || !n.name.starts_with("set") => ("invert_boolean", new),
                    _ => {
                        refuse("it can't be changed along")?;
                        continue;
                    }
                }
            } else if let Some(class) = change["class"].as_str() {
                ("facade", class.to_owned())
            } else if let Some(package) = change["package"].as_str() {
                // An object has a field at its place, too.
                if !line.contains(" {") || is_method {
                    continue;
                }
                ("move", package.to_owned())
            } else {
                refuse(change["refused"].as_str().unwrap_or("it can't be changed along"))?;
                continue;
            };
            if first.is_none() && matches!(named, "facade" | "move") {
                continue;
            }
            let range = json!({"start": at, "end": at});
            let action = json!({"title": named, "data": {"uri": uri, "range": range, "named": named, "newName": name}});
            let found = reader.query("codeAction/resolve", action)?;
            if let Some(why) = found["disabled"]["reason"].as_str() {
                return Err(Error::usage(format!("code in another language that uses `{}` can't be changed along: {why}", n.name)));
            }
            edit.add(&found["edit"], |u| !self.ws.is_stub_uri(u))?;
            changed |= text_edits(&found["edit"]).any(|(u, _)| !self.ws.is_stub_uri(&u));
        }
        Ok(changed)
    }

    /// The engine changes only its own language, so code of the other one must not use the declaration.
    fn refuse_foreign_uses(&self, s: &Arc<Session>, path: &Path, declaration: &Value) -> Result<()> {
        let Some((_, writer)) = self.ws.pair(s)? else {
            return Ok(());
        };
        // The writer doesn't read the other language's code, only what is declared there.
        let p = json!({"textDocument": {"uri": text::uri(path)}, "position": declaration});
        let (path, start) = self.declaration(s, &p)?.unwrap_or((path.to_owned(), declaration.clone()));
        let p = json!({"textDocument": {"uri": text::uri(&path)}, "position": start, "context": {"includeDeclaration": false}});
        let uses = writer.query("textDocument/references", p)?;
        let foreign = |u: &Value| s.spec.language_of(&text::path_of(u["uri"].as_str()?)?).is_none().then(|| u.clone());
        let Some(first) = uses.as_array().into_iter().flatten().find_map(foreign) else {
            return Ok(());
        };
        let place = self.location(&first["uri"], &first["range"], &mut Lines::default());
        let (file, line) = (place["path"].as_str().unwrap_or(""), &place["line"]);
        Err(Error::usage(format!("{file}:{line} uses it and would not be changed with it")))
    }

    /// The files that a change leaves alone though they say the old name of what it renames or moves: some may
    /// mean it, by a path that no engine follows for one.
    fn left_alone(&self, plan: &Plan, engines: &[Arc<Session>], names: &[String]) -> Vec<PathBuf> {
        let changed: HashSet<&Path> = plan.paths().collect();
        let source = |p: &Path| engines.iter().any(|s| s.spec.language_of(p).is_some());
        let imports = |l: &str| ["import", "export", "from ", "use ", "require", "include"].iter().any(|w| l.contains(w));
        let mut found: Vec<(bool, PathBuf)> = Vec::new();
        for f in session::walk(&self.ws.root, source) {
            if names.is_empty() || changed.contains(f.as_path()) {
                continue;
            }
            let Ok(t) = session::read(&f) else { continue };
            if names.iter().any(|n| !n.is_empty() && t.contains(n.as_str())) {
                let mut lines = t.lines().filter(|l| names.iter().any(|n| text::find_word(l, n).is_some())).peekable();
                if lines.peek().is_some() {
                    found.push((!lines.any(imports), f));
                }
            }
        }
        // Where an import says it, it is most likely meant.
        found.sort();
        found.into_iter().map(|(_, f)| f).take(LEFT_ALONE).collect()
    }

    /// Like `finish`, and says what the change broke in the files it touched, and in others that say one of `names`.
    fn finish_checked(&self, plan: Plan, engines: &[Arc<Session>], near: &Path, names: &[String]) -> Result<Value> {
        let of = |s: &Session, f: &Path| s.spec.language_of(f).is_some();
        let mut files: Vec<PathBuf> = plan.paths().map(Path::to_owned).filter(|f| engines.iter().any(|s| of(s, f))).collect();
        let itself = |s: &Session| s.client.capabilities["experimental"]["newErrors"] == json!(true);
        let errors = |s: &Session, files: &[PathBuf]| {
            let there = files.iter().filter(|f| of(s, f) && f.exists());
            let told = |d: &Value| d["severity"].as_u64().is_none_or(|n| n <= 2);
            there.map(|f| (f.clone(), s.diagnostics(f).unwrap_or_default().into_iter().filter(told).collect())).collect::<Vec<(PathBuf, Vec<Value>)>>()
        };
        // More files take longer than the answer is worth.
        let compare = self.flag("apply") && files.len() <= 20;
        if compare && !engines.iter().all(|s| itself(s)) {
            files.extend(self.left_alone(&plan, engines, names));
        }
        let later: Vec<PathBuf> = files.iter().map(|f| plan.after(f)).collect();
        let before: Vec<Vec<(PathBuf, Vec<Value>)>> =
            engines.iter().map(|s| if compare && !itself(s) { errors(s, &files) } else { Vec::new() }).collect();
        let mut v = self.finish(plan)?;
        if v["applied"] != json!(true) {
            return Ok(v);
        }
        let mut new: Option<Vec<Value>> = None;
        let mut warnings: Vec<Value> = Vec::new();
        // The first engine may read what another writes down of the changed files.
        for (s, before) in engines.iter().zip(before) {
            let found = if itself(s) {
                s.new_errors(near)
            } else if compare && self.ws.catch_up(s).is_ok() {
                let mut known: Vec<&Value> = before.iter().flat_map(|(_, all)| all).map(|d| &d["message"]).collect();
                let mut is_new = |d: &Value| match known.iter().position(|m| **m == d["message"]) {
                    Some(i) => {
                        known.swap_remove(i);
                        false
                    }
                    None => true,
                };
                let after = errors(s, &later);
                let more = more_warnings(before.iter().flat_map(|(_, all)| all), after.iter().flat_map(|(_, all)| all));
                let mut found: Vec<(PathBuf, Vec<Value>)> =
                    after.into_iter().map(|(f, all)| (f, all.into_iter().filter(&mut is_new).collect())).collect();
                for (f, all) in &mut found {
                    let (w, e): (Vec<Value>, Vec<Value>) = std::mem::take(all).into_iter().partition(|d| d["severity"] == json!(2));
                    *all = e;
                    let w: Vec<Value> = w.into_iter().filter(|d| more.contains(&code_of(d))).collect();
                    warnings.extend(self.problems(s, f, &w));
                }
                Some(found)
            } else {
                None
            };
            if let Some(found) = found {
                new.get_or_insert_default().extend(found.iter().flat_map(|(f, all)| self.problems(s, f, all)));
            }
        }
        match new {
            Some(new) => v["new_errors"] = json!(new),
            None if !compare && !files.is_empty() => v["notices"] = json!(["so many files changed that they weren't looked at for new errors; `check --all` does it"]),
            // An engine that has to compile for it says it only if it knows how things were before.
            None if !files.is_empty() => v["notices"] = json!(["not looked at for new errors, which takes a check before the change to compare with; `check --all` tells what is wrong now"]),
            None => {}
        }
        if !warnings.is_empty() {
            v["new_warnings"] = json!(warnings);
        }
        Ok(v)
    }

    /// What a library declares can't get another name here: the next installation brings the old one back, and other
    /// projects may share its files. Who asks at a place in a library means it.
    fn refuse_libraries(&self, plan: &Plan) -> Result<()> {
        let library = |p: &Path| match p.strip_prefix(&self.ws.root) {
            Ok(inside) => {
                let mut around = PathBuf::new();
                inside.components().any(|c| {
                    around.push(c);
                    let dir = self.ws.root.join(&around);
                    match c.as_os_str().to_str() {
                        // The name is also used for source.
                        Some("vendor") => dir.join("modules.txt").exists() || dir.join("composer").is_dir(),
                        Some(c) => crate::trace::LIBRARIES.contains(&c) && c != "rustc",
                        None => false,
                    }
                })
            }
            Err(_) => true,
        };
        let file = |at: &str| {
            let f = workspace::split_position(at)
                .map(|(f, _, _)| f)
                .or_else(|| at.split_once('#').map(|(f, _)| f))
                .unwrap_or(at);
            [self.cwd().join(f), self.ws.root.join(f)].into_iter().find(|p| p.is_file())
        };
        let asked = || self.str("at").and_then(file).is_some_and(|f| library(&f));
        match plan.paths().find(|p| library(p)) {
            Some(p) if !asked() => Err(Error::usage(format!("{} belongs to a library and would have to change; nothing was changed", self.ws.shown(p)))),
            _ => Ok(()),
        }
    }

    /// Shows a plan as a diff, and writes it when the call says so.
    fn finish(&self, plan: Plan) -> Result<Value> {
        if plan.is_empty() {
            return Ok(json!({"files": [], "applied": false, "diff": ""}));
        }
        self.refuse_libraries(&plan)?;
        let apply = self.flag("apply");
        if apply {
            plan.apply(&self.ws.root)?;
        }
        let files: Vec<String> = plan.paths().map(|p| self.ws.shown(&if apply { plan.after(p) } else { p.to_owned() })).collect();
        let moved: Vec<Value> = plan.moved().iter().map(|(from, to)| json!({"from": self.ws.shown(from), "to": self.ws.shown(to)})).collect();
        let moved = if moved.is_empty() { Value::Null } else { json!(moved) };
        Ok(tidy(json!({"moved": moved, "files": files, "applied": apply, "diff": text::narrow(&plan.diff(&self.ws.root))})))
    }

    /// The file or folder that `at` names, when it is one. A bare word is a symbol.
    fn file_or_folder(&self, at: &str, to: &str) -> Option<PathBuf> {
        if !at.contains(['/', '.', '\\']) && !to.contains(['/', '\\']) {
            return None;
        }
        // The name itself, even if it is a link.
        let real = |p: PathBuf| Some(crate::platform::canonical(p.parent()?).ok()?.join(p.file_name()?)).filter(|p| p.symlink_metadata().is_ok());
        let p = real(self.cwd().join(at)).or_else(|| real(self.ws.root.join(at)))?;
        (p.starts_with(&self.ws.root) && p != self.ws.root).then_some(p)
    }

    /// Moves or renames a file or folder, with everything that names it.
    fn rename_file(&self, from: &Path, to: &str) -> Result<Value> {
        let name = from.file_name().unwrap_or_default();
        // Without a slash it is a new name, where the file is.
        let mut target = if to.contains(['/', '\\']) { self.cwd().join(to) } else { from.with_file_name(to) };
        if to.ends_with(['/', '\\']) || target.is_dir() {
            target = target.join(name);
        }
        let mut plain = PathBuf::new();
        for c in target.components() {
            match c {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => _ = plain.pop(),
                c => plain.push(c),
            }
        }
        self.move_all(&[(from.to_owned(), plain)])
    }

    /// Moves files or folders together, so that what they use of each other goes along.
    fn move_all(&self, pairs: &[(PathBuf, PathBuf)]) -> Result<Value> {
        for (from, target) in pairs {
            if target.exists() {
                return Err(Error::usage(format!("{} already exists", self.ws.shown(target))));
            }
            if !target.starts_with(&self.ws.root) {
                return Err(Error::usage(format!("{} is outside the project", target.display())));
            }
            if target.starts_with(from) {
                return Err(Error::usage("a folder can't move into itself"));
            }
        }
        let source = |p: &Path| self.ws.specs().any(|e| e.language_of(p).is_some());
        let inside = |from: &PathBuf| if from.is_dir() { session::walk(from, source) } else { vec![from.clone()] };
        let files: Vec<PathBuf> = pairs.iter().flat_map(|(from, _)| inside(from)).collect();
        let moving = |plan: Plan| pairs.iter().fold(plan, |plan, (from, to)| plan.moving(from, to));
        let mut sessions: Vec<Arc<Session>> = Vec::new();
        for f in files.iter().filter(|f| source(f)) {
            self.ws.session_for_known(f, &mut sessions)?;
        }
        if sessions.is_empty() {
            // Code can name other files too, such as styles.
            sessions = self.ws.all_sessions()?;
        }
        let can = |s: &Session| !s.client.capabilities["workspace"]["fileOperations"]["willRename"].is_null();
        if let Some(s) = sessions.iter().find(|s| !can(s) && files.iter().any(|f| s.spec.language_of(f).is_some())) {
            return Err(Error::new(Kind::NoEngine, format!("the {} engine can't move files yet; `mv` moves it, and then `check` shows what no longer finds it", s.spec.id)));
        }
        // Code of the other language uses what moves too. The writer of stubs is asked first: the
        // reader can only be told where the stubs go once the new code is known.
        for s in sessions.clone() {
            if let Some((reader, writer)) = self.ws.pair(&s)? {
                sessions.retain(|s| !Arc::ptr_eq(s, &reader) && !Arc::ptr_eq(s, &writer));
                sessions.extend([writer, reader]);
            }
        }
        let place = |old: &Path, new: &Path| json!({"oldUri": text::uri(old), "newUri": text::uri(new)});
        let mut edit = Merged::default();
        for s in sessions.iter().filter(|s| can(s)) {
            let mut moves: Vec<Value> = pairs.iter().map(|(from, to)| place(from, to)).collect();
            if let Some(dir) = s.stubs_dir.as_deref().filter(|_| s.spec.stubs.is_some()) {
                let soon = moving(Plan::from_workspace_edit(&edit.clone().into_workspace_edit())?);
                for f in files.iter().filter(|f| s.spec.language_of(f).is_none()) {
                    let stubs = stubs::moved(dir, f, &soon.after(f), &soon.text_after(f).unwrap_or_default());
                    moves.extend(stubs.iter().map(|(old, new)| place(old, new)));
                }
            }
            // A refusal names files in full.
            let inner = |e: Error| {
                let msg = e
                    .message
                    .replace(&format!("{}/", self.ws.root.display()), "")
                    .replace(&format!("{}\\", self.ws.root.display()), "")
                    .replace(&format!("{}/", crate::platform::slash(&self.ws.root)), "");
                Error { message: msg, ..e }
            };
            let answer = s.query("workspace/willRenameFiles", json!({"files": moves})).map_err(inner)?;
            // Each engine speaks for its own language.
            let foreign = |p: &Path| s.spec.language_of(p).is_none() && sessions.iter().any(|o| o.spec.language_of(p).is_some());
            edit.add(&answer, |u| !self.ws.is_stub_uri(u) && !u.as_str().and_then(text::path_of).is_some_and(|p| foreign(&p)))?;
        }
        let plan = moving(Plan::from_workspace_edit(&edit.into_workspace_edit())?);
        // `src/cart/index.ts` is imported as `cart`.
        let names: Vec<String> = pairs.iter().filter_map(|(from, _)| {
            let stem = |p: &Path| Some(p.file_name()?.to_str()?.split('.').next()?.to_owned());
            stem(from).filter(|n| !["index", "mod", "__init__", "main", "lib"].contains(&n.as_str())).or_else(|| stem(from.parent()?))
        }).filter(|n| !n.is_empty()).collect();
        self.finish_checked(plan, &sessions, &pairs[0].1, &names)
    }

    /// The package that `at` stands for, by its name or by a place in a line `package a.b`: there `a` is the
    /// package around `a.b`.
    fn package_named(&self, at: &str) -> Option<String> {
        let file = |p: &Path| self.ws.specs().any(|e| e.packages && e.language_of(p).is_some());
        if at.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || c == '_')) {
            let has = |p: &PathBuf| session::read(p).is_ok_and(|t| stubs::package_of(&t) == at);
            return session::walk(&self.ws.root, file).iter().any(has).then(|| at.to_owned());
        }
        let place = self.ws.locate(at, self.cwd()).ok().filter(|p| file(&p.path))?;
        let text = session::read(&place.path).ok()?;
        let line = text.lines().nth(place.line)?;
        let start = line.find(|c: char| !c.is_whitespace()).filter(|&i| line[i..].starts_with("package "))? + "package ".len();
        let column = text::from_utf16(line, place.character);
        let end = line[column..].find(|c: char| !c.is_alphanumeric() && c != '_' && c != '`').map_or(line.len(), |i| column + i);
        (column >= start).then(|| line[start..end].chars().filter(|c| !c.is_whitespace() && *c != '`').collect())
    }

    /// Gives a package and those below it another name: its folders move, in every source root.
    fn rename_package(&self, old: &str, to: &str) -> Result<Value> {
        let new = if to.contains('.') { to.to_owned() } else { old.rsplit_once('.').map_or(to.to_owned(), |(above, _)| format!("{above}.{to}")) };
        let folder = |package: &str| package.split('.').collect::<PathBuf>();
        let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
        let file = |p: &Path| self.ws.specs().any(|e| e.packages && e.language_of(p).is_some());
        for f in session::walk(&self.ws.root, file) {
            let package = stubs::package_of(&session::read(&f)?);
            if package.strip_prefix(old).is_none_or(|rest| !rest.is_empty() && !rest.starts_with('.')) {
                continue;
            }
            let dir = f.parent().unwrap_or(&self.ws.root);
            let Some(root) = dir.to_str().and_then(|d| d.strip_suffix(folder(&package).to_str()?)).filter(|r| r.ends_with(['/', '\\'])) else {
                return Err(Error::usage(format!("{} says `package {package}` but is not in a folder of that name; nothing was changed", self.ws.shown(&f))));
            };
            let pair = (Path::new(root).join(folder(old)), Path::new(root).join(folder(&new)));
            if !pairs.contains(&pair) {
                pairs.push(pair);
            }
        }
        pairs.sort();
        self.move_all(&pairs)
    }

    fn rename(&self) -> Result<Value> {
        let to = self.need("to")?.to_owned();
        if let Some(from) = self.file_or_folder(self.need("at")?, &to) {
            return self.rename_file(&from, &to);
        }
        // A bare word that is a folder here, unless the project also has a symbol of that name.
        let at = self.need("at")?;
        let own = || self.ws.places(at).is_ok_and(|l| l.iter().any(|p| p.path.starts_with(&self.ws.root)));
        if !at.contains([':', '#', '/', '\\']) && self.cwd().join(at).is_dir() && self.cwd().starts_with(&self.ws.root) && !own() {
            return self.rename_file(&self.cwd().join(at), &to);
        }
        if let Some(package) = self.package_named(self.need("at")?) {
            return self.rename_package(&package, &to);
        }
        let mut views = self.views()?.into_iter();
        let View { session: s, params: p, .. } = views.next().expect("the place itself");
        self.require(&s, "renameProvider")?;
        let mut from = None;
        if s.client.capabilities["renameProvider"]["prepareProvider"] == json!(true) {
            let r = s.query("textDocument/prepareRename", p.clone())?;
            if r.is_null() {
                return Err(Error::usage("this can't be renamed"));
            }
            let range = r.get("range").unwrap_or(&r);
            // Asked at `import`, some engines take the name after it.
            if range["start"].is_object() && !holds(&p["textDocument"]["uri"], range, &p) {
                let path = p["textDocument"]["uri"].as_str().and_then(text::path_of).unwrap_or_default();
                let name = text::between(&session::read(&path)?, range).unwrap_or_default();
                let at = format!("{}:{}:{}", self.ws.shown(&path), line_of(&range["start"]), range["start"]["character"].as_u64().unwrap_or(0) + 1);
                return Err(Error::usage(format!("there is no name at this place; if you mean `{name}`, that is {at}")));
            }
            from = Some(range.clone());
        }
        let ask = |s: &Session, p: &Value, to: &str| {
            let mut p = p.clone();
            p["newName"] = json!(to);
            s.query("textDocument/rename", p)
        };
        let mut edit = Merged::default();
        let own = ask(&s, &p, &to)?;
        taken::refuse(self.ws, &s, &own, &to, true)?;
        // It is a second look: if it fails, what the engine says is the answer.
        let relatives = || {
            let (path, start) = self.declaration(&s, &p).ok()??;
            let at = |k: &str| start[k].as_u64().unwrap_or(0);
            taken::overrides(self.ws, &s, &path, (at("line"), at("character")), &to).ok()
        };
        if let Some(o) = relatives() {
            if !o.below.is_empty() {
                return Err(Error::usage(format!("nothing was changed: it would be overridden by {}", o.below.join("; "))));
            }
            // That may be what is wanted, such as for a name with a typing mistake.
            self.unsure.borrow_mut().extend(o.above.iter().map(|m| format!("with its new name it overrides {m}")));
        }
        let leaves = |edits: &Value| {
            let used = self.missed(self.lines_changed(edits), "changed");
            self.note_left_out(&used, "it is also used here, which the engine did not change");
        };
        let others: Vec<View> = views.collect();
        let old_name = |path: &Path| -> Result<String> {
            let source = session::read(path)?;
            let at = |k: &str| p["position"][k].as_u64().unwrap_or(0) as usize;
            let from = match &from {
                Some(r) => text::between(&source, r),
                None => text::word_at(&source, at("line"), at("character")).map(str::to_owned),
            };
            Ok(from.ok_or_else(|| Error::usage("this can't be renamed"))?.trim_matches('`').to_owned())
        };
        let path = p["textDocument"]["uri"].as_str().and_then(text::path_of).unwrap_or_default();
        if others.is_empty() {
            leaves(&own);
            let old = old_name(&path).unwrap_or_default();
            return self.finish_checked(Plan::from_workspace_edit(&own)?, std::slice::from_ref(&s), &path, &[old]);
        }
        let from = &old_name(&path)?;
        edit.add(&own, |u| !self.ws.is_stub_uri(u))?;
        let mut engines = vec![s];
        for v in others {
            engines.push(v.session.clone());
            match &v.name {
                // Declared in the language the stubs are made of.
                Some(name) => {
                    if let Some(new) = stubs::renamed(name, from, &to) {
                        edit.add(&ask(&v.session, &v.params, &new)?, |u| !self.ws.is_stub_uri(u))?;
                    }
                }
                None => self.rename_uses(&v, &own, from, &to, &mut edit)?,
            }
        }
        let edit = edit.into_workspace_edit();
        leaves(&edit);
        let plan = Plan::from_workspace_edit(&edit)?;
        if engines.iter().any(|e| e.spec.id != engines[0].spec.id) {
            return self.finish(plan);
        }
        self.finish_checked(plan, &engines, &path, std::slice::from_ref(from))
    }

    /// Renames what the writer of the stubs knows of a symbol of the reader's language: its uses,
    /// and the declarations that override it, which `own` changes in the stubs.
    fn rename_uses(&self, v: &View, own: &Value, from: &str, to: &str, edit: &mut Merged) -> Result<()> {
        let mut asks = vec![v.params.clone()];
        for (uri, edits) in text_edits(own).filter(|(u, _)| self.ws.is_stub_uri(u)) {
            let Some(stub) = uri.as_str().and_then(text::path_of) else {
                continue;
            };
            for e in edits.as_array().into_iter().flatten() {
                let Some((path, line, character)) = stubs::source_of(&stub, line_of(&e["range"]["start"]) as usize - 1) else { continue };
                let at = json!({"textDocument": {"uri": text::uri(&path)}, "position": text::position(line, character)});
                // A stub's line may mention the symbol without being about it.
                // A property is known by its getter.
                let same = text::word_at(&session::read(&path)?, line, character).is_some_and(|w| w == from || stubs::property_of(from).as_deref() == Some(w));
                if same && !asks.contains(&at) {
                    asks.push(at);
                }
            }
        }
        let mut any = false;
        for mut p in asks {
            p["context"] = json!({"includeDeclaration": true});
            for l in v.session.query("textDocument/references", p)?.as_array().into_iter().flatten() {
                let Some(path) = l["uri"].as_str().and_then(text::path_of).map(|p| self.ws.real(p)) else {
                    continue;
                };
                if v.session.spec.language_of(&path).is_none() || !path.starts_with(&self.ws.root) {
                    continue;
                }
                any |= v.files.contains(&path);
                let now = text::between(&session::read(&path)?, &l["range"]).unwrap_or_default();
                let new = if now.trim_matches('`') == from {
                    to.to_owned()
                } else if stubs::property_of(from).as_deref() == Some(now.trim_matches('`')) {
                    // `x.name` for `x.getName()`.
                    stubs::property_of(to).ok_or_else(|| {
                        Error::usage(format!("{}:{} uses `{from}` as `{now}`, which needs a name like `getX`; nothing was changed", self.ws.shown(&path), line_of(&l["range"]["start"])))
                    })?
                } else {
                    continue;
                };
                edit.add(&json!({"changes": {text::uri(&path): [{"range": l["range"], "newText": new}]}}), |_| true)?;
            }
        }
        if !any {
            self.uncovered.borrow_mut().extend(v.files.iter().cloned());
        }
        Ok(())
    }

    fn format(&self) -> Result<Value> {
        let mut synced = Vec::new();
        let mut plan = Plan::default();
        let mut refused = Vec::new();
        let files = self.chosen_files(Workspace::source_files)?;
        for f in &files {
            let s = self.ws.formatter_for(f, &mut synced)?;
            self.require(&s, "documentFormattingProvider")?;
            let content = s.open(f)?;
            let options = indentation(&content);
            let answer = match self.changed_ranges(&s, f, &content)? {
                Some(ranges) => format_ranges(&s, f, &ranges, &options),
                None => s.query("textDocument/formatting", json!({"textDocument": {"uri": text::uri(f)}, "options": options})),
            };
            match answer {
                Ok(e) => plan.edit(f, e.as_array().map_or(&[], Vec::as_slice))?,
                // Often a syntax error. The other files don't have to wait until it is gone.
                Err(e) if matches!(e.kind, Kind::Usage) => {
                    // A file known by its whole name, such as `Cargo.toml`, is no code, and nobody asked for it alone.
                    let named = f.file_name().and_then(|n| n.to_str()).is_some_and(|n| s.spec.languages.contains_key(n));
                    if named && (files.len() > 1 || self.flag("changed")) {
                        continue;
                    }
                    let message = format!("{}: {}", self.ws.shown(f), e.message);
                    if files.len() == 1 {
                        return Err(Error::usage(message));
                    }
                    refused.push(message);
                }
                Err(e) => return Err(e),
            }
        }
        plan.drop_unchanged();
        let mut v = self.finish(plan)?;
        if !refused.is_empty() {
            v["refused"] = json!(refused);
        }
        Ok(v)
    }

    /// With `--changed`, the lines of a file that differ, if its formatter can keep to them.
    fn changed_ranges(&self, s: &Session, path: &Path, content: &str) -> Result<Option<Vec<Value>>> {
        if !self.flag("changed") || !s.client.supports("documentRangeFormattingProvider") {
            return Ok(None);
        }
        let Some(hunks) = affected::hunks(&self.ws.root, path, self.str("base").unwrap_or("HEAD"))? else {
            return Ok(None);
        };
        let lines: Vec<&str> = content.lines().collect();
        let end = |line: u32| lines.get(line as usize).map_or(0, |l| l.encode_utf16().count());
        let range = |(from, n): (u32, u32)| json!({"start": text::position(from as usize - 1, 0), "end": text::position((from + n) as usize - 2, end(from + n - 2))});
        Ok(Some(hunks.into_iter().filter(|(_, n)| *n > 0).map(range).collect()))
    }

    fn imports(&self) -> Result<Value> {
        let mut synced = Vec::new();
        let mut plan = Plan::default();
        for f in self.chosen_files(Workspace::source_files)? {
            let s = self.ws.session_for_known(&f, &mut synced)?;
            self.require(&s, "codeActionProvider")?;
            let content = s.open(&f)?;
            let end = text::position(content.matches('\n').count(), 0);
            let r = s.query("textDocument/codeAction", json!({"textDocument": {"uri": text::uri(&f)}, "range": {"start": text::position(0, 0), "end": end},
                "context": {"diagnostics": [], "only": ["source.organizeImports"]}}))?;
            let organize = |a: &&Value| a["kind"].as_str().is_some_and(|k| k.starts_with("source.organizeImports"));
            let Some(mut a) = r.as_array().and_then(|l| l.iter().find(organize)).cloned() else {
                continue;
            };
            if a.get("edit").is_none() {
                a = s.resolve_action(a)?;
            }
            plan.merge(Plan::from_workspace_edit(&a["edit"])?);
        }
        plan.drop_unchanged();
        self.finish(plan)
    }

    fn tasks(&self) -> Value {
        // An engine's own tasks run anywhere, but are only listed where the engine has a project.
        let all = self.ws.tasks();
        let shown = all.iter().filter(|t| self.ws.is_here(t));
        let items: Vec<Value> = shown.map(|t| tidy(json!({"name": t.name, "command": t.command.join(" "), "about": t.about}))).collect();
        let mut v = json!({"total": items.len(), "items": items});
        let folders = self.ws.folders_with_tasks();
        if !folders.is_empty() {
            v["more_folders"] = json!(folders.len().saturating_sub(self.limit()));
            v["folders"] = folders.into_iter().take(self.limit()).map(|(dir, tasks)| json!({"dir": dir, "tasks": tasks})).collect();
        }
        v
    }

    /// `run replace` of Java and Kotlin, with the errors that it brought.
    fn replace_shape(&self, args: &[String]) -> Result<Value> {
        let shape::Outcome { mut answer, change } = shape::run(self.ws, self.cwd(), true, args)?;
        if let Some(change) = change {
            self.write_planned(change.plan, &change.engines, &change.near, &mut answer)?;
        }
        Ok(answer)
    }

    fn run_task(&self) -> Result<Value> {
        let t = self.ws.task(self.need("task")?, self.cwd())?;
        let mut args: Vec<String> =
            self.params["args"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        // `run unused --json` is meant for semadex. A command may have such an option of its own, and so may a
        // program that is profiled.
        if (t.core.is_some() || t.engine.is_some()) && !t.name.ends_with("profile") {
            let own = args.iter().position(|a| a == "--").unwrap_or(args.len());
            if let Some(i) = args[..own].iter().position(|a| a == "--json" || a == "--yaml") {
                let format = args.remove(i).split_off(2);
                let mut params = self.params.clone();
                params["args"] = json!(args);
                let mut v = Call { ws: self.ws, params: &params, settings: OnceCell::new(), types: Cell::new(false), uncovered: RefCell::default(), unsure: RefCell::default() }.run_task()?;
                v["format"] = json!(format);
                return Ok(v);
            }
        }
        if let Some(own) = t.core {
            let begin = Instant::now();
            // The build can be in a folder.
            let build = if own.builds() { Some(self.ws.build_root(self.cwd())?).filter(|d| *d != self.ws.root) } else { None };
            let of_build = build.map(|d| Workspace::new(d, None));
            let ws = of_build.as_ref().unwrap_or(self.ws);
            let mut v = match own {
                CoreTask::Dependencies => dependencies::run(self.ws, self.cwd(), &args)?,
                CoreTask::AffectedTests => affected::run(self.ws, self.cwd(), &args)?,
                CoreTask::Coverage => coverage::run(ws, self.cwd(), &args)?,
                CoreTask::Profile => profile::run(ws, self.cwd(), &args)?,
                CoreTask::Generate => generate::run(ws, &args)?,
                CoreTask::Packages => libraries::run(ws, Question::Packages, &args)?,
                CoreTask::Why => libraries::run(ws, Question::Why, &args)?,
                CoreTask::Outdated => libraries::run(ws, Question::Outdated, &args)?,
                CoreTask::Audit => libraries::run(ws, Question::Audit, &args)?,
                CoreTask::Unused => unused::run(self.ws, self.cwd(), &args)?,
                CoreTask::Find => shape::run(self.ws, self.cwd(), false, &args)?.answer,
                CoreTask::Replace => self.replace_shape(&args)?,
                CoreTask::Duplicates => duplicates::run(self.ws, self.cwd(), &args, self.limit())?,
            };
            v["task"] = json!(of_build.as_ref().map_or(t.name.clone(), |b| format!("{}:{}", self.ws.shown(&b.root), t.name)));
            v["seconds"] = json!((begin.elapsed().as_secs_f64() * 10.0).round() / 10.0);
            return Ok(v);
        }
        let Some(engine) = &t.engine else { return crate::tasks::run(self.ws, &t, args, self.params["within"].as_u64().map(|s| Duration::from_secs(s.max(1)))) };
        let begin = std::time::Instant::now();
        let spec = self.ws.specs().find(|e| e.id == *engine).ok_or_else(|| Error::internal(format!("no engine `{engine}`")))?;
        // `rust:unused` in a project with several languages.
        let own = t.name.strip_prefix(&format!("{}:", t.plugin)).unwrap_or(&t.name);
        // Works in a folder without a project as well.
        let root = self.ws.root_for_tasks(spec);
        let s = if t.early { self.ws.started(spec, &root)? } else { self.ws.session(spec, &root)? };
        let params = json!({"task": own, "args": args, "cwd": self.cwd()});
        let mut v = s.client.request_within("semadex/task", params, std::time::Duration::from_secs(600))?;
        if let Some(text) = v["text"].as_str() {
            v["text"] = json!(from_root(&self.ws.root, &s.root, text));
        }
        paths_from_root(&self.ws.root, &s.root, &mut v["data"]);
        if !v["edit"].is_null() {
            self.write_for(&s, &mut v)?;
        }
        Ok(json!({
            "task": t.name, "ok": v["ok"], "text": v["text"].take(), "data": v["data"].take(),
            "seconds": (begin.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        }))
    }

    /// Writes what a task wants changed, and adds to its answer what that broke.
    fn write_for(&self, s: &Arc<Session>, v: &mut Value) -> Result<()> {
        let plan = Plan::from_workspace_edit(&v["edit"])?;
        self.write_planned(plan, std::slice::from_ref(s), &self.ws.root, v)
    }

    fn write_planned(&self, plan: Plan, engines: &[Arc<Session>], near: &Path, v: &mut Value) -> Result<()> {
        let params = json!({"apply": true, "cwd": self.params["cwd"]});
        let done = Call { ws: self.ws, params: &params, settings: OnceCell::new(), types: Cell::new(false), uncovered: RefCell::default(), unsure: RefCell::default() }.finish_checked(plan, engines, near, &[])?;
        let mut text = v["text"].as_str().unwrap_or("").trim_end().to_owned();
        text += "\n";
        text += &match &done["new_errors"] {
            Value::Null => "not checked, because so many files changed; `semadex check` does it".to_owned(),
            new => crate::render::text("rename", &json!({"moved": [], "applied": true, "new_errors": new, "new_warnings": done["new_warnings"]})),
        };
        v["text"] = json!(text.trim_end());
        if v["data"].is_object() {
            v["data"]["applied"] = json!(true);
            v["data"]["new_errors"] = done["new_errors"].clone();
            if !done["new_warnings"].is_null() {
                v["data"]["new_warnings"] = done["new_warnings"].clone();
            }
        }
        Ok(())
    }

    /// What engines are loading, for those who wait.
    fn loading(&self) -> Option<String> {
        let all: Vec<String> = self.ws.sessions().iter().filter_map(|s| s.client.loading()).collect();
        (!all.is_empty()).then(|| all.join(", "))
    }

    fn status(&self) -> Value {
        let engines: Vec<Value> = self
            .ws
            .sessions()
            .iter()
            .map(|s| {
                let mut o = json!({"id": s.spec.id, "root": s.root, "pid": s.client.pid(), "memory_mb": memory::of_tree(s.client.pid()),
                    "check": if s.spec.check == Coverage::Complete { "complete" } else { "certain" }});
                if let Some(l) = s.client.loading() {
                    o["loading"] = json!(l);
                }
                let notices = s.notices();
                if !notices.is_empty() {
                    o["notices"] = json!(notices);
                }
                o
            })
            .collect();
        let plugins: Vec<Value> = self
            .ws
            .plugins
            .iter()
            .map(|p| {
                let ext: Vec<&String> = p.engines.iter().flat_map(|e| e.languages.keys()).collect();
                let missing: Vec<&String> = p
                    .engines
                    .iter()
                    .map(|e| &e.command[0])
                    .filter(|c| crate::platform::has_path_syntax(c) && crate::platform::existing_program(Path::new(c)).is_none())
                    .collect();
                let mut o = json!({"id": p.id, "version": p.version, "files": ext, "dir": p.dir});
                if !missing.is_empty() {
                    o["missing"] = json!(missing);
                }
                o
            })
            .collect();
        json!({"version": env!("CARGO_PKG_VERSION"), "root": self.ws.root, "pid": std::process::id(),
            "memory_mb": memory::of(std::process::id()), "memory_limit_mb": memory::limit(), "engines": engines, "plugins": plugins, "problems": ([self.ws.plugin_problems.clone(), self.ws.failures()].concat())})
    }
}

impl Knows for Call<'_> {
    fn declared(&self, at: &Spot) -> Result<Option<Spot>> {
        Ok(self.ask("def", at)?.into_iter().next())
    }

    fn used(&self, at: &Spot) -> Result<Vec<Spot>> {
        self.ask("refs", at)
    }

    fn implemented(&self, at: &Spot) -> Result<Vec<Spot>> {
        self.ask("impl", at)
    }

    fn shown(&self, path: &Path) -> String {
        self.ws.shown(path)
    }
}

/// The file and the name in it that a `Location` or a `LocationLink` points to.
fn target(v: &Value) -> (&Value, &Value) {
    (v.get("targetUri").unwrap_or(&v["uri"]), v.get("targetSelectionRange").unwrap_or(&v["range"]))
}

/// Whether the position asked about in `p` is in the range.
fn holds(uri: &Value, range: &Value, p: &Value) -> bool {
    let at = |v: &Value| (v["line"].as_u64(), v["character"].as_u64());
    *uri == p["textDocument"]["uri"] && at(&range["start"]) <= at(&p["position"]) && at(&p["position"]) <= at(&range["end"])
}

fn step_name(step: &str) -> &'static str {
    match step {
        "incomingCalls" => "callers",
        "outgoingCalls" => "calls out",
        "supertypes" => "supertypes",
        _ => "subtypes",
    }
}

fn some(items: Vec<Value>, none: impl FnOnce() -> String) -> Result<Vec<Value>> {
    if items.is_empty() { Err(Error::not_found(none())) } else { Ok(items) }
}

fn empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.get("contents").is_some_and(|c| markup(c).trim().is_empty()),
        _ => false,
    }
}

/// The name of a check, which some engines give as a number.
/// The kinds of warnings that there are more of than before. One that was there may only say another name now.
fn more_warnings<'a>(before: impl Iterator<Item = &'a Value>, after: impl Iterator<Item = &'a Value>) -> HashSet<String> {
    let mut n: HashMap<String, i64> = HashMap::new();
    let of = |d: &&Value| d["severity"] == json!(2);
    before.filter(of).for_each(|d| *n.entry(code_of(d)).or_default() -= 1);
    after.filter(of).for_each(|d| *n.entry(code_of(d)).or_default() += 1);
    n.into_iter().filter(|(_, n)| *n > 0).map(|(code, _)| code).collect()
}

fn code_of(d: &Value) -> String {
    match &d["code"] {
        Value::Number(n) => n.to_string(),
        c => c.as_str().unwrap_or("").to_owned(),
    }
}

pub fn severity_rank(s: &str) -> Result<usize> {
    ["error", "warning", "info", "hint"]
        .iter()
        .position(|x| *x == s)
        .ok_or_else(|| Error::usage(format!("unknown severity `{s}`; use error, warning, info or hint")))
}

/// Those of the project first: paths outside of it are absolute.
fn sort_locations(v: &mut Vec<Value>) {
    let key = |x: &Value| {
        let path = x["path"].as_str().unwrap_or("");
        (std::path::Path::new(path).is_absolute(), path.to_owned(), x["line"].as_u64(), x["col"].as_u64())
    };
    v.sort_by_key(key);
    v.dedup();
}

fn trailing_word(s: &str) -> String {
    let n = s.chars().rev().take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$')).count();
    s.chars().skip(s.chars().count() - n).collect()
}

/// The range of the smallest declaration around a position.
fn innermost(tree: &Value, at: (u64, u64)) -> Option<Value> {
    workspace::declaration_at(tree, at).map(|s| s.get("range").unwrap_or(&s["location"]["range"]).clone())
}

/// Does `java.util.Map`, as typed, name this symbol?
fn names_match(query: &str, symbol: &Value) -> bool {
    let plain = |s: &str| s.replace("::", ".").replace(['\\', '#', '$', '/'], ".");
    let have = format!(".{}.{}", plain(symbol["containerName"].as_str().unwrap_or("")), last_part(symbol["name"].as_str().unwrap_or("")));
    have.ends_with(&format!(".{}", plain(query).trim_start_matches('.')))
}

/// Formats some lines of a file and leaves the others.
fn format_ranges(s: &Session, path: &Path, ranges: &[Value], options: &Value) -> Result<Value> {
    if s.client.supports_also("documentRangeFormattingProvider", "rangesSupport") {
        return s.query("textDocument/rangesFormatting", json!({"textDocument": {"uri": text::uri(path)}, "ranges": ranges, "options": options}));
    }
    let mut edits: Vec<Value> = Vec::new();
    for range in ranges {
        let more = s.query("textDocument/rangeFormatting", json!({"textDocument": {"uri": text::uri(path)}, "range": range, "options": options}))?;
        let at = |p: &Value| (p["line"].as_u64(), p["character"].as_u64());
        // Lines next to each other can ask for the same thing.
        let is_new = |e: &Value, before: &[Value]| before.iter().all(|b| at(&b["range"]["end"]) <= at(&e["range"]["start"]) && b["range"] != e["range"] || at(&e["range"]["end"]) <= at(&b["range"]["start"]) && b["range"] != e["range"]);
        let more: Vec<Value> = more.as_array().into_iter().flatten().filter(|e| is_new(e, &edits)).cloned().collect();
        edits.extend(more);
    }
    Ok(json!(edits))
}

/// Formatting options read off the file itself.
fn indentation(content: &str) -> Value {
    let tabs = content.lines().filter(|l| l.starts_with('\t')).count();
    let spaces: Vec<usize> = content
        .lines()
        .map(|l| l.len() - l.trim_start_matches(' ').len())
        .filter(|n| *n > 1)
        .collect();
    let size = spaces.iter().copied().min().filter(|n| matches!(n, 2 | 4 | 8)).unwrap_or(4);
    json!({"tabSize": size, "insertSpaces": tabs <= spaces.len()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_name_files_from_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let (root, project) = (dir.path(), dir.path().join("libs/core"));
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/a.py"), "").unwrap();
        let note = "not changed: src/a.py:19, src/b.py:2, `src/a.py`, version 1.2";
        assert_eq!(from_root(root, &project, note), "not changed: libs/core/src/a.py:19, src/b.py:2, `libs/core/src/a.py`, version 1.2");
        assert_eq!(from_root(&project, &project, note), note);
        let mut data = json!({"unused": [{"path": "src/a.py", "name": "src/a.py"}]});
        paths_from_root(root, &project, &mut data);
        assert_eq!(data, json!({"unused": [{"path": "libs/core/src/a.py", "name": "src/a.py"}]}));
    }

    #[test]
    fn the_smallest_declaration_wins() {
        let r = |a, b| json!({"start": {"line": a, "character": 0}, "end": {"line": b, "character": 1}});
        let t = json!([{"range": r(0, 9), "children": [{"range": r(2, 4)}]}]);
        assert_eq!(innermost(&t, (3, 0)), Some(r(2, 4)));
        assert_eq!(innermost(&t, (5, 0)), Some(r(0, 9)));
        assert_eq!(innermost(&t, (12, 0)), None);
    }

    #[test]
    fn indentation_is_read_from_the_file() {
        assert_eq!(indentation("a\n  b\n    c\n"), json!({"tabSize": 2, "insertSpaces": true}));
        assert_eq!(indentation("a\n\tb\n"), json!({"tabSize": 4, "insertSpaces": false}));
    }

    #[test]
    fn the_word_being_typed() {
        assert_eq!(trailing_word("user.getNa"), "getNa");
        assert_eq!(trailing_word("user."), "");
    }
}
