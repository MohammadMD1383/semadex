//! What uses what in a project, for questions about all of it: code that nothing uses, and tests that a
//! change can reach. What a file declares comes from its syntax, what a name in it means from PHPantom.

mod affected;
mod dependencies;
mod read;
pub mod tainted;
mod unused;

use crate::testing::Test;
use phpantom_lsp::Backend;
use phpantom_lsp::uses::{MemberUse, Used};
use read::{Decl, Kind, Seen, Source, What};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// So many lines are printed; the data has all.
const PRINTED: usize = 100;
/// A name that more members share says little where the object is unknown.
const SHARED: usize = 8;

/// Methods that PHP calls by itself.
const MAGIC: &[&str] = &[
    "__construct", "__destruct", "__call", "__callstatic", "__get", "__set", "__isset", "__unset", "__sleep", "__wakeup", "__serialize", "__unserialize",
    "__tostring", "__invoke", "__set_state", "__clone", "__debuginfo",
    // Of what `stream_wrapper_register` is given.
    "stream_open", "stream_read", "stream_write", "stream_close", "stream_eof", "stream_stat", "stream_seek", "stream_tell", "stream_flush", "stream_lock",
    "stream_metadata", "stream_set_option", "stream_truncate", "stream_cast", "url_stat", "dir_opendir", "dir_readdir", "dir_closedir", "dir_rewinddir",
];

/// What a file declares and what it names.
struct Read {
    uri: String,
    text: String,
    source: Source,
    uses: Vec<(u32, Used)>,
}

struct Node {
    file: usize,
    decl: Decl,
    line: u32,
    end_line: u32,
    first_line: u32,
}

/// From one declaration to those it uses.
#[derive(Default)]
struct Edges {
    /// It does.
    sure: BTreeSet<usize>,
    /// It can't be without it: the class has to have a method that an interface asks for.
    needed: BTreeSet<usize>,
    /// By name only, or a computed one.
    likely: BTreeSet<usize>,
    /// Many have the name, or only a comment has it.
    vague: BTreeSet<usize>,
}

struct Class {
    nodes: Vec<usize>,
    /// Lower case, as everything that is looked up.
    above: Vec<String>,
    members: HashMap<(String, Sort), Vec<usize>>,
    aliases: HashMap<String, String>,
    of_project: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Sort {
    Method,
    Property,
    Constant,
}

pub struct Graph {
    root: PathBuf,
    files: Vec<PathBuf>,
    /// Which files only tests need.
    of_tests: Vec<bool>,
    nodes: Vec<Node>,
    edges: Vec<Edges>,
    /// The classes of the project by their names in lower case.
    classes: HashMap<String, Class>,
    /// The classes below each, directly or not.
    below: HashMap<String, Vec<String>>,
    tests: Vec<bool>,
    /// Something like `json_encode` reads all public properties of an object.
    shows_properties: bool,
    /// Classes that inherit from one of a package.
    of_package: HashSet<usize>,
}

fn sort_of(what: What) -> Option<Sort> {
    match what {
        What::Method => Some(Sort::Method),
        What::Property => Some(Sort::Property),
        What::ClassConstant | What::Case => Some(Sort::Constant),
        _ => None,
    }
}

/// Only properties and constants tell upper from lower case.
fn key(name: &str, sort: Sort) -> (String, Sort) {
    (if sort == Sort::Method { name.to_ascii_lowercase() } else { name.to_owned() }, sort)
}

impl Graph {
    pub fn of(b: &Backend, root: &Path) -> Graph {
        Self::with_files(b, root).0
    }

    /// Also gives what it was made from, and the first declaration of each file.
    fn with_files(b: &Backend, root: &Path) -> (Graph, Vec<Read>, Vec<usize>) {
        let read = Mutex::new(Vec::new());
        b.uses_of_whole_project(true, &|f| {
            let one = Read { uri: f.uri.to_owned(), text: f.text.to_owned(), source: Source::of(f.text), uses: f.uses };
            read.lock().unwrap_or_else(|e| e.into_inner()).push(one);
        });
        let mut read = read.into_inner().unwrap_or_else(|e| e.into_inner());
        read.sort_by(|a, b| a.uri.cmp(&b.uri));
        let files: Vec<PathBuf> = read.iter().map(|r| path_of(&r.uri)).collect();
        let of_tests = only_of_tests(root, files.iter().map(PathBuf::as_path));
        let mut g = Graph {
            root: root.to_owned(),
            files,
            of_tests,
            nodes: Vec::new(),
            edges: Vec::new(),
            classes: HashMap::new(),
            below: HashMap::new(),
            tests: Vec::new(),
            shows_properties: false,
            of_package: HashSet::new(),
        };
        let first: Vec<usize> = read.iter_mut().enumerate().map(|(i, r)| g.declare(i, r)).collect();
        let shows = ["json_encode", "get_object_vars", "serialize", "var_export", "(array)"];
        g.shows_properties = read.iter().zip(&g.of_tests).any(|(r, t)| !t && shows.iter().any(|s| r.text.contains(s)));
        g.edges.resize_with(g.nodes.len(), Edges::default);
        g.know_ancestors(b);
        g.find_tests();
        g.inherit(b);
        g.follow(&read, &first);
        (g, read, first)
    }

