//! Which modules and packages of a Java or Kotlin project use which, and packages that need each other.
//!
//! Read from the text: whoever uses a package names it, in an `import` or in full. That sees both
//! languages at once and needs no engine. What is not named, such as the type of `val x = a.b()`, isn't seen.

use crate::error::{Error, Result};
use crate::session;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// So many lines for one question; the data has all.
const LISTED: usize = 40;

/// A name in the code, with the names after its dots.
struct Word {
    parts: Vec<String>,
    line: usize,
}

struct File {
    path: PathBuf,
    module: usize,
    package: String,
    tests: bool,
    /// The imported name in full, whether all of it (`*`), what it is called here, and the line.
    imports: Vec<(Vec<String>, bool, String, usize)>,
    words: Vec<Word>,
    declared: Vec<String>,
}

/// How often one uses the other, and where first.
#[derive(Debug, Clone)]
struct Use {
    times: usize,
    at: (usize, usize),
    only_tests: bool,
}

type Uses<'a> = BTreeMap<(&'a str, &'a str), Use>;

fn note<'a>(all: &mut Uses<'a>, from: &'a str, to: &'a str, times: usize, at: (usize, usize), tests: bool) {
    let u = all.entry((from, to)).or_insert(Use { times: 0, at, only_tests: tests });
    // A place in the program says more than one in a test.
    if (tests, at) < (u.only_tests, u.at) {
        u.at = at;
    }
    u.times += times;
    u.only_tests &= tests;
}

/// The code with comments and texts blanked out. Lines stay where they are.
pub fn bare(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    let skip_to = |from: usize, end: &str| text[from..].find(end).map_or(b.len(), |n| from + n + end.len());
    while i < b.len() {
        let rest = &b[i..];
        let end = if rest.starts_with(b"//") {
            text[i..].find('\n').map_or(b.len(), |n| i + n)
        } else if rest.starts_with(b"/*") {
            skip_to(i + 2, "*/")
        } else if rest.starts_with(b"\"\"\"") {
            skip_to(i + 3, "\"\"\"")
        } else if b[i] == b'"' || b[i] == b'\'' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b[i] && b[j] != b'\n' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            (j + 1).min(b.len())
        } else {
            i += 1;
            continue;
        };
        out[i..end].iter_mut().filter(|c| **c != b'\n').for_each(|c| *c = b' ');
        i = end;
    }
    String::from_utf8(out).unwrap_or_default()
}

const DECLARING: &[&str] = &["class", "interface", "enum", "record", "object", "typealias", "fun", "val", "var"];
/// Folders of code for tests: `src/test`, `src/jvmTest`, `src/testFixtures`.
pub fn of_tests(path: &str) -> bool {
    let set = path.split(['/', '\\']).skip_while(|p| *p != "src").nth(1).unwrap_or("");
    set.starts_with("test") || set.ends_with("Test") || set.ends_with("Tests") || path.starts_with("test/") || path.starts_with("tests/") || path.starts_with("test\\") || path.starts_with("tests\\")
}

fn read(path: PathBuf, shown: &str, module: usize) -> Option<File> {
    let text = bare(&session::read(&path).ok()?);
    let mut f = File { path, module, package: String::new(), tests: of_tests(shown), imports: Vec::new(), words: Vec::new(), declared: Vec::new() };
    let mut depth = 0i32;
    let name = |s: &str| s.trim().replace('`', "");
    for (n, line) in text.lines().enumerate() {
        let l = line.trim();
        if depth == 0 && f.package.is_empty() && let Some(p) = l.strip_prefix("package ") {
            f.package = name(p.split(';').next().unwrap_or(p));
            continue;
        }
        if depth == 0 && let Some(i) = l.strip_prefix("import ") {
            for i in i.split(';').map(|i| i.trim().trim_start_matches("import ").trim_start_matches("static ")).filter(|i| !i.is_empty()) {
                let (full, alias) = i.split_once(" as ").unwrap_or((i, ""));
                let mut parts: Vec<String> = full.split('.').map(name).collect();
                let all = parts.last().is_some_and(|p| p == "*");
                if all {
                    parts.pop();
                }
                let here = if alias.is_empty() { parts.last().cloned().unwrap_or_default() } else { name(alias) };
                f.imports.push((parts, all, here, n + 1));
            }
            continue;
        }
        words(line, n + 1, &mut depth, &mut f);
    }
    Some(f)
}

