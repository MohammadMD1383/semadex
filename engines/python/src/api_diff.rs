//! `semadex run api-diff`: what a change breaks for those who use a package, or what a new version of a package breaks here.

use crate::api::{self, Api, By, Class, Function, Item, Kind, Key, Origin, Param, Signature, Type, Variable, What};
use crate::imports::{ProjectFiles, last, package_of};
use crate::{graph, moving, text};
use ruff_db::files::{File, system_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_text_size::TextSize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use ty_module_resolver::{ModuleResolveMode, search_paths};
use ty_project::{Db as _, ProjectDatabase, SemanticDb as _};

/// So many changes of one level are printed; the data has all.
const PRINTED: usize = 60;
const PLACES: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    /// Code that calls or names it fails.
    Callers,
    /// A class that inherits from it fails.
    Subclasses,
    /// Works, but may do something else, or a type checker complains.
    Maybe,
    Deprecated,
    Added,
}

impl Level {
    const ALL: [(Level, &'static str, &'static str); 5] = [
        (Level::Callers, "breaks_callers", "breaks code that uses it"),
        (Level::Subclasses, "breaks_subclasses", "breaks classes that inherit from it"),
        (Level::Maybe, "maybe", "may matter"),
        (Level::Deprecated, "deprecated", "deprecated now"),
        (Level::Added, "added", "added"),
    ];
}

#[derive(Clone, Debug)]
struct Change {
    level: Level,
    /// `flask.Flask.run()`.
    name: String,
    what: String,
    /// In the old version: file and offset.
    place: Option<(String, TextSize)>,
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

fn turn(old: Option<&Type>, new: Option<&Type>) -> Turn {
    let (Some(a), Some(b)) = (old, new) else { return Turn::Same };
    match (b.has(a), a.has(b)) {
        (true, true) => Turn::Same,
        (true, false) => Turn::Wider,
        (false, true) => Turn::Narrower,
        (false, false) => Turn::Other,
    }
}

fn was(old: Option<&Type>, new: Option<&Type>) -> String {
    let t = |t: Option<&Type>| t.map_or_else(String::new, |t| t.text.clone());
    format!("`{}`, was `{}`", t(new), t(old))
}

type Said = Vec<(Level, String)>;

/// What of the calls that were right isn't any more.
fn fits(old: &Signature, new: &Signature) -> Said {
    let mut out: Said = Vec::new();
    let find = |s: &Signature, name: &str| s.params.iter().position(|p| p.name == name);
    let by_position = |s: &Signature| s.params.iter().filter(|p| p.by != By::Keyword).cloned().collect::<Vec<Param>>();
    let (before, now) = (by_position(old), by_position(new));
    let mut renamed: BTreeSet<&str> = BTreeSet::new();
    let mut is_moved = false;
    for o in old.params.iter().filter(|p| !p.name.starts_with('_') || p.by == By::Position) {
        let name = &o.name;
        let own = before.iter().position(|p| p.name == *name);
        let Some(n) = find(new, name).map(|i| &new.params[i]) else {
            // Another name at the same place.
            let other = own.and_then(|i| now.get(i)).filter(|p| find(old, &p.name).is_none());
            if let Some(p) = other {
                renamed.insert(find(new, &p.name).map_or("", |i| new.params[i].name.as_str()));
                if o.by != By::Position && !new.takes_other_names {
                    out.push((Level::Callers, format!("parameter `{name}` is gone; `{}` is in its place", p.name)));
                }
                if p.default.is_none() && (o.default.is_some() || p.by == By::Keyword) {
                    out.push((Level::Callers, format!("new parameter `{}` needs a value", p.name)));
                }
                continue;
            }
            let (place, by_name) = (o.by == By::Keyword || new.takes_more, o.by == By::Position || new.takes_other_names);
            if !place || !by_name {
                let left = match (place && o.by != By::Keyword, by_name && o.by != By::Position) {
                    (true, _) => " by name",
                    (_, true) => " by position",
                    _ => "",
                };
                out.push((Level::Callers, format!("parameter `{name}` is gone{left}")));
                is_moved = true;
            }
            continue;
        };
        if o.default.is_some() && n.default.is_none() {
            out.push((Level::Callers, format!("parameter `{name}` needs a value now")));
        }
        if own.is_some() && n.by == By::Keyword && !new.takes_more {
            out.push((Level::Callers, format!("parameter `{name}` can only be given by name now")));
            is_moved = true;
        }
        if o.by != By::Position && n.by == By::Position && !new.takes_other_names {
            out.push((Level::Callers, format!("parameter `{name}` can't be given by name any more")));
        }
        if let (Some(i), Some(j)) = (own, now.iter().position(|p| p.name == *name))
            && i != j
            && !is_moved
        {
            is_moved = true;
            let before = now[..j].iter().find(|p| find(old, &p.name).is_none()).or_else(|| now.get(i));
            out.push((Level::Callers, format!("parameter `{name}` is at another place, after `{}`", before.map_or("", |p| &p.name))));
        }
        if let (Some(a), Some(b)) = (&o.default, &n.default)
            && a != b
        {
            out.push((Level::Maybe, format!("default of `{name}` is `{b}`, was `{a}`")));
        }
        match turn(o.ty.as_ref(), n.ty.as_ref()) {
            Turn::Narrower => out.push((Level::Maybe, format!("parameter `{name}` takes less: {}", was(o.ty.as_ref(), n.ty.as_ref())))),
            Turn::Other => out.push((Level::Maybe, format!("parameter `{name}` has the type {}", was(o.ty.as_ref(), n.ty.as_ref())))),
            Turn::Same | Turn::Wider => {}
        }
    }
    for n in new.params.iter().filter(|p| find(old, &p.name).is_none() && !renamed.contains(p.name.as_str())) {
        let was_among = if n.by == By::Keyword { old.takes_other_names } else { old.takes_more };
        match n.default {
            None if was_among => out.push((Level::Maybe, format!("parameter `{}` needs a value; before, `{}` took it if given", n.name, if n.by == By::Keyword { "**" } else { "*" }))),
            None => out.push((Level::Callers, format!("new parameter `{}` needs a value", n.name))),
            Some(_) => out.push((Level::Added, format!("parameter `{}`", n.name))),
        }
    }
    if old.takes_more && !new.takes_more {
        out.push((Level::Callers, format!("takes no more than {} values by position", now.len())));
    }
    if old.takes_other_names && !new.takes_other_names {
        out.push((Level::Callers, "takes no other names any more (`**`)".into()));
    }
    match turn(old.returns.as_ref(), new.returns.as_ref()) {
        Turn::Wider => out.push((Level::Maybe, format!("may give more: {}", was(old.returns.as_ref(), new.returns.as_ref())))),
        Turn::Other => out.push((Level::Maybe, format!("gives {}", was(old.returns.as_ref(), new.returns.as_ref())))),
        Turn::Same | Turn::Narrower => {}
    }
    joined(out)
}

/// One line for all parameters of which the same is to be said.
fn joined(said: Said) -> Said {
    let mut out: Said = Vec::new();
    for (one, many) in [(" can only be given by name now", " can only be given by name now"), (" is gone", " are gone"), (" needs a value now", " need a value now")] {
        let names: Vec<&str> = said.iter().filter_map(|(_, s)| s.strip_prefix("parameter ")?.strip_suffix(one)).collect();
        match names[..] {
            [] => {}
            [name] => out.push((Level::Callers, format!("parameter {name}{one}"))),
            _ => out.push((Level::Callers, format!("parameters {}{many}", names.join(", ")))),
        }
    }
    let is_new = |s: &str| ![" can only be given by name now", " is gone", " needs a value now"].iter().any(|e| s.starts_with("parameter ") && s.ends_with(e));
    out.extend(said.into_iter().filter(|(_, s)| is_new(s)));
    out
}

/// Each way to call it before needs one now.
fn all_fit(old: &[Signature], new: &[Signature]) -> Said {
    let mut out: Said = Vec::new();
    for o in old {
        let weight = |s: &Said| s.iter().map(|(l, _)| match l { Level::Callers => 1000, Level::Maybe => 10, _ => 1 }).sum::<usize>();
        for said in new.iter().map(|n| fits(o, n)).min_by_key(weight).unwrap_or_default() {
            if !out.contains(&said) {
                out.push(said);
            }
        }
    }
    out
}

impl Diff<'_> {
    fn all(old: &Api, new: &Api) -> Vec<Change> {
        let mut d = Diff { old, new, found: Vec::new() };
        d.compare();
        d.found
    }