    /// Takes over what a file declares, with a node for the file itself first.
    fn declare(&mut self, file: usize, r: &mut Read) -> usize {
        let first = self.nodes.len();
        let starts: Vec<usize> = std::iter::once(0).chain(r.text.match_indices('\n').map(|(i, _)| i + 1)).collect();
        let line = |at: usize| starts.partition_point(|s| *s <= at) as u32;
        let whole = Decl {
            what: What::File,
            name: crate::process::slash(self.files[file].strip_prefix(&self.root).unwrap_or(&self.files[file])),
            from: 0,
            to: r.text.len() + 1,
            at: 0,
            parent: None,
            seen: Seen::Public,
            is_final: false,
            is_abstract: false,
            marked: false,
            allowed: false,
            internal: false,
            test: false,
            extends: Vec::new(),
            implements: Vec::new(),
            traits: Vec::new(),
            aliases: Vec::new(),
        };
        for mut decl in std::iter::once(whole).chain(std::mem::take(&mut r.source.decls)) {
            decl.parent = decl.parent.map(|p| p + first + 1);
            let n = self.nodes.len();
            let lower = decl.name.to_ascii_lowercase();
            if decl.what.is_class() {
                let c = self.classes.entry(lower).or_insert_with(|| Class {
                    nodes: Vec::new(),
                    above: Vec::new(),
                    members: HashMap::new(),
                    aliases: HashMap::new(),
                    of_project: true,
                });
                c.nodes.push(n);
                // As PHP looks for a method: the class, its traits, its parent.
                c.above.extend(decl.traits.iter().chain(&decl.extends).chain(&decl.implements).map(|x| x.to_ascii_lowercase()));
                c.aliases.extend(decl.aliases.iter().cloned());
            } else if let (Some(p), Some(sort)) = (decl.parent, sort_of(decl.what)) {
                let owner = self.nodes[p].decl.name.to_ascii_lowercase();
                if let Some(c) = self.classes.get_mut(&owner) {
                    c.members.entry(key(&decl.name, sort)).or_default().push(n);
                }
            }
            let (first_line, end_line) = (line(decl.from), line(decl.to.saturating_sub(1)));
            self.nodes.push(Node { file, line: line(decl.at), first_line, end_line, decl });
        }
        first
    }

    /// Adds the classes of packages and of PHP that those of the project inherit from.
    fn know_ancestors(&mut self, b: &Backend) {
        let mut open: Vec<String> = self.classes.values().flat_map(|c| c.above.iter().cloned()).collect();
        while let Some(name) = open.pop() {
            if self.classes.contains_key(&name) {
                continue;
            }
            let Some(info) = b.class_named(&name) else { continue };
            let above: Vec<String> =
                info.used_traits.iter().chain(&info.parent_class).chain(&info.interfaces).map(|n| n.trim_start_matches('\\').to_ascii_lowercase()).collect();
            open.extend(above.iter().cloned());
            let members = info.methods.iter().map(|m| (key(&m.name, Sort::Method), Vec::new())).collect();
            self.classes.insert(name, Class { nodes: Vec::new(), above, members, aliases: HashMap::new(), of_project: false });
        }
        for name in self.classes.keys().cloned().collect::<Vec<_>>() {
            for a in self.ancestors(&name) {
                self.below.entry(a).or_default().push(name.clone());
            }
        }
    }

    /// All above a class, the nearest first; also those that nothing is known of.
    fn ancestors(&self, class: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut open: Vec<&str> = self.classes.get(class).into_iter().flat_map(|c| c.above.iter().rev()).map(String::as_str).collect();
        while let Some(a) = open.pop() {
            if a != class && !out.iter().any(|o| o == a) {
                out.push(a.to_owned());
                open.extend(self.classes.get(a).into_iter().flat_map(|c| c.above.iter().rev()).map(String::as_str));
            }
        }
        out
    }