/// The names of a line, and what it declares outside of all braces.
fn words(line: &str, n: usize, depth: &mut i32, f: &mut File) {
    let letter = |c: char| c.is_alphanumeric() || c == '_' || c == '$' || c == '`';
    // The keyword that waits for its name, and how deep in its type parameters this is.
    let (mut declaring, mut typed, mut angle) = (false, false, 0);
    let mut chars = line.char_indices().peekable();
    let mut joined = false;
    while let Some((i, c)) = chars.next() {
        if !letter(c) {
            match c {
                '{' | '(' => *depth += 1,
                '}' | ')' => *depth -= 1,
                _ => {}
            }
            match c {
                '<' if declaring => angle += 1,
                '>' if declaring => angle -= 1,
                '.' | '?' | ' ' => {}
                _ if angle > 0 => {}
                _ => declaring = false,
            }
            // `?.` and `::` don't go on with a package.
            joined = c == '.' || (joined && c == ' ');
            continue;
        }
        let mut end = i + c.len_utf8();
        while let Some(&(j, d)) = chars.peek().filter(|(_, d)| letter(*d)) {
            end = j + d.len_utf8();
            chars.next();
        }
        let word = line[i..end].trim_matches('`').to_owned();
        if *depth == 0 && DECLARING.contains(&word.as_str()) {
            (declaring, typed, angle) = (true, !matches!(word.as_str(), "fun" | "val" | "var"), 0);
            continue;
        }
        if declaring && angle == 0 {
            // The last name before the parameters or the type; those before it are receivers.
            let next = line[end..].trim_start().chars().next();
            if !matches!(next, Some('.' | '?')) && (typed || next != Some('<')) {
                f.declared.push(word);
                declaring = false;
                continue;
            }
        }
        match f.words.last_mut().filter(|w| joined && w.line == n) {
            Some(w) => w.parts.push(word),
            None => f.words.push(Word { parts: vec![word], line: n }),
        }
        joined = false;
    }
}

