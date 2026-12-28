//! `run api-diff`: what changed for those who use a package between two of its versions.

use crate::api::{self, Api, Class, Member, Notes, Param, Place, Signature, Type};
use crate::process::{Scratch, finish};
use crate::text::Lines;
use phpantom_lsp::Backend;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tower_lsp_server::LanguageServer;
use tower_lsp_server::gen_lsp_types::*;

/// So many changes of one level are printed; the data has all.
const PRINTED: usize = 60;
const PLACES: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    /// Code that calls or names it fails.
    Callers,
    /// A class that extends, implements or overrides it fails.
    Subclasses,
    /// Works, but may do something else, or fails with named arguments.
    Maybe,
    Deprecated,
    Added,
}

impl Level {
    const ALL: [(Level, &'static str, &'static str); 5] = [
        (Level::Callers, "breaks_callers", "breaks code that uses it"),
        (Level::Subclasses, "breaks_subclasses", "breaks classes that extend, implement or override it"),
        (Level::Maybe, "maybe", "may matter"),
        (Level::Deprecated, "deprecated", "deprecated now"),
        (Level::Added, "added", "added"),
    ];
}

#[derive(Clone, Debug)]
struct Change {
    level: Level,
    /// `Psr\Log\LoggerInterface::log()`.
    name: String,
    what: String,
    /// Class and member, or function, or constant as in `Api`.
    key: Key,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Class(String),
    Member(String, String),
    Function(String),
    Constant(String),
}

struct Diff<'a> {
    old: &'a Api,
    new: &'a Api,
    found: Vec<Change>,
}

/// How a type changed.
#[derive(PartialEq, Debug)]
enum Turn {
    Same,
    Wider,
    Narrower,
    Other,
}

