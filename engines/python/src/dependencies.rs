//! Which modules of a project import which, and where they need each other.
//!
//! Modules are compared level by level: `a.b.c` importing `a.d` counts for `b` and `d` in `a`. That a package and a
//! module inside of it import each other is how Python is written, and left out. `import-cycles` tells which circles
//! matter while Python loads the modules; here an import in a function counts too.

use crate::imports::{ProjectFiles, in_each, parent};
use crate::names::Names;
use crate::{cycles, graph, moving, text};
use ruff_db::files::File;
use ruff_db::source::line_index;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_text_size::TextRange;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use ty_project::ProjectDatabase;

/// So many modules are listed for one question; the data has all.
const LISTED: usize = 40;

/// How often one imports from the other, and where first.
#[derive(Debug, Clone, PartialEq)]
struct Use {
    times: usize,
    at: (usize, usize),
    only_tests: bool,
    only_types: bool,
}

type Uses<'a> = BTreeMap<(&'a str, &'a str), Use>;

fn note<'a>(all: &mut Uses<'a>, from: &'a str, to: &'a str, new: &Use) {
    let u = all.entry((from, to)).or_insert_with(|| Use { times: 0, ..new.clone() });
    // A place in the program says more than one in a test.
    if (new.only_tests, new.only_types, new.at) < (u.only_tests, u.only_types, u.at) {
        u.at = new.at;
    }
    u.times += new.times;
    u.only_tests &= new.only_tests;
    u.only_types &= new.only_types;
}

/// `(a, a.b, a.d)` of `a.b.c` and `a.d`: where the two part. None if one is in the other.
fn fork<'a>(from: &'a str, to: &'a str) -> Option<(&'a str, &'a str, &'a str)> {
    let ends = |s: &'a str| s.match_indices('.').map(|(i, _)| i).chain([s.len()]);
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
    let all: Vec<&str> = uses.keys().flat_map(|(a, b)| [*a, *b]).collect::<BTreeSet<_>>().into_iter().collect();
    let number: FxHashMap<&str, usize> = all.iter().enumerate().map(|(n, m)| (*m, n)).collect();
    let mut next: Vec<Vec<usize>> = vec![Vec::new(); all.len()];
    uses.keys().for_each(|(a, b)| next[number[a]].push(number[b]));
    let mut out: Vec<Vec<&str>> = Vec::new();
    for mut group in cycles::groups(&next).into_iter().filter(|g| g.len() > 1) {
        group.sort_unstable();
        let inside: FxHashSet<usize> = group.iter().copied().collect();
        let mut covered: FxHashSet<usize> = FxHashSet::default();
        for start in group {
            if !covered.contains(&start)
                && let Some(way) = cycles::way_round(&next, start, &inside)
            {
                covered.extend(&way);
                out.push(way.into_iter().map(|m| all[m]).collect());
            }
        }
    }
    out.sort_by_key(|w| (w.len(), w[0]));
    out
}