/// The shortest ways from something back to itself, until each member of a group that needs each other is on one.
fn circles<'a>(uses: &Uses<'a>) -> Vec<Vec<&'a str>> {
    let mut next: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (a, b) in uses.iter().filter(|(_, u)| !u.only_tests).map(|(k, _)| k) {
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

/// The first names of a package.
fn cut(package: &str, depth: usize) -> &str {
    let end = package.match_indices('.').map(|(i, _)| i).nth(depth.saturating_sub(1));
    end.map_or(package, |i| &package[..i])
}

const USAGE: &str = "usage: dependencies [PACKAGE|PATH..] [--depth N] [--cycles]";

pub fn run(ws: &Workspace, cwd: &Path, args: &[String]) -> Result<Value> {
    let (mut asked, mut only_circles, mut depth) = (Vec::new(), false, usize::MAX);
    let mut left = args.iter();
    while let Some(a) = left.next() {
        match a.as_str() {
            "--cycles" => only_circles = true,
            "--depth" => depth = left.next().and_then(|n| n.parse().ok()).filter(|n| *n > 0).ok_or_else(|| Error::usage(USAGE))?,
            o if o.starts_with('-') => return Err(Error::usage(USAGE)),
            a => asked.push(a.trim_end_matches(".*")),
        }
    }
    let mut modules: Vec<String> = Vec::new();
    let mut paths = session::walk(&ws.root, |p| p.extension().is_some_and(|e| e == "java" || e == "kt"));
    paths.sort();
    let mut files: Vec<File> = Vec::new();
    for p in paths {
        let m = ws.project_of(&p).unwrap_or_else(|| ".".into());
        let i = modules.iter().position(|x| *x == m).unwrap_or_else(|| {
            modules.push(m);
            modules.len() - 1
        });
        let shown = ws.shown(&p);
        files.extend(read(p, &shown, i));
    }
    if files.is_empty() {
        return Err(Error::not_found("no Java or Kotlin code here"));
    }

    // Who declares a name of a package, and where.
    let mut names: HashMap<&str, HashMap<&str, Vec<usize>>> = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        let own = names.entry(&f.package).or_default();
        f.declared.iter().for_each(|d| own.entry(d).or_default().push(i));
    }
    let firsts: HashSet<&str> = names.keys().map(|p| p.split('.').next().unwrap_or("")).collect();
    // The longest package that a full name begins with, and the name after it.
    let split = |parts: &[String]| -> Option<(&str, Option<String>)> {
        firsts.contains(parts.first()?.as_str()).then_some(())?;
        (1..=parts.len()).rev().find_map(|n| names.get_key_value(parts[..n].join(".").as_str()).map(|(p, _)| (*p, parts.get(n).cloned())))
    };

    let label = |f: usize| cut(&files[f].package, depth);
    let is_asked = |f: usize| {
        let file = &files[f];
        asked.iter().any(|a| {
            let below = file.package.strip_prefix(*a).is_some_and(|r| r.is_empty() || r.starts_with('.'));
            let path = cwd.join(a);
            below || (path.exists() && file.path.starts_with(crate::platform::canonical(&path).unwrap_or(path)))
        })
    };
    let hit: Vec<bool> = (0..files.len()).map(is_asked).collect();
    if let Some(a) = asked.iter().find(|_| !hit.contains(&true)) {
        return Err(Error::not_found(format!("no package, file or folder `{a}` with Java or Kotlin code")));
    }
    let (mut between, mut packages, mut out, mut back) = (Uses::new(), Uses::new(), Uses::new(), Uses::new());
    for (i, f) in files.iter().enumerate() {
        let mut count: HashMap<&str, (usize, usize)> = HashMap::new();
        for w in &f.words {
            count.entry(&w.parts[0]).or_insert((0, w.line)).0 += 1;
        }
        // Package, name in it, times and line.
        let mut used: Vec<(&str, Option<String>, usize, usize)> = Vec::new();
        for (parts, all, here, line) in &f.imports {
            let Some((p, name)) = split(parts) else { continue };
            if *all && name.is_none() {
                let mentioned = names[p].keys().filter_map(|n| Some((*n, *count.get(n)?)));
                let before = used.len();
                used.extend(mentioned.map(|(n, (times, at))| (p, Some(n.to_owned()), times, at)));
                if used.len() == before {
                    used.push((p, None, 1, *line));
                }
            } else {
                let (times, at) = count.get(here.as_str()).copied().unwrap_or((1, *line));
                used.push((p, name, times, at));
            }
        }
        for w in f.words.iter().filter(|w| w.parts.len() > 1) {
            if let Some((p, Some(name))) = split(&w.parts)
                && names[p].contains_key(name.as_str())
            {
                used.push((p, Some(name), 1, w.line));
            }
        }
        // The same package goes on in other modules without a word.
        for (n, by) in names.get(f.package.as_str()).into_iter().flatten() {
            if !by.iter().any(|b| files[*b].module == f.module)
                && let Some((times, at)) = count.get(n)
            {
                used.push((f.package.as_str(), Some((*n).to_owned()), *times, *at));
            }
        }
        for (p, name, times, line) in used {
            let own = names.get(p).and_then(|n| n.get(name.as_deref()?));
            let homes: BTreeSet<usize> = own.into_iter().flatten().map(|d| files[*d].module).collect();
            let at = (i, line);
            // With two of the same name, as in source sets, the one in reach is meant.
            if !homes.contains(&f.module) && let [home] = homes.iter().copied().collect::<Vec<_>>()[..] {
                note(&mut between, &modules[f.module], &modules[home], times, at, f.tests);
            }
            let (a, b) = (label(i), cut(p, depth));
            if a != b {
                note(&mut packages, a, b, times, at, f.tests);
            }
            if f.package != p {
                let there = own.map_or_else(|| files.iter().enumerate().filter(|(_, x)| x.package == p).any(|(x, _)| hit[x]), |o| o.iter().any(|x| hit[*x]));
                match (hit[i], there) {
                    (true, false) => note(&mut out, "", b, times, at, f.tests),
                    (false, true) => note(&mut back, "", a, times, at, f.tests),
                    _ => {}
                }
            }
        }
    }
    drop(names);
    Ok(answer(&Found { ws, files: &files, hit: &hit, label: &label, between, packages, out, back }, !asked.is_empty(), only_circles))
}