    fn add(&mut self, level: Level, name: &str, place: Option<&(String, TextSize)>, what: impl Into<String>) {
        self.found.push(Change { level, name: name.to_string(), what: what.into(), place: place.cloned() });
    }

    fn compare(&mut self) {
        let (old, new) = (self.old, self.new);
        let (before, now) = (old.offered(), new.offered());
        // A module that went away is one line, not one for each name.
        let is_gone = |m: &str| !new.modules.contains_key(m) && {
            // A name of the package with what the module had, such as `sys.modules[…] = `, is rare enough.
            new.origin(package_of(m, false), last(m)) == Origin::Missing || !m.contains('.') || !new.modules.contains_key(package_of(m, false))
        };
        for m in old.modules.keys().filter(|m| api::is_public_module(m) && is_gone(m)) {
            if !m.contains('.') || !is_gone(package_of(m, false)) {
                self.add(Level::Callers, m, None, "the module is gone");
            }
        }
        let mut kept: BTreeSet<&Key> = BTreeSet::new();
        for (key, ways) in &before {
            let Some(item) = old.item(key) else { continue };
            let place = old.modules.get(&key.0).map(|m| (m.file.clone(), item.at));
            let full = |(m, n): &Key| format!("{m}.{n}");
            let is_lost = |(m, n): &&Key| new.modules.contains_key(m) && new.origin(m, n) == Origin::Missing;
            let found = ways.iter().filter(|w| new.modules.contains_key(&w.0)).find_map(|(m, n)| Some((full(&(m.clone(), n.clone())), new.origin(m, n))).filter(|(_, o)| *o != Origin::Missing));
            let lost: Vec<&Key> = ways.iter().filter(is_lost).collect();
            let kind = title(&item.what);
            let Some((_, now_is)) = found else {
                if let Some(first) = lost.first() {
                    let same = now.iter().find(|(k, _)| k.1 == key.1 && new.item(k).is_some_and(|i| title(&i.what) == kind)).map(|(_, w)| full(&w[0]));
                    let hint = same.map_or_else(String::new, |s| format!("; there is `{s}`"));
                    self.add(Level::Callers, &full(first), place.as_ref(), format!("the {kind} is gone{hint}"));
                }
                continue;
            };
            for w in &lost {
                let there = ways.iter().find(|w| new.modules.contains_key(&w.0) && new.origin(&w.0, &w.1) != Origin::Missing).map_or_else(String::new, full);
                self.add(Level::Callers, &full(w), place.as_ref(), format!("can't be imported from there; `{there}` still can"));
            }
            if let Some(w) = ways.iter().find(|w| new.may_give(w)).filter(|_| !matches!(now_is, Origin::Here(_))) {
                self.add(Level::Maybe, &full(w), place.as_ref(), format!("the {kind} is gone, unless `__getattr__` of the module still gives it"));
            }
            let Origin::Here(target) = now_is else { continue };
            let Some(to) = new.item(&target) else { continue };
            kept.extend(now.get_key_value(&target).map(|(k, _)| k));
            self.item(&full(&ways[0]), (key, item), (&target, to), place.as_ref());
        }
        for (key, ways) in now.iter().filter(|(k, _)| !kept.contains(k)) {
            if ways.iter().all(|(m, n)| old.origin(m, n) == Origin::Missing || !old.modules.contains_key(m)) {
                let kind = new.item(key).map_or("", |i| title(&i.what));
                self.add(Level::Added, &format!("{}.{}", ways[0].0, ways[0].1), None, kind);
            }
        }
        let order = |c: &Change| (c.level, c.name.clone());
        self.found.sort_by_key(order);
        self.found.dedup_by(|a, b| a.level == b.level && a.name == b.name && a.what == b.what);
    }

