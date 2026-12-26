//! `run dependencies`: which namespace uses which, where they go round in circles, and which packages they need.

use super::read::{Source, What};
use phpantom_lsp::Backend;
use phpantom_lsp::uses::Used;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Without `--depth`, names are cut to the longest that give at most so many groups.
const GROUPS: usize = 60;
/// So many of a list are printed; the data has all.
const LISTED: usize = 12;
const PLACES: usize = 40;

#[derive(Default)]
pub struct Asked {
    about: Option<String>,
    depth: Option<usize>,
    cycles: bool,
    tests: bool,
}

impl Asked {
    pub fn read(args: &[String]) -> Result<Asked, String> {
        let mut asked = Asked::default();
        let mut all = args.iter();
        while let Some(a) = all.next() {
            match a.as_str() {
                "--depth" => {
                    let n = all.next().and_then(|n| n.parse().ok()).filter(|n| *n > 0);
                    asked.depth = Some(n.ok_or("`--depth` needs a number, such as 2")?);
                }
                "--cycles" => asked.cycles = true,
                "--tests" => asked.tests = true,
                "--json" | "--yaml" => return Err(format!("`{a}` goes before the task: `semadex {a} run …`")),
                a if a.starts_with("--") => return Err(format!("no option `{a}`")),
                _ if asked.about.is_some() => return Err("give one namespace, file or folder".into()),
                a => asked.about = Some(a.to_owned()),
            }
        }
        Ok(asked)
    }

    pub fn about(&self) -> Option<&str> {
        self.about.as_deref()
    }
}

/// Something named somewhere.
struct Use {
    file: usize,
    line: usize,
    name: String,
    to: To,
}

enum To {
    /// A place of the project: its namespace or folder, and the file.
    Own(Vec<String>, usize),
    Package(String),
}

struct Read {
    path: PathBuf,
    /// Its namespace, or its folder where it has none.
    group: Vec<String>,
    decls: Vec<(What, String)>,
    named: Vec<(usize, Used)>,
    /// `'App\Mail\Mailer'`
    strings: Vec<String>,
}

/// `["App", "Http"]` of `App\Http\Kernel`; a folder ends with a slash.
fn group_of(name: Option<&str>, path: &Path, root: &Path) -> Vec<String> {
    if let Some((namespace, _)) = name.and_then(|n| n.rsplit_once('\\')) {
        return namespace.split('\\').map(str::to_owned).collect();
    }
    let folder = path.strip_prefix(root).unwrap_or(path).parent();
    let parts: Vec<String> = folder.into_iter().flat_map(Path::components).map(|c| format!("{}/", c.as_os_str().to_string_lossy())).collect();
    if parts.is_empty() { vec!["./".into()] } else { parts }
}

fn shown(group: &[String]) -> String {
    let folder = group.first().is_some_and(|g| g.ends_with('/'));
    group.join(if folder { "" } else { "\\" })
}

fn cut(group: &[String], depth: usize) -> String {
    shown(&group[..group.len().min(depth)])
}

/// What Composer installed, and what `composer.json` asks for.
struct Packages {
    /// With the longest folders first.
    folders: Vec<(PathBuf, String)>,
    with_code: HashSet<String>,
    /// `Symfony\Component\Finder\` and where its classes are, in order.
    prefixes: Vec<(String, PathBuf)>,
    /// `symfony/polyfill` for `symfony/polyfill-mbstring` and others that stand in for something.
    asked: BTreeMap<String, bool>,
    own_name: String,
}