impl Diff<'_> {
    fn add(&mut self, level: Level, name: &str, key: &Key, what: impl Into<String>) {
        self.found.push(Change { level, name: name.to_string(), what: what.into(), key: key.clone() });
    }

    fn all(old: &Api, new: &Api) -> Vec<Change> {
        let mut d = Diff { old, new, found: Vec::new() };
        for (key, class) in old.classes.iter().filter(|(_, c)| !c.notes.internal) {
            match new.class(key) {
                Some(now) => d.class(key, class, now),
                None => d.add(Level::Callers, &class.shown, &Key::Class(key.clone()), format!("{} is gone{}", class.what, d.moved(class))),
            }
        }
        for (key, class) in new.classes.iter().filter(|(k, c)| !c.notes.internal && old.class(k).is_none()) {
            d.add(Level::Added, &class.shown, &Key::Class(key.clone()), format!("new {}", class.what));
        }
        for (key, f) in old.functions.iter().filter(|(_, f)| !f.notes.internal) {
            let (shown, k) = (format!("{}()", f.shown), Key::Function(key.clone()));
            let Some(now) = new.functions.get(key) else {
                d.add(Level::Callers, &shown, &k, "function is gone");
                continue;
            };
            d.signature(&shown, &k, &f.signature, &now.signature, ["", ""], false);
            d.notes(&shown, &k, &f.notes, &now.notes);
        }
        for (key, f) in new.functions.iter().filter(|(k, f)| !f.notes.internal && !old.functions.contains_key(*k)) {
            d.add(Level::Added, &format!("{}()", f.shown), &Key::Function(key.clone()), "new function");
        }
        for (name, (value, _)) in &old.constants {
            let key = Key::Constant(name.clone());
            match new.constants.get(name) {
                None => d.add(Level::Callers, name, &key, "constant is gone"),
                Some((now, _)) if now != value => d.add(Level::Maybe, name, &key, format!("is now {}, was {}", short(now), short(value))),
                _ => {}
            }
        }
        for name in new.constants.keys().filter(|n| !old.constants.contains_key(*n)) {
            d.add(Level::Added, name, &Key::Constant(name.clone()), "new constant");
        }
        d.short_list()
    }

    /// Without what a class only repeats from what is above it, and with one entry for each name.
    fn short_list(self) -> Vec<Change> {
        let mut said: BTreeMap<(&str, &str), Vec<&str>> = BTreeMap::new();
        for c in &self.found {
            if let Key::Member(class, member) = &c.key {
                said.entry((member, &c.what)).or_default().push(class);
            }
        }
        let repeats = |c: &Change| {
            let Key::Member(class, member) = &c.key else { return false };
            let others = &said[&(member.as_str(), c.what.as_str())];
            others.len() > 1 && self.old.above(class).iter().skip(1).any(|a| others.contains(&a.as_str()))
        };
        let mut list: Vec<Change> = self.found.iter().filter(|c| !repeats(c)).cloned().collect();
        list.sort_by(|a, b| (a.level, &a.name).cmp(&(b.level, &b.name)));
        list.dedup_by(|b, a| {
            let same = (a.level, &a.key) == (b.level, &b.key);
            if same {
                a.what += &format!("; {}", b.what);
            }
            same
        });
        list
    }

    /// Where a class that is gone may be now: the only new one with its short name.
    fn moved(&self, class: &Class) -> String {
        let last = |n: &str| n.rsplit('\\').next().unwrap_or(n).to_string();
        let mut same = self.new.classes.iter().filter(|(k, c)| last(&c.shown) == last(&class.shown) && self.old.class(k).is_none());
        match (same.next(), same.next()) {
            (Some((_, c)), None) => format!("; there is a new {}", c.shown),
            _ => String::new(),
        }
    }

    fn notes(&mut self, name: &str, key: &Key, old: &Notes, new: &Notes) {
        if let (None, Some(why)) = (&old.deprecated, &new.deprecated) {
            self.add(Level::Deprecated, name, key, short(why));
        }
        if !old.internal && new.internal {
            self.add(Level::Maybe, name, key, "is now internal: it may change or go without notice");
        }
    }

    fn class(&mut self, id: &str, old: &Class, new: &Class) {
        let (name, key) = (old.shown.as_str(), Key::Class(id.to_string()));
        if old.what != new.what {
            // A class that becomes an enum has nothing in common with what it was.
            self.add(Level::Callers, name, &key, format!("is now {} {}, was {} {}", article(new.what), new.what, article(old.what), old.what));
        } else if old.what == "class" {
            if !old.is_abstract && new.is_abstract {
                self.add(Level::Callers, name, &key, "is now abstract: it can't be created");
            }
            if !old.is_final && new.is_final {
                self.add(Level::Subclasses, name, &key, "is now final");
            }
            if !old.is_final && old.readonly != new.readonly {
                self.add(Level::Subclasses, name, &key, if new.readonly { "is now readonly, and subclasses must be too" } else { "is no longer readonly, and subclasses can't be" });
            }
        }
        self.notes(name, &key, &old.notes, &new.notes);
        let now = self.new.above(id);
        let unknown: Vec<&String> = now.iter().filter(|p| self.new.class(p).is_none()).collect();
        for p in self.old.above(id).iter().skip(1) {
            let is_trait = self.old.class(p).is_some_and(|c| c.what == "trait");
            let same = self.new.aliases.get(p).is_some_and(|p| now.contains(p));
            if !is_trait && !now.contains(p) && !same {
                let shown = self.old.class(p).map_or(p.clone(), |c| c.shown.clone());
                let level = if unknown.iter().all(|u| self.old.above(id).contains(u)) { Level::Callers } else { Level::Maybe };
                self.add(level, name, &key, format!("is no longer {} {shown}", article(&shown)));
            }
        }

        // What a class outside can't get at is not offered.
        let closed = |c: &Class, m: &Member| m.protected && c.is_final;
        for (k, m) in old.members.iter().filter(|(_, m)| !m.notes.internal && !closed(old, m)) {
            let (shown, key) = (format!("{name}{}", m.shown), Key::Member(id.to_string(), k.clone()));
            match self.new.member(id, k).cloned() {
                Some(now) => self.member(&shown, &key, (old, m), (new, &now)),
                None => {
                    // `__call` and `__get` may answer for it.
                    let magic = match m.what {
                        "method" if m.is_static => "__callstatic()",
                        "method" => "__call()",
                        "property" => "__get()",
                        _ => "",
                    };
                    let maybe = unknown.iter().find(|u| !self.old.above(id).contains(u));
                    let who = if m.protected { Level::Subclasses } else { Level::Callers };
                    if let Some(u) = maybe {
                        self.add(who, &shown, &key, format!("{} is gone, unless {u} has it", m.what));
                    } else if self.new.member(id, magic).is_some() && self.old.member(id, magic).is_none() {
                        self.add(Level::Maybe, &shown, &key, format!("{} is gone, but {magic} may answer for it", m.what));
                    } else {
                        self.add(who, &shown, &key, format!("{} is gone", m.what));
                    }
                }
            }
        }
        for (k, m) in new.members.iter().filter(|(_, m)| !m.notes.internal && !closed(new, m)) {
            if self.old.member(id, k).is_none() {
                let what = format!("new {}", m.what);
                self.add(Level::Added, &format!("{}{}", new.shown, m.shown), &Key::Member(id.to_string(), k.clone()), what);
            }
        }
        // What those who extend or implement it must write now.
        if !old.is_final && !new.is_final && old.what == new.what {
            let must: BTreeSet<String> = self.new.above(id).iter().filter_map(|c| self.new.class(c)).flat_map(|c| c.members.iter()).filter(|(_, m)| m.is_abstract).map(|(k, _)| k.clone()).collect();
            for k in must {
                let abstract_now = self.new.member(id, &k).is_some_and(|m| m.is_abstract);
                let had = self.old.member(id, &k);
                if abstract_now && !had.is_some_and(|m| m.is_abstract) {
                    let shown = self.new.member(id, &k).map(|m| m.shown.trim_start_matches("::").to_string()).unwrap_or_default();
                    let must = if old.what == "interface" { "implement" } else { "write" };
                    self.add(Level::Subclasses, name, &key, format!("one must {must} {shown} now"));
                }
            }
        }
    }

    fn member(&mut self, name: &str, key: &Key, (old_class, old): (&Class, &Member), (new_class, new): (&Class, &Member)) {
        let open = !old_class.is_final && !old.is_final && old_class.what != "enum";
        let users = if old.protected { Level::Subclasses } else { Level::Callers };
        if !old.protected && new.protected {
            self.add(Level::Callers, name, key, "is now protected");
        }
        if old.protected && !new.protected && open && !new_class.is_final {
            self.add(Level::Subclasses, name, key, "is now public, and what overrides it must be too");
        }
        if old.is_static != new.is_static {
            // `$a->f()` may call a static method.
            let level = if new.is_static && old.what == "method" { Level::Subclasses } else { users };
            self.add(level, name, key, if new.is_static { "is now static" } else { "is no longer static" });
        }
        if open && new.is_final && !new_class.is_final {
            self.add(Level::Subclasses, name, key, "is now final");
        }
        if !old.is_abstract && new.is_abstract && new.is_static {
            self.add(users, name, key, "is now abstract");
        }
        if old.what == "property" && !old.closed && new.closed {
            self.add(users, name, key, if new.readonly { "is now readonly" } else { "can no longer be written from outside" });
        }
        self.notes(name, key, &old.notes, &new.notes);
        if let (Some(a), Some(b)) = (&old.signature, &new.signature) {
            let made = name.ends_with("::__construct()") && !old.is_abstract;
            self.signature(name, key, a, b, [&class_of(key), ""], open && !made);
        } else if old.what == "property" {
            match self.turn(&old.hint, &new.hint, &class_of(key)) {
                Turn::Same => {}
                turn => {
                    let level = if turn == Turn::Wider { Level::Maybe } else { users };
                    self.add(level, name, key, was(&new.hint, &old.hint));
                }
            }
        } else if old.value != new.value {
            let show = |v: &Option<String>| v.as_deref().map_or("without a value".into(), short);
            self.add(Level::Maybe, name, key, format!("is now {}, was {}", show(&new.value), show(&old.value)));
        }
    }

    fn signature(&mut self, name: &str, key: &Key, old: &Signature, new: &Signature, [class, _]: [&str; 2], open: bool) {
        let users = Level::Callers;
        // Whoever writes the method again has to follow every change of it.
        let mut follow = Vec::new();
        for (i, p) in new.params.iter().enumerate() {
            let Some(was_there) = old.params.get(i) else {
                // `...$rest` took them before.
                if old.params.last().is_some_and(|l| l.variadic) {
                    continue;
                }
                if p.needed() {
                    self.add(users, name, key, format!("needs one more argument, {}", shown(p)));
                } else {
                    follow.push(format!("takes {} too", shown(p)));
                }
                continue;
            };
            self.param(name, key, i + 1, was_there, p, class, &mut follow);
        }
        for p in old.params.iter().skip(new.params.len()) {
            if new.params.last().is_some_and(|l| l.variadic) {
                continue;
            }
            // PHP takes more arguments than there are parameters, but not by a name that is none.
            self.add(Level::Maybe, name, key, format!("no longer takes {}, and ignores it", shown(p)));
        }
        match self.turn(&old.returns, &new.returns, class) {
            Turn::Same => {}
            Turn::Narrower => follow.push(format!("returns {}, was {}", type_of(&new.returns), type_of(&old.returns))),
            // Without a type it may return what it did before.
            _ if new.returns.is_none() => self.add(Level::Maybe, name, key, format!("no longer says that it returns {}", type_of(&old.returns))),
            _ => self.add(users, name, key, format!("returns {}, was {}", type_of(&new.returns), type_of(&old.returns))),
        }
        for what in follow {
            self.add(if open { Level::Subclasses } else { Level::Added }, name, key, what);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn param(&mut self, name: &str, key: &Key, n: usize, old: &Param, new: &Param, class: &str, follow: &mut Vec<String>) {
        let users = Level::Callers;
        if !old.needed() && new.needed() {
            self.add(users, name, key, format!("argument {n}, {}, is needed now", shown(new)));
        }
        if old.variadic && !new.variadic {
            self.add(users, name, key, format!("takes one {} in place of any number of {}", new.name, old.name));
        }
        if !old.by_ref && new.by_ref {
            self.add(users, name, key, format!("takes {} by reference now", new.name));
        } else if old.by_ref && !new.by_ref {
            self.add(users, name, key, format!("no longer takes {} by reference", new.name));
        }
        let turn = self.turn(&old.hint, &new.hint, class);
        // Another parameter in its place has another name and another type.
        let renamed = old.name != new.name;
        let says = format!("argument {n}, {}: takes {}, was {}{}", new.name, type_of(&new.hint), type_of(&old.hint), if renamed { format!(" {}", old.name) } else { String::new() });
        match turn {
            Turn::Same if renamed => self.add(Level::Maybe, name, key, format!("argument {n} is named {} now, was {}", new.name, old.name)),
            Turn::Same => {}
            Turn::Wider => follow.push(says),
            // Most wrote the type in a comment before.
            _ if old.hint.is_none() => self.add(Level::Maybe, name, key, format!("argument {n}, {}, must be {} now", new.name, type_of(&new.hint))),
            Turn::Narrower | Turn::Other => self.add(users, name, key, says),
        }
        if let (Some(a), Some(b)) = (&old.default, &new.default)
            && a != b
            && [a, b].map(|t| t.replace("array()", "[]").to_ascii_lowercase()).windows(2).any(|w| w[0] != w[1])
        {
            self.add(Level::Maybe, name, key, format!("{} is {} by default now, was {}", new.name, short(b), short(a)));
        }
    }

    fn turn(&self, old: &Option<Type>, new: &Option<Type>, class: &str) -> Turn {
        let any = |t: &Option<Type>| t.as_ref().is_none_or(|t| t.parts.contains("mixed"));
        match (any(old), any(new)) {
            (true, true) => return Turn::Same,
            (true, false) => return Turn::Narrower,
            (false, true) => return Turn::Wider,
            _ => {}
        }
        let parts = |t: &Option<Type>| -> Vec<String> {
            let one = |p: &String| if p == "self" { class.to_string() } else { p.clone() };
            t.iter().flat_map(|t| t.parts.iter().map(one)).collect()
        };
        let (old, new) = (parts(old), parts(new));
        let fits = |a: &str, all: &[String]| all.iter().any(|b| self.fits(a, b, class));
        match (old.iter().all(|a| fits(a, &new)), new.iter().all(|a| fits(a, &old))) {
            (true, true) => Turn::Same,
            (true, false) => Turn::Wider,
            (false, true) => Turn::Narrower,
            _ => Turn::Other,
        }
    }

    /// Whether every value of one type is one of the other.
    fn fits(&self, a: &str, b: &str, class: &str) -> bool {
        if a == b || self.new.aliases.get(a).is_some_and(|a| a == b) {
            return true;
        }
        // An intersection is each of its parts.
        if b.contains('&') {
            return b.split('&').all(|b| self.fits(a, b, class));
        }
        let above = |a: &str| self.new.above(if a == "static" { class } else { a });
        a.split('&').any(|a| {
            let class = api::is_class(a) || a == "static";
            a == "int" && b == "float" || class && (b == "object" || above(a).iter().any(|p| p == b))
        })
    }
}

fn class_of(key: &Key) -> String {
    match key {
        Key::Class(c) | Key::Member(c, _) => c.clone(),
        _ => String::new(),
    }
}

fn article(word: &str) -> &'static str {
    if word.starts_with(['a', 'e', 'i', 'o', 'A', 'E', 'I', 'O']) { "an" } else { "a" }
}

