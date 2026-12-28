//! `run tainted`: where data that a visitor sends gets into SQL, HTML, a command or a file name.
//!
//! Every function is read once into what matters here (`lower`) and then run with values that only
//! know where they came from. What a function does with its parameters is kept as its summary, and
//! who calls it uses that; this goes on until no summary changes.

mod known;
mod lower;

use super::{Asked, Graph, PRINTED, Read, project_of};
use known::Harm;
use lower::{Around, Body, Call, Expr, Field, Place, Step, Test};
use phpantom_lsp::Backend;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// So often a function is looked at again because something it uses changed.
const ROUNDS: u8 = 12;
/// So many places of a way are kept.
const WAY: u8 = 14;
/// So many origins of one value are kept.
const ORIGINS: usize = 24;
/// And so many of those that were kept in a property, which are rarely looked at.
const KEPT: usize = 4;
const KEYS: usize = 60;
/// So many functions each thread looks at before the others know what came out.
const AT_ONCE: usize = 8;
const STACK: usize = 64 << 20;
/// So many more origins are named for one place.
const OTHERS: usize = 6;

// ─── Values ───

#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    /// Sent by a visitor. `whole` is `$_GET` itself, before one takes a key of it.
    Sent { file: usize, at: u32, what: Arc<str>, whole: bool },
    /// What the function gets, and the key of it that is used.
    Param(u16, Option<Arc<str>>),
    /// A variable that whoever includes the file has set.
    Free(Arc<str>, Option<Arc<str>>),
}

/// The places a value went through, the last one first.
#[derive(Debug)]
struct Stop {
    file: usize,
    at: u32,
    before: Way,
    length: u8,
}

type Way = Option<Arc<Stop>>;

fn then(way: &Way, file: usize, at: u32) -> Way {
    let length = way.as_ref().map_or(0, |w| w.length);
    if length >= WAY || way.as_ref().is_some_and(|w| w.file == file && w.at == at) {
        return way.clone();
    }
    Some(Arc::new(Stop { file, at, before: way.clone(), length: length + 1 }))
}

fn stops(way: &Way) -> Vec<(usize, u32)> {
    let mut out = Vec::new();
    let mut w = way;
    while let Some(s) = w {
        out.push((s.file, s.at));
        w = &s.before;
    }
    out.reverse();
    out
}

#[derive(Debug, Clone)]
struct Taint {
    origin: Origin,
    harm: Harm,
    /// It was kept in a property or a global variable on the way, perhaps of another object.
    kept: bool,
    way: Way,
}

#[derive(Debug, Clone, Default)]
struct Data {
    own: Vec<Taint>,
    /// What is known to be under a key.
    keys: BTreeMap<Arc<str>, Data>,
}

fn put(all: &mut Vec<Taint>, t: &Taint) -> bool {
    if t.harm == 0 {
        return false;
    }
    // Each has the way of what it can do, so those that can do different things stay apart.
    let same = |o: &Taint| o.kept == t.kept && o.origin == t.origin;
    if all.iter().any(|o| o.harm & t.harm == t.harm && same(o)) {
        return false;
    }
    all.retain(|o| o.harm & !t.harm != 0 || !same(o));
    if all.len() >= ORIGINS || t.kept && all.iter().filter(|o| o.kept).count() >= KEPT {
        return false;
    }
    all.push(t.clone());
    true
}

impl Data {
    fn is_clean(&self) -> bool {
        self.own.is_empty() && self.keys.values().all(Data::is_clean)
    }

    /// Everything in it.
    fn flat(&self) -> Vec<Taint> {
        let mut out = self.own.clone();
        for d in self.keys.values() {
            for t in &d.flat() {
                put(&mut out, t);
            }
        }
        out
    }

    fn of(own: Vec<Taint>) -> Data {
        Data { own, keys: BTreeMap::new() }
    }

    fn key(&self, k: Option<&Arc<str>>) -> Data {
        let Some(k) = k else { return Data::of(self.flat().iter().filter_map(|t| under(t, None)).collect()) };
        if let Some(d) = self.keys.get(k) {
            return d.clone();
        }
        Data::of(self.own.iter().filter_map(|t| under(t, Some(k))).collect())
    }

    /// Takes over what `other` has too. Tells whether that is more.
    fn join(&mut self, other: &Data) -> bool {
        self.join_to(other, 0)
    }

    fn join_to(&mut self, other: &Data, depth: u8) -> bool {
        let mut more = false;
        if depth > 3 || self.keys.len() + other.keys.len() > KEYS {
            for t in &other.flat() {
                more |= put(&mut self.own, t);
            }
            return more;
        }
        if !self.keys.is_empty() || !other.keys.is_empty() {
            for (k, d) in &other.keys {
                if let Some(mine) = self.keys.get_mut(k) {
                    more |= mine.join_to(d, depth + 1);
                } else {
                    let mut mine = self.key(Some(k));
                    more |= mine.join_to(d, depth + 1);
                    self.keys.insert(k.clone(), mine);
                }
            }
            for (k, mine) in &mut self.keys {
                if !other.keys.contains_key(k) && !other.own.is_empty() {
                    more |= mine.join_to(&other.key(Some(k)), depth + 1);
                }
            }
        }
        for t in &other.own {
            more |= put(&mut self.own, t);
        }
        more
    }