impl Packages {
    fn of(root: &Path) -> Packages {
        let read = |p: PathBuf| -> Value {
            let text = std::fs::read_to_string(p).unwrap_or_default();
            serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default()
        };
        let composer = read(root.join("composer.json"));
        let vendor = root.join(composer["config"]["vendor-dir"].as_str().unwrap_or("vendor"));
        let installed = read(vendor.join("composer/installed.json"));
        let mut out = Packages { folders: Vec::new(), with_code: HashSet::new(), prefixes: Vec::new(), asked: BTreeMap::new(), own_name: composer["name"].as_str().unwrap_or("").to_owned() };
        for (key, dev) in [("require-dev", true), ("require", false)] {
            for name in composer[key].as_object().into_iter().flat_map(|o| o.keys()).filter(|k| k.contains('/')) {
                out.asked.insert(name.to_ascii_lowercase(), dev);
            }
        }
        let list = installed["packages"].as_array().or(installed.as_array());
        for p in list.into_iter().flatten() {
            let Some(name) = p["name"].as_str() else { continue };
            let path = p["install-path"].as_str().map_or_else(|| vendor.join(name), |i| vendor.join("composer").join(i));
            let full = path.canonicalize().unwrap_or(path);
            let loads = p["autoload"].as_object().is_some_and(|a| a.iter().any(|(k, v)| k != "exclude-from-classmap" && !v.as_object().is_some_and(|o| o.is_empty())));
            // Others only run a tool, stand in for a part of PHP, or are part of this repository.
            let plain = !matches!(p["type"].as_str(), Some("metapackage" | "composer-plugin" | "project" | "composer-installer"));
            let own = full.starts_with(root) && !full.starts_with(&vendor);
            if loads && plain && !own && !name.contains("polyfill") && p["bin"].as_array().is_none_or(Vec::is_empty) {
                out.with_code.insert(name.to_ascii_lowercase());
            }
            for (prefix, folders) in p["autoload"]["psr-4"].as_object().into_iter().flatten() {
                let folders = folders.as_array().map_or_else(|| vec![folders], |a| a.iter().collect());
                out.prefixes.extend(folders.into_iter().filter_map(Value::as_str).map(|f| (prefix.clone(), full.join(f))));
            }
            out.folders.push((full, name.to_ascii_lowercase()));
        }
        out.prefixes.sort();
        out.folders.sort_by_key(|(f, _)| std::cmp::Reverse(f.as_os_str().len()));
        out
    }

    /// Where Composer would load it from. The tests of a project can hold copies of a package.
    fn file_of_class(&self, b: &Backend, name: &str) -> Option<PathBuf> {
        let at = self.prefixes.partition_point(|(p, _)| p.as_str() <= name);
        let near = self.prefixes[..at].iter().rev().take_while(|(p, _)| p.split('\\').next() == name.split('\\').next());
        let mut loaded = near.filter_map(|(p, folder)| Some(folder.join(format!("{}.php", name.strip_prefix(p.as_str())?.replace('\\', "/")))));
        loaded.find(|f| f.is_file()).or_else(|| {
            let uri = b.file_of_class(name)?;
            match uri.strip_prefix("phar://") {
                Some(inside) => Some(inside.into()),
                None => uri.starts_with("file:").then(|| super::path_of(&uri)),
            }
        })
    }

    fn of_file(&self, file: &Path) -> Option<&str> {
        let full = file.canonicalize();
        let full = full.as_deref().unwrap_or(file);
        self.folders.iter().find(|(f, _)| full.starts_with(f)).map(|(_, n)| n.as_str())
    }
}

/// Those that lead to each other, by Tarjan.
fn tangles(next: &[BTreeSet<usize>]) -> Vec<Vec<usize>> {
    struct State<'a> {
        next: &'a [BTreeSet<usize>],
        number: Vec<Option<usize>>,
        low: Vec<usize>,
        open: Vec<usize>,
        on: Vec<bool>,
        count: usize,
        found: Vec<Vec<usize>>,
    }
    fn visit(s: &mut State<'_>, n: usize) {
        s.number[n] = Some(s.count);
        s.low[n] = s.count;
        s.count += 1;
        s.open.push(n);
        s.on[n] = true;
        for &m in &s.next[n] {
            match s.number[m] {
                None => {
                    visit(s, m);
                    s.low[n] = s.low[n].min(s.low[m]);
                }
                Some(k) if s.on[m] => s.low[n] = s.low[n].min(k),
                _ => {}
            }
        }
        if s.number[n] == Some(s.low[n]) {
            let from = s.open.iter().rposition(|o| *o == n).unwrap_or(0);
            let group = s.open.split_off(from);
            group.iter().for_each(|g| s.on[*g] = false);
            if group.len() > 1 {
                s.found.push(group);
            }
        }
    }
    let size = next.len();
    let mut s = State { next, number: vec![None; size], low: vec![0; size], open: Vec::new(), on: vec![false; size], count: 0, found: Vec::new() };
    for n in 0..size {
        if s.number[n].is_none() {
            visit(&mut s, n);
        }
    }
    s.found
}