    /// What `class` has under this name. `None` when nothing in the project or known above declares it.
    fn member(&self, class: &str, name: &(String, Sort)) -> Option<&[usize]> {
        let own = |c: &str| {
            let c = self.classes.get(c)?;
            c.members.get(name).map(Vec::as_slice).or_else(|| {
                let method = c.aliases.get(&name.0).filter(|_| name.1 == Sort::Method)?;
                c.above.iter().find_map(|t| self.classes.get(t)?.members.get(&(method.clone(), Sort::Method))).map(Vec::as_slice)
            })
        };
        // What has a body comes before what only asks for one.
        let mut asked = None;
        for c in std::iter::once(class.to_owned()).chain(self.ancestors(class)) {
            if let Some(found) = own(&c) {
                if !found.first().is_some_and(|n| self.only_asks(*n)) {
                    return Some(found);
                }
                asked = asked.or(Some(found));
            }
        }
        asked
    }

    /// Whether a member has no body, so that the classes below have to have one.
    fn only_asks(&self, n: usize) -> bool {
        let d = &self.nodes[n].decl;
        d.what == What::Method && (d.is_abstract || d.parent.is_some_and(|p| self.nodes[p].decl.what == What::Interface))
    }

    fn find_tests(&mut self) {
        let is_case = |c: &String| *c == "phpunit\\framework\\testcase" || !self.classes.contains_key(c) && c.ends_with("testcase");
        let cases: HashSet<usize> =
            self.classes.iter().filter(|(name, c)| c.of_project && self.ancestors(name).iter().any(is_case)).flat_map(|(_, c)| c.nodes.iter().copied()).collect();
        let used_by_case: HashSet<usize> = self
            .classes
            .iter()
            .filter(|(_, c)| c.nodes.iter().any(|n| cases.contains(n)))
            .flat_map(|(name, _)| self.ancestors(name))
            .filter_map(|a| self.classes.get(&a))
            .flat_map(|c| c.nodes.iter().copied())
            .filter(|n| self.nodes[*n].decl.what == What::Trait)
            .collect();
        let tests = (0..self.nodes.len()).map(|n| {
            let d = &self.nodes[n].decl;
            d.what == What::PestTest && self.of_tests[self.nodes[n].file]
                || d.what == What::Method
                    && d.seen == Seen::Public
                    && (d.test || d.name.len() > 4 && d.name[..4].eq_ignore_ascii_case("test"))
                    && d.parent.is_some_and(|p| cases.contains(&p) || used_by_case.contains(&p))
        });
        self.tests = tests.collect();
        for n in cases {
            let file = self.nodes[n].file;
            let below = self.files[file].strip_prefix(&self.root).unwrap_or(&self.files[file]);
            // A class to inherit tests from can be part of what a library offers.
            if !below.starts_with("src") {
                self.of_tests[file] = true;
            }
        }
    }

    /// Who calls a method may call what overrides it; and packages and PHP call what overrides theirs.
    fn inherit(&mut self, b: &Backend) {
        let mut more: Vec<(usize, usize)> = Vec::new();
        let mut needed: Vec<(usize, usize)> = Vec::new();
        for (name, c) in self.classes.iter().filter(|(_, c)| c.of_project) {
            let ancestors = self.ancestors(name);
            let mut asked: HashSet<&(String, Sort)> = HashSet::new();
            let mut all_known = true;
            for a in &ancestors {
                let Some(above) = self.classes.get(a) else {
                    all_known = false;
                    continue;
                };
                for (key, theirs) in &above.members {
                    if !above.of_project {
                        asked.insert(key);
                    } else if let Some(own) = self.member(name, key) {
                        if theirs.iter().any(|t| self.only_asks(*t)) {
                            needed.extend(own.iter().flat_map(|o| c.nodes.iter().map(|n| (*n, *o))));
                        }
                        more.extend(theirs.iter().flat_map(|t| own.iter().filter(move |o| *o != t).map(move |o| (*t, *o))));
                    }
                }
            }
            let magic: Vec<(String, Sort)> = MAGIC.iter().map(|m| ((*m).to_owned(), Sort::Method)).collect();
            for key in asked.into_iter().chain(&magic) {
                for own in self.member(name, key).into_iter().flatten() {
                    more.extend(c.nodes.iter().map(|n| (*n, *own)));
                }
            }
            if !all_known {
                // It may override anything of a class that isn't there.
                let own = c.members.iter().filter(|((_, sort), _)| *sort == Sort::Method).flat_map(|(_, n)| n);
                more.extend(own.filter(|n| self.nodes[**n].decl.seen != Seen::Private && !self.tests[**n]).flat_map(|o| c.nodes.iter().map(|n| (*n, *o))));
            }
            if !all_known || ancestors.iter().any(|a| self.classes.get(a).is_some_and(|c| !c.of_project) && !is_of_php(b, a)) {
                self.of_package.extend(&c.nodes);
            }
        }
        for (from, to) in more {
            self.edges[from].sure.insert(to);
        }
        for (from, to) in needed {
            self.edges[from].needed.insert(to);
        }
        for n in 0..self.nodes.len() {
            if let Some(p) = self.nodes[n].decl.parent {
                self.edges[n].sure.insert(p);
                if self.tests[n] {
                    // It also runs in the classes that inherit it.
                    let below: Vec<usize> = self.below_of(&self.nodes[p].decl.name.to_ascii_lowercase()).collect();
                    self.edges[n].sure.extend(below);
                }
            }
        }
    }