fn short(text: &str) -> String {
    if text.chars().count() > 80 { text.chars().take(79).chain(['…']).collect() } else { text.to_string() }
}

fn type_of(t: &Option<Type>) -> &str {
    t.as_ref().map_or("anything", |t| &t.shown)
}

fn was(new: &Option<Type>, old: &Option<Type>) -> String {
    format!("is now {}, was {}", type_of(new), type_of(old))
}

fn shown(p: &Param) -> String {
    let hint = p.hint.as_ref().map(|h| format!("{} ", h.shown)).unwrap_or_default();
    let default = p.default.as_ref().map(|d| format!(" = {}", short(d))).unwrap_or_default();
    format!("{hint}{}{}{}{default}", if p.by_ref { "&" } else { "" }, if p.variadic { "..." } else { "" }, p.name)
}

/// One of the two versions.
struct Side {
    dir: PathBuf,
    /// What to call it: `monolog/monolog 3.5.0`.
    shown: String,
    /// The package's name, if it says one.
    package: Option<String>,
    _scratch: Option<Scratch>,
}

fn json_of(file: &Path) -> Value {
    std::fs::read_to_string(file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn installed(root: &Path, name: &str) -> Option<Side> {
    let dir = root.join("vendor").join(name);
    let all = json_of(&root.join("vendor/composer/installed.json"));
    let list = all["packages"].as_array().or(all.as_array());
    let version = list.into_iter().flatten().find(|p| p["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))).and_then(|p| p["version"].as_str()).unwrap_or("installed");
    let shown = format!("{name} {version}");
    dir.is_dir().then(|| Side { dir, shown, package: Some(name.to_string()), _scratch: None })
}

fn download(name: &str, version: &str, end: Instant) -> Result<Side, String> {
    let scratch = Scratch::new()?;
    let dir = scratch.0.join("package");
    let mut c = crate::process::command("composer");
    c.current_dir(&scratch.0).args(["create-project", "--no-install", "--no-scripts", "--no-plugins", "--no-interaction", "--no-progress", "--no-ansi", "--prefer-dist", "--ignore-platform-reqs", "--remove-vcs"]);
    c.arg("--").arg(name).arg(&dir);
    if !version.is_empty() {
        c.arg(version);
    }
    let said = finish(c, end)?;
    if !said.ok {
        let why: Vec<&str> = said.err.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        return Err(format!("Composer could not get {name} {version}: {}", why[why.len().saturating_sub(4)..].join(" ")));
    }
    // `  - Installing monolog/monolog (3.5.0): Extracting archive`
    let version = said.err.lines().chain(said.out.lines()).filter(|l| l.contains("Installing")).find_map(|l| l.split_once(&format!("{name} ("))?.1.split(')').next()).unwrap_or(version).to_string();
    Ok(Side { dir, shown: format!("{name} {version}"), package: Some(name.to_string()), _scratch: Some(scratch) })
}

fn side(asked: &str, root: &Path, cwd: &Path, end: Instant) -> Result<Side, String> {
    let dir = cwd.join(asked);
    if dir.is_dir() {
        let package = json_of(&dir.join("composer.json"))["name"].as_str().map(String::from);
        return Ok(Side { dir, shown: asked.to_string(), package, _scratch: None });
    }
    let (name, version) = asked.split_once(':').unwrap_or((asked, ""));
    if name.split('/').count() != 2 || name.starts_with(['.', '/', '-']) || name.contains("..") {
        return Err(format!("{asked} is neither a folder nor a package such as monolog/monolog or monolog/monolog:3.5.0"));
    }
    match installed(root, name).filter(|_| version.is_empty()) {
        Some(s) => Ok(s),
        None => download(name, version, end),
    }
}

struct Compared {
    text: String,
    changes: Vec<Change>,
    /// Where the installed version declares what changed, and whether only subclasses can use it.
    places: BTreeMap<Key, (Place, bool)>,
    root: PathBuf,
    used: bool,
    all: bool,
    broken: Vec<String>,
}

fn compare(args: &[String], cwd: &Path) -> Result<Compared, String> {
    let end = Instant::now() + Duration::from_secs(240);
    let (flags, names): (Vec<_>, Vec<_>) = args.iter().partition(|a| a.starts_with("--"));
    if let Some(f) = flags.iter().find(|f| !matches!(f.as_str(), "--used" | "--all")) {
        return Err(format!("no option {f}; there are --used and --all"));
    }
    let root = cwd.ancestors().find(|d| d.join("composer.json").is_file()).unwrap_or(cwd).to_path_buf();
    let (old, new) = match names[..] {
        [new] => {
            let name = new.split(':').next().unwrap_or(new);
            let old = installed(&root, name).ok_or_else(|| format!("{name} is not in vendor/, so name the old version too: api-diff {name}:OLD {name}:NEW"))?;
            // The newest one, if no version is asked for.
            let new = if new.contains(':') { side(new, &root, cwd, end)? } else { download(name, "", end)? };
            (old, new)
        }
        [old, new] => (side(old, &root, cwd, end)?, side(new, &root, cwd, end)?),
        _ => return Err("name the old and the new version: a folder, `vendor/name`, or `vendor/name:version`".into()),
    };
    let (was, now) = (Api::read(&old.dir), Api::read(&new.dir));
    for (side, api) in [(&old, &was), (&new, &now)] {
        if api.files == 0 {
            return Err(format!("{} has no PHP files", side.shown));
        }
    }
    let changes = Diff::all(&was, &now);
    // Usages are asked for where the project's own copy is.
    let mut places = BTreeMap::new();
    if let Some(here) = old.package.as_deref().or(new.package.as_deref()).and_then(|n| installed(&root, n)) {
        let api = Api::read(&here.dir);
        for c in &changes {
            let place = match &c.key {
                Key::Class(n) => api.classes.get(n).map(|c| (c.place.clone(), false)),
                Key::Member(n, m) => api.member(n, m).map(|m| (m.place.clone(), m.protected)),
                Key::Function(n) => api.functions.get(n).map(|f| (f.place.clone(), false)),
                Key::Constant(n) => api.constants.get(n).map(|c| (c.1.clone(), false)),
            };
            places.extend(place.map(|p| (c.key.clone(), p)));
        }
    }
    let broken = [(&old, &was), (&new, &now)].iter().flat_map(|(s, a)| a.broken.iter().map(|f| format!("{}: {}", s.shown, crate::process::slash(f.strip_prefix(&s.dir).unwrap_or(f))))).collect();
    let has = |f: &str| flags.iter().any(|g| *g == f);
    Ok(Compared { text: format!("{} → {}", old.shown, new.shown), changes, places, used: has("--used"), all: has("--all"), root, broken })
}

/// Every word in the project's own files, so that only what is named there is looked up.
fn words(root: &Path) -> HashSet<String> {
    let mut files = BTreeSet::new();
    let mut roots = crate::coverage::own_code(root, "autoload");
    roots.extend(crate::coverage::own_code(root, "autoload-dev"));
    roots.push(root.to_path_buf());
    roots.iter().for_each(|r| api::php_files(r, &mut files));
    let mut found = HashSet::new();
    for f in files {
        let text = std::fs::read(f).unwrap_or_default();
        for w in text.split(|b| !b.is_ascii_alphanumeric() && *b != b'_' && *b < 0x80).filter(|w| !w.is_empty()) {
            let w = String::from_utf8_lossy(w).to_ascii_lowercase();
            if !found.contains(&w) {
                found.insert(w);
            }
        }
    }
    found
}

pub async fn run(b: &Backend, args: Vec<String>, cwd: PathBuf) -> Result<Value, String> {
    let work = move || {
        let c = compare(&args, &cwd)?;
        let w = if c.places.is_empty() { HashSet::new() } else { words(&c.root) };
        Ok::<_, String>((c, w))
    };
    let (c, words) = tokio::task::spawn_blocking(work).await.map_err(|e| e.to_string())??;
    let mut usages: BTreeMap<(Key, bool), Vec<String>> = BTreeMap::new();
    for change in c.changes.iter().filter(|c| c.level != Level::Added) {
        let by_subclasses = change.level == Level::Subclasses;
        let Some((place, protected)) = c.places.get(&change.key) else { continue };
        let name = match &change.key {
            Key::Class(n) | Key::Function(n) | Key::Constant(n) => n.rsplit('\\').next().unwrap_or(n).to_ascii_lowercase(),
            // A constructor is called by its class's name, which may be `parent`.
            Key::Member(n, m) if m == "__construct()" => n.rsplit('\\').next().unwrap_or(n).to_string(),
            Key::Member(_, m) => m.trim_start_matches('$').trim_end_matches("()").to_ascii_lowercase(),
        };
        let key = (change.key.clone(), by_subclasses);
        if words.contains(&name) && !usages.contains_key(&key) {
            let found = usages_of(b, place, by_subclasses, *protected, &c.root).await;
            usages.insert(key, found);
        }
    }
    Ok(told(&c, &usages))
}

/// Usages outside `vendor`, or for what only subclasses notice, what extends or overrides it.
async fn usages_of(b: &Backend, (file, at): &Place, by_subclasses: bool, protected: bool, root: &Path) -> Vec<String> {
    let text = std::fs::read(file).map(|t| String::from_utf8_lossy(&t).into_owned()).unwrap_or_default();
    let Ok(uri) = Uri::from_file_path(file) else { return Vec::new() };
    // A property's name begins after its `$`.
    let position = Lines::new(&text).position(*at + usize::from(text[*at..].starts_with('$')));
    let at = TextDocumentPositionParams { text_document: TextDocumentIdentifier { uri }, position };
    let mut found: Vec<Location> = Vec::new();
    if by_subclasses {
        let p = ImplementationParams { text_document_position_params: at.clone(), work_done_progress_params: Default::default(), partial_result_params: Default::default() };
        let answer = b.goto_implementation(p).await.ok().flatten();
        found = answer.map(|a| serde_json::to_value(a).unwrap_or_default()).map(locations).unwrap_or_default();
    }
    if !by_subclasses || protected {
        let p = ReferenceParams {
            text_document_position_params: at,
            context: ReferenceContext { include_declaration: false },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        found.extend(b.references(p).await.ok().flatten().unwrap_or_default());
    }
    let vendor = root.join("vendor");
    let mut all: Vec<(PathBuf, u32)> = found.into_iter().filter_map(|l| Some((crate::process::strip_verbatim(l.uri.to_file_path().ok()?), l.range.start.line + 1))).filter(|(f, _)| f.starts_with(root) && !f.starts_with(&vendor)).collect();
    all.sort();
    all.dedup();
    all.iter().map(|(f, l)| format!("{}:{l}", crate::process::slash(f.strip_prefix(root).unwrap_or(f)))).collect()
}

/// A place, several, or links to them.
fn locations(v: Value) -> Vec<Location> {
    let list = match v {
        Value::Array(a) => a,
        one => vec![one],
    };
    let one = |v: Value| match v.get("targetUri") {
        Some(uri) => serde_json::from_value(json!({"uri": uri, "range": v["targetSelectionRange"]})).ok(),
        None => serde_json::from_value(v).ok(),
    };
    list.into_iter().filter_map(one).collect()
}

fn told(c: &Compared, usages: &BTreeMap<(Key, bool), Vec<String>>) -> Value {
    let none = Vec::new();
    let used = |x: &Change| usages.get(&(x.key.clone(), x.level == Level::Subclasses)).unwrap_or(&none);
    let looked = !c.places.is_empty();
    let mut text = vec![c.text.clone()];
    let mut data = serde_json::Map::new();
    for (level, id, title) in Level::ALL {
        let mut list: Vec<&Change> = c.changes.iter().filter(|x| x.level == level && (!c.used || !used(x).is_empty())).collect();
        let row = |x: &&Change| {
            let mut v = json!({"name": x.name, "what": x.what});
            if looked && level != Level::Added {
                v["used_in"] = json!(used(x));
            }
            v
        };
        data.insert(id.into(), list.iter().map(row).collect());
        if list.is_empty() {
            continue;
        }
        if level == Level::Added && c.used {
            continue;
        }
        if level == Level::Added && !c.all {
            text.push(format!("\n{title}: {}; --all lists them", list.len()));
            continue;
        }
        list.sort_by_key(|x| used(x).is_empty());
        let in_use = list.iter().filter(|x| !used(x).is_empty()).count();
        let of = if looked && level != Level::Added && !c.used { format!(", {in_use} used here") } else { String::new() };
        text.push(format!("\n{title}: {}{of}", list.len()));
        let most = if c.all { usize::MAX } else { PRINTED.max(in_use) };
        for x in list.iter().take(most) {
            let what = if x.what.is_empty() { String::new() } else { format!("  {}", x.what) };
            text.push(format!("  {}{what}", x.name));
            let places = used(x);
            if !places.is_empty() {
                let more = if places.len() > PLACES { format!(" and {} more", places.len() - PLACES) } else { String::new() };
                text.push(format!("      used in {}{more}", places[..places.len().min(PLACES)].join(", ")));
            }
        }
        if list.len() > most {
            text.push(format!("  … and {} more; --all lists them, --used only what your code uses", list.len() - most));
        }
    }
    if text.len() == 1 {
        text.push(if c.used && looked { "nothing that changed is used here" } else { "nothing changed for those who use it" }.into());
    }
    if c.used && !looked {
        text.push("the package is not in vendor/ here, so nothing is known about its use".into());
    }
    if !c.broken.is_empty() {
        text.push(format!("\nnames may be missing, because these files have syntax errors: {}", c.broken.join(", ")));
    }
    json!({"ok": true, "text": text.join("\n"), "data": data})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(old: &str, new: &str) -> Vec<(Level, String)> {
        let of = |t: &str| api::of(&format!("<?php {t}"));
        Diff::all(&of(old), &of(new)).into_iter().map(|c| (c.level, format!("{} {}", c.name, c.what))).collect()
    }

    fn one(old: &str, new: &str) -> (Level, String) {
        let mut all = diff(old, new);
        assert_eq!(all.len(), 1, "{all:?}");
        all.remove(0)
    }

    #[test]
    fn what_breaks_callers() {
        for (old, new) in [
            ("class A {}", ""),
            ("function f() {}", ""),
            ("const A = 1;", ""),
            ("define('A', 1);", ""),
            ("class A { const X = 1; }", "class A {}"),
            ("enum A { case X; }", "enum A {}"),
            ("final class A { public $x; }", "final class A { private $x; }"),
            ("final class A { public $x; }", "final class A { protected $x; }"),
            ("final class A { function f() {} }", "final class A { private function f() {} }"),
            ("final class A { static function f() {} }", "final class A { function f() {} }"),
            ("class A {}", "abstract class A {}"),
            ("class A implements B {}", "class A {}"),
            ("function f($a = 1) {}", "function f($a) {}"),
            ("function f() {}", "function f($a) {}"),
            ("function f(int|string $a) {}", "function f(int $a) {}"),
            ("function f(?int $a) {}", "function f(int $a) {}"),
            ("function f(): int {}", "function f(): ?int {}"),
            ("function f($a) {}", "function f(&$a) {}"),
            ("class A { public int $x; }", "class A { public string $x; }"),
        ] {
            assert_eq!(one(old, new).0, Level::Callers, "{old} / {new}");
        }
    }

    #[test]
    fn what_breaks_subclasses() {
        for (old, new) in [
            ("class A {}", "final class A {}"),
            ("class A { function f() {} }", "class A { final function f() {} }"),
            ("class A { function f() {} }", "class A { function f($a = 1) {} }"),
            ("class A { function f() {} }", "class A { function f(): int {} }"),
            ("class A { function f(int $a) {} }", "class A { function f(?int $a) {} }"),
            ("class A { protected function f() {} }", "class A { }"),
        ] {
            assert_eq!(one(old, new).0, Level::Subclasses, "{old} / {new}");
        }
        let all = diff("interface A {}", "interface A { function f(); }");
        assert!(all.iter().any(|(l, t)| *l == Level::Subclasses && t.contains("must implement f() now")), "{all:?}");
    }

    #[test]
    fn what_changes_nothing() {
        for (old, new) in [
            ("class A { private $x; }", "class A {}"),
            ("final class A { protected $x; }", "final class A {}"),
            ("/** @internal */ class A {}", ""),
            ("class A { function f(A $a): self {} }", "class A { function f(self $a): A {} }"),
            ("class A { function f(bool $a, ?int $b) {} }", "class A { function f(true|false $a, int|null $b) {} }"),
            ("function f(array $a = array()) {}", "function f(array $a = []) {}"),
            ("class A { function __construct(public int $x) {} }", "class A { public int $x; function __construct(int $x) {} }"),
        ] {
            assert_eq!(diff(old, new), [], "{old} / {new}");
        }
        // An interface asks for what a trait has.
        let old = "interface I { function f(); } abstract class A implements I { function f() {} }";
        assert_eq!(diff(old, "interface I { function f(); } trait T { function f() {} } abstract class A implements I { use T; }").iter().filter(|c| c.0 != Level::Added).count(), 0);
        // Moved up, or under another name.
        assert!(diff("class A { function f() {} }", "class A extends B {} class B { function f() {} }").iter().all(|c| c.0 == Level::Added));
        assert!(diff("class A {}", "class B {} class_alias(B::class, 'A');").iter().all(|c| c.0 == Level::Added));
    }

    #[test]
    fn what_may_matter() {
        assert_eq!(one("function f($a) {}", "function f($b) {}"), (Level::Maybe, "f() argument 1 is named $b now, was $a".into()));
        assert_eq!(one("const A = 1;", "const A = 2;").0, Level::Maybe);
        assert_eq!(one("class A { function f() {} }", "class A { /** @deprecated use g() */ function f() {} }"), (Level::Deprecated, "A::f() use g()".into()));
    }
}