struct Found<'a> {
    ws: &'a Workspace,
    files: &'a [File],
    hit: &'a [bool],
    label: &'a dyn Fn(usize) -> &'a str,
    between: Uses<'a>,
    packages: Uses<'a>,
    out: Uses<'a>,
    back: Uses<'a>,
}

impl Found<'_> {
    fn place(&self, u: &Use) -> String {
        format!("{}:{}", self.ws.shown(&self.files[u.at.0].path), u.at.1)
    }

    fn tail(&self, u: &Use) -> String {
        let tests = if u.only_tests { ", only tests" } else { "" };
        format!("{} {}{tests}, first at {}", u.times, if u.times == 1 { "use" } else { "uses" }, self.place(u))
    }

    fn data(&self, uses: &Uses) -> Vec<Value> {
        let one = |((a, b), u): (&(&str, &str), &Use)| {
            let mut v = json!({"to": b, "uses": u.times, "file": self.ws.shown(&self.files[u.at.0].path), "line": u.at.1, "only_tests": u.only_tests});
            if !a.is_empty() {
                v["from"] = json!(a);
            }
            v
        };
        uses.iter().map(one).collect()
    }
}

fn answer(f: &Found, asked: bool, only_circles: bool) -> Value {
    let mut text: Vec<String> = Vec::new();
    let mut list = |title: &str, lines: Vec<String>, none: &str, what: &str| {
        if lines.is_empty() && none.is_empty() {
            return;
        }
        text.push(title.into());
        let n = lines.len();
        text.extend(lines.into_iter().take(LISTED).map(|l| format!("  {l}")));
        if n > LISTED {
            text.push(format!("  … and {} more {what}", n - LISTED));
        } else if n == 0 {
            text.push(format!("  {none}"));
        }
        text.push(String::new());
    };
    if asked && !only_circles {
        for (title, uses) in [("It uses:", &f.out), ("It is used by:", &f.back)] {
            let mut all: Vec<_> = uses.iter().collect();
            all.sort_by_key(|(_, u)| std::cmp::Reverse(u.times));
            list(title, all.iter().map(|((_, p), u)| format!("{p}  {}", f.tail(u))).collect(), "nothing else in the project", "packages");
        }
    } else if !only_circles {
        list("Modules:", f.between.iter().map(|((a, b), u)| format!("{a} -> {b}  {}", f.tail(u))).collect(), "", "uses");
        let mut by: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for ((a, b), u) in &f.packages {
            by.entry(a).or_default().push(if u.only_tests { format!("{b} (tests)") } else { (*b).to_owned() });
        }
        list("Packages:", by.into_iter().map(|(a, b)| format!("{a} -> {}", b.join(", "))).collect(), "", "packages");
    }
    let here: BTreeSet<&str> = (0..f.files.len()).filter(|i| f.hit[*i]).map(|i| (f.label)(i)).collect();
    let ways: Vec<Vec<&str>> = circles(&f.packages).into_iter().filter(|w| !asked || w.iter().any(|p| here.contains(p))).collect();
    let mut tangled = Vec::new();
    let mut lines = Vec::new();
    for way in &ways {
        let places: Vec<String> = (0..way.len()).map(|i| f.place(&f.packages[&(way[i], way[(i + 1) % way.len()])])).collect();
        lines.push(format!("{}  {}", way.iter().chain(&way[..1]).copied().collect::<Vec<_>>().join(" -> "), places.join(", ")));
        tangled.push(json!({"members": way, "places": places}));
    }
    list("Packages that need each other:", lines, "", "circles");
    if ways.is_empty() {
        text.push(if asked { "Nothing here is part of a circle.".into() } else { "No packages need each other.".into() });
    }
    let mut data = if asked {
        json!({"uses": f.data(&f.out), "used_by": f.data(&f.back)})
    } else {
        json!({"modules": f.data(&f.between), "packages": f.data(&f.packages)})
    };
    data["circles"] = json!(tangled);
    // `--cycles` is a question that CI can ask.
    json!({"ok": !only_circles || ways.is_empty(), "text": text.join("\n").trim_end(), "data": data})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(files: &[(&str, &str)], args: &[&str]) -> (Vec<String>, bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        for (name, text) in files {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let ws = Workspace::new(root.clone(), None);
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let v = run(&ws, &root, &args).unwrap();
        (v["text"].as_str().unwrap().lines().map(str::to_owned).collect(), v["ok"] == json!(true))
    }

    const FILES: &[(&str, &str)] = &[
        ("src/main/java/a/Cart.java", "package a;\n\nimport b.Tax;\nimport java.util.List;\n\npublic class Cart {\n  Tax t = new Tax(); // c.Shop\n}\n"),
        ("src/main/kotlin/b/Tax.kt", "package b\n\nimport c.d.*\n\nclass Tax { val s = \"a.Cart\"; fun f() = round(1) }\nfun <T> List<T>.sum(): Int = 0\n"),
        ("src/main/java/c/d/Round.java", "package c.d;\nclass Round { static int f() { return a.Cart.x; } }\n"),
        ("src/main/kotlin/c/d/Fun.kt", "package c.d\nfun round(n: Int) = n\n"),
        ("src/test/java/b/TaxTest.java", "package b;\nimport e.Only;\nclass TaxTest { Only o; }\n"),
        ("src/main/java/e/Only.java", "package e;\nimport static b.Tax.VALUE;\npublic class Only {}\n"),
    ];

    #[test]
    fn packages_use_what_they_name() {
        let (text, ok) = ask(FILES, &[]);
        assert_eq!(
            text,
            [
                "Packages:", "  a -> b", "  b -> c.d, e (tests)", "  c.d -> a", "  e -> b", "", "Packages that need each other:",
                "  a -> b -> c.d -> a  src/main/java/a/Cart.java:7, src/main/kotlin/b/Tax.kt:5, src/main/java/c/d/Round.java:2",
            ]
        );
        assert!(ok);
        assert!(!ask(FILES, &["--cycles"]).1);
    }

    #[test]
    fn one_package_or_file_can_be_asked_about() {
        let expected = ["It uses:", "  c.d  1 use, first at src/main/kotlin/b/Tax.kt:5", "", "It is used by:", "  a  2 uses, first at src/main/java/a/Cart.java:7", "  e  1 use, first at src/main/java/e/Only.java:2"];
        assert_eq!(ask(FILES, &["src/main/kotlin/b/Tax.kt"]).0[..6], expected);
        let (text, _) = ask(FILES, &["c", "--depth", "1"]);
        assert_eq!(text[..5], ["It uses:", "  a  1 use, first at src/main/java/c/d/Round.java:2", "", "It is used by:", "  b  1 use, first at src/main/kotlin/b/Tax.kt:5"]);
    }

    #[test]
    fn declarations_are_told_from_receivers() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("A.kt");
        std::fs::write(&p, "package p\nfun <T : Any> Map<String, List<T>>?.first(x: Int) {\n  val inner = 1\n}\nval String.size: Int get() = 1\ndata class Two(val a: Int)\n@A(\"class X\") object Three\n").unwrap();
        assert_eq!(read(p, "A.kt", 0).unwrap().declared, ["first", "size", "Two", "Three"]);
    }
}
