//! Which crates and modules of a project use which, and where they need each other.
//!
//! Modules are compared level by level: `a::b::c` using `a::d` counts for `b` and `d` in `a`. That a module and one
//! inside of it use each other is how Rust is written, and left out.

use super::{Graph, shown};
use crate::{Engine, cargo, early};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

/// So many modules are listed for one question; the data has all.
const LISTED: usize = 40;

/// How often one uses the other, and where first.
#[derive(Debug, Clone, PartialEq)]
struct Use {
    times: usize,
    at: (usize, u32),
    only_tests: bool,
}

type Uses<'a> = BTreeMap<(&'a str, &'a str), Use>;

fn note<'a>(all: &mut Uses<'a>, from: &'a str, to: &'a str, times: usize, at: (usize, u32), tests: bool) {
    let u = all.entry((from, to)).or_insert(Use { times: 0, at, only_tests: tests });
    // A place in the program says more than one in a test.
    if (tests, at) < (u.only_tests, u.at) {
        u.at = at;
    }
    u.times += times;
    u.only_tests &= tests;
}

/// `(a, b, d)` of `a::b::c` and `a::d`: where the two part. `None` if one is in the other.
fn fork<'a>(from: &'a str, to: &'a str) -> Option<(&'a str, &'a str, &'a str)> {
    let ends = |s: &'a str| s.match_indices("::").map(|(i, _)| i).chain([s.len()]);
    let mut above = 0;
    for (a, b) in ends(from).zip(ends(to)) {
        if from[..a] != to[..b] {
            return Some((&from[..above], &from[..a], &to[..b]));
        }
        above = a;
    }
    None
}

/// The shortest ways from something back to itself, until each member of a group that needs each other is on one.
fn circles<'a>(uses: &Uses<'a>) -> Vec<Vec<&'a str>> {
    let mut next: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (a, b) in uses.keys() {
        next.entry(a).or_default().insert(b);
    }
    let back = |start: &'a str| -> Option<Vec<&'a str>> {
        let mut before: BTreeMap<&str, &str> = BTreeMap::new();
        let mut todo = VecDeque::from([start]);
        while let Some(x) = todo.pop_front() {
            for &y in next.get(x).into_iter().flatten() {
                if y == start {
                    let mut way = vec![x];
                    while let Some(b) = before.get(way[way.len() - 1]) {
                        way.push(b);
                    }
                    way.reverse();
                    return Some(way);
                }
                if !before.contains_key(y) {
                    before.insert(y, x);
                    todo.push_back(y);
                }
            }
        }
        None
    };
    let mut covered = BTreeSet::new();
    let mut out = Vec::new();
    for &start in next.keys() {
        if !covered.contains(start)
            && let Some(way) = back(start)
        {
            covered.extend(way.iter().copied());
            out.push(way);
        }
    }
    out.sort_by_key(Vec::len);
    out
}