    fn clean(mut self, of: Harm) -> Data {
        self.own.retain_mut(|t| {
            t.harm &= !of;
            t.harm != 0
        });
        self.keys = self.keys.into_iter().map(|(k, d)| (k, d.clean(of))).collect();
        self
    }

    fn each(&mut self, f: &mut impl FnMut(&mut Taint)) {
        self.own.iter_mut().for_each(&mut *f);
        self.keys.values_mut().for_each(|d| d.each(f));
    }

    fn went(mut self, file: usize, at: u32) -> Data {
        self.each(&mut |t| t.way = then(&t.way, file, at));
        self
    }
}

/// What a taint of an array is for one of its elements.
fn under(t: &Taint, k: Option<&Arc<str>>) -> Option<Taint> {
    let mut t = t.clone();
    match &mut t.origin {
        Origin::Param(_, key @ None) | Origin::Free(_, key @ None) => *key = k.cloned(),
        Origin::Sent { what, whole, .. } if *whole => {
            if what.starts_with("$_FILES[") {
                // PHP itself gives the name of the temporary file and the size, and there is nothing else in it.
                if k.is_some_and(|k| !matches!(k.as_ref(), "name" | "type" | "full_path")) {
                    return None;
                }
                *whole = false;
            } else if what.starts_with("$_FILES") {
                // The next key tells what of the file it is.
            } else {
                *whole = false;
            }
            // Most of what is in it, the server says; with a computed key it is rather that.
            if what.as_ref() == "$_SERVER" && k.is_none_or(|k| !known::server_key_is_open(k)) {
                return None;
            }
            if what.as_ref() == "$_SERVER" {
                t.harm &= !k.map_or(0, |k| known::server_key_is_harmless(k));
            }
            let key = k.map_or_else(|| "…".to_owned(), |k| if k.parse::<u32>().is_ok() { k.to_string() } else { format!("'{k}'") });
            *what = format!("{what}[{key}]").into();
        }
        _ => {}
    }
    Some(t)
}

/// The place where harm is done.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Sink {
    file: usize,
    at: u32,
    harm: Harm,
    by: Arc<str>,
}

/// What a function does, for who calls it.
#[derive(Debug, Default, Clone)]
struct Summary {
    gives: Data,
    /// Which of its parameters get where.
    sinks: BTreeMap<Sink, Vec<Taint>>,
    /// What its parameters by reference have afterwards.
    outs: BTreeMap<u16, Data>,
    fields: HashMap<Field, Data>,
    /// What a file has set when it is over.
    leaves: BTreeMap<Arc<str>, Data>,
}

fn join_all<K: Clone + Ord>(to: &mut BTreeMap<K, Data>, from: &BTreeMap<K, Data>) -> bool {
    let mut more = false;
    for (k, d) in from {
        if !d.is_clean() {
            more |= to.entry(k.clone()).or_default().join(d);
        }
    }
    more
}

impl Summary {
    fn join(&mut self, other: &Summary) -> bool {
        let mut more = self.gives.join(&other.gives);
        for (s, taints) in &other.sinks {
            let mine = self.sinks.entry(s.clone()).or_default();
            for t in taints {
                more |= put(mine, t);
            }
        }
        more |= join_all(&mut self.outs, &other.outs);
        more |= join_all(&mut self.leaves, &other.leaves);
        for (f, d) in &other.fields {
            if !d.is_clean() {
                more |= self.fields.entry(f.clone()).or_default().join(d);
            }
        }
        more
    }
}

// ─── Running a function ───

#[derive(Debug, Clone, Default)]
struct State {
    vars: Vec<Option<Data>>,
    /// Properties that this function has set itself.
    fields: HashMap<Field, Data>,
    over: bool,
}

impl State {
    fn join(&mut self, other: &State) {
        if other.over {
            return;
        }
        if self.over {
            *self = other.clone();
            return;
        }
        for (mine, theirs) in self.vars.iter_mut().zip(&other.vars) {
            match (mine.as_mut(), theirs) {
                (Some(m), Some(t)) => {
                    m.join(t);
                }
                (None, Some(t)) => *mine = Some(t.clone()),
                _ => {}
            }
        }
        // Where only one side has set it, it can be what it was before.
        self.fields.retain(|f, d| other.fields.get(f).is_some_and(|o| {
            d.join(o);
            true
        }));
    }
}

struct Run<'a> {
    all: &'a All,
    file: usize,
    body: &'a Body,
    now: State,
    /// States that `break` left a loop with.
    left: Vec<State>,
    loops: u8,
    out: Summary,
    lambdas: u8,
}

/// The whole project.
struct All {
    /// By the number of the declaration.
    bodies: HashMap<usize, (usize, Body)>,
    sums: HashMap<usize, Summary>,
    fields: HashMap<Field, Data>,
    no_text: HashSet<Field>,
}