    fn item(&mut self, name: &str, (old_key, old): (&Key, &Item), (new_key, new): (&Key, &Item), place: Option<&(String, TextSize)>) {
        match (&old.what, &new.what) {
            (What::Function(a), What::Function(b)) => self.function(&format!("{name}()"), a, b, place),
            (What::Class(a), What::Class(b)) => self.class(name, (old_key, a), (new_key, b), place),
            (What::Variable(a), What::Variable(b)) => self.variable(name, a, b, place),
            (What::Function(a), What::Class(b)) => {
                if let Some((_, now)) = Api::constructor(&self.new.ancestors(new_key, b)) {
                    let before: Vec<Signature> = a.signatures.iter().cloned().map(|s| Signature { returns: None, ..s }).collect();
                    self.said(&format!("{name}()"), all_fit(&before, &now), place);
                }
            }
            (What::Class(_), What::Function(_)) => self.add(Level::Callers, name, place, "is a function now; nothing can inherit from it or ask `isinstance`"),
            _ => {}
        }
    }

    fn said(&mut self, name: &str, said: Said, place: Option<&(String, TextSize)>) {
        for (level, what) in said {
            self.add(level, name, place, what);
        }
    }

    fn function(&mut self, name: &str, a: &Function, b: &Function, place: Option<&(String, TextSize)>) {
        let is_same_kind = a.is_async == b.is_async && a.is_context == b.is_context;
        if a.is_async != b.is_async {
            self.add(Level::Callers, name, place, if b.is_async { "is `async` now, so it needs `await`" } else { "isn't `async` any more, so `await` fails" });
        }
        if a.is_context != b.is_context {
            self.add(Level::Callers, name, place, if b.is_context { "is for `with` now" } else { "isn't for `with` any more" });
        }
        // Those are called by Python, always in the same way.
        let method = last(name.trim_end_matches("()"));
        let is_pythons = method.starts_with("__") && method.ends_with("__") && method != "__call__";
        if !a.is_turned && !b.is_turned && !is_pythons {
            let mut said = all_fit(&a.signatures, &b.signatures);
            if !is_same_kind {
                said.retain(|(_, s)| !s.starts_with("gives") && !s.starts_with("may give"));
            }
            self.said(name, said, place);
        }
        if b.is_deprecated && !a.is_deprecated {
            self.add(Level::Deprecated, name, place, "");
        }
    }

    fn variable(&mut self, name: &str, a: &Variable, b: &Variable, place: Option<&(String, TextSize)>) {
        if last(name).starts_with("__") {
            return;
        }
        match turn(a.ty.as_ref(), b.ty.as_ref()) {
            Turn::Wider => self.add(Level::Maybe, name, place, format!("may be more: {}", was(a.ty.as_ref(), b.ty.as_ref()))),
            Turn::Other => self.add(Level::Maybe, name, place, format!("has the type {}", was(a.ty.as_ref(), b.ty.as_ref()))),
            Turn::Same | Turn::Narrower => {}
        }
        if let (Some(a), Some(b)) = (&a.value, &b.value)
            && a != b
        {
            self.add(Level::Maybe, name, place, format!("is `{b}`, was `{a}`"));
        }
    }

    fn class(&mut self, name: &str, (old_key, a): (&Key, &Class), (new_key, b): (&Key, &Class), place: Option<&(String, TextSize)>) {
        let (before, now) = (self.old.ancestors(old_key, a), self.new.ancestors(new_key, b));
        let is_hidden = |k: &Key| k.1.starts_with('_') || !api::is_public_module(&k.0) && !self.old.offered_somewhere(k);
        let is_own = |k: &Key, own: &Key| k == own || is_hidden(k);
        let new_names: BTreeSet<&str> = now.ours.iter().map(|(k, _)| k.1.as_str()).chain(now.outside.iter().map(|o| last(o))).collect();
        let bases = before.ours.iter().skip(1).filter(|(k, _)| !is_hidden(k)).map(|(k, _)| k.1.clone()).chain(before.outside.iter().map(|o| last(o).to_string()));
        let gone: Vec<String> = bases.filter(|n| !new_names.contains(n.as_str()) && !matches!(n.as_str(), "object" | "Generic" | "Protocol" | "ABC") && !n.starts_with('_')).collect();
        // What a class above has lost is said there.
        let is_said = |n: &String| {
            before.ours.iter().skip(1).filter(|(k, _)| !is_hidden(k) && new_names.contains(k.1.as_str())).any(|(k, c)| {
                let above = self.old.ancestors(k, c);
                above.ours.iter().skip(1).any(|(k, _)| k.1 == *n) || above.outside.iter().any(|o| last(o) == n)
            })
        };
        if let Some(first) = gone.iter().find(|n| !is_said(n)) {
            self.add(Level::Callers, name, place, format!("is no `{first}` any more"));
        }
        if b.is_final && !a.is_final {
            self.add(Level::Subclasses, name, place, "nothing may inherit from it any more (`@final`)");
        }
        if b.is_deprecated && !a.is_deprecated {
            self.add(Level::Deprecated, name, place, "");
        }
        if let (Some((ka, old)), Some((kb, new))) = (Api::constructor(&before), Api::constructor(&now))
            && (is_own(&ka, old_key) || is_own(&kb, new_key))
        {
            self.said(&format!("{name}()"), all_fit(&old, &new), place);
        }
        // What comes from another package now may have it.
        let may_have_more = now.outside.iter().any(|o| !before.outside.iter().any(|b| last(b) == last(o)));
        let own: BTreeSet<&String> = before.ours.iter().filter(|(k, _)| is_own(k, old_key)).flat_map(|(_, c)| c.members.keys()).filter(|n| api::is_public_member(n)).collect();
        for m in own {
            let Some((at, old)) = Api::member(&before, m).filter(|(k, _)| is_own(k, old_key)) else { continue };
            let place = self.old.modules.get(&at.0).map(|f| (f.file.clone(), old.at));
            let full = format!("{name}.{m}");
            let Some((_, new)) = Api::member(&now, m) else {
                let is_called = matches!(&old.what, What::Function(f) if f.kind != Kind::Property);
                if !may_have_more && (is_called || Api::member(&now, "__getattr__").is_none()) {
                    self.add(Level::Callers, &full, place.as_ref(), format!("the {} is gone", title_in(&old.what)));
                }
                continue;
            };
            match (&old.what, &new.what) {
                (What::Function(a), What::Function(b)) => self.method(&full, a, b, place.as_ref()),
                (What::Variable(a), What::Variable(b)) => self.variable(&full, a, b, place.as_ref()),
                (What::Variable(_), What::Function(b)) if b.kind != Kind::Property => self.add(Level::Maybe, &full, place.as_ref(), "is a method now"),
                (What::Function(a), What::Variable(b)) if a.kind != Kind::Property && b.value.is_some() => self.add(Level::Callers, &full, place.as_ref(), "is no method any more"),
                (What::Variable(a), What::Function(b)) if b.kind == Kind::Property && !b.can_be_set && a.value.is_none() => self.add(Level::Maybe, &full, place.as_ref(), "is a property now, which can't be set"),
                _ => {}
            }
        }
        for (k, c) in now.ours.iter().filter(|(k, _)| is_own(k, new_key)) {
            for (m, i) in c.members.iter().filter(|(n, _)| api::is_public_member(n)) {
                let is_known = Api::member(&before, m).is_some();
                let is_asked = |i: &Item| matches!(&i.what, What::Function(f) if f.is_abstract);
                if is_asked(i) && !Api::member(&before, m).is_some_and(|(_, i)| is_asked(i)) && Api::member(&now, m).is_some_and(|(at, _)| at == *k) {
                    self.add(Level::Subclasses, &format!("{name}.{m}"), place, "has to be defined by classes that inherit from it");
                } else if !is_known {
                    self.add(Level::Added, &format!("{name}.{m}"), None, title_in(&i.what));
                }
            }
        }
    }