    fn below_of(&self, class: &str) -> impl Iterator<Item = usize> {
        self.below.get(class).into_iter().flatten().filter_map(|c| self.classes.get(c)).flat_map(|c| c.nodes.iter().copied())
    }

    /// Follows every name in the files to what it means.
    fn follow(&mut self, read: &[Read], first: &[usize]) {
        let mut functions: HashMap<String, Vec<usize>> = HashMap::new();
        let mut constants: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_name: HashMap<(String, Sort), Vec<usize>> = HashMap::new();
        for (n, x) in self.nodes.iter().enumerate() {
            match x.decl.what {
                What::Function => functions.entry(x.decl.name.to_ascii_lowercase()).or_default().push(n),
                What::Constant => constants.entry(x.decl.name.clone()).or_default().push(n),
                what => {
                    if let Some(sort) = sort_of(what) {
                        by_name.entry(key(&x.decl.name, sort)).or_default().push(n);
                    }
                }
            }
        }
        // `'wp_ajax_' . $action`: functions and classes by how their names start or end.
        let mut from_start: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut from_end: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (n, x) in self.nodes.iter().enumerate() {
            if x.decl.what == What::Function || x.decl.what.is_class() {
                let name = x.decl.name.rsplit('\\').next().unwrap_or("").to_ascii_lowercase();
                from_end.entry(name.chars().rev().collect()).or_default().push(n);
                from_start.entry(name).or_default().push(n);
            }
        }
        let beginning = |all: &BTreeMap<String, Vec<usize>>, with: String| -> Vec<usize> {
            all.range(with.clone()..).take_while(|(name, _)| name.starts_with(&with)).flat_map(|(_, n)| n.iter().copied()).collect()
        };
        for (f, r) in read.iter().enumerate() {
            let own = first[f]..first.get(f + 1).copied().unwrap_or(self.nodes.len());
            // The innermost declaration around a place: the last one that starts before it and isn't over.
            let around = |g: &Graph, at: usize| {
                own.clone().filter(|n| g.nodes[*n].decl.from <= at && at < g.nodes[*n].decl.to).min_by_key(|n| g.nodes[*n].decl.to - g.nodes[*n].decl.from).unwrap_or(own.start)
            };
            let class_of = |g: &Graph, n: usize| {
                let c = if g.nodes[n].decl.what.is_class() { Some(n) } else { g.nodes[n].decl.parent };
                c.map(|c| g.nodes[c].decl.name.to_ascii_lowercase())
            };
            for (at, used) in &r.uses {
                let at = *at as usize;
                if r.source.in_import(at) {
                    continue;
                }
                let from = around(self, at);
                let mut found: Vec<usize> = Vec::new();
                let mut likely: Vec<usize> = Vec::new();
                let mut vague: Vec<usize> = Vec::new();
                match used {
                    Used::Class(name) => found.extend(self.classes.get(&name.to_ascii_lowercase()).into_iter().flat_map(|c| &c.nodes)),
                    Used::OwnClass | Used::ParentClass => {}
                    Used::Function(name) => {
                        let name = name.to_ascii_lowercase();
                        let global = name.rsplit('\\').next().unwrap_or("");
                        found.extend(functions.get(&name).or_else(|| functions.get(global)).into_iter().flatten());
                    }
                    Used::Constant(name) => {
                        let global = name.rsplit('\\').next().unwrap_or("");
                        found.extend(constants.get(name).or_else(|| constants.get(global)).into_iter().flatten());
                    }
                    Used::Member { owners, name, kind, .. } => {
                        let sorts: &[Sort] = match kind {
                            MemberUse::Method => &[Sort::Method],
                            MemberUse::Property => &[Sort::Property],
                            MemberUse::Constant => &[Sort::Constant],
                            MemberUse::Any => &[Sort::Method, Sort::Property, Sort::Constant],
                        };
                        for sort in sorts {
                            let key = key(name, *sort);
                            let mut known = false;
                            for o in owners {
                                let o = o.to_ascii_lowercase();
                                known |= self.used_member(&o, &key, &mut found);
                            }
                            if !known {
                                let all = by_name.get(&key).map(Vec::as_slice).unwrap_or_default();
                                if all.len() <= SHARED { &mut likely } else { &mut vague }.extend(all);
                            }
                        }
                    }
                }
                if r.source.in_comment(at) {
                    vague.append(&mut found);
                    vague.append(&mut likely);
                }
                let e = &mut self.edges[from];
                e.sure.extend(found);
                e.likely.extend(likely);
                e.vague.extend(vague);
            }
            for (at, s) in &r.source.strings {
                let from = around(self, *at);
                let class = class_of(self, from);
                for sort in [Sort::Method, Sort::Property, Sort::Constant] {
                    let key = key(s, sort);
                    // `usort($all, [$this, 'compare'])`, `#[DataProvider('cases')]`
                    let own = class.as_ref().filter(|_| sort == Sort::Method).and_then(|c| self.member(c, &key)).map(<[usize]>::to_vec);
                    let all = by_name.get(&key).cloned().unwrap_or_default();
                    let e = &mut self.edges[from];
                    if let Some(own) = own {
                        e.sure.extend(own);
                    }
                    if all.len() <= SHARED { &mut e.likely } else { &mut e.vague }.extend(all);
                }
                let e = &mut self.edges[from];
                e.likely.extend(functions.get(&s.to_ascii_lowercase()).into_iter().flatten());
                e.likely.extend(constants.get(s).into_iter().flatten());
            }
            for (at, s) in r.source.starts.iter().filter(|(_, s)| s.len() > 2) {
                let from = around(self, *at);
                self.edges[from].vague.extend(beginning(&from_start, s.to_ascii_lowercase()));
            }
            for (at, s) in r.source.ends.iter().filter(|(_, s)| s.len() > 3) {
                let from = around(self, *at);
                self.edges[from].vague.extend(beginning(&from_end, s.to_ascii_lowercase().chars().rev().collect()));
            }
            for c in &r.source.computed {
                let from = around(self, c.at);
                let class = class_of(self, from).filter(|_| c.of_this);
                let sort = match c.of {
                    Kind::Method => Sort::Method,
                    Kind::Property => Sort::Property,
                    Kind::Constant => Sort::Constant,
                };
                // Where the object is unknown, some fixed part of the name has to be there.
                let near = |list: &[(usize, String)]| -> Vec<String> {
                    let of_class = |at: usize| class_of(self, around(self, at)) == class_of(self, from);
                    list.iter().filter(|(at, s)| !s.is_empty() && of_class(*at)).map(|(_, s)| s.to_ascii_lowercase()).collect()
                };
                let (starts, ends) = (near(&r.source.starts), near(&r.source.ends));
                let fits = |name: &str| starts.iter().any(|s| name.to_ascii_lowercase().starts_with(s)) || ends.iter().any(|s| name.to_ascii_lowercase().ends_with(s));
                let mut found: Vec<usize> = Vec::new();
                if let Some(class) = &class {
                    let family = std::iter::once(class.clone()).chain(self.ancestors(class)).chain(self.below.get(class).into_iter().flatten().cloned());
                    let any = starts.is_empty() && ends.is_empty();
                    for (k, n) in family.filter_map(|c| self.classes.get(&c)).flat_map(|c| &c.members) {
                        if k.1 == sort && (any || fits(&k.0)) {
                            found.extend(n);
                        }
                    }
                    self.edges[from].likely.extend(found);
                } else {
                    let long = |list: &[String]| list.iter().filter(|s| s.len() > 1).cloned().collect::<Vec<_>>();
                    let (starts, ends) = (long(&starts), long(&ends));
                    for (k, n) in by_name.iter().filter(|(k, _)| k.1 == sort) {
                        let name = k.0.to_ascii_lowercase();
                        if starts.iter().any(|s| name.starts_with(s)) || ends.iter().any(|s| name.ends_with(s)) {
                            found.extend(n);
                        }
                    }
                    // The object is likely of a class that is named here.
                    let here: Vec<String> =
                        self.edges[from].sure.iter().filter(|n| self.nodes[**n].decl.what.is_class()).map(|n| self.nodes[*n].decl.name.to_ascii_lowercase()).collect();
                    let any = starts.is_empty() && ends.is_empty();
                    let mut near: Vec<usize> = Vec::new();
                    for c in &here {
                        for (k, n) in std::iter::once(c.clone()).chain(self.ancestors(c)).filter_map(|c| self.classes.get(&c)).flat_map(|c| &c.members) {
                            if k.1 == sort && (any && sort == Sort::Constant || !any && fits(&k.0)) {
                                near.extend(n);
                            }
                        }
                    }
                    self.edges[from].likely.extend(near);
                    self.edges[from].vague.extend(found);
                }
            }
            for (at, path) in &r.source.included {
                let from = around(self, *at);
                let to: Vec<usize> = first.iter().copied().filter(|n| self.files[self.nodes[*n].file].ends_with(path)).collect();
                self.edges[from].sure.extend(to);
            }
            // What a Pest file sets up, it does for its tests.
            for n in own.clone().filter(|n| self.nodes[*n].decl.what == What::PestTest) {
                let pest = first.iter().copied().filter(|n| self.files[self.nodes[*n].file].ends_with("tests/Pest.php"));
                self.edges[n].sure.extend(pest.chain([own.start]));
            }
        }
        for (n, e) in self.edges.iter_mut().enumerate() {
            for list in [&mut e.sure, &mut e.likely, &mut e.vague] {
                list.remove(&n);
            }
        }
    }