impl Run<'_> {
    fn var(&self, v: u32) -> Data {
        if let Some(d) = &self.now.vars[v as usize] {
            return d.clone();
        }
        let name = &self.body.names[v as usize];
        let what = name.as_ref();
        if matches!(what, "$_GET" | "$_POST" | "$_COOKIE" | "$_REQUEST" | "$_FILES" | "$_SERVER") {
            let origin = Origin::Sent { file: self.file, at: 0, what: name.clone(), whole: true };
            return Data::of(vec![Taint { origin, harm: known::ALL, kept: false, way: None }]);
        }
        if self.body.is_file && !what.starts_with("$ ") {
            let origin = Origin::Free(name.clone(), None);
            return Data::of(vec![Taint { origin, harm: known::ALL, kept: false, way: None }]);
        }
        Data::default()
    }

    fn read(&self, p: &Place) -> Data {
        match p {
            Place::Var(v) => self.var(*v),
            Place::Field(f) => {
                if self.all.no_text.contains(f) {
                    return Data::default();
                }
                self.now.fields.get(f).or_else(|| self.all.fields.get(f)).cloned().unwrap_or_default()
            }
            Place::Key(p, k) => self.read(p).key(k.as_ref()),
        }
    }

    /// Reads for the program, at a place that one can be told of.
    fn get(&self, p: &Place, at: u32) -> Data {
        let mut d = self.read(p);
        d.each(&mut |t| {
            if let Origin::Sent { at: from, file, .. } = &mut t.origin
                && *from == 0
                && t.way.is_none()
            {
                (*from, *file) = (at, self.file);
                t.way = then(&None, self.file, at);
            }
        });
        d
    }

    fn write(&mut self, p: &Place, d: Data) {
        match p {
            Place::Var(v) => self.now.vars[*v as usize] = Some(d),
            Place::Field(f) => {
                if !d.is_clean() {
                    self.out.fields.entry(f.clone()).or_default().join(&d);
                }
                self.now.fields.insert(f.clone(), d);
            }
            Place::Key(inner, k) => {
                let mut whole = self.read(inner);
                match k {
                    Some(k) if whole.keys.len() < KEYS => {
                        whole.keys.insert(k.clone(), d);
                    }
                    _ => {
                        for t in &d.flat() {
                            put(&mut whole.own, t);
                        }
                    }
                }
                if let Place::Field(f) = &**inner
                    && !d_is_clean(&whole)
                {
                    self.out.fields.entry(f.clone()).or_default().join(&whole);
                    self.now.fields.insert(f.clone(), whole);
                    return;
                }
                self.write(inner, whole);
            }
        }
    }

    fn harmless(&mut self, places: &[Place]) {
        for p in places {
            match p {
                // Not for others that have it from the property.
                Place::Field(f) => {
                    self.now.fields.insert(f.clone(), Data::default());
                }
                p => self.write(p, Data::default()),
            }
        }
    }

    fn sink(&mut self, sink: &Sink, d: &[Taint]) {
        let found: Vec<Taint> = d
            .iter()
            .filter(|t| t.harm & sink.harm != 0)
            .map(|t| Taint { origin: t.origin.clone(), harm: sink.harm, kept: t.kept, way: then(&t.way, sink.file, sink.at) })
            .collect();
        if !found.is_empty() {
            let mine = self.out.sinks.entry(sink.clone()).or_default();
            for t in &found {
                put(mine, t);
            }
        }
    }

    /// What a value of the called function's summary is here.
    fn here(&self, d: &Data, args: &dyn Fn(&Origin) -> Data, at: u32) -> Data {
        let mut out = Data::default();
        for t in &d.own {
            self.one_here(t, args, at).iter().for_each(|t| {
                put(&mut out.own, t);
            });
        }
        out.keys = d.keys.iter().map(|(k, d)| (k.clone(), self.here(d, args, at))).collect();
        out
    }

    fn one_here(&self, t: &Taint, args: &dyn Fn(&Origin) -> Data, at: u32) -> Vec<Taint> {
        let (Origin::Param(..) | Origin::Free(..)) = &t.origin else { return vec![t.clone()] };
        let given = args(&t.origin).flat();
        let inside = stops(&t.way);
        let join = |mut g: Taint| {
            g.harm &= t.harm;
            g.kept |= t.kept;
            g.way = then(&g.way, self.file, at);
            for (file, at) in &inside {
                g.way = then(&g.way, *file, *at);
            }
            g
        };
        given.into_iter().map(join).filter(|t| t.harm != 0).collect()
    }

    fn expr(&mut self, e: &Expr) -> Data {
        match e {
            Expr::Nothing => Data::default(),
            Expr::Source(what, at) => {
                let origin = Origin::Sent { file: self.file, at: *at, what: what.clone(), whole: false };
                Data::of(vec![Taint { origin, harm: known::ALL, kept: false, way: then(&None, self.file, *at) }])
            }
            Expr::Get(p, at) => self.get(p, *at),
            Expr::Key(e, k) => self.expr(e).key(k.as_ref()),
            Expr::List(all) => {
                let mut out = Data::default();
                for (k, e) in all {
                    let d = self.expr(e);
                    match k {
                        Some(k) if out.keys.len() < KEYS => {
                            out.keys.insert(k.clone(), d);
                        }
                        _ => {
                            for t in &d.flat() {
                                put(&mut out.own, t);
                            }
                        }
                    }
                }
                // Without anything in it, which keys there are doesn't matter.
                if out.is_clean() { Data::default() } else { out }
            }
            Expr::Join(all) => {
                let mut out = Data::default();
                let all: Vec<Data> = all.iter().map(|e| self.expr(e)).collect();
                all.iter().for_each(|d| {
                    out.join(d);
                });
                out
            }
            Expr::Merge(all) => {
                let mut out = Data::default();
                for e in all {
                    let d = self.expr(e);
                    for t in &d.own {
                        put(&mut out.own, t);
                    }
                    out.keys.extend(d.keys);
                }
                out
            }
            Expr::Clean(of, e) => {
                let d = self.expr(e);
                if *of == known::ALL { Data::default() } else { d.clean(*of) }
            }
            Expr::Set(p, e, at) => {
                let d = self.expr(e).went(self.file, *at);
                self.write(p, d.clone());
                d
            }
            Expr::Add(p, e, at) => {
                let d = self.expr(e).went(self.file, *at);
                let mut whole = self.get(p, *at);
                whole.join(&d);
                self.write(p, whole.clone());
                whole
            }
            Expr::If(test, then, other) => {
                self.expr(&test.value);
                let before = self.now.clone();
                self.harmless(&test.yes);
                let mut d = self.expr(then);
                let after = std::mem::replace(&mut self.now, before);
                self.harmless(&test.no);
                let o = self.expr(other);
                if after.over {
                    d = o;
                } else if !self.now.over {
                    d.join(&o);
                }
                self.now.join(&after);
                d
            }
            Expr::Seq(all) => {
                let mut last = Data::default();
                for e in all {
                    last = self.expr(e);
                }
                last
            }
            Expr::Sink(harm, by, at, e) => {
                let d = self.expr(e);
                if !self.now.over {
                    self.sink(&Sink { file: self.file, at: *at, harm: *harm, by: by.clone() }, &d.flat());
                }
                Data::default()
            }
            Expr::Call(c) => self.call(c),
            Expr::Lambda(body, taken, given) => self.lambda(body, taken, given.as_deref()),
            Expr::Include(files, at) => {
                self.include(files, *at);
                Data::default()
            }
            Expr::Extract(e, at) => {
                let d = self.expr(e).went(self.file, *at);
                if !d.is_clean() {
                    for v in 0..self.body.names.len() {
                        let name: Arc<str> = self.body.names[v].trim_start_matches('$').into();
                        let new = d.key(Some(&name));
                        if self.now.vars[v].is_none() && !name.starts_with('_') && !new.is_clean() {
                            self.now.vars[v] = Some(new);
                        }
                    }
                }
                Data::default()
            }
            Expr::Stop => {
                self.now.over = true;
                Data::default()
            }
        }
    }

    fn call(&mut self, c: &Call) -> Data {
        let receiver = c.receiver.as_ref().map(|r| self.expr(r)).unwrap_or_default();
        let mut args: Vec<Data> = Vec::new();
        let mut named: HashMap<&str, usize> = HashMap::new();
        let mut spread: Option<usize> = None;
        for (i, a) in c.args.iter().enumerate() {
            args.push(self.expr(&a.value));
            if let Some(n) = &a.name {
                named.insert(n, i);
            }
            if a.spread {
                spread = spread.or(Some(i));
            }
        }
        if self.now.over {
            return Data::default();
        }
        for (i, harm) in &c.harms {
            if let Some(d) = args.get(*i) {
                self.sink(&Sink { file: self.file, at: c.at, harm: *harm, by: c.name.clone() }, &d.flat());
            }
        }
        let mut out = Data::default();
        let mut known = false;
        for to in &c.to {
            let Some((_, body)) = self.all.bodies.get(to) else { continue };
            known = true;
            let Some(sum) = self.all.sums.get(to) else { continue };
            let given = |o: &Origin| -> Data {
                let Origin::Param(i, k) = o else { return Data::default() };
                let i = *i as usize;
                let name = body.params.get(i).and_then(|p| body.names.get(p.var as usize));
                let mut d = match name.and_then(|n| named.get(n.as_ref())) {
                    Some(n) => args[*n].clone(),
                    None if spread.is_some_and(|s| i >= s) => args[spread.unwrap_or(0)].key(None),
                    None if body.params.get(i).is_some_and(|p| p.variadic) => {
                        let rest = args.iter().skip(i).enumerate().map(|(n, d)| (Arc::from(n.to_string()), d.clone()));
                        Data { own: Vec::new(), keys: rest.collect() }
                    }
                    None if c.args.get(i).is_some_and(|a| a.name.is_none()) => args[i].clone(),
                    None => Data::default(),
                };
                if k.is_some() {
                    d = d.key(k.as_ref());
                }
                d
            };
            if !c.is_new && body.gives_text {
                out.join(&self.here(&sum.gives, &given, c.at));
            }
            let mut sinks: Vec<(Sink, Vec<Taint>)> = Vec::new();
            for (s, taints) in &sum.sinks {
                let found: Vec<Taint> = taints.iter().filter(|t| matches!(t.origin, Origin::Param(..))).flat_map(|t| self.one_here(t, &given, c.at)).collect();
                if !found.is_empty() {
                    sinks.push((s.clone(), found));
                }
            }
            let fields: Vec<(Field, Data)> = sum.fields.iter().map(|(f, d)| (f.clone(), self.here(d, &given, c.at))).filter(|(_, d)| !d.is_clean()).collect();
            let outs: Vec<(Place, Data)> = sum
                .outs
                .iter()
                .filter_map(|(i, d)| Some((c.args.get(*i as usize)?.place.clone()?, self.here(d, &given, c.at))))
                .collect();
            for (s, found) in sinks {
                self.sink(&s, &found);
            }
            for (f, d) in fields {
                if let Some(own) = self.now.fields.get_mut(&f) {
                    own.join(&d);
                }
                self.out.fields.entry(f).or_default().join(&d);
            }
            for (p, d) in outs {
                self.write(&p, d);
            }
        }
        if known || c.keeps == 0 {
            return out;
        }
        let mut own = receiver.flat();
        for t in args.iter().flat_map(Data::flat) {
            put(&mut own, &t);
        }
        Data::of(own).clean(!c.keeps)
    }

    fn include(&mut self, files: &[usize], at: u32) {
        for f in files {
            let (Some((_, body)), Some(sum)) = (self.all.bodies.get(f), self.all.sums.get(f)) else { continue };
            let names = &self.body.names;
            let given = |o: &Origin| -> Data {
                let Origin::Free(name, k) = o else { return Data::default() };
                let d = match names.iter().position(|n| n == name) {
                    Some(v) => self.var(v as u32),
                    None if self.body.is_file => Data::of(vec![Taint { origin: Origin::Free(name.clone(), None), harm: known::ALL, kept: false, way: None }]),
                    None => Data::default(),
                };
                if k.is_some() { d.key(k.as_ref()) } else { d }
            };
            let sinks: Vec<(Sink, Vec<Taint>)> = sum
                .sinks
                .iter()
                .map(|(s, t)| (s.clone(), t.iter().filter(|t| matches!(t.origin, Origin::Free(..))).flat_map(|t| self.one_here(t, &given, at)).collect::<Vec<_>>()))
                .filter(|(_, t)| !t.is_empty())
                .collect();
            let leaves: Vec<(Arc<str>, Data)> = sum.leaves.iter().map(|(n, d)| (n.clone(), self.here(d, &given, at))).collect();
            let _ = body;
            for (s, found) in sinks {
                self.sink(&s, &found);
            }
            for (name, d) in leaves {
                if let Some(v) = self.body.names.iter().position(|n| *n == name) {
                    let mut d = d;
                    if let Some(old) = &self.now.vars[v] {
                        d.join(old);
                    }
                    self.now.vars[v] = Some(d);
                } else if self.body.is_file {
                    self.out.leaves.entry(name).or_default().join(&d);
                }
            }
        }
    }

    fn lambda(&mut self, body: &Body, taken: &[(u32, u32)], given: Option<&Expr>) -> Data {
        let given = given.map(|g| self.expr(g));
        if self.lambdas > 6 {
            return Data::default();
        }
        let mut inner = Run {
            all: self.all,
            file: self.file,
            body,
            now: State { vars: vec![None; body.names.len()], fields: self.now.fields.clone(), over: false },
            left: Vec::new(),
            loops: self.loops,
            out: Summary::default(),
            lambdas: self.lambdas + 1,
        };
        for (outer, i) in taken {
            inner.now.vars[*i as usize] = Some(self.var(*outer));
        }
        let gives = given.is_some();
        if let (Some(d), Some(p)) = (given, body.params.first()) {
            inner.now.vars[p.var as usize] = Some(d);
        }
        inner.steps(&body.steps);
        let out = inner.out;
        for (s, t) in out.sinks {
            let mine = self.out.sinks.entry(s).or_default();
            for t in &t {
                put(mine, t);
            }
        }
        for (f, d) in out.fields {
            self.out.fields.entry(f).or_default().join(&d);
        }
        if gives { out.gives } else { Data::default() }
    }

    fn steps(&mut self, all: &[Step]) {
        for s in all {
            if self.now.over {
                return;
            }
            self.step(s);
        }
    }

    fn test(&mut self, t: &Test) {
        self.expr(&t.value);
    }

    /// Runs what can be run again and again, and leaves the state that is there after it.
    fn again(&mut self, body: &mut dyn FnMut(&mut Self)) {
        let outer = std::mem::take(&mut self.left);
        self.loops += 1;
        for _ in 0..if self.loops > 3 { 1 } else { 2 } {
            let before = self.now.clone();
            body(self);
            let after = std::mem::replace(&mut self.now, before);
            self.now.join(&after);
            for l in std::mem::take(&mut self.left) {
                self.now.join(&l);
            }
        }
        self.loops -= 1;
        self.left = outer;
    }

    fn step(&mut self, s: &Step) {
        match s {
            Step::Do(e) => {
                self.expr(e);
            }
            Step::Return(e) => {
                let d = self.expr(e);
                if !self.now.over {
                    self.out.gives.join(&d);
                    self.leave();
                }
                self.now.over = true;
            }
            Step::Leave => {
                self.left.push(self.now.clone());
                self.now.over = true;
            }
            Step::If(test, then, other) => {
                self.test(test);
                let before = self.now.clone();
                self.harmless(&test.yes);
                self.steps(then);
                let after = std::mem::replace(&mut self.now, before);
                self.harmless(&test.no);
                self.steps(other);
                self.now.join(&after);
            }
            Step::Loop(body) => self.again(&mut |r| r.steps(body)),
            Step::Each(over, key, value, body, at) => {
                let d = self.expr(over).went(self.file, *at);
                // Its keys are the visitor's too where nothing is known of them.
                let keys = Data::of(d.own.iter().filter_map(|t| under(t, None)).collect());
                let each = d.key(None);
                self.again(&mut |r| {
                    if let Some(k) = key {
                        r.write(k, keys.clone());
                    }
                    if let Some(v) = value {
                        r.write(v, each.clone());
                    }
                    r.steps(body);
                });
            }
            Step::Cases(on, place, cases, always) => {
                self.expr(on);
                let outer = std::mem::take(&mut self.left);
                let before = self.now.clone();
                let mut falls = State { over: true, ..State::default() };
                for (fixed, steps) in cases {
                    self.now = before.clone();
                    if let (true, Some(p)) = (*fixed, place) {
                        self.harmless(std::slice::from_ref(p));
                    }
                    self.now.join(&falls);
                    self.steps(steps);
                    falls = self.now.clone();
                }
                self.now = falls;
                if !always {
                    self.now.join(&before);
                }
                for l in std::mem::replace(&mut self.left, outer) {
                    self.now.join(&l);
                }
            }
            Step::Try(body, catches, last) => {
                let before = self.now.clone();
                self.steps(body);
                let after = self.now.clone();
                let mut start = before;
                start.join(&after);
                let mut end = after;
                for c in catches {
                    self.now = start.clone();
                    self.steps(c);
                    end.join(&self.now);
                }
                let over = end.over;
                if over {
                    end = start;
                }
                self.now = end;
                self.steps(last);
                self.now.over |= over;
            }
            Step::Unset(p) => self.write(p, Data::default()),
        }
    }

    /// Takes down what the parameters by reference, and the variables of a file, have in the end.
    fn leave(&mut self) {
        if self.now.over {
            return;
        }
        for (i, p) in self.body.params.iter().enumerate().filter(|(_, p)| p.by_ref) {
            if let Some(d) = &self.now.vars[p.var as usize] {
                self.out.outs.entry(i as u16).or_default().join(d);
            }
        }
        if self.body.is_file {
            for (name, d) in self.body.names.iter().zip(&self.now.vars) {
                if let Some(d) = d.as_ref().filter(|d| !d.is_clean() && !name.starts_with("$ ")) {
                    self.out.leaves.entry(name.clone()).or_default().join(d);
                }
            }
        }
    }
}