    fn method(&mut self, name: &str, a: &Function, b: &Function, place: Option<&(String, TextSize)>) {
        match (a.kind == Kind::Property, b.kind == Kind::Property) {
            (true, true) => {
                if let (Some(old), Some(new)) = (a.signatures.first(), b.signatures.first()) {
                    let said = fits(&Signature { params: vec![], ..old.clone() }, &Signature { params: vec![], ..new.clone() });
                    self.said(name, said, place);
                }
                if a.can_be_set && !b.can_be_set {
                    self.add(Level::Callers, name, place, "can't be set any more");
                }
                if b.is_deprecated && !a.is_deprecated {
                    self.add(Level::Deprecated, name, place, "");
                }
            }
            (false, true) => self.add(Level::Callers, name, place, "is a property now, so calling it fails"),
            (true, false) => self.add(Level::Callers, name, place, "is a method now, so it has to be called"),
            (false, false) => {
                if a.kind != Kind::Plain && b.kind == Kind::Plain {
                    self.add(Level::Callers, name, place, "needs an object now, not only the class");
                }
                self.function(&format!("{name}()"), a, b, place);
            }
        }
    }
}

fn title(w: &What) -> &'static str {
    match w {
        What::Function(_) => "function",
        What::Class(_) => "class",
        What::Variable(_) => "variable",
        What::Import { .. } => "name",
    }
}

fn title_in(w: &What) -> &'static str {
    match w {
        What::Function(f) if f.kind == Kind::Property => "property",
        What::Function(_) => "method",
        What::Variable(_) => "attribute",
        w => title(w),
    }
}

/// One of the two versions.
struct Side {
    title: String,
    api: Api,
    about: About,
    is_here: bool,
}

/// What its settings say.
#[derive(Debug, Default)]
struct About {
    python: Option<(u32, u32)>,
    extras: BTreeSet<String>,
    commands: BTreeSet<String>,
}

/// `>=3.9,<4` or `^3.9` begins with 3.9.
fn first_python(asked: &str) -> Option<(u32, u32)> {
    let of = |s: &str| {
        let mut n = s.trim_matches(|c: char| c == '=' || c == '~' || c == '^' || c == '>' || c.is_whitespace()).split('.');
        Some((n.next()?.parse().ok()?, n.next().and_then(|m| m.trim_end_matches('*').parse().ok()).unwrap_or(0)))
    };
    asked.split(',').map(str::trim).find(|p| p.starts_with(">=") || p.starts_with('^') || p.starts_with("~=") || p.starts_with("==")).and_then(of)
}

impl About {
    fn of_settings(pyproject: &str, setup: &str) -> About {
        let t: toml::Table = pyproject.parse().unwrap_or_default();
        let at = |path: &[&str]| path.split_first().and_then(|(f, rest)| rest.iter().try_fold(t.get(*f)?, |v, k| v.get(k)));
        let keys = |path: &[&str]| at(path).and_then(|v| v.as_table()).into_iter().flat_map(|t| t.keys().cloned()).collect::<Vec<_>>();
        let asked = at(&["project", "requires-python"]).or(at(&["tool", "poetry", "dependencies", "python"])).and_then(|v| v.as_str()).map(str::to_string);
        let asked = asked.or_else(|| setup.lines().find_map(|l| Some(l.trim().strip_prefix("python_requires")?.trim_start_matches([' ', '=']).trim_matches([',', '"', '\'', ' ']).to_string())).map(|s| if s.starts_with(|c: char| c.is_ascii_digit()) { format!(">={s}") } else { s }));
        About {
            python: asked.and_then(|a| first_python(&a)),
            extras: [keys(&["project", "optional-dependencies"]), keys(&["tool", "poetry", "extras"])].concat().into_iter().collect(),
            commands: [keys(&["project", "scripts"]), keys(&["tool", "poetry", "scripts"])].concat().into_iter().collect(),
        }
    }

    /// From the folder that an installed package has beside its code.
    fn of_installed(info: &Path) -> About {
        let read = |f: &str| std::fs::read_to_string(info.join(f)).unwrap_or_default();
        let about = read("METADATA");
        let head = || about.lines().take_while(|l| !l.is_empty());
        let points = read("entry_points.txt");
        let commands = points.lines().skip_while(|l| l.trim() != "[console_scripts]").skip(1).take_while(|l| !l.starts_with('['));
        About {
            python: head().find_map(|l| l.strip_prefix("Requires-Python:")).and_then(first_python),
            extras: head().filter_map(|l| l.strip_prefix("Provides-Extra:")).map(|e| e.trim().to_string()).collect(),
            commands: commands.filter_map(|l| Some(l.split_once('=')?.0.trim().to_string())).collect(),
        }
    }