/// The shortest way from one to another, both included.
fn way(next: &[BTreeSet<usize>], from: usize, to: usize) -> Option<Vec<usize>> {
    let mut before: HashMap<usize, usize> = HashMap::new();
    let mut open = VecDeque::from([from]);
    while let Some(n) = open.pop_front() {
        if n == to {
            let mut out = vec![n];
            while let Some(b) = out.last().filter(|n| **n != from).and_then(|n| before.get(n)) {
                out.push(*b);
            }
            out.reverse();
            return Some(out);
        }
        for &m in &next[n] {
            if m != from && !before.contains_key(&m) {
                before.insert(m, n);
                open.push_back(m);
            }
        }
    }
    None
}

struct Project {
    root: PathBuf,
    files: Vec<Read>,
    of_tests: Vec<bool>,
    uses: Vec<Use>,
    packages: Packages,
    named_in_strings: HashSet<String>,
}

impl Project {
    fn of(b: &Backend, root: &Path) -> Project {
        let read = Mutex::new(Vec::new());
        b.uses_of_whole_project(false, &|f| {
            let source = Source::of(f.text);
            let path = super::path_of(f.uri);
            let decls: Vec<(What, String)> = source.decls.iter().filter(|d| d.parent.is_none()).map(|d| (d.what, d.name.clone())).collect();
            let starts: Vec<usize> = std::iter::once(0).chain(f.text.match_indices('\n').map(|(i, _)| i + 1)).collect();
            let mut named: Vec<(usize, Used)> = f
                .uses
                .into_iter()
                .filter(|(at, u)| matches!(u, Used::Class(_) | Used::Function(_) | Used::Constant(_)) && !source.in_import(*at as usize) && !source.in_comment(*at as usize))
                .map(|(at, u)| (starts.partition_point(|s| *s <= at as usize), u))
                .collect();
            named.sort_by_key(|(line, _)| *line);
            let strings = source.strings.iter().filter(|(_, s)| s.contains('\\')).map(|(_, s)| s.replace("\\\\", "\\")).collect();
            let first = decls.iter().find(|(w, _)| *w != What::PestTest && *w != What::Constant).map(|(_, n)| n.as_str());
            let one = Read { group: group_of(first, &path, root), path, decls, named, strings };
            read.lock().unwrap_or_else(|e| e.into_inner()).push(one);
        });
        let mut files = read.into_inner().unwrap_or_else(|e| e.into_inner());
        files.sort_by(|a, b| a.path.cmp(&b.path));
        // Functions and settings without a namespace belong to the classes that they lie beside.
        let mut beside: HashMap<PathBuf, BTreeMap<Vec<String>, usize>> = HashMap::new();
        for f in files.iter().filter(|f| !f.group[0].ends_with('/')) {
            *beside.entry(f.path.parent().unwrap_or(root).to_owned()).or_default().entry(f.group.clone()).or_default() += 1;
        }
        let mut plain: HashMap<PathBuf, usize> = HashMap::new();
        for f in files.iter().filter(|f| f.group[0].ends_with('/')) {
            *plain.entry(f.path.parent().unwrap_or(root).to_owned()).or_default() += 1;
        }
        // Not where most have none.
        beside.retain(|folder, all| plain.get(folder).is_none_or(|n| *n <= all.values().sum::<usize>()));
        for f in files.iter_mut().filter(|f| f.group[0].ends_with('/')) {
            if let Some((group, _)) = f.path.parent().and_then(|p| beside.get(p)).and_then(|all| all.iter().max_by_key(|(_, n)| **n)) {
                f.group = group.clone();
            }
        }
        let of_tests = super::only_of_tests(root, files.iter().map(|f| f.path.as_path()));
        let packages = Packages::of(root);

        let mut classes: HashMap<String, (Vec<String>, usize)> = HashMap::new();
        let mut functions = HashMap::new();
        let mut constants = HashMap::new();
        for (i, f) in files.iter().enumerate() {
            for (what, name) in &f.decls {
                let at = (if name.contains('\\') { group_of(Some(name), &f.path, root) } else { f.group.clone() }, i);
                match what {
                    What::Function => functions.insert(name.to_ascii_lowercase(), at),
                    What::Constant => constants.insert(name.clone(), at),
                    w if w.is_class() => classes.insert(name.to_ascii_lowercase(), at),
                    _ => None,
                };
            }
        }
        // Many files name the same; each is looked up once.
        let mut known: HashMap<Used, Option<String>> = HashMap::new();
        let mut uses = Vec::new();
        for (i, f) in files.iter().enumerate() {
            for (line, used) in &f.named {
                let short = |n: &str| n.rsplit('\\').next().unwrap_or(n).to_owned();
                let (mut name, mut own) = match used {
                    Used::Class(n) => (n.clone(), classes.get(&n.to_ascii_lowercase())),
                    Used::Function(n) => (n.clone(), functions.get(&n.to_ascii_lowercase())),
                    Used::Constant(n) => (n.clone(), constants.get(n)),
                    _ => continue,
                };
                // PHP takes the global function or constant where the namespace has none.
                if own.is_none() {
                    match used {
                        // Packages declare some for older versions of PHP.
                        Used::Function(n) if b.brings_function(&short(n)) => continue,
                        Used::Function(n) => own = functions.get(&short(n).to_ascii_lowercase()),
                        Used::Constant(n) => own = constants.get(&short(n)),
                        _ => {}
                    }
                    if own.is_some() {
                        name = short(&name);
                    }
                }
                let to = match own {
                    // Tests declare functions of the same name as something of PHP.
                    Some((_, file)) if of_tests[*file] && !of_tests[i] => continue,
                    Some((group, file)) => To::Own(group.clone(), *file),
                    None => {
                        let package = known.entry(used.clone()).or_insert_with(|| {
                            let file = match used {
                                Used::Class(n) => packages.file_of_class(b, n),
                                Used::Function(n) => b.file_of_function(n).or_else(|| b.file_of_function(&short(n))),
                                _ => None,
                            };
                            packages.of_file(&file?).filter(|p| !p.contains("polyfill")).map(str::to_owned)
                        });
                        match package {
                            Some(p) => To::Package(p.clone()),
                            None => continue,
                        }
                    }
                };
                uses.push(Use { file: i, line: *line, name, to });
            }
        }
        let texts: BTreeSet<&str> = files.iter().flat_map(|f| f.strings.iter().map(String::as_str)).collect();
        let named_in_strings = texts
            .into_iter()
            .filter_map(|s| packages.file_of_class(b, s.split("::").next().unwrap_or(s)))
            .filter_map(|f| packages.of_file(&f).map(str::to_owned))
            .collect();
        Project { root: root.to_owned(), files, of_tests, uses, packages, named_in_strings }
    }

