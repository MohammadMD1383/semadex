//! Questions about a whole project that no other command answers. Each is a task of the plugin.

use crate::graph::{Export, Graph, Wanted, units_of};
use crate::{Answer, Engine, failure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn run(e: &Engine, p: &Value) -> Answer {
    let args: Vec<&str> = p["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let cwd = Path::new(p["cwd"].as_str().unwrap_or("/"));
    match p["task"].as_str().unwrap_or("") {
        "unused" => unused(e, cwd, &args),
        "affected-tests" => affected(e, cwd, &args),
        "package-api" => crate::api::run(e, cwd, &args),
        "api-diff" => crate::api_diff::run(e, cwd, &args),
        "coverage" => crate::coverage::run(e, cwd, &args),
        "profile" => crate::profile::run(e, cwd, &args),
        "tests" => crate::testing::run(e, cwd, &args),
        "typescript" => crate::to_typescript::run(e, cwd, &args),
        "find" | "replace" => crate::refactor::shape::run(e, cwd, p["task"] == "replace", &args),
        "dependencies" => crate::dependencies::run(e, cwd, &args),
        "import-cycles" => cycles(e, cwd, &args),
        "verify" if ["deno.json", "deno.jsonc"].iter().any(|f| e.root().join(f).is_file()) => crate::deno::verify(e.root()),
        "verify" => crate::verify::run(e),
        t => Err(failure(format!("no task `{t}`"))),
    }
}

pub fn answer(text: String, data: Value) -> Answer {
    Ok(json!({"ok": true, "text": text.trim_end(), "data": data}))
}

pub fn count(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// The options with their values, and the rest.
pub type Options<'a> = (Vec<(&'a str, &'a str)>, Vec<&'a str>);

/// Splits `--name VALUE` options that can come more than once from the other arguments.
pub fn options<'a>(args: &[&'a str], known: &[&str]) -> Result<Options<'a>, Value> {
    let (mut named, mut rest) = (Vec::new(), Vec::new());
    let mut all = args.iter();
    while let Some(a) = all.next() {
        if known.contains(a) {
            named.push((*a, *all.next().ok_or_else(|| failure(format!("`{a}` needs a value")))?));
        } else if matches!(*a, "--json" | "--yaml") {
            return Err(failure(format!("`{a}` goes before the task: `semadex {a} run ..`")));
        } else if a.starts_with("--") {
            return Err(failure(format!("no option `{a}`; there is {}", known.join(", "))));
        } else {
            rest.push(*a);
        }
    }
    Ok((named, rest))
}

/// Follows all uses from some files. Gives the files that are reached; the exports go to `used`.
fn reach(g: &Graph, from: impl IntoIterator<Item = usize>, reached: &mut HashSet<usize>, used: &mut HashSet<(usize, Wanted)>) {
    let mut open: Vec<usize> = from.into_iter().filter(|i| reached.insert(*i)).collect();
    while let Some(i) = open.pop() {
        for l in &g.files[i].links {
            for w in &l.wanted {
                for f in g.find(l.target, w) {
                    open.extend(f.through.into_iter().chain([f.file, l.target]).filter(|i| reached.insert(*i)));
                    used.insert((f.file, f.wanted));
                }
            }
        }
        // What is passed on runs, but nobody may want it.
        open.extend(g.passed(i).filter(|i| reached.insert(*i)));
    }
}

/// Folders in place of many files, where nothing in them is anything else.
fn by_folder(g: &Graph, files: &[usize]) -> Vec<(String, usize)> {
    let mut all: HashMap<&Path, usize> = HashMap::new();
    let mut ours: HashMap<&Path, usize> = HashMap::new();
    let folders = |i: usize| g.files[i].path.ancestors().skip(1);
    (0..g.files.len()).filter(|&i| g.files[i].code).for_each(|i| folders(i).for_each(|d| *all.entry(d).or_default() += 1));
    files.iter().for_each(|&i| folders(i).for_each(|d| *ours.entry(d).or_default() += 1));
    let mut out = BTreeMap::new();
    for &i in files {
        let whole = folders(i).filter(|d| ours[d] > 5 && ours[d] == all[d]).last();
        match whole {
            Some(d) => out.insert(d.strip_prefix(g.root()).unwrap_or(d).to_string_lossy().into_owned(), ours[d]),
            None => out.insert(g.name(i), 1),
        };
    }
    out.into_iter().collect()
}