fn d_is_clean(d: &Data) -> bool {
    d.is_clean()
}

impl All {
    fn look_at(&self, n: usize) -> Summary {
        let (file, body) = &self.bodies[&n];
        let mut run = Run {
            all: self,
            file: *file,
            body,
            now: State { vars: vec![None; body.names.len()], fields: HashMap::new(), over: false },
            left: Vec::new(),
            loops: 0,
            out: Summary::default(),
            lambdas: 0,
        };
        for (i, p) in body.params.iter().enumerate() {
            let taints = if p.is_text { vec![Taint { origin: Origin::Param(i as u16, None), harm: known::ALL, kept: false, way: None }] } else { Vec::new() };
            let d = Data::of(taints);
            if let Some(f) = &p.field {
                run.write(&Place::Field(f.clone()), d.clone());
            }
            run.now.vars[p.var as usize] = Some(d);
        }
        run.steps(&body.steps);
        run.leave();
        run.out
    }

    /// Looks at all functions until nothing new comes out.
    fn solve(&mut self) {
        let mut callers: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut readers: HashMap<Field, Vec<usize>> = HashMap::new();
        for (n, (_, b)) in &self.bodies {
            b.calls.iter().for_each(|c| callers.entry(*c).or_default().push(*n));
            b.reads.iter().for_each(|f| readers.entry(f.clone()).or_default().push(*n));
        }
        // What is called comes first, so that most have to be looked at only a few times.
        let order = self.called_first();
        let rank: HashMap<usize, usize> = order.iter().enumerate().map(|(i, n)| (*n, i)).collect();
        let mut open: BTreeSet<usize> = (0..order.len()).collect();
        // Who reads a property waits until all that is put there now is known.
        let mut later: BTreeSet<usize> = BTreeSet::new();
        let mut rounds: HashMap<usize, u8> = HashMap::new();
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        while !open.is_empty() || !later.is_empty() {
            if open.is_empty() {
                open = std::mem::take(&mut later);
            }
            let mut now: Vec<usize> = Vec::new();
            while now.len() < threads * AT_ONCE
                && let Some(i) = open.pop_first()
            {
                let n = order[i];
                let round = rounds.entry(n).or_default();
                *round += 1;
                if *round <= ROUNDS {
                    now.push(n);
                }
            }
            let new: Vec<(usize, Summary)> = self.look_at_all(&now, threads);
            for (n, new) in new {
                let mut again: Vec<usize> = Vec::new();
                // What is known for sure in a property, whoever puts it there.
                for (f, d) in &new.fields {
                    self.keep(f, d, &mut again, &readers);
                }
                if self.bodies[&n].1.is_file {
                    for (name, d) in &new.leaves {
                        let f = Field::Global(name.to_string());
                        if readers.contains_key(&f) {
                            self.keep(&f, d, &mut again, &readers);
                        }
                    }
                }
                later.extend(again.iter().filter_map(|n| rank.get(n)));
                if self.sums.entry(n).or_default().join(&new) {
                    open.extend(callers.get(&n).into_iter().flatten().filter_map(|n| rank.get(n)));
                }
            }
        }
    }