    fn compare(&self, new: &About) -> Vec<Change> {
        let of = |name: &str, what: String| Change { level: Level::Callers, name: name.to_string(), what, place: None };
        let mut out = Vec::new();
        if let (Some(a), Some(b)) = (self.python, new.python)
            && b > a
        {
            out.push(of("Python", format!("{}.{} is needed now, was {}.{}", b.0, b.1, a.0, a.1)));
        }
        out.extend(self.extras.difference(&new.extras).map(|e| of(&format!("[{e}]"), "the extra is gone".into())));
        out.extend(self.commands.difference(&new.commands).map(|c| of(c, "the command is gone".into())));
        out
    }
}

/// A folder of its own that goes away again.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Scratch, String> {
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("semadex-python-{}-{time:x}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        #[cfg(not(unix))]
        let _ = &mut builder;
        builder.create(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_code(path: &str) -> bool {
    path.ends_with(".py") || path.ends_with(".pyi")
}

/// Files of a project, with paths below it, by the names that they are imported by.
fn named(files: Vec<(String, String)>, roots: &[String]) -> Vec<(String, String, String)> {
    let packages: BTreeSet<String> = files.iter().filter_map(|(f, _)| f.strip_suffix("__init__.py").or(f.strip_suffix("__init__.pyi")).map(|d| d.trim_end_matches('/').to_string())).collect();
    let name = |file: &str| {
        let stem = file.rsplit_once('.')?.0;
        let (folder, last) = stem.rsplit_once('/').unwrap_or(("", stem));
        let mut parts: Vec<&str> = if last == "__init__" { vec![] } else { vec![last] };
        // A root that is set wins, else the highest folder with `__init__.py`.
        if let Some(r) = roots.iter().filter(|r| !r.is_empty()).find(|r| folder == r.as_str() || folder.strip_prefix(r.as_str()).is_some_and(|f| f.starts_with('/'))) {
            parts.splice(0..0, folder[r.len()..].split('/').filter(|p| !p.is_empty()));
        } else if packages.contains(folder) {
            let mut now = folder;
            while packages.contains(now) && !now.is_empty() {
                let (up, own) = now.rsplit_once('/').unwrap_or(("", now));
                parts.insert(0, own);
                now = up;
            }
        } else {
            parts.splice(0..0, folder.split('/').filter(|p| !p.is_empty() && *p != "src"));
        }
        let is_name = |p: &&str| !p.starts_with(|c: char| c.is_ascii_digit()) && p.chars().all(|c| c == '_' || c.is_alphanumeric());
        (!parts.is_empty() && parts.iter().all(is_name)).then(|| parts.join("."))
    };
    files.into_iter().filter_map(|(f, t)| Some((name(&f)?, f, t))).collect()
}

fn folder(at: &Path, title: String, roots: &[String]) -> Result<Side, String> {
    let walk = ignore::WalkBuilder::new(at).filter_entry(|e| !matches!(e.file_name().to_str(), Some("node_modules" | ".venv" | "venv" | "__pycache__"))).build();
    let mut files: Vec<(String, String)> = Vec::new();
    for e in walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_file())) {
        let Some(path) = e.path().strip_prefix(at).ok().and_then(Path::to_str).filter(|p| is_code(p)) else { continue };
        if let Ok(t) = std::fs::read(e.path()) {
            files.push((path.replace('\\', "/"), String::from_utf8_lossy(&t).into_owned()));
        }
    }
    let read = |f: &str| std::fs::read_to_string(at.join(f)).unwrap_or_default();
    let about = About::of_settings(&read("pyproject.toml"), &(read("setup.cfg") + "\n" + &read("setup.py")));
    if files.is_empty() {
        return Err(format!("{} has no Python files", at.display()));
    }
    Ok(Side { title, api: Api::new(named(files, roots)), about, is_here: false })
}

struct Git<'a>(&'a Path);

impl Git<'_> {
    fn ask(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new("git").arg("-C").arg(self.0).args(args).stdin(Stdio::null()).output().map_err(|e| format!("git can't be started: {e}"))?;
        if out.status.success() { Ok(String::from_utf8_lossy(&out.stdout).into_owned()) } else { Err(format!("git: {}", String::from_utf8_lossy(&out.stderr).trim())) }
    }

    fn commit(&self, name: &str) -> Option<String> {
        if name.starts_with('-') {
            return None;
        }
        self.ask(&["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")]).ok().map(|s| s.trim().to_string())
    }

    fn side(&self, name: &str, commit: &str, roots: &[String]) -> Result<Side, String> {
        let list = self.ask(&["ls-tree", "-r", "-z", commit])?;
        const SETTINGS: &[&str] = &["pyproject.toml", "setup.cfg", "setup.py"];
        // `100644 blob 1234…\tsrc/a.py`.
        let wanted: Vec<(&str, &str)> = list
            .split('\0')
            .filter_map(|l| l.split_once('\t'))
            .filter(|(about, path)| about.contains(" blob ") && (is_code(path) || SETTINGS.contains(path)))
            .filter_map(|(about, path)| Some((about.rsplit(' ').next()?, path)))
            .collect();
        let mut child = Command::new("git").arg("-C").arg(self.0).args(["cat-file", "--batch"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("git can't be started: {e}"))?;
        let mut to = child.stdin.take().ok_or("git takes nothing")?;
        let asked: String = wanted.iter().map(|(id, _)| format!("{id}\n")).collect();
        let writer = std::thread::spawn(move || to.write_all(asked.as_bytes()));
        let mut from = BufReader::new(child.stdout.take().ok_or("git says nothing")?);
        let (mut files, mut settings) = (Vec::new(), BTreeMap::new());
        for (_, path) in &wanted {
            let mut head = String::new();
            from.read_line(&mut head).map_err(|e| e.to_string())?;
            let size: usize = head.trim().rsplit(' ').next().and_then(|n| n.parse().ok()).ok_or_else(|| format!("git can't read {path}"))?;
            let mut text = vec![0; size + 1];
            from.read_exact(&mut text).map_err(|e| e.to_string())?;
            text.pop();
            let text = String::from_utf8_lossy(&text).into_owned();
            if SETTINGS.contains(path) {
                settings.insert(*path, text.clone());
            }
            if is_code(path) {
                files.push((path.to_string(), text));
            }
        }
        let _ = writer.join();
        let _ = child.wait();
        if files.is_empty() {
            return Err(format!("{name} has no Python files"));
        }
        let of = |n: &str| settings.get(n).cloned().unwrap_or_default();
        let about = About::of_settings(&of("pyproject.toml"), &(of("setup.cfg") + "\n" + &of("setup.py")));
        Ok(Side { title: name.to_string(), api: Api::new(named(files, roots)), about, is_here: false })
    }
}