    fn place(&self, u: &Use) -> String {
        let f = &self.files[u.file].path;
        format!("{}:{}", f.strip_prefix(&self.root).unwrap_or(f).display(), u.line)
    }

    fn depth(&self, asked: &Asked) -> usize {
        asked.depth.unwrap_or_else(|| {
            let of = |depth: usize| self.asked_files(asked).map(|i| cut(&self.files[i].group, depth)).collect::<BTreeSet<_>>().len();
            let most = self.files.iter().map(|f| f.group.len()).max().unwrap_or(1);
            (2..=most).take_while(|d| of(*d) <= GROUPS).last().unwrap_or(1)
        })
    }

    fn asked_files(&self, asked: &Asked) -> impl Iterator<Item = usize> {
        let tests = asked.tests;
        (0..self.files.len()).filter(move |i| tests || !self.of_tests[*i])
    }

    fn overview(&self, asked: &Asked) -> Value {
        let depth = self.depth(asked);
        let mut names: Vec<String> = self.asked_files(asked).map(|i| cut(&self.files[i].group, depth)).collect::<BTreeSet<_>>().into_iter().collect();
        let mut number: HashMap<String, usize> = names.iter().enumerate().map(|(i, n)| (n.clone(), i)).collect();
        let mut files = vec![0; names.len()];
        self.asked_files(asked).for_each(|i| files[number[&cut(&self.files[i].group, depth)]] += 1);
        let mut links: BTreeMap<(usize, usize), Vec<&Use>> = BTreeMap::new();
        let mut packages: BTreeMap<(usize, &str), Vec<&Use>> = BTreeMap::new();
        for u in self.uses.iter().filter(|u| asked.tests || !self.of_tests[u.file]) {
            let from = number[&cut(&self.files[u.file].group, depth)];
            match &u.to {
                To::Own(group, _) => {
                    let to = cut(group, depth);
                    let to = *number.entry(to.clone()).or_insert_with(|| {
                        names.push(to);
                        files.push(0);
                        names.len() - 1
                    });
                    if from != to {
                        links.entry((from, to)).or_default().push(u);
                    }
                }
                To::Package(p) => packages.entry((from, p)).or_default().push(u),
            }
        }
        let mut next: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); names.len()];
        links.keys().for_each(|(a, b)| {
            next[*a].insert(*b);
        });

        let mut text = Vec::new();
        let mut groups = Vec::new();
        let mut order: Vec<usize> = (0..names.len()).collect();
        order.sort_by(|a, b| names[*a].cmp(&names[*b]));
        for &n in &order {
            let mut uses: Vec<(usize, &Vec<&Use>)> = links.range((n, 0)..=(n, usize::MAX)).map(|((_, to), u)| (*to, u)).collect();
            uses.sort_by_key(|(_, u)| std::cmp::Reverse(u.len()));
            let mut needs: Vec<(&str, usize)> = packages.range((n, "")..(n + 1, "")).map(|((_, p), u)| (*p, u.len())).collect();
            needs.sort_by_key(|(_, u)| std::cmp::Reverse(*u));
            let by: Vec<&String> = (0..names.len()).filter(|m| next[*m].contains(&n)).map(|m| &names[m]).collect();
            if !asked.cycles {
                text.push(format!("{}  {} file{}", names[n], files[n], if files[n] == 1 { "" } else { "s" }));
                let some = |list: Vec<String>| {
                    let more = list.len().saturating_sub(LISTED);
                    let shown = list[..list.len() - more].join(", ");
                    if more > 0 { format!("{shown} and {more} more") } else { shown }
                };
                if !uses.is_empty() {
                    text.push(format!("  uses {}", some(uses.iter().map(|(m, u)| format!("{} {}", names[*m], u.len())).collect())));
                }
                if !by.is_empty() {
                    text.push(format!("  used by {}", some(by.iter().map(|b| (*b).clone()).collect())));
                }
                if !needs.is_empty() {
                    text.push(format!("  packages {}", some(needs.iter().map(|(p, u)| format!("{p} {u}")).collect())));
                }
            }
            groups.push(json!({
                "name": names[n], "files": files[n],
                "uses": uses.iter().map(|(m, u)| json!({"name": names[*m], "count": u.len(), "first": self.place(u[0])})).collect::<Vec<_>>(),
                "packages": needs.iter().map(|(p, u)| json!({"name": p, "count": u})).collect::<Vec<_>>(),
            }));
        }

        let mut rings = Vec::new();
        for group in tangles(&next) {
            // The rarest uses first: they are the easiest to give up.
            let mut inside: Vec<(usize, usize)> = links.keys().filter(|(a, b)| group.contains(a) && group.contains(b)).copied().collect();
            inside.sort_by_key(|l| links[l].len());
            let mut met: HashSet<usize> = HashSet::new();
            let mut seen: HashSet<(usize, usize)> = HashSet::new();
            let mut found: Vec<Vec<usize>> = Vec::new();
            for (a, b) in inside {
                if met.contains(&a) && met.contains(&b) {
                    continue;
                }
                let Some(back) = way(&next, b, a) else { continue };
                let rarest = (0..back.len()).map(|i| (back[i], back[(i + 1) % back.len()])).min_by_key(|s| links[s].len());
                if rarest.is_some_and(|r| seen.insert(r)) {
                    met.extend(&back);
                    found.push(back);
                }
            }
            rings.push((group, found));
        }
        rings.sort_by_key(|(g, _)| std::cmp::Reverse(g.len()));
        let mut cycles = Vec::new();
        text.push(String::new());
        if rings.is_empty() {
            text.push("No cycles.".into());
        }
        for (group, found) in &rings {
            text.push(format!("{} of {} need each other. Cycles, each with its rarest use:", group.len(), names.len()));
            for (i, ring) in found.iter().enumerate() {
                let steps: Vec<(usize, usize)> = (0..ring.len()).map(|i| (ring[i], ring[(i + 1) % ring.len()])).collect();
                let Some(weak) = steps.iter().min_by_key(|s| links[s].len()) else { continue };
                let places: Vec<String> = links[weak].iter().map(|u| format!("{} {}", self.place(u), u.name)).collect();
                if i < LISTED {
                    // Started where it could be cut.
                    let at = steps.iter().position(|s| s == weak).unwrap_or(0);
                    let turned: Vec<&str> = (0..=ring.len()).map(|k| names[ring[(at + k) % ring.len()]].as_str()).collect();
                    text.push(format!("  {}", turned.join(" -> ")));
                    text.push(format!("    {} -> {} {}: {}{}", names[weak.0], names[weak.1], places.len(), places[..places.len().min(3)].join(", "), if places.len() > 3 { ", …" } else { "" }));
                }
                cycles.push(json!({"names": ring.iter().map(|r| &names[*r]).collect::<Vec<_>>(), "rarest": {"from": names[weak.0], "to": names[weak.1], "places": places}}));
            }
            if found.len() > LISTED {
                text.push(format!("  … and {} more; --json has all", found.len() - LISTED));
            }
        }
        let composer = if asked.cycles { json!(null) } else { self.required(&mut text) };
        if !asked.cycles {
            let whole = self.files.iter().all(|f| f.group.len() <= depth);
            let cut = if whole { "`--depth 2` cuts names to two parts".to_owned() } else { format!("Names are cut to {depth} part{}: `--depth N` for others", if depth == 1 { "" } else { "s" }) };
            text.push(format!("\n{cut}. Counted is what code names, not what a comment names or an object gives.{}", if asked.tests { "" } else { " Tests are left out: --tests." }));
            text.push(format!("`semadex run dependencies '{}'` lists every place.", names[order[order.len() / 2]]));
        }
        json!({"ok": true, "text": text.join("\n").trim(), "data": {"depth": depth, "groups": groups, "cycles": cycles, "composer": composer}})
    }

    /// What `composer.json` asks for without need, and what it should ask for.
    fn required(&self, text: &mut Vec<String>) -> Value {
        let p = &self.packages;
        if p.folders.is_empty() {
            return Value::Null;
        }
        let mut by_code: BTreeMap<&str, &Use> = BTreeMap::new();
        let mut by_tests: BTreeSet<&str> = BTreeSet::new();
        for u in &self.uses {
            if let To::Package(name) = &u.to {
                if self.of_tests[u.file] {
                    by_tests.insert(name);
                } else {
                    by_code.entry(name).or_insert(u);
                }
            }
        }
        let missing: Vec<(&str, &Use, bool)> =
            by_code.iter().filter(|(n, _)| **n != p.own_name && p.asked.get(**n) != Some(&false)).map(|(n, u)| (*n, *u, p.asked.contains_key(*n))).collect();
        let idle: Vec<(&String, bool)> = p
            .asked
            .iter()
            .filter(|(n, dev)| !**dev && p.with_code.contains(*n) && !by_code.contains_key(n.as_str()) && !self.named_in_strings.contains(*n))
            .map(|(n, _)| (n, by_tests.contains(n.as_str())))
            .collect();
        let in_dev = |wanted: bool| missing.iter().filter(|m| m.2 == wanted).map(|(n, u, _)| format!("{n}  {} {}", self.place(u), u.name)).collect::<Vec<_>>();
        let named_by_tests = |wanted: bool| idle.iter().filter(|i| i.1 == wanted).map(|(n, _)| (*n).clone()).collect::<Vec<_>>();
        let lists = [
            ("Code uses these packages, which composer.json doesn't require; they are there because others need them:", in_dev(false)),
            ("Code outside of tests uses these packages, which are only in require-dev:", in_dev(true)),
            ("Required, but only tests name them:", named_by_tests(true)),
            ("Required, but no PHP code names them; a framework or a setting still can:", named_by_tests(false)),
        ];
        for (title, list) in lists.into_iter().filter(|(_, l)| !l.is_empty()) {
            text.push(format!("\n{title}"));
            text.extend(list.into_iter().map(|l| format!("  {l}")));
        }
        json!({
            "not_required": missing.iter().map(|(n, u, dev)| json!({"name": n, "in_require_dev": dev, "first": self.place(u), "uses": u.name})).collect::<Vec<_>>(),
            "not_named": idle.iter().map(|(n, tests)| json!({"name": n, "tests_name_it": tests})).collect::<Vec<_>>(),
        })
    }

    /// One namespace, file or folder against all the rest.
    fn about(&self, asked: &Asked, about: &str, cwd: &Path) -> Result<Value, String> {
        let path = cwd.join(about).canonicalize().ok();
        let name: Vec<&str> = about.trim_matches('\\').split('\\').collect();
        let within = |group: &[String]| group.len() >= name.len() && group.iter().zip(&name).all(|(a, b)| a.eq_ignore_ascii_case(b));
        let inside: Vec<bool> = self.files.iter().map(|f| path.as_ref().map_or_else(|| within(&f.group), |p| f.path.starts_with(p))).collect();
        if !inside.contains(&true) {
            return Err(format!("no namespace, file or folder of the project is `{about}`"));
        }
        let depth = asked.depth.unwrap_or(usize::MAX);
        let mut uses: BTreeMap<String, Vec<&Use>> = BTreeMap::new();
        let mut by: BTreeMap<String, Vec<&Use>> = BTreeMap::new();
        let mut packages: BTreeMap<String, Vec<&Use>> = BTreeMap::new();
        for u in self.uses.iter().filter(|u| asked.tests || !self.of_tests[u.file] || inside[u.file]) {
            match &u.to {
                To::Own(group, file) if inside[u.file] && !inside[*file] => uses.entry(cut(group, depth)).or_default().push(u),
                To::Own(_, file) if !inside[u.file] && inside[*file] => by.entry(cut(&self.files[u.file].group, depth)).or_default().push(u),
                To::Package(p) if inside[u.file] => packages.entry(p.clone()).or_default().push(u),
                _ => {}
            }
        }
        let mut text = Vec::new();
        let mut data = json!({"files": inside.iter().filter(|i| **i).count()});
        for (title, key, list) in [("uses", "uses", &uses), ("is used by", "used_by", &by), ("needs packages", "packages", &packages)] {
            let mut list: Vec<(&String, &Vec<&Use>)> = list.iter().collect();
            list.sort_by_key(|(_, u)| std::cmp::Reverse(u.len()));
            data[key] = list.iter().map(|(n, u)| json!({"name": n, "count": u.len(), "places": u.iter().map(|u| json!({"at": self.place(u), "name": u.name})).collect::<Vec<_>>()})).collect();
            if list.is_empty() {
                text.push(format!("{about} {title}: nothing"));
                continue;
            }
            text.push(format!("{about} {title}:"));
            let mut left = PLACES;
            for (n, u) in list {
                text.push(format!("  {n} {}", u.len()));
                // By what is named: that is what would have to change.
                let mut names: BTreeMap<&str, Vec<&Use>> = BTreeMap::new();
                u.iter().for_each(|u| names.entry(&u.name).or_default().push(u));
                let all = names.len();
                for (name, at) in names.into_iter().take(left) {
                    let places: Vec<String> = at.iter().take(3).map(|u| self.place(u)).collect();
                    text.push(format!("    {name}  {}{}", places.join(", "), if at.len() > 3 { format!(" and {} more", at.len() - 3) } else { String::new() }));
                }
                if all > left {
                    text.push(format!("    … and {} more names; --json has all", all - left));
                }
                left = left.saturating_sub(all);
            }
        }
        Ok(json!({"ok": true, "text": text.join("\n"), "data": data}))
    }
}

pub fn run(b: &Backend, asked: &Asked, root: &Path, cwd: &Path) -> Result<Value, String> {
    let p = Project::of(b, root);
    if p.files.is_empty() {
        return Err("no PHP files here".into());
    }
    match asked.about() {
        Some(a) => p.about(asked, a, cwd),
        None => Ok(p.overview(asked)),
    }
}