/// How much of a list an answer shows. The data has all.
const SHOWN: usize = 60;

fn more(n: usize) -> String {
    if n > SHOWN { format!("  and {} more; name a folder to see less\n", n - SHOWN) } else { String::new() }
}

fn unused(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let (named, below) = options(args, &["--entry"])?;
    let g = e.graph();
    let mut roots = g.roots();
    let mut globs = globset::GlobSetBuilder::new();
    for (_, glob) in named {
        globs.add(globset::Glob::new(glob).map_err(|e| failure(format!("--entry: {e}")))?);
    }
    let globs = globs.build().map_err(|e| failure(format!("--entry: {e}")))?;
    roots.extend((0..g.files.len()).filter(|&i| globs.is_match(g.name(i))));
    // A program or a library can only be told from tests when it says where it begins.
    let (mut reached, mut used) = (HashSet::new(), HashSet::new());
    // Users of a package see everything that the files it names export.
    for &r in &roots {
        for f in g.find(r, &Wanted::All) {
            used.insert((f.file, f.wanted));
        }
    }
    reach(&g, roots.iter().copied(), &mut reached, &mut used);
    let program = (reached.clone(), used.clone());
    reach(&g, (0..g.files.len()).filter(|&i| g.files[i].test), &mut reached, &mut used);
    let tests = (reached.clone(), used.clone());
    reach(&g, 0..g.files.len(), &mut reached, &mut used);

    let folders: Vec<PathBuf> = below.iter().map(|b| cwd.join(b)).collect();
    let shown = |i: usize| folders.is_empty() || folders.iter().any(|f| g.files[i].path.starts_with(f));
    let is_used = |used: &HashSet<(usize, Wanted)>, i: usize, e: &Export| {
        used.contains(&(i, Wanted::All)) || used.contains(&(i, Wanted::Name(e.name.clone())))
    };
    let (mut files, mut dead, mut only_tests, mut only_here, mut only_dead) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for i in (0..g.files.len()).filter(|&i| g.files[i].code && shown(i)) {
        if !tests.0.contains(&i) {
            // Pages of a documentation are read by people.
            if g.files[i].path.extension().is_none_or(|x| x != "mdx") {
                files.push(i);
            }
            continue;
        }
        if g.files[i].test {
            continue;
        }
        for x in g.files[i].exports.iter().filter(|x| !x.public && !is_used(&program.1, i, x)) {
            let list = if is_used(&tests.1, i, x) {
                // Helpers of tests are there for them, and what the file needs itself is not dead.
                if x.used_here || !program.0.contains(&i) {
                    continue;
                }
                &mut only_tests
            } else if is_used(&used, i, x) {
                &mut only_dead
            } else if x.used_here {
                &mut only_here
            } else {
                &mut dead
            };
            list.push((i, x));
        }
    }
    let passers = g.passers();
    let passed = |i: usize, x: &Export| -> Vec<String> {
        passers.get(&(i, Wanted::Name(x.name.clone()))).into_iter().flatten().map(|&p| g.name(p)).collect()
    };
    let mut text = String::new();
    let mut group = |title: &str, list: &[(usize, &Export)]| {
        if list.is_empty() {
            return;
        }
        text += &format!("{title} ({}):\n", list.len());
        for (i, x) in list.iter().take(SHOWN) {
            let call = x.made_by.as_ref().map(|f| format!(" = {f}(..)")).unwrap_or_default();
            text += &format!("  {}:{} {} {}{call}", g.name(*i), x.line, x.kind, x.name);
            let by = passed(*i, x);
            text += &if by.is_empty() { "\n".to_owned() } else { format!("  (passed on by {})\n", by.join(", ")) };
        }
        text += &more(list.len());
    };
    group("Exports that nothing uses", &dead);
    group("Exports that only unused files use", &only_dead);
    group("Exports that only tests use", &only_tests);
    if !files.is_empty() {
        text += &format!("Files that nothing imports, starts or names ({}):\n", files.len());
        let folders = by_folder(&g, &files);
        for (name, n) in folders.iter().take(SHOWN) {
            text += &if *n == 1 { format!("  {name}\n") } else { format!("  {name}/  ({n} files)\n") };
        }
        text += &more(folders.len());
    }
    let all = g.files.iter().filter(|f| f.code).count();
    if !only_here.is_empty() {
        text += &format!("{} used in their own file only, so `export` can go. JSON output lists them.\n", count(only_here.len(), "export"));
    }
    let packages: Vec<_> = crate::packages::unused(g.root()).into_iter().filter(|u| folders.is_empty() || folders.iter().any(|f| u.file.starts_with(f))).collect();
    let place = |u: &crate::packages::Unused| u.file.strip_prefix(g.root()).unwrap_or(&u.file).display().to_string();
    if !packages.is_empty() {
        text += &format!("Packages that a package.json lists and no file names ({}):\n", packages.len());
        for u in packages.iter().take(SHOWN) {
            let by = u.brought_by.as_ref().map(|b| format!("  ({b} brings it anyway)")).unwrap_or_default();
            text += &format!("  {}:{} {} in {}{by}\n", place(u), u.line, u.name, u.section);
        }
        text += &more(packages.len());
        if packages.iter().any(|u| u.guessed) {
            text += "  Not everything is installed. Packages that others need beside them can be in this list by mistake.\n";
        }
    }
    if text.is_empty() {
        text = format!("Everything in {} is used.\n", count(all, "file"));
    }
    if files.len() * 3 > all {
        text += "So many unused files mean that the program begins somewhere unknown. Name it with --entry GLOB, from the root of the project.\n";
    }
    text += "Not seen: names built at run time, and frameworks that find files or exports by their name.\n";
    let list = |l: &[(usize, &Export)]| -> Vec<Value> {
        let one = |(i, x): &(usize, &Export)| {
            let mut v = json!({"file": g.name(*i), "line": x.line, "kind": x.kind, "name": x.name});
            let by = passed(*i, x);
            if !by.is_empty() {
                v["passed_on_by"] = json!(by);
            }
            v
        };
        l.iter().map(one).collect()
    };
    let data = json!({
        "unused": list(&dead), "used_by_unused_files": list(&only_dead), "used_by_tests": list(&only_tests),
        "used_in_own_file": list(&only_here), "files": files.iter().map(|i| g.name(*i)).collect::<Vec<_>>(),
        "packages": packages.iter().map(|u| json!({"file": place(u), "line": u.line, "section": u.section, "name": u.name, "brought_by": u.brought_by, "guessed": u.guessed})).collect::<Vec<_>>(),
    });
    answer(text, data)
}