    fn look_at_all(&self, all: &[usize], threads: usize) -> Vec<(usize, Summary)> {
        if all.len() < 4 || threads < 2 {
            return all.iter().map(|n| (*n, self.look_at(*n))).collect();
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let work = || {
            let mut done = Vec::new();
            while let Some(n) = all.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                done.push((*n, self.look_at(*n)));
            }
            done
        };
        let mut done: Vec<(usize, Summary)> = std::thread::scope(|s| {
            let others: Vec<_> = (1..threads).filter_map(|_| std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, work).ok()).collect();
            let mut done = work();
            done.extend(others.into_iter().filter_map(|t| t.join().ok()).flatten());
            done
        });
        // The same answer every time.
        done.sort_by_key(|d| d.0);
        done
    }

    /// The functions, each after those that it calls, as far as they don't call each other.
    fn called_first(&self) -> Vec<usize> {
        let mut start: Vec<usize> = self.bodies.keys().copied().collect();
        start.sort_unstable();
        let calls = |n: usize| -> Vec<usize> {
            let mut all: Vec<usize> = self.bodies.get(&n).into_iter().flat_map(|b| b.1.calls.iter().copied()).filter(|c| self.bodies.contains_key(c)).collect();
            all.sort_unstable();
            all
        };
        let mut seen: HashSet<usize> = HashSet::new();
        let mut out = Vec::new();
        for n in start {
            if !seen.insert(n) {
                continue;
            }
            let mut open = vec![(n, calls(n))];
            while let Some((n, rest)) = open.last_mut() {
                match rest.pop() {
                    Some(c) if seen.insert(c) => open.push((c, calls(c))),
                    Some(_) => {}
                    None => {
                        out.push(*n);
                        open.pop();
                    }
                }
            }
        }
        out
    }

    fn keep(&mut self, f: &Field, d: &Data, again: &mut Vec<usize>, readers: &HashMap<Field, Vec<usize>>) {
        if self.no_text.contains(f) {
            return;
        }
        let mut sent = d.clone();
        only_sent(&mut sent);
        if !sent.is_clean() && self.fields.entry(f.clone()).or_default().join(&sent) {
            again.extend(readers.get(f).into_iter().flatten());
        }
    }
}