fn plain_name(name: &str) -> String {
    name.to_lowercase().replace(['-', '.'], "_")
}

/// The folder with the description of a package: `flask-3.0.dist-info`, and its version.
fn description(site: &Path, name: &str) -> Option<(PathBuf, String)> {
    let wanted = plain_name(name);
    std::fs::read_dir(site).ok()?.flatten().find_map(|e| {
        let file = e.file_name().into_string().ok()?;
        let (n, version) = file.strip_suffix(".dist-info")?.rsplit_once('-')?;
        (plain_name(n) == wanted).then(|| (e.path(), version.to_string()))
    })
}

fn installed(sites: &[PathBuf], name: &str) -> Result<Side, String> {
    let (site, info, version) = sites.iter().find_map(|s| description(s, name).map(|(i, v)| (s, i, v))).ok_or_else(|| format!("`{name}` is no folder, no commit and no installed package"))?;
    let record = std::fs::read_to_string(info.join("RECORD")).unwrap_or_default();
    let mut files: Vec<(String, String, String)> = Vec::new();
    for l in record.lines() {
        let path = l.trim_start_matches('"').split([',', '"']).next().unwrap_or("");
        if !is_code(path) || path.starts_with("..") || path.starts_with('/') {
            continue;
        }
        let module = path.rsplit_once('.').map_or(path, |(p, _)| p).replace('/', ".");
        let module = module.strip_suffix(".__init__").unwrap_or(&module).to_string();
        if let Ok(t) = std::fs::read(site.join(path)) {
            files.push((module, site.join(path).to_string_lossy().into_owned(), String::from_utf8_lossy(&t).into_owned()));
        }
    }
    if files.is_empty() {
        return Err(format!("{name} {version} is installed without Python files, or from a folder; name that folder"));
    }
    Ok(Side { title: format!("{name} {version}"), api: Api::new(files), about: About::of_installed(&info), is_here: true })
}

/// Fetches a version without running anything of it.
fn download(name: &str, version: &str) -> Result<Side, String> {
    let is_plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.+!".contains(c)) && !s.starts_with('-');
    if !is_plain(name) || !is_plain(version) {
        return Err(format!("`{name}=={version}` is no version of a package"));
    }
    let to = Scratch::new()?;
    let mut c = if let Some(uv) = crate::run::on_path("uv") {
        let mut c = Command::new(uv);
        c.args(["pip", "install", "-q", "--no-config"]);
        c
    } else {
        let mut c = Command::new(crate::env::python(&to.0));
        c.args(["-m", "pip", "install", "-q", "--disable-pip-version-check", "--no-compile", "--ignore-requires-python"]);
        c
    };
    c.args(["--no-deps", "--only-binary", ":all:", "--target"]).arg(&to.0).arg(format!("{name}=={version}")).current_dir(&to.0).stdin(Stdio::null());
    let out = c.output().map_err(|e| format!("pip can't be started: {e}"))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{name} {version} can't be downloaded: {}", said.trim()));
    }
    let side = installed(std::slice::from_ref(&to.0), name)?;
    Ok(Side { is_here: false, ..side })
}

struct Asked<'a> {
    db: &'a ProjectDatabase,
    root: SystemPathBuf,
    cwd: &'a SystemPath,
    roots: Vec<String>,
    sites: Vec<PathBuf>,
}

impl Asked<'_> {
    fn side(&self, asked: &str) -> Result<Side, String> {
        let version = asked.split_once("==").or_else(|| {
            asked.split_once(':').filter(|(n, v)| {
                !n.contains(['/', '\\'])
                    && !(n.len() == 1 && n.as_bytes()[0].is_ascii_alphabetic() && v.starts_with(['/', '\\']))
            })
        });
        if let Some((name, version)) = version {
            return download(name.trim(), version.trim());
        }
        let path = SystemPath::absolute(asked, self.cwd);
        if asked.contains('/') && path.as_std_path().is_dir() || asked == "." {
            return folder(path.as_std_path(), asked.to_string(), if path == self.root { &self.roots } else { &[] });
        }
        let git = Git(self.root.as_std_path());
        if let Some(commit) = git.commit(asked) {
            return git.side(asked, &commit, &self.roots);
        }
        if path.as_std_path().is_dir() && self.sites.iter().all(|s| description(s, asked).is_none()) {
            return folder(path.as_std_path(), asked.to_string(), &[]);
        }
        installed(&self.sites, asked)
    }

    fn here(&self) -> Result<Side, String> {
        folder(self.root.as_std_path(), "the files here".into(), &self.roots)
    }

    /// Where the project uses what is at this place of an installed package.
    fn uses(&self, (path, at): &(String, TextSize), name: &str) -> Vec<String> {
        let Ok(file) = system_path_to_file(self.db, SystemPath::new(path)) else { return vec![] };
        let has_word = |f: &File| text::has_word(source_text(self.db, *f).as_str(), name);
        if !self.db.project_files().any(|f| has_word(&f)) {
            return vec![];
        }
        let found = salsa::attach(self.db, || ty_ide::find_references(self.db, self.db.program_file(file), *at, false));
        let mut out: BTreeSet<(String, usize)> = BTreeSet::new();
        for r in found.into_iter().flatten() {
            if let Some(p) = text::disk_path(self.db, r.file()).filter(|p| p.starts_with(&self.root) && !p.components().any(|c| c.as_str() == "site-packages")) {
                out.insert((graph::shown(p, self.cwd), text::line(self.db, r.file(), r.range().start())));
            }
        }
        out.into_iter().map(|(p, l)| format!("{p}:{l}")).collect()
    }
}