/// `semadex run dependencies [PATH..]`.
pub fn run(db: &ProjectDatabase, args: &[&str], cwd: &SystemPath) -> Result<(bool, String, Value), String> {
    let mut paths: Vec<SystemPathBuf> = Vec::new();
    for a in args {
        let p = SystemPath::absolute(a, cwd);
        if a.starts_with("--") {
            return Err(format!("no option `{a}`"));
        }
        if !p.as_std_path().exists() {
            return Err(format!("{a} is not there"));
        }
        paths.push(p);
    }
    let names = Names::new(db);
    let mut files: Vec<(File, SystemPathBuf)> = db.project_files().filter_map(|f| Some((f, text::disk_path(db, f).filter(|p| moving::is_python(p))?.to_path_buf()))).collect();
    files.sort_by(|a, b| a.1.cmp(&b.1));
    let known = in_each(db, files.iter().map(|f| f.0).collect(), |db, file| names.of(db, file));
    let modules: FxHashSet<&str> = known.iter().map(|k| k.module.as_str()).collect();
    let is_asked = |f: usize| paths.iter().any(|p| files[f].1.starts_with(p));
    let asked: FxHashSet<&str> = (0..files.len()).filter(|f| is_asked(*f)).map(|f| known[f].module.as_str()).collect();
    let place = |at: (usize, usize)| format!("{}:{}", graph::shown(&files[at.0].1, cwd), at.1);

    let (mut inner, mut out, mut back, mut outside) = (BTreeMap::<&str, Uses>::new(), Uses::new(), Uses::new(), Uses::new());
    for (n, k) in known.iter().enumerate() {
        let is_test = graph::is_test_file(&files[n].1, ruff_db::source::source_text(db, files[n].0).as_str());
        let index = line_index(db, files[n].0);
        let line = |r: TextRange| index.line_index(r.start()).get();
        let stars = k.stars.iter().map(|(m, r)| (m.as_str(), None, *r, false));
        let imports = k.imports.iter().map(|i| (i.from.as_str(), i.item.as_deref(), i.range, i.is_for_types));
        for (from, item, range, only_types) in imports.chain(stars) {
            let full = item.map(|i| format!("{from}.{i}"));
            // The module itself, or the package that a name comes from.
            let mut to = full.as_deref().and_then(|f| modules.get(f)).or_else(|| modules.get(from)).copied();
            let mut above = from;
            while to.is_none() && !above.is_empty() {
                above = parent(above);
                to = modules.get(above).copied();
            }
            let new = Use { times: 1, at: (n, line(range)), only_tests: is_test, only_types };
            let own = k.module.as_str();
            let Some(to) = to else {
                if paths.is_empty() || is_asked(n) {
                    note(&mut outside, "", from.split('.').next().unwrap_or(from), &new);
                }
                continue;
            };
            if to == own {
                continue;
            }
            match (asked.contains(own), asked.contains(to)) {
                (true, false) => note(&mut out, "", to, &new),
                (false, true) => note(&mut back, "", own, &new),
                _ => {}
            }
            if let Some((above, x, y)) = fork(own, to) {
                note(inner.entry(above).or_default(), x, y, &new);
            }
        }
    }

    let mut lines: Vec<String> = Vec::new();
    let tail = |u: &Use| {
        let only = if u.only_tests { ", only in tests" } else if u.only_types { ", only for types" } else { "" };
        format!("{} import{}{only}, first at {}", u.times, if u.times == 1 { "" } else { "s" }, place(u.at))
    };
    let data = |uses: &Uses| -> Vec<Value> {
        let one = |((a, b), u): (&(&str, &str), &Use)| {
            let mut v = json!({"to": b, "imports": u.times, "file": graph::shown(&files[u.at.0].1, cwd), "line": u.at.1, "only_tests": u.only_tests, "only_types": u.only_types});
            if !a.is_empty() {
                v["from"] = json!(a);
            }
            v
        };
        uses.iter().map(one).collect()
    };
    let mut list = |title: &str, uses: &Uses| {
        let mut all: Vec<_> = uses.iter().collect();
        all.sort_by_key(|(_, u)| std::cmp::Reverse(u.times));
        lines.push(title.to_string());
        lines.extend(all.iter().take(LISTED).map(|((a, b), u)| format!("  {}{b}  {}", if a.is_empty() { String::new() } else { format!("{a} -> ") }, tail(u))));
        if all.len() > LISTED {
            lines.push(format!("  … and {} more; --json has all", all.len() - LISTED));
        } else if all.is_empty() {
            lines.push("  nothing else in the project".into());
        }
        lines.push(String::new());
    };
    let mut answer = if paths.is_empty() {
        let all: Vec<Value> = inner.values().flat_map(&data).collect();
        // The first level at which the program has parts, and not only its tests.
        let parts = |uses: &Uses| uses.values().filter(|u| !u.only_tests).count().min(3);
        if let Some((above, uses)) = inner.iter().max_by_key(|(above, uses)| (parts(uses), std::cmp::Reverse(above.len()))) {
            list(&if above.is_empty() { "Modules:".to_string() } else { format!("Modules in {above}:") }, uses);
        }
        json!({"modules": all, "outside": data(&outside)})
    } else {
        if asked.is_empty() {
            return Ok((true, "No Python files there.".into(), json!({})));
        }
        list("It imports:", &out);
        list("It is imported by:", &back);
        if !outside.is_empty() {
            list("From outside of the project:", &outside);
        }
        json!({"uses": data(&out), "used_by": data(&back), "outside": data(&outside)})
    };

    let mut tangled = Vec::new();
    for (above, uses) in &mut inner {
        // What only tests or type checkers need doesn't tie modules together.
        uses.retain(|_, u| !u.only_tests && !u.only_types);
        let touches = |m: &str| asked.iter().any(|a| *a == m || a.strip_prefix(m).is_some_and(|r| r.starts_with('.')));
        let ways: Vec<Vec<&str>> = circles(uses).into_iter().filter(|w| paths.is_empty() || w.iter().any(|m| touches(m))).collect();
        if ways.is_empty() {
            continue;
        }
        lines.push(if above.is_empty() { "Modules that need each other:".to_string() } else { format!("Modules in {above} that need each other:") });
        for (n, way) in ways.iter().enumerate() {
            let places: Vec<String> = (0..way.len()).map(|i| place(uses[&(way[i], way[(i + 1) % way.len()])].at)).collect();
            if n < LISTED {
                let bare = |m: &&str| m.strip_prefix(*above).unwrap_or(m).trim_start_matches('.').to_string();
                let round: Vec<String> = way.iter().chain(&way[..1]).map(bare).collect();
                lines.push(format!("  {}  {}", round.join(" -> "), places.join(", ")));
            } else if n == LISTED {
                lines.push(format!("  … and {} more circles", ways.len() - LISTED));
            }
            tangled.push(json!({"in": above, "members": way, "places": places}));
        }
        lines.push(String::new());
    }
    if tangled.is_empty() {
        lines.push(if paths.is_empty() { "No modules need each other.".into() } else { "Nothing here is part of a circle.".into() });
    }
    answer["circles"] = json!(tangled);
    Ok((true, lines.join("\n").trim_end().to_string(), answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_modules_where_they_part() {
        assert_eq!(fork("a.b.c", "a.d"), Some(("a", "a.b", "a.d")));
        assert_eq!(fork("a", "b.c"), Some(("", "a", "b")));
        assert_eq!((fork("a.b", "a"), fork("a", "a.b.c")), (None, None));
    }
}