impl Graph {
    pub(super) fn dependencies(&self, e: &Engine, root: &Path, paths: &[PathBuf], only_circles: bool) -> Value {
        let modules: Vec<String> = self.files.iter().map(|f| early::module_of(f, &self.targets)).collect();
        let packages: Vec<&str> = (0..self.files.len()).map(|f| self.package(f).map_or("", |t| t.package_name.as_str())).collect();
        let reach = cargo::within_reach(root);
        let asked = |f: usize| paths.iter().any(|p| self.files[f].starts_with(p));
        let place = |at: (usize, u32)| format!("{}:{}", shown(e, &self.files[at.0]), at.1);

        let (mut crates, mut inner, mut out, mut back) = (Uses::new(), BTreeMap::<&str, Uses>::new(), Uses::new(), Uses::new());
        for (&(from, to), &(times, line)) in &self.words {
            let (a, b) = (self.nodes[from].file, self.nodes[to].file);
            let tests = self.is_test(from) || self.nodes[from].for_tests || self.of_tests(a);
            let at = (a, line);
            // In code that is off here the index goes by names alone.
            let can = packages[a] == packages[b] || reach.get(packages[a]).is_some_and(|r| r[tests as usize].contains(packages[b]));
            if !can || !self.nodes[from].built {
                continue;
            }
            if packages[a] != packages[b] {
                note(&mut crates, packages[a], packages[b], times, at, tests);
            } else if !tests && let Some((above, x, y)) = fork(&modules[a], &modules[b]).filter(|f| !f.0.is_empty()) {
                note(inner.entry(above).or_default(), x, y, times, at, false);
            }
            if modules[a] != modules[b] {
                match (asked(a), asked(b)) {
                    (true, false) => note(&mut out, "", &modules[b], times, at, tests),
                    (false, true) => note(&mut back, "", &modules[a], times, at, tests),
                    _ => {}
                }
            }
        }

        let mut text: Vec<String> = Vec::new();
        let tail = |u: &Use| {
            let tests = if u.only_tests { ", only tests" } else { "" };
            format!("{} {}{tests}, first at {}", u.times, if u.times == 1 { "use" } else { "uses" }, place(u.at))
        };
        let data = |uses: &Uses| -> Vec<Value> {
            let one = |((a, b), u): (&(&str, &str), &Use)| {
                let mut v =
                    json!({"to": b, "uses": u.times, "file": shown(e, &self.files[u.at.0]), "line": u.at.1, "only_tests": u.only_tests});
                if !a.is_empty() {
                    v["from"] = json!(a);
                }
                v
            };
            uses.iter().map(one).collect()
        };
        if !paths.is_empty() {
            for (title, uses) in [("It uses:", &out), ("It is used by:", &back)] {
                let mut all: Vec<_> = uses.iter().collect();
                all.sort_by_key(|(_, u)| std::cmp::Reverse(u.times));
                text.push(title.into());
                text.extend(all.iter().take(LISTED).map(|((_, m), u)| format!("  {m}  {}", tail(u))));
                if all.len() > LISTED {
                    text.push(format!("  … and {} more modules", all.len() - LISTED));
                } else if all.is_empty() {
                    text.push("  nothing else in the project".into());
                }
                text.push(String::new());
            }
            // Of circles only those that go through here.
            let here: BTreeSet<&str> = (0..self.files.len()).filter(|f| asked(*f)).map(|f| modules[f].as_str()).collect();
            let touches = |m: &str| here.iter().any(|h| *h == m || h.strip_prefix(m).is_some_and(|r| r.starts_with("::")));
            inner.values_mut().for_each(|uses| {
                let through: BTreeSet<&str> = circles(uses).into_iter().filter(|c| c.iter().any(|m| touches(m))).flatten().collect();
                uses.retain(|(a, b), _| through.contains(a) && through.contains(b));
            });
        } else if !crates.is_empty() {
            text.push("Packages:".into());
            text.extend(crates.iter().map(|((a, b), u)| format!("  {a} -> {b}  {}", tail(u))));
            text.push(String::new());
        }

        if only_circles {
            text.clear();
        }
        let mut tangled = Vec::new();
        // Cargo sees to it that packages have none.
        for (above, uses) in &inner {
            let ways = circles(uses);
            if ways.is_empty() {
                continue;
            }
            text.push(format!("Modules in {above} that need each other:"));
            for (n, way) in ways.iter().enumerate() {
                let steps: Vec<(&str, &Use)> = (0..way.len()).map(|i| (way[i], &uses[&(way[i], way[(i + 1) % way.len()])])).collect();
                let bare = |m: &str| m.strip_prefix(*above).unwrap_or(m).trim_start_matches("::").to_owned();
                if n < LISTED {
                    let names: Vec<String> = way.iter().chain(&way[..1]).map(|m| bare(m)).collect();
                    let places: Vec<String> = steps.iter().map(|(_, u)| place(u.at)).collect();
                    text.push(format!("  {}  {}", names.join(" -> "), places.join(", ")));
                } else if n == LISTED {
                    text.push(format!("  … and {} more circles", ways.len() - LISTED));
                }
                tangled.push(json!({"in": above, "members": way, "places": steps.iter().map(|(_, u)| place(u.at)).collect::<Vec<_>>()}));
            }
            text.push(String::new());
        }
        if tangled.is_empty() {
            text.push(if paths.is_empty() { "No modules need each other.".into() } else { "Nothing here is part of a circle.".into() });
        }
        let mut data = if paths.is_empty() {
            let modules: Vec<Value> = inner.values().flat_map(&data).collect();
            json!({"packages": data(&crates), "modules": modules})
        } else {
            json!({"uses": data(&out), "used_by": data(&back)})
        };
        if only_circles {
            data = json!({});
        }
        data["circles"] = json!(tangled);
        json!({"ok": !only_circles || tangled.is_empty(), "text": text.join("\n").trim_end(), "data": data})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_part_where_their_paths_do() {
        assert_eq!(fork("a::b::c", "a::d"), Some(("a", "a::b", "a::d")));
        assert_eq!(fork("a::b::c", "a::bc"), Some(("a", "a::b", "a::bc")));
        assert_eq!(fork("a::b::c", "a::b"), None);
        assert_eq!(fork("a", "b::c"), Some(("", "a", "b")));
    }

    #[test]
    fn circles_are_short() {
        let mut uses = Uses::new();
        for (a, b) in [("a", "b"), ("b", "c"), ("c", "a"), ("b", "a"), ("c", "d"), ("e", "e2")] {
            note(&mut uses, a, b, 1, (0, 1), false);
        }
        assert_eq!(circles(&uses), [vec!["a", "b"], vec!["c", "a", "b"]]);
    }
}