/// `semadex run api-diff [OLD] [NEW] [--used] [--all] [--fail-on breaking]`.
pub fn run(db: &ProjectDatabase, args: &[&str], cwd: &SystemPath) -> Result<(bool, String, Value), String> {
    let (mut names, mut used, mut everything, mut fails) = (Vec::new(), false, false, false);
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        match *a {
            "--used" => used = true,
            "--all" => everything = true,
            "--fail-on" => match rest.next() {
                Some(&"breaking") => fails = true,
                _ => return Err("`--fail-on` takes only `breaking`".into()),
            },
            f if f.starts_with('-') => return Err(format!("`{f}` is not known; there are --used, --all and --fail-on breaking")),
            f => names.push(f),
        }
    }
    let root = db.project().root(db).to_path_buf();
    let first = db.project_files().next();
    let roots: Vec<String> = first.map(|f| moving::roots(db, f)).unwrap_or_default().iter().filter_map(|r| Some(r.strip_prefix(&root).ok()?.as_str().to_string())).collect();
    let sites: Vec<PathBuf> = first.map_or_else(Vec::new, |f| {
        let environment = db.program_file(f).resolver_environment(db);
        search_paths(db, environment, ModuleResolveMode::Typing).filter_map(|p| Some(p.as_system_path()?.as_std_path().to_path_buf())).filter(|p| p.ends_with("site-packages") || p.ends_with("dist-packages")).collect()
    });
    let asked = Asked { db, root: root.clone(), cwd, roots, sites };
    let is_own = |s: &Side| !s.is_here;
    let (old, new) = match names[..] {
        [] => {
            let git = Git(root.as_std_path());
            let tag = git.ask(&["describe", "--tags", "--abbrev=0"]).map(|t| t.trim().to_string()).unwrap_or_else(|_| "HEAD".into());
            let commit = git.commit(&tag).ok_or("compare with what? Name a commit, a folder or `package==version`")?;
            (git.side(&tag, &commit, &asked.roots)?, asked.here()?)
        }
        [one] if one.contains("==") || one.contains(':') => {
            let name = one.split(['=', ':']).next().unwrap_or("").trim();
            (installed(&asked.sites, name).map_err(|_| format!("`{name}` is not installed here; name two versions"))?, asked.side(one)?)
        }
        [one] => (asked.side(one)?, asked.here()?),
        [a, b] => (asked.side(a)?, asked.side(b)?),
        _ => return Err("compare what? At most two versions".into()),
    };
    let mut changes = old.about.compare(&new.about);
    changes.extend(Diff::all(&old.api, &new.api));
    let mut places: BTreeMap<(String, TextSize), Vec<String>> = BTreeMap::new();
    if !is_own(&old) {
        for c in changes.iter().filter(|c| c.level != Level::Added) {
            if let Some(p) = &c.place {
                places.entry(p.clone()).or_insert_with(|| asked.uses(p, last(c.name.trim_end_matches("()"))));
            }
        }
    }
    let broken: Vec<&str> = [&old, &new].iter().flat_map(|s| s.api.modules.iter().filter(|(n, m)| m.is_broken && api::is_public_module(n))).map(|(_, m)| m.file.as_str()).collect();
    let is_breaking = changes.iter().any(|c| c.level <= Level::Subclasses && (!used || c.place.as_ref().is_some_and(|p| !places[p].is_empty())));
    let (text, data) = told(&old, &new, &changes, &places, &broken, used, everything);
    Ok((!(fails && is_breaking), text, data))
}

