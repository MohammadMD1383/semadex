//! Which folders and files of a project use which, and where they need each other.
//!
//! Files are compared where their paths part: `src/a/x.ts` that imports `src/b/y.ts` counts for `a` and `b` in `src`.
//! `import-cycles` tells which circles matter while files are loaded; here an import in a function counts too.

use crate::graph::{Graph, When};
use crate::tasks::{answer, count, shortest, tangles};
use crate::{Answer, Engine, failure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

/// So many lines are listed for one question; the data has all.
const LISTED: usize = 40;

/// How often one uses the other, and where first.
#[derive(Debug, Clone)]
struct Use {
    times: usize,
    at: (usize, usize),
    only_tests: bool,
    only_types: bool,
}

type Uses = BTreeMap<(String, String), Use>;

fn note(all: &mut Uses, from: &str, to: &str, new: &Use) {
    let u = all.entry((from.to_owned(), to.to_owned())).or_insert_with(|| Use { times: 0, ..new.clone() });
    // A place in the program says more than one in a test.
    if (new.only_tests, new.only_types, new.at) < (u.only_tests, u.only_types, u.at) {
        u.at = new.at;
    }
    u.times += new.times;
    u.only_tests &= new.only_tests;
    u.only_types &= new.only_types;
}

/// `(src, src/a, src/b)` of `src/a/x.ts` and `src/b/y.ts`: where the two part.
fn fork<'a>(from: &'a str, to: &'a str) -> Option<(&'a str, &'a str, &'a str)> {
    let ends = |s: &'a str| s.match_indices('/').map(|(i, _)| i).chain([s.len()]);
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
fn circles(uses: &Uses) -> Vec<Vec<&str>> {
    let all: Vec<&str> = uses.keys().flat_map(|(a, b)| [a.as_str(), b]).collect::<BTreeSet<_>>().into_iter().collect();
    let number = |m: &str| all.binary_search(&m).expect("each use has two ends");
    let mut next: Vec<Vec<usize>> = vec![Vec::new(); all.len()];
    uses.keys().for_each(|(a, b)| next[number(a)].push(number(b)));
    let mut out = Vec::new();
    for mut group in tangles(&next) {
        group.sort_unstable();
        let mut covered = HashSet::new();
        for start in group {
            if !covered.contains(&start) && let Some(mut way) = shortest(&next, start) {
                way.pop();
                covered.extend(way.iter().copied());
                out.push(way.into_iter().map(|m| all[m]).collect::<Vec<_>>());
            }
        }
    }
    out.sort_by(|a, b| (a.len(), a[0]).cmp(&(b.len(), b[0])));
    out
}

/// `semadex run dependencies [PATH..] [--cycles]`.
pub fn run(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let mut only_circles = false;
    let mut paths: Vec<PathBuf> = Vec::new();
    for a in args {
        if *a == "--cycles" {
            only_circles = true;
            continue;
        }
        if a.starts_with('-') {
            return Err(failure(format!("no option `{a}`; there is --cycles")));
        }
        paths.push(crate::platform::canonical(&cwd.join(a)).map_err(|_| failure(format!("{a} is not there")))?);
    }
    let g = e.graph();
    let is_asked = |f: usize| paths.iter().any(|p| g.files[f].path.starts_with(p));
    if !paths.is_empty() && !(0..g.files.len()).any(is_asked) {
        return Err(failure("no JavaScript or TypeScript of the project is there"));
    }
    let aside: Vec<bool> = (0..g.files.len()).map(|n| g.files[n].test || is_aside(&g.name(n))).collect();
    let (mut inner, mut out, mut back, mut outside) = (BTreeMap::<String, Uses>::new(), Uses::new(), Uses::new(), Uses::new());
    for (n, f) in g.files.iter().enumerate() {
        let own = g.name(n);
        for (to, line, when) in g.uses(n) {
            // Pictures, styles and data don't use anything back.
            if to == n || !g.files[to].code && paths.is_empty() {
                continue;
            }
            let new = Use { times: 1, at: (n, line), only_tests: aside[n], only_types: when == When::Never };
            let to_name = g.name(to);
            match (is_asked(n), is_asked(to)) {
                (true, false) => note(&mut out, "", &to_name, &new),
                (false, true) => note(&mut back, "", &own, &new),
                _ => {}
            }
            if let Some((above, x, y)) = fork(&own, &to_name) {
                note(inner.entry(above.to_owned()).or_default(), x, y, &new);
            }
        }
        for (package, line, types) in f.outside.iter().filter(|_| paths.is_empty() || is_asked(n)) {
            note(&mut outside, "", package, &Use { times: 1, at: (n, *line), only_tests: aside[n], only_types: *types });
        }
    }

    let mut lines: Vec<String> = Vec::new();
    let mut data = if paths.is_empty() {
        let all: Vec<Value> = inner.values().flat_map(|u| listed(&g, u)).collect();
        // The packages of a workspace, and the place where most of the program is.
        let of_program = |uses: &Uses| uses.values().filter(|u| !u.only_tests).map(|u| u.times).sum::<usize>();
        let between = |(_, uses): &(&String, &Uses)| uses.iter().any(|((a, b), u)| !u.only_tests && g.is_package(a) && g.is_package(b));
        let workspace = inner.iter().filter(between).max_by_key(|(_, uses)| of_program(uses));
        let most = inner.iter().max_by_key(|(above, uses)| (of_program(uses), std::cmp::Reverse(above.len())));
        let levels: BTreeSet<&String> = workspace.into_iter().chain(most).map(|(above, _)| above).collect();
        for above in levels {
            show(&g, &mut lines, &format!("Folders and files{}:", within(above)), above, &inner[above]);
        }
        json!({"uses": all, "packages": listed(&g, &outside)})
    } else {
        show(&g, &mut lines, "It uses:", "", &out);
        show(&g, &mut lines, "It is used by:", "", &back);
        if !outside.is_empty() {
            show(&g, &mut lines, "Packages:", "", &outside);
        }
        json!({"uses": listed(&g, &out), "used_by": listed(&g, &back), "packages": listed(&g, &outside)})
    };
    if only_circles {
        lines.clear();
    }
    let asked: Vec<String> = paths.iter().map(|p| p.strip_prefix(e.root()).unwrap_or(p).to_string_lossy().into_owned()).collect();
    let (mut tangled, mut shown) = (Vec::new(), 0);
    for (above, uses) in &mut inner {
        // What only tests or the compiler need doesn't tie parts together.
        uses.retain(|_, u| !u.only_tests && !u.only_types);
        let touches = |m: &str| asked.iter().any(|a| Path::new(a).starts_with(m) || Path::new(m).starts_with(a));
        let ways: Vec<Vec<&str>> = circles(uses).into_iter().filter(|w| paths.is_empty() || w.iter().any(|m| touches(m))).collect();
        if ways.is_empty() {
            continue;
        }
        if shown < LISTED {
            lines.push(format!("Need each other{}:", within(above)));
        }
        for way in &ways {
            let places: Vec<String> = (0..way.len()).map(|i| place(&g, uses[&(way[i].to_owned(), way[(i + 1) % way.len()].to_owned())].at)).collect();
            shown += 1;
            if shown <= LISTED {
                let bare = |m: &&str| m.strip_prefix(above.as_str()).unwrap_or(m).trim_start_matches('/').to_owned();
                let round: Vec<String> = way.iter().chain(&way[..1]).map(bare).collect();
                lines.push(format!("  {}  {}", round.join(" -> "), places.join(", ")));
            }
            tangled.push(json!({"in": above, "members": way, "places": places}));
        }
        if shown <= LISTED {
            lines.push(String::new());
        }
    }
    if shown > LISTED {
        lines.push(format!("… and {} more circles; --json has all, a folder or file limits them", shown - LISTED));
    }
    if tangled.is_empty() {
        lines.push(if paths.is_empty() { "No folders or files need each other.".into() } else { "Nothing here is part of a circle.".into() });
    }
    data["circles"] = json!(tangled);
    let failed = only_circles && !tangled.is_empty();
    let mut a = answer(lines.join("\n"), data)?;
    a["ok"] = json!(!failed);
    Ok(a)
}

/// Tests, examples and the like, which nothing of the program is tied to.
fn is_aside(name: &str) -> bool {
    let folders = name.rsplit_once('/').map_or("", |(f, _)| f);
    folders.split('/').any(|c| {
        let c = c.trim_matches('_').to_ascii_lowercase();
        matches!(c.trim_end_matches('s'), "test" | "spec" | "e2e" | "example" | "sample" | "benchmark" | "bench" | "fixture" | "mock") || c.ends_with("-tests") || c.ends_with("-test")
    })
}

fn within(above: &str) -> String {
    if above.is_empty() { String::new() } else { format!(" in {above}") }
}

fn place(g: &Graph, at: (usize, usize)) -> String {
    format!("{}:{}", g.name(at.0), at.1)
}

fn listed(g: &Graph, uses: &Uses) -> Vec<Value> {
    let one = |((a, b), u): (&(String, String), &Use)| {
        let mut v = json!({"to": b, "imports": u.times, "file": g.name(u.at.0), "line": u.at.1, "only_tests": u.only_tests, "only_types": u.only_types});
        if !a.is_empty() {
            v["from"] = json!(a);
        }
        v
    };
    uses.iter().map(one).collect()
}

/// `above` is the folder that all of them are in, which the title tells.
fn show(g: &Graph, lines: &mut Vec<String>, title: &str, above: &str, uses: &Uses) {
    let bare = |m: &str| m.strip_prefix(above).unwrap_or(m).trim_start_matches('/').to_owned();
    let mut all: Vec<_> = uses.iter().collect();
    all.sort_by_key(|(_, u)| std::cmp::Reverse(u.times));
    lines.push(title.to_owned());
    for ((a, b), u) in all.iter().take(LISTED) {
        let only = if u.only_tests { ", only in tests" } else if u.only_types { ", only for types" } else { "" };
        let from = if a.is_empty() { String::new() } else { format!("{} -> ", bare(a)) };
        lines.push(format!("  {from}{}  {}{only}, first at {}", bare(b), count(u.times, "import"), place(g, u.at)));
    }
    if all.len() > LISTED {
        lines.push(format!("  … and {} more; --json has all", all.len() - LISTED));
    } else if all.is_empty() {
        lines.push("  nothing else in the project".into());
    }
    lines.push(String::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_files_where_they_part() {
        assert_eq!(fork("src/a/x.ts", "src/b.ts"), Some(("src", "src/a", "src/b.ts")));
        assert_eq!(fork("a.ts", "b/c.ts"), Some(("", "a.ts", "b")));
        assert_eq!(fork("a/ab.ts", "a/a.ts"), Some(("a", "a/ab.ts", "a/a.ts")));
        assert_eq!(fork("a.ts", "a.ts"), None);
    }
}
