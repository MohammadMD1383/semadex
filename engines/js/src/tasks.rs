//! Questions about a whole project that no other command answers. Each is a task of the plugin.

use crate::graph::{Export, Graph, Wanted, When};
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
        "import-cycles" => cycles(e, cwd, &args),
        t => Err(failure(format!("no task `{t}`"))),
    }
}

pub fn answer(text: String, data: Value) -> Answer {
    Ok(json!({"ok": true, "text": text.trim_end(), "data": data}))
}

fn count(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// The options with their values, and the rest.
type Options<'a> = (Vec<(&'a str, &'a str)>, Vec<&'a str>);

/// Splits `--name VALUE` options that can come more than once from the other arguments.
fn options<'a>(args: &[&'a str], known: &[&str]) -> Result<Options<'a>, Value> {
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
    });
    answer(text, data)
}

/// Paths that git says are changed, seen from `dir`.
fn changed(dir: &Path, since: &str) -> Result<Vec<PathBuf>, Value> {
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().map_err(|e| failure(format!("git: {e}")))?;
        if !out.status.success() {
            return Err(failure(format!("git: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let top = PathBuf::from(git(&["rev-parse", "--show-toplevel"])?.trim_end());
    let mut all = git(&["diff", "--name-only", "-z", "--no-renames", since, "--"])?;
    all += &git(&["ls-files", "--others", "--exclude-standard", "--full-name", "-z"])?;
    Ok(all.split('\0').filter(|l| !l.is_empty()).map(|l| top.join(l)).collect())
}

/// The files that a change of some can reach, each with the one that it comes from. `types` counts
/// what only takes types from another.
fn reached_by(g: &Graph, changed: &BTreeSet<usize>, types: bool) -> HashMap<usize, Option<usize>> {
    // A file that only passes a name on counts when it changed itself.
    let mut users: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, f) in g.files.iter().enumerate() {
        let mut uses = BTreeSet::new();
        for l in f.links.iter().filter(|l| types || l.when != When::Never) {
            uses.extend(changed.contains(&l.target).then_some(l.target));
            for f in l.wanted.iter().flat_map(|w| g.find(l.target, w)) {
                uses.insert(f.file);
                uses.extend(f.through.into_iter().filter(|t| changed.contains(t)));
            }
        }
        uses.remove(&i);
        uses.into_iter().for_each(|u| users.entry(u).or_default().push(i));
    }
    let mut from: HashMap<usize, Option<usize>> = changed.iter().map(|&c| (c, None)).collect();
    let mut open: VecDeque<usize> = changed.iter().copied().collect();
    while let Some(i) = open.pop_front() {
        for &u in users.get(&i).into_iter().flatten() {
            from.entry(u).or_insert_with(|| {
                open.push_back(u);
                Some(i)
            });
        }
    }
    from
}

fn affected(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let (named, files) = options(args, &["--since"])?;
    let since = named.last().map_or("HEAD", |(_, v)| *v);
    let paths = if files.is_empty() {
        changed(e.root(), since)?
    } else {
        files.iter().map(|f| cwd.join(f).canonicalize().map_err(|e| failure(format!("{f}: {e}")))).collect::<Result<_, _>>()?
    };
    if paths.is_empty() {
        return Err(failure(format!("git shows no change since {since}; name files, or a commit with --since")));
    }
    let g = e.graph();
    let changed: BTreeSet<usize> = paths.iter().filter_map(|p| g.at(p)).collect();
    let from = reached_by(&g, &changed, false);
    let with_types = reached_by(&g, &changed, true);
    let all = g.files.iter().filter(|f| f.test).count();
    let mut tests: Vec<usize> = from.keys().copied().filter(|&i| g.files[i].test).collect();
    // The nearest first: they are the likeliest to fail.
    let steps = |i: usize| std::iter::successors(Some(i), |i| from[i]).count();
    tests.sort_by_cached_key(|&i| (steps(i), g.name(i)));
    let what = if let [one] = paths.as_slice() { g.at(one).map(|i| g.name(i)) } else { None };
    let what = what.unwrap_or_else(|| count(paths.len(), "changed file"));
    let mut text = format!("{} of {all} can notice {what}{}\n", count(tests.len(), "test file"), if tests.is_empty() { "." } else { ":" });
    let mut data = Vec::new();
    for (n, &t) in tests.iter().enumerate() {
        let mut way = Vec::new();
        let mut at = from[&t];
        while let Some(i) = at {
            way.push(g.name(i));
            at = from[&i];
        }
        // The ends tell enough of a long way.
        let through = match way.as_slice() {
            [] => "  (changed itself)".to_owned(),
            [_] => String::new(),
            [first, _] => format!("  through {first}"),
            [first, ..] => format!("  through {first} and {} more", way.len() - 2),
        };
        if n < SHOWN {
            text += &format!("  {}{through}\n", g.name(t));
        }
        data.push(json!({"file": g.name(t), "through": way}));
    }
    if tests.len() > SHOWN {
        text += &format!("  and {} more, which JSON output lists\n", tests.len() - SHOWN);
    }
    let settings: Vec<String> = paths
        .iter()
        .filter(|p| g.at(p).is_none() && p.extension().is_some_and(|x| ["json", "yaml", "yml", "toml", "lock"].iter().any(|k| x == *k)))
        .map(|p| p.strip_prefix(e.root()).unwrap_or(p).display().to_string())
        .collect();
    let mut typed: Vec<String> = with_types.keys().filter(|i| g.files[**i].test && !from.contains_key(i)).map(|&i| g.name(i)).collect();
    typed.sort();
    if !typed.is_empty() {
        text += &format!("{} it by types only, which matters to a type check and to tests of types.\n", count(typed.len(), "more test file") + if typed.len() == 1 { " reaches" } else { " reach" });
    }
    if !settings.is_empty() {
        text += &format!("Settings and dependencies can change every test: {}\n", settings.join(", "));
    }
    answer(text, json!({"tests": data, "of": all, "by_types": typed, "settings": settings}))
}

/// Groups of files that all reach each other when they are loaded, by Tarjan's algorithm.
fn tangles(next: &[Vec<usize>]) -> Vec<Vec<usize>> {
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
fn shortest(next: &[Vec<usize>], start: usize) -> Option<Vec<usize>> {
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