fn only_sent(d: &mut Data) {
    d.own.retain_mut(|t| {
        t.kept = true;
        matches!(t.origin, Origin::Sent { .. })
    });
    d.keys.values_mut().for_each(only_sent);
}

// ─── The task ───

struct Found {
    sink: Sink,
    taint: Taint,
    /// All that gets there.
    from: BTreeSet<(usize, u32, Arc<str>)>,
}

pub async fn run(b: &Backend, args: Vec<String>, cwd: PathBuf) -> Result<Value, String> {
    let mut only: Harm = known::ALL;
    let mut kept = false;
    let mut rest = Vec::new();
    let mut all = args.into_iter();
    let words = || known::HARMS.iter().map(|h| h.1).collect::<Vec<_>>().join(", ");
    while let Some(a) = all.next() {
        if a == "--only" {
            only = 0;
            let given = all.next().unwrap_or_default();
            for w in given.split(',') {
                only |= known::HARMS.iter().find(|h| h.1 == w).map(|h| h.0).ok_or_else(|| format!("`--only` takes some of {}, such as `--only sql,html`", words()))?;
            }
        } else if a == "--kept" {
            kept = true;
        } else {
            rest.push(a);
        }
    }
    let mut asked = Asked::read(&rest, true)?;
    if !b.project_ready().await {
        return Err("the engine is stopping".into());
    }
    tokio::task::block_in_place(|| {
        asked.find_files(&cwd, false)?;
        let near = asked.paths.first().map_or(cwd.as_path(), PathBuf::as_path);
        let root = project_of(b, near);
        let (g, read, first) = Graph::with_files(b, &root);
        Ok(g.tainted(b, &read, &first, &asked, only, kept))
    })
}