    /// The members that `$owner->name` can mean. `false` when that is not known.
    fn used_member(&self, owner: &str, key: &(String, Sort), found: &mut Vec<usize>) -> bool {
        // An enum gives all its cases.
        if key.1 == Sort::Method && matches!(key.0.as_str(), "cases" | "from" | "tryfrom") {
            let cases = self.classes.get(owner).into_iter().flat_map(|c| c.members.values().flatten()).filter(|n| self.nodes[**n].decl.what == What::Case);
            found.extend(cases);
        }
        if let Some(all) = self.member(owner, key) {
            found.extend(all);
            return true;
        }
        let before = found.len();
        // `$this->name()` in a trait or an abstract class can mean what the classes below have.
        for below in self.below.get(owner).into_iter().flatten() {
            found.extend(self.member(below, key).into_iter().flatten());
        }
        if found.len() > before {
            return true;
        }
        let magic: &[&str] = if key.1 == Sort::Method { &["__call", "__callstatic"] } else { &["__get", "__set", "__isset", "__unset"] };
        for m in magic {
            found.extend(self.member(owner, &((*m).to_owned(), Sort::Method)).into_iter().flatten());
        }
        // Whatever it is, it is not in the project when all above the class is known.
        found.len() > before || self.classes.get(owner).is_none_or(|_| self.ancestors(owner).iter().all(|a| self.classes.contains_key(a)))
    }