pub struct Git {
    top: PathBuf,
}

impl Git {
    fn run(dir: &Path, args: &[&str]) -> Result<String, Value> {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().map_err(|e| failure(format!("git: {e}")))?;
        if !out.status.success() {
            return Err(failure(format!("git: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn at(dir: &Path) -> Result<Git, Value> {
        let top = PathBuf::from(Self::run(dir, &["rev-parse", "--show-toplevel"])?.trim_end());
        Ok(Git { top: crate::platform::canonical(&top).unwrap_or(top) })
    }

    /// The files that differ from a commit, new ones included.
    fn changed(&self, dir: &Path, since: &str) -> Result<Vec<PathBuf>, Value> {
        let mut all = Self::run(dir, &["diff", "--name-only", "-z", "--no-renames", since, "--"])?;
        all += &Self::run(dir, &["ls-files", "--others", "--exclude-standard", "--full-name", "-z"])?;
        Ok(all.split('\0').filter(|l| !l.is_empty()).map(|l| self.top.join(l)).collect())
    }

    /// The lines of each file that a commit doesn't have; none for a file that git doesn't know at all.
    pub fn lines(&self, dir: &Path, since: &str) -> Result<BTreeMap<PathBuf, Option<BTreeSet<u32>>>, Value> {
        let mut all: BTreeMap<PathBuf, Option<BTreeSet<u32>>> = BTreeMap::new();
        let mut lines: Option<&mut BTreeSet<u32>> = None;
        let options = ["-c", "core.quotePath=false", "diff", "-U0", "--no-ext-diff", "--no-color", "--no-renames", "--dst-prefix=b/", since, "--", "."];
        let diff = Self::run(dir, &options)?;
        for l in diff.lines() {
            if let Some(f) = l.strip_prefix("+++ ") {
                lines = f.strip_prefix("b/").and_then(|f| all.entry(self.top.join(f)).or_insert_with(|| Some(BTreeSet::new())).as_mut());
            } else if let (Some(at), Some(lines)) = (l.strip_prefix("@@ -"), &mut lines) {
                // @@ -10,2 +10,3 @@
                let new = at.split(" +").nth(1).and_then(|r| r.split(' ').next()).unwrap_or("");
                let (from, n) = new.split_once(',').unwrap_or((new, "1"));
                let (from, n): (u32, u32) = (from.parse().unwrap_or(0), n.parse().unwrap_or(0));
                lines.extend(from..from + n);
            }
        }
        let new = Self::run(dir, &["ls-files", "--others", "--exclude-standard", "--full-name", "-z"])?;
        all.extend(new.split('\0').filter(|f| !f.is_empty()).map(|f| (self.top.join(f), None)));
        Ok(all)
    }

    /// A file as it was.
    fn before(&self, path: &Path, since: &str) -> Option<String> {
        let name = crate::platform::slash(path.strip_prefix(&self.top).ok()?);
        Self::run(&self.top, &["show", &format!("{since}:{name}")]).ok()
    }
}

/// A unit of a file. The first of each file is what runs when it is loaded.
type Node = (usize, usize);

fn every(g: &Graph, file: usize) -> Vec<Node> {
    (0..g.files[file].units.len()).map(|u| (file, u)).collect()
}

/// The units of a file that differ from what they were.
fn differ(g: &Graph, file: usize, old: &str) -> Vec<Node> {
    let new = &g.files[file].units;
    let old = units_of(&g.files[file].path, old);
    if new.len() == 1 || old.len() == 1 {
        // One that could not be told apart.
        let same = new.len() == old.len() && new[0].hash == old[0].hash;
        return if same { Vec::new() } else { every(g, file) };
    }
    let mut out: Vec<usize> = Vec::new();
    for (i, u) in new.iter().enumerate().skip(1) {
        let before = old[1..].iter().find(|o| o.name == u.name);
        if before.is_none_or(|o| o.hash != u.hash) {
            out.push(i);
        }
    }
    // Who asks for an export that is gone gets nothing.
    let gone = old[1..].iter().flat_map(|o| &o.exports).any(|e| !new.iter().any(|u| u.exports.contains(e)));
    if gone || new[0].hash != old[0].hash {
        out.push(0);
    }
    out.into_iter().map(|u| (file, u)).collect()
}

/// What a change of some units can reach, each with the one that it comes from. `types` counts what
/// is only used as a type.
fn reached_by(g: &Graph, changed: &[Node], types: bool) -> HashMap<Node, Option<Node>> {
    let mut users: HashMap<Node, Vec<Node>> = HashMap::new();
    let mut found: HashMap<(usize, &Wanted), Vec<Node>> = HashMap::new();
    for (i, f) in g.files.iter().enumerate() {
        for (t, only_types) in g.needed(i) {
            if types || !only_types {
                users.entry((t, 0)).or_default().push((i, 0));
            }
        }
        for (n, u) in f.units.iter().enumerate() {
            for &(other, only_types) in &u.here {
                if types || !only_types {
                    users.entry((i, other)).or_default().push((i, n));
                }
            }
            for (t, w, _) in u.links.iter().filter(|l| types || !l.2) {
                let nodes = found.entry((*t, w)).or_insert_with(|| used(g, *t, w));
                nodes.iter().for_each(|x| users.entry(*x).or_default().push((i, n)));
            }
        }
    }
    let mut from: HashMap<Node, Option<Node>> = changed.iter().map(|&c| (c, None)).collect();
    let mut open: VecDeque<Node> = changed.iter().copied().collect();
    while let Some(n) = open.pop_front() {
        for &u in users.get(&n).into_iter().flatten() {
            from.entry(u).or_insert_with(|| {
                open.push_back(u);
                Some(n)
            });
        }
    }
    from
}

/// The units that some export of a file stands for, and the files that are loaded for it.
fn used(g: &Graph, file: usize, wanted: &Wanted) -> Vec<Node> {
    let mut out = BTreeSet::from([(file, 0)]);
    for f in g.find(file, wanted) {
        out.extend(f.through.iter().map(|&t| (t, 0)));
        out.insert((f.file, 0));
        let units = g.files[f.file].units.iter().enumerate().skip(1);
        match &f.wanted {
            Wanted::Name(n) => out.extend(units.filter(|(_, u)| u.exports.contains(n)).map(|(u, _)| (f.file, u))),
            Wanted::All => out.extend(units.filter(|(_, u)| !u.exports.is_empty()).map(|(u, _)| (f.file, u))),
            Wanted::Nothing => {}
        }
    }
    out.into_iter().collect()
}

/// `src/a.ts:12` or `src/a.ts:12-20`, or a file alone.
pub fn place(cwd: &Path, arg: &str) -> Result<(PathBuf, Option<(usize, usize)>), Value> {
    let find = |f: &str| crate::platform::canonical(&cwd.join(f));
    if let Ok(p) = find(arg) {
        return Ok((p, None));
    }
    let lines = arg.rsplit_once(':').and_then(|(f, l)| {
        let (a, b) = l.split_once('-').unwrap_or((l, l));
        Some((find(f).ok()?, Some((a.parse().ok()?, b.parse().ok()?))))
    });
    lines.ok_or_else(|| failure(format!("{arg}: no such file")))
}

/// The files that git shows as changed, and the units in them that differ.
fn since_commit(e: &Engine, since: &str) -> Result<(Vec<PathBuf>, Graph, Vec<Node>), Value> {
    let git = Git::at(e.root())?;
    let paths = git.changed(e.root(), since)?;
    if paths.is_empty() {
        return Err(failure(format!("git shows no change since {since}; name files, or a commit with --since")));
    }
    let g = e.graph();
    let mut changed = Vec::new();
    // With very many files the question is not about one function any more.
    let exact = paths.len() <= 200;
    for (p, i) in paths.iter().filter_map(|p| Some((p, g.at(p)?))) {
        let old = if exact { git.before(p, since) } else { None };
        changed.extend(old.map_or_else(|| every(&g, i), |old| differ(&g, i, &old)));
    }
    Ok((paths, g, changed))
}

/// The test files that can reach some files.
pub fn reaching<'a>(g: &Graph, files: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    let all: Vec<Node> = files.filter_map(|f| g.at(f)).flat_map(|i| every(g, i)).collect();
    let found: BTreeSet<PathBuf> = reached_by(g, &all, false).keys().filter(|n| g.files[n.0].test).map(|n| g.files[n.0].path.clone()).collect();
    found.into_iter().collect()
}

/// The test files that can notice what changed since a commit.
pub fn affected_files(e: &Engine, since: &str) -> Result<BTreeSet<PathBuf>, Value> {
    let (_, g, changed) = since_commit(e, since)?;
    let from = reached_by(&g, &changed, false);
    Ok(from.keys().filter(|n| g.files[n.0].test).map(|n| g.files[n.0].path.clone()).collect())
}

fn affected(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let (named, files) = options(args, &["--since"])?;
    let since = named.last().map_or("HEAD", |(_, v)| *v);
    let mut changed: Vec<Node>;
    let paths: Vec<PathBuf>;
    let g;
    if files.is_empty() {
        (paths, g, changed) = since_commit(e, since)?;
    } else {
        changed = Vec::new();
        let places = files.iter().map(|f| place(cwd, f)).collect::<Result<Vec<_>, _>>()?;
        g = e.graph();
        for (p, lines) in &places {
            let Some(i) = g.at(p) else { continue };
            let there = |(a, b): (usize, usize)| {
                let units = g.files[i].units.iter().enumerate().skip(1).filter(|(_, u)| u.lines.0 <= b && a <= u.lines.1);
                let mut units: Vec<Node> = units.map(|(u, _)| (i, u)).collect();
                // In the comment above it.
                let text = std::fs::read_to_string(p).unwrap_or_default();
                let line = text.lines().nth(b.saturating_sub(1)).unwrap_or("").trim_start();
                if units.is_empty() && ["//", "/*", "*"].iter().any(|c| line.starts_with(c)) {
                    let next = g.files[i].units.iter().enumerate().skip(1).filter(|(_, u)| u.lines.0 > b).min_by_key(|(_, u)| u.lines.0);
                    units.extend(next.map(|(u, _)| (i, u)));
                }
                if units.is_empty() { vec![(i, 0)] } else { units }
            };
            changed.extend(lines.map_or_else(|| every(&g, i), there));
        }
        paths = places.into_iter().map(|(p, _)| p).collect();
    }
    let from = reached_by(&g, &changed, false);
    let with_types = reached_by(&g, &changed, true);
    let all = g.files.iter().filter(|f| f.test).count();
    // The nearest first: they are the likeliest to fail.
    let steps = |n: Node| std::iter::successors(Some(n), |n| from[n]).count();
    let mut nearest: BTreeMap<usize, (usize, Node)> = BTreeMap::new();
    for &n in from.keys().filter(|n| g.files[n.0].test) {
        let at = (steps(n), n);
        nearest.entry(n.0).and_modify(|o| *o = at.min(*o)).or_insert(at);
    }
    let mut tests: Vec<(usize, Node)> = nearest.into_values().collect();
    tests.sort_by_cached_key(|(s, n)| (*s, g.name(n.0)));
    let title = |n: Node| {
        let u = &g.files[n.0].units[n.1];
        if u.name.is_empty() { g.name(n.0) } else { format!("{} in {}", u.name, g.name(n.0)) }
    };
    let whole = |i: usize| changed.iter().filter(|c| c.0 == i).count() == g.files[i].units.len();
    let mut what: Vec<String> = Vec::new();
    for &c in &changed {
        let one = if whole(c.0) { g.name(c.0) } else if c.1 == 0 { format!("the code that {} runs when it is loaded", g.name(c.0)) } else { title(c) };
        if !what.contains(&one) {
            what.push(one);
        }
    }
    let subject = match what.as_slice() {
        [] => count(paths.len(), "changed file"),
        [one] => one.clone(),
        many => format!("{} changes", many.len()),
    };
    let mut text = format!("{} of {all} can notice {subject}{}\n", count(tests.len(), "test file"), if tests.is_empty() { "." } else { ":" });
    let mut data = Vec::new();
    for (n, &(_, t)) in tests.iter().enumerate() {
        // Of each file on the way, the unit that leads on.
        let mut nodes: Vec<Node> = Vec::new();
        for n in std::iter::successors(from[&t], |n| from[n]).filter(|n| n.0 != t.0) {
            match nodes.last_mut() {
                Some(last) if last.0 == n.0 => *last = n,
                _ => nodes.push(n),
            }
        }
        let way: Vec<String> = nodes.into_iter().map(|n| if whole(n.0) { g.name(n.0) } else { title(n) }).collect();
        // The ends tell enough of a long way.
        let through = match way.as_slice() {
            [] => "  (changed itself)".to_owned(),
            [_] => String::new(),
            [first, _] => format!("  through {first}"),
            [first, ..] => format!("  through {first} and {} more", way.len() - 2),
        };
        if n < SHOWN {
            text += &format!("  {}{through}\n", g.name(t.0));
        }
        data.push(json!({"file": g.name(t.0), "through": way}));
    }
    if tests.len() > SHOWN {
        text += &format!("  and {} more, which JSON output lists\n", tests.len() - SHOWN);
    }
    if what.len() > 1 {
        let shown: Vec<&str> = what.iter().take(12).map(String::as_str).collect();
        let more = if what.len() > 12 { format!(" and {} more", what.len() - 12) } else { String::new() };
        text += &format!("Changed: {}{more}\n", shown.join("; "));
    }
    let settings: Vec<String> = paths
        .iter()
        .filter(|p| g.at(p).is_none() && p.extension().is_some_and(|x| ["json", "yaml", "yml", "toml", "lock"].iter().any(|k| x == *k)))
        .map(|p| p.strip_prefix(e.root()).unwrap_or(p).display().to_string())
        .collect();
    let reached: HashSet<usize> = from.keys().map(|n| n.0).collect();
    let typed: BTreeSet<String> = with_types.keys().filter(|n| g.files[n.0].test && !reached.contains(&n.0)).map(|n| g.name(n.0)).collect();
    if !typed.is_empty() {
        text += &format!("{} it by types only, which matters to a type check and to tests of types.\n", count(typed.len(), "more test file") + if typed.len() == 1 { " reaches" } else { " reach" });
    }
    if !settings.is_empty() {
        text += &format!("Settings and dependencies can change every test: {}\n", settings.join(", "));
    }
    answer(text, json!({"tests": data, "of": all, "changed": what, "by_types": typed, "settings": settings}))
}

/// Groups of files that all reach each other when they are loaded, by Tarjan's algorithm.
pub fn tangles(next: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = next.len();
    let (mut index, mut low) = (vec![usize::MAX; n], vec![0; n]);
    let (mut on, mut stack, mut out, mut counter) = (vec![false; n], Vec::new(), Vec::new(), 0);
    for start in 0..n {
        if index[start] != usize::MAX {
            continue;
        }
        let mut calls = vec![(start, 0)];
        while let Some((v, i)) = calls.pop() {
            if i == 0 {
                (index[v], low[v]) = (counter, counter);
                counter += 1;
                stack.push(v);
                on[v] = true;
            } else {
                low[v] = low[v].min(low[next[v][i - 1]]);
            }
            let open = (i..next[v].len()).find(|&j| {
                let w = next[v][j];
                if index[w] != usize::MAX && on[w] {
                    low[v] = low[v].min(index[w]);
                }
                index[w] == usize::MAX
            });
            if let Some(j) = open {
                calls.push((v, j + 1));
                calls.push((next[v][j], 0));
            } else if low[v] == index[v] {
                let at = stack.iter().rposition(|&w| w == v).expect("a file is on the stack until its group is known");
                let group = stack.split_off(at);
                group.iter().for_each(|&w| on[w] = false);
                if group.len() > 1 || next[v].contains(&v) {
                    out.push(group);
                }
            }
        }
    }
    out
}

/// The shortest way from a file back to itself.
pub fn shortest(next: &[Vec<usize>], start: usize) -> Option<Vec<usize>> {
    let mut from: HashMap<usize, usize> = HashMap::new();
    let mut open = VecDeque::from([start]);
    while let Some(v) = open.pop_front() {
        for &w in &next[v] {
            if w == start {
                let mut way = vec![start];
                let mut at = v;
                while at != start {
                    way.push(at);
                    at = from[&at];
                }
                way.push(start);
                way.reverse();
                return Some(way);
            }
            from.entry(w).or_insert_with(|| {
                open.push_back(w);
                v
            });
        }
    }
    None
}

fn cycles(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let (_, below) = options(args, &[])?;
    let g = e.graph();
    let next: Vec<Vec<usize>> = (0..g.files.len()).map(|i| g.loads(i).map(|(t, _)| t).collect::<BTreeSet<_>>().into_iter().collect()).collect();
    let folders: Vec<PathBuf> = below.iter().map(|b| cwd.join(b)).collect();
    let mut found = Vec::new();
    for mut group in tangles(&next) {
        group.sort_by_key(|&i| g.name(i));
        // Every short cycle once, until each file of the group is in one.
        let mut covered = HashSet::new();
        let mut ways: Vec<Vec<usize>> = Vec::new();
        for &i in &group {
            if !covered.contains(&i) && let Some(way) = shortest(&next, i) {
                covered.extend(way.iter().copied());
                ways.push(way);
            }
        }
        ways.retain(|w| folders.is_empty() || w.iter().any(|&i| folders.iter().any(|f| g.files[i].path.starts_with(f))));
        ways.sort_by_key(Vec::len);
        if !ways.is_empty() {
            found.push((group, ways));
        }
    }
    found.sort_by_key(|(group, _)| group.len());
    if found.is_empty() {
        return answer("No file needs itself while it is loaded.".into(), json!({"cycles": []}));
    }
    let (mut text, mut data) = (String::new(), Vec::new());
    for (group, ways) in &found {
        text += &format!("{} that need each other while they are loaded:\n", count(group.len(), "file"));
        for way in ways {
            let line = |a: usize, b: usize| g.loads(a).find(|(t, _)| *t == b).map_or(1, |(_, l)| l);
            let steps: Vec<String> = way.windows(2).map(|w| format!("{}:{}", g.name(w[0]), line(w[0], w[1]))).collect();
            text += &format!("  {} -> {}\n", steps.join(" -> "), g.name(way[0]));
            data.push(json!({"group": group.len(), "files": way[1..].iter().map(|i| g.name(*i)).collect::<Vec<_>>()}));
        }
    }
    text += "Imports of types only are left out: they are gone at run time.\n";
    answer(text, json!({"cycles": data}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_their_shortest_ways() {
        let next = vec![vec![1], vec![2, 0], vec![0], vec![4], vec![], vec![5]];
        let mut groups = tangles(&next);
        groups.iter_mut().for_each(|g| g.sort());
        groups.sort();
        assert_eq!(groups, [vec![0, 1, 2], vec![5]]);
        assert_eq!(shortest(&next, 0).unwrap(), [0, 1, 0]);
        assert_eq!(shortest(&next, 2).unwrap(), [2, 0, 1, 2]);
        assert_eq!(shortest(&next, 3), None);
    }
}