fn told(old: &Side, new: &Side, changes: &[Change], places: &BTreeMap<(String, TextSize), Vec<String>>, broken: &[&str], only_used: bool, everything: bool) -> (String, Value) {
    let none = Vec::new();
    let used = |c: &Change| c.place.as_ref().and_then(|p| places.get(p)).unwrap_or(&none);
    let looked = old.is_here;
    let mut text = vec![format!("{} → {}", old.title, new.title)];
    let mut data = serde_json::Map::new();
    data.insert("old".into(), json!(old.title));
    data.insert("new".into(), json!(new.title));
    for (level, id, title) in Level::ALL {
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
        list.sort_by_key(|c| used(c).is_empty());
        let in_use = list.iter().filter(|c| !used(c).is_empty()).count();
        let of = if looked && level != Level::Added && !only_used { format!(", {in_use} used here") } else { String::new() };
        text.push(format!("\n{title}: {}{of}", list.len()));
        let most = if everything { usize::MAX } else { PRINTED.max(in_use) };
        for c in list.iter().take(most) {
            text.push(format!("  {}  {}", c.name, c.what).trim_end().to_string());
            let at = used(c);
            if !at.is_empty() {
                let more = if at.len() > PLACES { format!(" and {} more", at.len() - PLACES) } else { String::new() };
                text.push(format!("      used in {}{more}", at[..at.len().min(PLACES)].join(", ")));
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
        text.push("only for an installed package it is known what your code uses of it".into());
    }
    if !broken.is_empty() {
        text.push(format!("\nnames may be missing, because these files have syntax errors: {}", broken.join(", ")));
    }
    (text.join("\n"), data.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(old: &str, new: &str) -> Vec<String> {
        let of = |t: &str| {
            let files = t.split("\n## ").map(|f| f.split_once('\n').unwrap_or((f, ""))).map(|(name, code)| (name.trim_start_matches("## ").to_string(), code.to_string()));
            Api::new(named(files.collect(), &[]))
        };
        let level = |c: &Change| Level::ALL.iter().find(|l| l.0 == c.level).unwrap().1;
        Diff::all(&of(old), &of(new)).iter().map(|c| format!("{}: {} {}", level(c), c.name, c.what).trim_end().to_string()).collect()
    }

    /// The same change in a module `p`.
    fn one(old: &str, new: &str) -> String {
        diff(&format!("## p.py\n{old}\n"), &format!("## p.py\n{new}\n")).join("; ").replace("breaks_", "")
    }

    #[test]
    fn what_a_call_notices() {
        for (old, new, said) in [
            ("def f(a): 1", "def f(a, b=1): 1", "added: p.f() parameter `b`"),
            ("def f(a): 1", "def f(a, b): 1", "callers: p.f() new parameter `b` needs a value"),
            ("def f(a, b): 1", "def f(a): 1", "callers: p.f() parameter `b` is gone"),
            ("def f(a, b, c): 1", "def f(a): 1", "callers: p.f() parameters `b`, `c` are gone"),
            ("def f(a, b): 1", "def f(a, **k): 1", "callers: p.f() parameter `b` is gone by position"),
            ("def f(a, b): 1", "def f(*a, **k): 1", ""),
            ("def f(a): 1", "def f(b): 1", "callers: p.f() parameter `a` is gone; `b` is in its place"),
            ("def f(a, /): 1", "def f(b, /): 1", ""),
            ("def f(a, b): 1", "def f(b, a): 1", "callers: p.f() parameter `a` is at another place, after `b`"),
            ("def f(a, b=1): 1", "def f(a, *, b=1): 1", "callers: p.f() parameter `b` can only be given by name now"),
            ("def f(a): 1", "def f(a, /): 1", "callers: p.f() parameter `a` can't be given by name any more"),
            ("def f(a=1): 1", "def f(a): 1", "callers: p.f() parameter `a` needs a value now"),
            ("def f(a=1): 1", "def f(a=2): 1", "maybe: p.f() default of `a` is `2`, was `1`"),
            ("def f(a='x'): 1", "def f(a=\"x\"): 1", ""),
            ("def f(*a, **k): 1", "def f(): 1", "callers: p.f() takes no more than 0 values by position; callers: p.f() takes no other names any more (`**`)"),
            ("def f(): 1", "async def f(): 1", "callers: p.f() is `async` now, so it needs `await`"),
            ("def f(): 1", "x = 1", "callers: p.f the function is gone; added: p.x variable"),
            ("def f(): 1", "def f():\n  import warnings\n  warnings.warn('', DeprecationWarning)", "deprecated: p.f()"),
            ("def f(a): 1", "class f:\n  def __init__(self, a, b): 1", "callers: p.f() new parameter `b` needs a value"),
            ("def _f(a): 1", "", ""),
            ("X = 1", "X = 2", "maybe: p.X is `2`, was `1`"),
        ] {
            assert_eq!(one(old, new), said, "{old} → {new}");
        }
    }

    #[test]
    fn what_a_type_says() {
        for (old, new, said) in [
            ("Optional[int]", "int | None", ""),
            ("typing.List['int']", "list[int]", ""),
            ("int", "float", ""),
            ("list[int]", "Iterable[int]", ""),
            ("Callable[[Union[int, None]], 'str']", "t.Callable[['int | None'], str]", ""),
            ("int | None", "int", "maybe: p.f() parameter `a` takes less: `int`, was `int | None`"),
            ("int", "str", "maybe: p.f() parameter `a` has the type `str`, was `int`"),
        ] {
            assert_eq!(one(&format!("def f(a: {old}): 1"), &format!("def f(a: {new}): 1")), said, "{old} → {new}");
        }
        assert_eq!(one("def f() -> int: 1", "def f() -> int | None: 1"), "maybe: p.f() may give more: `int | None`, was `int`");
        assert_eq!(one("def f() -> int | None: 1", "def f() -> int: 1"), "");
    }

    #[test]
    fn what_a_class_has() {
        for (old, new, said) in [
            ("class A:\n  def f(self): 1", "class A: 1", "callers: p.A.f the method is gone"),
            ("class A:\n  def f(self): 1", "class B:\n  def f(self): 1\nclass A(B): 1", "added: p.B class"),
            ("class A:\n  def __init__(self): self.x = 1", "class A: 1", "callers: p.A.x the attribute is gone"),
            ("class A:\n  @property\n  def x(self): 1", "class A:\n  def x(self): 1", "callers: p.A.x is a method now, so it has to be called"),
            ("class A:\n  @property\n  def x(self): 1\n  @x.setter\n  def x(self, v): 1", "class A:\n  @property\n  def x(self): 1", "callers: p.A.x can't be set any more"),
            ("class A:\n  @staticmethod\n  def x(a): 1", "class A:\n  def x(self, a): 1", "callers: p.A.x needs an object now, not only the class"),
            ("class A(ValueError): 1", "class A(Exception): 1", "callers: p.A is no `ValueError` any more"),
            ("class A: 1", "class A:\n  @abstractmethod\n  def f(self): 1", "subclasses: p.A.f has to be defined by classes that inherit from it"),
            ("class A: 1", "@final\nclass A: 1", "subclasses: p.A nothing may inherit from it any more (`@final`)"),
            ("@dataclass\nclass A:\n  x: int", "@dataclass\nclass A:\n  x: int\n  y: int", "callers: p.A() new parameter `y` needs a value; added: p.A.y attribute"),
            ("@dataclass\nclass A:\n  x: int\n  y: int = 1", "@dataclass\nclass A:\n  x: int\n  y: int = field(default=1, kw_only=True)", "callers: p.A() parameter `y` can only be given by name now"),
        ] {
            assert_eq!(one(old, new), said, "{old} → {new}");
        }
    }

    #[test]
    fn where_a_name_can_be_imported_from() {
        let old = "## p/__init__.py\nfrom .a import F, G as H\n## p/a.py\nclass F: 1\ndef G(): 1\n## p/b.py\nx = 1\n";
        let moved = "## p/__init__.py\nfrom ._x import F, G as H\n## p/_x.py\nclass F: 1\ndef G(): 1\n## p/a.py\nfrom ._x import F\n## p/b.py\nx = 1\n";
        assert_eq!(diff(old, moved), ["breaks_callers: p.a.G can't be imported from there; `p.H` still can"]);
        let without = "## p/__init__.py\nfrom .a import *\n## p/a.py\n__all__ = ['F']\nclass F: 1\ndef G(): 1\n";
        assert_eq!(diff(old, without), ["breaks_callers: p.H can't be imported from there; `p.a.G` still can", "breaks_callers: p.b the module is gone"]);
        let lazy = "## p/__init__.py\ndef __getattr__(name): 1\n## p/a.py\nclass F: 1\ndef G(): 1\n## p/b.py\nx = 1\n";
        assert_eq!(diff(old, lazy), ["maybe: p.F the class is gone, unless `__getattr__` of the module still gives it", "maybe: p.H the function is gone, unless `__getattr__` of the module still gives it"]);
    }
}