    /// All that some declarations lead to along `edges`.
    fn reach(edges: &[Vec<usize>], from: impl IntoIterator<Item = usize>) -> HashSet<usize> {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut open: Vec<usize> = from.into_iter().collect();
        while let Some(n) = open.pop() {
            if seen.insert(n) {
                open.extend(edges[n].iter().filter(|m| !seen.contains(m)));
            }
        }
        seen
    }

    fn shown(&self, n: usize) -> String {
        let f = &self.files[self.nodes[n].file];
        crate::process::slash(f.strip_prefix(&self.root).unwrap_or(f))
    }

    /// `App\Cart::add`
    fn as_tests(&self, nodes: impl Iterator<Item = usize>) -> Vec<Test> {
        let test = |n: usize| {
            let d = &self.nodes[n].decl;
            let class = d.parent.map(|p| self.nodes[p].decl.name.clone());
            let inherited = |c: &String| self.below.get(&c.to_ascii_lowercase()).is_some_and(|b| !b.is_empty());
            let in_trait = d.parent.is_some_and(|p| self.nodes[p].decl.what == What::Trait);
            Test {
                file: self.files[self.nodes[n].file].clone(),
                class: class.filter(|c| !in_trait && !inherited(c)),
                name: d.name.clone(),
                is_pest: d.what == What::PestTest,
            }
        };
        nodes.map(test).collect()
    }