impl Graph {
    fn tainted(&self, b: &Backend, read: &[Read], first: &[usize], asked: &Asked, only: Harm, kept: bool) -> Value {
        let mut functions: HashMap<String, Vec<usize>> = HashMap::new();
        for (n, x) in self.nodes.iter().enumerate() {
            if x.decl.what == super::What::Function {
                functions.entry(x.decl.name.to_ascii_lowercase()).or_default().push(n);
            }
        }
        let around = Around {
            g: self,
            b,
            functions,
            at: self.nodes.iter().enumerate().filter(|(_, x)| x.decl.what != super::What::File).map(|(n, x)| ((x.file, x.decl.at), n)).collect(),
            first,
            gives: Mutex::new(HashMap::new()),
        };
        let mut all = All { bodies: HashMap::new(), sums: HashMap::new(), fields: HashMap::new(), no_text: HashSet::new() };
        let next = std::sync::atomic::AtomicUsize::new(0);
        let done = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..std::thread::available_parallelism().map_or(1, usize::from) {
                let work = || {
                    loop {
                        let f = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(r) = read.get(f) else { break };
                        // What tests send to themselves is no visitor's.
                        if !self.of_tests[f] {
                            let l = lower::lower(&around, f, r);
                            done.lock().unwrap_or_else(|e| e.into_inner()).push((f, l));
                        }
                    }
                };
                // Code can be nested deeply.
                if std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, work).is_err() {
                    break;
                }
            }
        });
        for (f, l) in done.into_inner().unwrap_or_else(|e| e.into_inner()) {
            all.no_text.extend(l.no_text);
            all.bodies.extend(l.bodies.into_iter().map(|(n, b)| (n, (f, b))));
        }
        std::thread::scope(|s| {
            let solve = || all.solve();
            if let Ok(t) = std::thread::Builder::new().stack_size(256 << 20).spawn_scoped(s, solve) {
                let _ = t.join();
            }
        });
        // One for each place where harm is done, by the shortest way.
        let mut found: BTreeMap<(usize, u32, Harm), Found> = BTreeMap::new();
        for sum in all.sums.values() {
            for (sink, taints) in &sum.sinks {
                if sink.harm & only == 0 {
                    continue;
                }
                for t in taints {
                    let Origin::Sent { file, at, what, .. } = &t.origin else { continue };
                    let rank = |t: &Taint| {
                        let vague = matches!(&t.origin, Origin::Sent { what, .. } if what.contains('…'));
                        (t.kept, vague, t.way.as_ref().map_or(0, |w| w.length), stops(&t.way))
                    };
                    let f = found.entry((sink.file, sink.at, sink.harm)).or_insert_with(|| Found { sink: sink.clone(), taint: t.clone(), from: BTreeSet::new() });
                    f.from.insert((*file, *at, what.clone()));
                    if rank(t) < rank(&f.taint) {
                        f.taint = t.clone();
                    }
                }
            }
        }
        let mut found: Vec<Found> = found.into_values().collect();
        found.retain(|f| asked.has(&self.files[f.sink.file]) || stops(&f.taint.way).iter().any(|s| asked.has(&self.files[s.0])));
        found.sort_by_key(|f| (f.taint.kept, f.sink.file, f.sink.at));
        let hidden = found.iter().filter(|f| f.taint.kept).count();
        if !kept {
            found.truncate(found.len() - hidden);
        }
        self.tell_tainted(read, &found, if kept { 0 } else { hidden })
    }

    fn tell_tainted(&self, read: &[Read], found: &[Found], hidden: usize) -> Value {
        let line = |file: usize, at: u32| read[file].text.as_bytes()[..(at as usize).min(read[file].text.len())].iter().filter(|b| **b == b'\n').count() + 1;
        let shown = |file: usize| crate::process::slash(self.files[file].strip_prefix(&self.root).unwrap_or(&self.files[file]));
        let code = |file: usize, n: usize| {
            let l = read[file].text.lines().nth(n - 1).unwrap_or("").trim();
            if l.chars().count() > 110 { format!("{}…", l.chars().take(109).collect::<String>()) } else { l.to_owned() }
        };
        let mut text = String::new();
        let mut list = Vec::new();
        let sure = found.iter().filter(|f| !f.taint.kept).count();
        // With many, those that are the easiest to follow, which are also the likeliest.
        let mut shortest: Vec<usize> = (0..found.len()).collect();
        shortest.sort_by_key(|i| (found[*i].taint.kept, found[*i].taint.way.as_ref().map_or(0, |w| w.length)));
        shortest.truncate(PRINTED);
        let printed: HashSet<usize> = shortest.into_iter().collect();
        let first_kept = printed.iter().copied().filter(|i| *i >= sure).min();
        for (i, f) in found.iter().enumerate() {
            let what = match &f.taint.origin {
                Origin::Sent { what, .. } => what.to_string(),
                _ => String::new(),
            };
            let kind = known::HARMS.iter().find(|h| h.0 == f.sink.harm);
            let (word, title) = kind.map_or(("", ""), |k| (k.1, k.2));
            let mut way: Vec<(usize, usize)> = stops(&f.taint.way).into_iter().map(|(file, at)| (file, line(file, at))).collect();
            way.dedup();
            let at = line(f.sink.file, f.sink.at);
            if printed.contains(&i) {
                if Some(i) == first_kept {
                    text.push_str("\nKept in a property or a global variable on the way, so that it may be another object's:\n");
                }
                text.push_str(&format!("{}:{at}: {title}: {what} gets into {}\n", shown(f.sink.file), f.sink.by));
                if way.len() > 1 {
                    for (file, n) in &way {
                        text.push_str(&format!("    {}:{n}  {}\n", shown(*file), code(*file, *n)));
                    }
                }
                // Each of these is to be looked at too.
                let own = match &f.taint.origin {
                    Origin::Sent { file, at, .. } => (*file, *at),
                    _ => (0, 0),
                };
                let mut others: Vec<String> = f.from.iter().filter(|(file, at, _)| (*file, *at) != own).map(|(file, at, what)| format!("{what} ({}:{})", shown(*file), line(*file, *at))).collect();
                others.dedup();
                if !others.is_empty() {
                    let rest = if others.len() > OTHERS { format!(" and {} more", others.len() - OTHERS) } else { String::new() };
                    others.truncate(OTHERS);
                    text.push_str(&format!("    also {}{rest}\n", others.join(", ")));
                }
            }
            list.push(json!({
                "file": shown(f.sink.file), "line": at, "kind": word, "from": what, "into": f.sink.by.as_ref(), "sure": !f.taint.kept,
                "also_from": f.from.iter().map(|(file, at, what)| json!({ "from": what.as_ref(), "file": shown(*file), "line": line(*file, *at) })).collect::<Vec<_>>(),
                "way": way.iter().map(|(file, n)| json!({ "file": shown(*file), "line": n })).collect::<Vec<_>>(),
            }));
        }
        let more = if found.len() > PRINTED { format!("; the {PRINTED} with the shortest way are shown, `--json` has all") } else { String::new() };
        if found.is_empty() {
            text = "nothing found that a visitor sends and that gets into SQL, HTML, a command or a file name unchecked\n".into();
        } else {
            text.push_str(&format!("\n{} found{more}\n", found.len()));
        }
        if hidden > 0 {
            text.push_str(&format!("{hidden} more go through a property or a global variable, so that it may be another object's; `--kept` lists them\n"));
        }
        json!({ "ok": true, "text": text.trim_end(), "data": { "found": list, "kept_not_listed": hidden } })
    }
}