    /// Whether a test has this name, or is of a class that has it.
    fn is_called(&self, n: usize, name: &str) -> bool {
        let d = &self.nodes[n].decl;
        let is = |full: &str, name: &str| {
            let name = name.trim_start_matches('\\').to_lowercase();
            let full = full.to_lowercase();
            full == name || full.ends_with(&format!("\\{name}"))
        };
        let class = d.parent.map(|p| self.nodes[p].decl.name.as_str());
        match name.rsplit_once("::") {
            Some((c, m)) => class.is_some_and(|x| is(x, c)) && d.name.eq_ignore_ascii_case(m),
            None => d.name.eq_ignore_ascii_case(name) || class.is_some_and(|x| is(x, name)),
        }
    }

    /// Whether a test is in the files, or on the lines, that are asked for.
    fn is_in(&self, n: usize, asked: &Asked) -> bool {
        let x = &self.nodes[n];
        asked.paths.iter().zip(&asked.lines).any(|(p, lines)| {
            self.files[x.file].starts_with(p)
                && lines.is_none_or(|(from, to)| {
                    // On the line of the class, all of it is meant.
                    let of_class = |n: &usize| self.nodes[*n].line >= from && self.nodes[*n].line <= to;
                    x.first_line <= to && from <= x.end_line || x.decl.parent.as_ref().is_some_and(of_class)
                })
        })
    }

    fn full_name(&self, n: usize) -> String {
        let d = &self.nodes[n].decl;
        let dollar = if d.what == What::Property { "$" } else { "" };
        d.parent.map_or_else(|| d.name.clone(), |p| format!("{}::{dollar}{}", self.nodes[p].decl.name, d.name))
    }
}

pub fn path_of(uri: &str) -> PathBuf {
    uri.parse::<tower_lsp_server::gen_lsp_types::Uri>().ok().and_then(|u| u.to_file_path().ok()).map(crate::process::strip_verbatim).unwrap_or_default()
}

/// Which files only tests need.
fn only_of_tests<'a>(root: &Path, files: impl Iterator<Item = &'a Path>) -> Vec<bool> {
    let dev = crate::coverage::own_code(root, "autoload-dev");
    let own = crate::coverage::own_code(root, "autoload");
    files
        .map(|f| {
            let below = f.strip_prefix(root).unwrap_or(f);
            let folder = || below.parent().is_some_and(|p| p.components().any(|c| ["test", "tests", "spec"].iter().any(|t| c.as_os_str().eq_ignore_ascii_case(t))));
            dev.iter().any(|d| f.starts_with(d)) && !own.iter().any(|d| f.starts_with(d) && !dev.iter().any(|e| e.starts_with(d) && f.starts_with(e)))
                || folder() && !own.iter().any(|d| d != root && f.starts_with(d))
        })
        .collect()
}

fn is_of_php(b: &Backend, class: &str) -> bool {
    b.brings_class(class)
}

pub async fn dependencies(b: &Backend, args: Vec<String>, cwd: PathBuf) -> Result<Value, String> {
    let asked = dependencies::Asked::read(&args)?;
    if !b.project_ready().await {
        return Err("the engine is stopping".into());
    }
    tokio::task::block_in_place(|| {
        let near = asked.about().and_then(|a| crate::process::try_canonical(&cwd.join(a)).ok()).unwrap_or_else(|| cwd.clone());
        dependencies::run(b, &asked, &project_of(b, &near), &cwd)
    })
}

/// The project that a file or folder is in.
fn project_of(b: &Backend, near: &Path) -> PathBuf {
    let root = near.ancestors().find(|d| d.join("composer.json").is_file()).map(Path::to_owned);
    let root = root.or_else(|| b.workspace_root().read().clone()).unwrap_or_else(|| near.to_owned());
    crate::process::canonical(&root)
}

pub async fn run(b: &Backend, unused: bool, args: Vec<String>, cwd: PathBuf) -> Result<Value, String> {
    if !b.project_ready().await {
        return Err("the engine is stopping".into());
    }
    tokio::task::block_in_place(|| {
        let mut asked = Asked::read(&args, unused)?;
        asked.find_files(&cwd, !unused)?;
        let near = asked.paths.first().map_or(cwd.as_path(), PathBuf::as_path);
        let root = project_of(b, near);
        let g = Graph::of(b, &root);
        if unused { g.unused(&asked) } else { g.affected(&asked) }
    })
}

/// The tests that can get to these files, or to what changed `since` a commit.
pub fn tests_for(b: &Backend, near: &Path, paths: &[PathBuf], since: Option<&str>) -> Result<Vec<Test>, String> {
    let g = Graph::of(b, &project_of(b, near));
    let asked = Asked { paths: paths.to_vec(), lines: vec![None; paths.len()], since: since.map(str::to_owned), public: false };
    let found = g.noticing(&asked)?;
    Ok(g.as_tests(found.tests()))
}

/// `run tests`: `[FILE[:LINE]|FOLDER|NAME..] [--affected] [--since COMMIT] [-- ARGS]`.
pub async fn run_tests(b: &Backend, args: Vec<String>, cwd: PathBuf) -> Result<Value, String> {
    if !b.project_ready().await {
        return Err("the engine is stopping".into());
    }
    tokio::task::block_in_place(|| {
        let (own, rest) = match args.iter().position(|a| a == "--") {
            Some(i) => (&args[..i], &args[i + 1..]),
            None => (&args[..], &[][..]),
        };
        let affected = own.iter().any(|a| a == "--affected" || a == "--since");
        let own: Vec<String> = own.iter().filter(|a| *a != "--affected").cloned().collect();
        let mut asked = Asked::read(&own, false)?;
        let mut names = Vec::new();
        if !affected {
            // What is no file is a name.
            asked.paths.retain(|p| {
                let is_file = cwd.join(p).exists() || with_line(p).is_some();
                if !is_file {
                    names.push(p.to_string_lossy().replace("()", ""));
                }
                is_file
            });
            asked.lines.resize(asked.paths.len(), None);
        }
        asked.find_files(&cwd, true)?;
        if !affected && names.is_empty() && asked.paths.is_empty() {
            return Err("name tests: a file, `FILE:LINE`, a folder, a class or a method, or take `--affected`; `semadex run test` runs all".into());
        }
        let near = asked.paths.first().cloned().unwrap_or_else(|| cwd.clone());
        let g = Graph::of(b, &project_of(b, &near));
        let chosen: Vec<usize> = if affected {
            g.noticing(&asked)?.tests().collect()
        } else {
            let all = (0..g.nodes.len()).filter(|n| g.tests[*n]);
            all.filter(|n| names.iter().any(|name| g.is_called(*n, name)) || g.is_in(*n, &asked)).collect()
        };
        if chosen.is_empty() && !affected {
            return Err("there is no such test".into());
        }
        crate::testing::run(&near, &g.as_tests(chosen.into_iter()), rest)
    })
}

/// `src/Cart.php:12`, also with a column, a name or a last line behind it.
fn with_line(given: &Path) -> Option<(String, (u32, u32))> {
    let given = given.to_str()?;
    let (at, _) = given.match_indices(".php:").next()?;
    let (file, rest) = (&given[..at + 4], &given[at + 5..]);
    let lines = rest.split(':').next()?;
    let (from, to) = lines.split_once('-').unwrap_or((lines, lines));
    Some((file.to_owned(), (from.parse().ok()?, to.parse().ok()?)))
}

#[derive(Default)]
struct Asked {
    paths: Vec<PathBuf>,
    /// The lines asked for in each of them, where it isn't the whole file.
    lines: Vec<Option<(u32, u32)>>,
    since: Option<String>,
    public: bool,
}

impl Asked {
    /// Makes the paths whole, and takes the lines from them.
    fn find_files(&mut self, cwd: &Path, with_lines: bool) -> Result<(), String> {
        for (p, lines) in self.paths.iter_mut().zip(&mut self.lines) {
            let mut full = cwd.join(&*p);
            if with_lines
                && !full.exists()
                && let Some((file, at)) = with_line(p)
            {
                (full, *lines) = (cwd.join(file), Some(at));
            }
            *p = crate::process::try_canonical(&full).map_err(|e| format!("{}: {e}", full.display()))?;
        }
        Ok(())
    }

    fn read(args: &[String], unused: bool) -> Result<Asked, String> {
        let mut asked = Asked::default();
        let mut all = args.iter();
        while let Some(a) = all.next() {
            match a.as_str() {
                "--public" if unused => asked.public = true,
                "--since" if !unused => asked.since = Some(all.next().ok_or("`--since` needs a commit, such as HEAD")?.clone()),
                "--json" | "--yaml" => return Err(format!("`{a}` goes before the task: `semadex {a} run …`")),
                a if a.starts_with("--") => return Err(format!("no option `{a}`")),
                a => asked.paths.push(a.into()),
            }
        }
        asked.lines.resize(asked.paths.len(), None);
        Ok(asked)
    }

    fn has(&self, f: &Path) -> bool {
        self.paths.is_empty() || self.paths.iter().any(|p| f.starts_with(p))
    }
}
