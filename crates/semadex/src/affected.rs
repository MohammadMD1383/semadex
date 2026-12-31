//! The tests of a Java or Kotlin project that can notice a change: backwards through all that uses the
//! changed declarations, the nearest tests first.

use crate::error::{Error, Result};
use crate::graph::{At, Decl, Graph, Kind};
use crate::history::{base_of, changed, git};
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// So many classes in the text; the data has all.
const LISTED: usize = 40;
/// So many tests in one command; more are run with their whole class.
const NAMED: usize = 12;
/// So many classes in one command; for more, all tests of their module are run.
const CLASSES: usize = 25;

const USAGE: &str = "usage: affected-tests [FILE[:LINE]..] [--since COMMIT]";

/// The lines that are not as in `base`, from 0. A place where lines are gone counts as the lines around it.
pub fn changed_lines(root: &Path, path: &Path, base: &str) -> Result<Vec<(u32, u32)>> {
    let Some(hunks) = hunks(root, path, base)? else {
        return Ok(vec![(0, u32::MAX)]);
    };
    Ok(hunks.into_iter().map(|(from, n)| if n == 0 { (from.saturating_sub(1), from) } else { (from - 1, from + n - 2) }).collect())
}

/// Where a file differs from `base`: a line counted from 1, and how many there are (none where
/// some were removed). `None` for a file that is new and that git doesn't have yet.
pub fn hunks(root: &Path, path: &Path, base: &str) -> Result<Option<Vec<(u32, u32)>>> {
    let shown = path.strip_prefix(root).unwrap_or(path).display().to_string();
    let diff = git(root, &["diff", "-U0", "--no-ext-diff", "--no-color", &base_of(root, base)?, "--", &shown])?;
    if diff.is_empty() {
        return Ok(None);
    }
    let hunk = |l: &str| {
        let new = l.strip_prefix("@@ ")?.split(' ').nth(1)?.strip_prefix('+')?;
        let (from, n) = new.split_once(',').unwrap_or((new, "1"));
        Some((from.parse().ok()?, n.parse().ok()?))
    };
    Ok(Some(diff.lines().filter_map(hunk).collect()))
}

fn is_test(g: &Graph, d: usize) -> bool {
    let decl = &g.decls[d];
    // `@Test`, `@ParameterizedTest`, `@TestFactory`; and the names that JUnit 3 went by.
    g.files[decl.file].tests && decl.kind == Kind::Function && (decl.annotations().any(|a| a.contains("Test") && !matches!(a, "TestOnly" | "VisibleForTesting" | "BeforeTest" | "AfterTest" | "TestInstance")) || matches!(decl.annotations().next(), Some("Property" | "Example" | "Theory" | "Scenario" | "Benchmark")) || (decl.name.starts_with("test") && decl.annotations().next().is_none() && decl.parent.is_some() && !decl.says("private") && !decl.says("static")))
}

/// Tests that are written as code of their class, as with Kotest and Spek.
fn is_spec(g: &Graph, d: usize) -> bool {
    let decl = &g.decls[d];
    g.files[decl.file].tests && decl.kind == Kind::Type && decl.parent.is_none() && ["Test", "Tests", "Spec", "IT"].iter().any(|e| decl.name.ends_with(e))
}

struct Back<'a> {
    g: &'a Graph,
    users: Vec<Vec<usize>>,
    /// Files that import something, for what is used without its name.
    importers: Vec<Vec<usize>>,
    over: Vec<Vec<usize>>,
    of_library: HashSet<usize>,
    members: Vec<Vec<usize>>,
    /// Types that name this one before their body.
    below: Vec<Vec<usize>>,
}

impl<'a> Back<'a> {
    fn new(g: &'a Graph) -> Back<'a> {
        let n = g.decls.len();
        let mut b = Back { g, users: vec![Vec::new(); n], importers: vec![Vec::new(); n], over: vec![Vec::new(); n], of_library: HashSet::new(), members: vec![Vec::new(); n], below: vec![Vec::new(); n] };
        for u in &g.uses {
            match u.by {
                Some(by) => {
                    b.users[u.of].push(by);
                    let decl = &g.decls[by];
                    if decl.kind == Kind::Type && g.decls[u.of].kind != Kind::Function && u.at > decl.at {
                        let f = &g.files[u.file];
                        if !f.text[f.offset(decl.at)..f.offset(u.at)].contains('{') {
                            // The constructor of a class means the class.
                            let of = if g.decls[u.of].kind == Kind::Constructor { g.decls[u.of].parent.unwrap_or(u.of) } else { u.of };
                            b.below[of].push(by);
                        }
                    }
                }
                None => b.importers[u.of].push(u.file),
            }
        }
        for (i, d) in g.decls.iter().enumerate() {
            if let Some(p) = d.parent {
                b.members[p].push(i);
            }
        }
        for (d, o) in &g.overrides {
            match o {
                Some(o) => b.over[*d].push(*o),
                None => {
                    b.of_library.insert(*d);
                }
            }
        }
        b.of_library.extend((0..n).filter(|d| b.over[*d].is_empty() && (g.decls[*d].says("override") || g.decls[*d].annotations().any(|a| a == "Override"))));
        b
    }

    /// What can behave in another way when this one does.
    fn users(&self, d: usize) -> Vec<usize> {
        let decl = &self.g.decls[d];
        let mut out = self.users[d].clone();
        // Who calls what it overrides may reach it.
        out.extend(&self.over[d]);
        // Called by a library, by a sign such as `+`, or whenever an object is made: seen by who has the object.
        let quietly = self.of_library.contains(&d) || decl.kind == Kind::Constructor || decl.says("operator") || decl.name.starts_with("component");
        if let Some(p) = decl.parent.filter(|_| quietly) {
            out.push(p);
        } else if decl.says("operator") {
            out.extend(self.importers[d].iter().flat_map(|f| &self.g.of_file[*f]));
            out.extend(&self.g.of_file[decl.file]);
        }
        // Set up and torn down around each test of the class, or a rule for them.
        if let Some(p) = decl.parent.filter(|_| self.g.files[decl.file].tests && !is_test(self.g, d))
            && decl.annotations().any(|a| ["Before", "After", "Rule", "Mock", "Spy", "Inject", "Autowired", "TempDir", "ClassRule", "Register", "MethodSource"].iter().any(|s| a.contains(s)))
        {
            out.push(p);
        }
        out
    }

    /// Whether it is worked out when its class is loaded. If that fails, so does all that touches the class.
    fn at_load(&self, d: usize) -> bool {
        let decl = &self.g.decls[d];
        let f = &self.g.files[decl.file];
        decl.kind == Kind::Value && self.of_class(d) && f.text[f.offset(decl.at)..f.offset(decl.to)].contains('=')
    }

    /// Whether it is there without an object: static, or in an object of Kotlin.
    fn of_class(&self, d: usize) -> bool {
        let decl = &self.g.decls[d];
        decl.says("static") || decl.parent.is_some_and(|p| self.g.decls[p].says("object"))
    }

    /// How far each declaration is from `from`.
    fn reached(&self, from: &[usize]) -> BTreeMap<usize, usize> {
        let mut far: BTreeMap<usize, usize> = from.iter().map(|d| (*d, 0)).collect();
        let mut todo: VecDeque<usize> = from.iter().copied().collect();
        while let Some(d) = todo.pop_front() {
            let n = far[&d] + 1;
            let mut users = self.users(d);
            // A change of its own value reaches those that read it.
            if n > 1 && self.at_load(d) {
                let class = self.g.decls[d].parent;
                users.extend(class);
                users.extend(class.into_iter().flat_map(|c| &self.members[c]).copied().filter(|m| self.of_class(*m)));
            }
            for u in users {
                if let std::collections::btree_map::Entry::Vacant(e) = far.entry(u) {
                    e.insert(n);
                    todo.push_back(u);
                }
            }
        }
        far
    }
}

/// `--tests` for Gradle, `-Dtest` for Maven, in the module of the file.
fn command(ws: &Workspace, g: &Graph, module: &str, set: &str, classes: &[&Class]) -> Vec<String> {
    let dir = if module == "." { ws.root.clone() } else { ws.root.join(module) };
    let name = |c: &Class| {
        let package = &g.files[g.decls[c.decl].file].package;
        let inner = g.title(c.decl).replace('.', "$");
        if package.is_empty() { inner } else { format!("{package}.{inner}") }
    };
    if dir.join("pom.xml").exists() {
        // Maven has its own meaning for other signs.
        let plain = |c: &Class| c.tests.iter().all(|(t, _)| g.decls[*t].name.chars().all(|x| x.is_alphanumeric() || x == '_'));
        let tests: Vec<String> = classes.iter().map(|c| if c.whole || c.tests.len() > NAMED || !plain(c) { name(c) } else { format!("{}#{}", name(c), c.tests.iter().map(|(t, _)| g.decls[*t].name.as_str()).collect::<Vec<_>>().join("+")) }).collect();
        let mut all = vec![maven(ws)];
        if module != "." {
            all.extend(["-pl", module, "-am"].map(str::to_owned));
        }
        all.push("test".into());
        if classes.len() <= CLASSES {
            all.extend((module != ".").then(|| "-Dsurefire.failIfNoSpecifiedTests=false".to_owned()));
            all.push(format!("-Dtest={}", tests.join(",")));
        }
        return all;
    }
    let mut all = vec![gradle(ws), if module == "." { set.to_owned() } else { format!(":{}:{set}", module.replace('/', ":")) }];
    for c in classes.iter().filter(|_| classes.len() <= CLASSES) {
        if c.whole || c.tests.len() > NAMED {
            all.extend(["--tests".to_owned(), name(c)]);
        } else {
            all.extend(c.tests.iter().flat_map(|(t, _)| ["--tests".to_owned(), format!("{}.{}", name(c), g.decls[*t].name)]));
        }
    }
    all
}

pub fn maven(ws: &Workspace) -> String {
    #[cfg(windows)]
    if ws.root.join("mvnw.cmd").exists() {
        return "./mvnw.cmd".into();
    }
    if ws.root.join("mvnw").exists() { "./mvnw" } else { "mvn" }.into()
}

pub fn gradle(ws: &Workspace) -> String {
    #[cfg(windows)]
    if ws.root.join("gradlew.bat").exists() {
        return "./gradlew.bat".into();
    }
    if ws.root.join("gradlew").exists() { "./gradlew" } else { "gradle" }.into()
}

/// As one would write it in a shell.
fn written(command: &[String]) -> String {
    let quoted = |s: &String| if s.contains(|c: char| c.is_whitespace() || "$()`&*#'\"".contains(c)) { format!("'{}'", s.replace('\'', "'\\''")) } else { s.clone() };
    command.iter().map(quoted).collect::<Vec<_>>().join(" ")
}

/// The commands for all tests that can notice changes of these lines.
pub fn commands(ws: &Workspace, changes: &[(PathBuf, Vec<(u32, u32)>)]) -> Result<Vec<Vec<String>>> {
    let g = Graph::of(ws)?;
    let (from, _) = starts(ws, &g, changes, false);
    let back = Back::new(&g);
    Ok(by_task(ws, &g, &classes(&g, &back, &back.reached(&from))))
}

/// One command for each task that has some.
fn by_task(ws: &Workspace, g: &Graph, all: &[Class]) -> Vec<Vec<String>> {
    let mut by: BTreeMap<(String, &str), Vec<&Class>> = BTreeMap::new();
    for c in all {
        let f = &g.files[g.decls[c.decl].file];
        by.entry((ws.project_of(&f.path).unwrap_or_else(|| ".".into()), task_of(&f.shown))).or_default().push(c);
    }
    by.iter().map(|((module, set), classes)| command(ws, g, module, set, classes)).collect()
}

/// The Gradle task of a source set: `test` for `src/test`, `jvmTest` for `src/jvmTest`, `integrationTest` for its own.
pub fn task_of(shown: &str) -> &str {
    match shown.split('/').skip_while(|p| *p != "src").nth(1) {
        Some("commonTest") => "jvmTest",
        Some(set) if set != "test" && !set.starts_with("test") => set,
        _ => "test",
    }
}

/// A class with tests.
struct Class {
    decl: usize,
    /// Each with how far it is from the change.
    tests: Vec<(usize, usize)>,
    /// All it has.
    whole: bool,
    near: usize,
}

pub fn run(ws: &Workspace, cwd: &Path, args: &[String]) -> Result<Value> {
    let (mut asked, mut base) = (Vec::new(), None);
    let mut left = args.iter();
    while let Some(a) = left.next() {
        match a.as_str() {
            "--since" => base = Some(left.next().ok_or_else(|| Error::usage(USAGE))?.as_str()),
            o if o.starts_with('-') => return Err(Error::usage(USAGE)),
            a => asked.push(a),
        }
    }
    // Files with the lines that matter; all of it without a line.
    let mut changes: Vec<(PathBuf, Vec<(u32, u32)>)> = Vec::new();
    if asked.is_empty() {
        for f in changed(&ws.root, base.unwrap_or("HEAD"))? {
            let lines = changed_lines(&ws.root, &f, base.unwrap_or("HEAD"))?;
            changes.push((f, lines));
        }
    }
    for a in &asked {
        let (path, line) = match a.rsplit_once(':').and_then(|(p, l)| Some((p, l.parse::<u32>().ok()?))) {
            Some((p, l)) => (p, Some(l.saturating_sub(1))),
            None => (*a, None),
        };
        let path = crate::platform::canonical(&cwd.join(path)).map_err(|_| Error::not_found(format!("no such file: {path}")))?;
        let lines = match (line, base) {
            (Some(l), _) => vec![(l, l)],
            (None, Some(base)) => changed_lines(&ws.root, &path, base)?,
            (None, None) => vec![(0, u32::MAX)],
        };
        changes.push((path, lines));
    }
    let what = if asked.is_empty() { format!("what changed since {}", base.unwrap_or("the last commit")) } else { asked.join(", ") };
    if changes.is_empty() {
        return Ok(json!({"ok": true, "text": format!("Nothing changed since {}.", base.unwrap_or("the last commit")), "data": {"tests": 0, "classes": []}}));
    }
    Ok(tell(ws, &Graph::of(ws)?, &changes, !asked.is_empty() && base.is_none(), &what))
}

/// `named`: the places are those of a question, and not of a change.
fn tell(ws: &Workspace, g: &Graph, changes: &[(PathBuf, Vec<(u32, u32)>)], named: bool, what: &str) -> Value {
    let (from, unknown) = starts(ws, g, changes, named);
    let back = Back::new(g);
    let far = back.reached(&from);
    let all = classes(g, &back, &far);
    let total = (0..g.decls.len()).filter(|d| is_test(g, *d)).count();
    answer(ws, g, &all, total, what, &unknown)
}

/// The declarations that changes are in, and changed files that say nothing about code.
fn starts(ws: &Workspace, g: &Graph, changes: &[(PathBuf, Vec<(u32, u32)>)], named: bool) -> (Vec<usize>, Vec<String>) {
    let mut from = HashSet::new();
    let mut unknown = Vec::new();
    for (path, lines) in changes {
        let Some(file) = g.files.iter().position(|f| f.path == *path) else {
            // Read by name, such as `"/carts.json"` in a test.
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let mut any = false;
            for (n, f) in g.files.iter().enumerate() {
                for (i, _) in f.text.match_indices(&name) {
                    any = true;
                    from.extend(g.around(n, f.at(i)));
                }
            }
            if !any && !matches!(path.extension().and_then(|e| e.to_str()), Some("md" | "txt" | "adoc")) {
                unknown.push(ws.shown(path));
            }
            continue;
        };
        let f = &g.files[file];
        for &(first, last) in lines {
            for n in first..=last.min(f.text.lines().count() as u32) {
                let line = f.line(n);
                let code = line.trim();
                let comment = ["//", "/*", "* ", "*/"].iter().any(|c| code.starts_with(c)) || code == "*";
                if ((code.is_empty() || comment) && !(named && first == last)) || code.starts_with("import ") || code.starts_with("package ") {
                    continue;
                }
                let start: At = (n, line.chars().take_while(|c| c.is_whitespace()).count() as u32);
                // A declaration on a part of the line, or the one around it.
                let on = g.of_file[file].iter().copied().filter(|d| g.decls[*d].at.0 == n);
                from.extend(on);
                from.extend(g.around(file, start));
            }
        }
    }
    // A closing bracket of a class is no change of it, as long as something in it changed too.
    let only: Vec<usize> = from.iter().copied().filter(|d| !(g.decls[*d].kind == Kind::Type && from.iter().any(|o| g.decls[*o].parent == Some(*d)))).collect();
    let mut from: Vec<usize> = only;
    from.sort_unstable();
    (from, unknown)
}

fn classes(g: &Graph, back: &Back, far: &BTreeMap<usize, usize>) -> Vec<Class> {
    let mut found: BTreeMap<usize, Class> = BTreeMap::new();
    let mut add = |class: usize, test: Option<usize>, n: usize| {
        let c = found.entry(class).or_insert(Class { decl: class, tests: Vec::new(), whole: false, near: n });
        c.near = c.near.min(n);
        match test {
            Some(t) if !c.tests.iter().any(|(x, _)| *x == t) => c.tests.push((t, n)),
            Some(_) => {}
            None => c.whole = true,
        }
    };
    for (&d, &n) in far {
        let decl: &Decl = &g.decls[d];
        if !g.files[decl.file].tests {
            continue;
        }
        if is_test(g, d) {
            // Those of an abstract class run in the classes below it.
            let own = decl.parent.unwrap_or(d);
            for class in concrete(g, back, own) {
                add(class, Some(d), n);
            }
        } else if decl.kind == Kind::Type {
            let tests: Vec<usize> = back.members[d].iter().copied().filter(|m| is_test(g, *m)).collect();
            for class in concrete(g, back, d) {
                for t in &tests {
                    add(class, Some(*t), n);
                }
            }
            if tests.is_empty() && is_spec(g, d) && !decl.says("abstract") && !back.members[d].iter().any(|m| g.decls[*m].kind == Kind::Type) {
                add(d, None, n);
            }
        }
    }
    let mut all: Vec<Class> = found.into_values().collect();
    for c in &mut all {
        c.tests.sort_by_key(|(t, n)| (*n, g.decls[*t].file, g.decls[*t].at));
        let has = back.members[c.decl].iter().filter(|m| is_test(g, **m)).count();
        c.whole |= has > 1 && c.tests.iter().filter(|(t, _)| g.decls[*t].parent == Some(c.decl)).count() == has;
    }
    all.sort_by_key(|c| (c.near, g.files[g.decls[c.decl].file].shown.clone(), g.decls[c.decl].at));
    all
}

/// The class itself, or those that extend it if it can't run.
fn concrete(g: &Graph, back: &Back, class: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut met = HashSet::from([class]);
    let mut todo = vec![class];
    while let Some(c) = todo.pop() {
        let decl = &g.decls[c];
        if !decl.says("abstract") && !decl.says("interface") {
            out.push(c);
        }
        todo.extend(back.below[c].iter().copied().filter(|b| met.insert(*b)));
    }
    out
}

fn answer(ws: &Workspace, g: &Graph, all: &[Class], total: usize, what: &str, unknown: &[String]) -> Value {
    let tests: HashSet<usize> = all.iter().flat_map(|c| c.tests.iter().map(|(t, _)| *t)).collect();
    let mut text = Vec::new();
    let specs = all.iter().filter(|c| c.tests.is_empty()).count();
    let counted = match (tests.len(), specs) {
        (0, 0) => "No test".to_owned(),
        (n, 0) => format!("{n} of {total} tests"),
        (0, s) => format!("{s} test {}", if s == 1 { "class" } else { "classes" }),
        (n, s) => format!("{n} of {total} tests and {s} more test {}", if s == 1 { "class" } else { "classes" }),
    };
    text.push(format!("{counted} can notice {what}{}", if all.is_empty() { "." } else { ", the nearest first:" }));
    let mut data = Vec::new();
    for (i, c) in all.iter().enumerate() {
        let d = &g.decls[c.decl];
        let (path, line) = (&g.files[d.file].shown, d.at.0 + 1);
        let names: Vec<&str> = c.tests.iter().map(|(t, _)| g.decls[*t].name.as_str()).collect();
        if i < LISTED {
            let some = if c.whole { if names.is_empty() { String::new() } else { format!("all {}", names.len()) } } else { names.iter().take(6).copied().collect::<Vec<_>>().join(", ") + &if names.len() > 6 { format!(" and {} more", names.len() - 6) } else { String::new() } };
            text.push(format!("  {path}:{line} {}  {some}", g.title(c.decl)).trim_end().to_owned());
        }
        data.push(json!({"path": path, "line": line, "class": g.title(c.decl), "tests": names, "all": c.whole, "distance": c.near}));
    }
    if all.len() > LISTED {
        text.push(format!("  … and {} more classes", all.len() - LISTED));
    }
    let commands: Vec<String> = by_task(ws, g, all).iter().map(|c| written(c)).collect();
    if !commands.is_empty() {
        text.push("Run them:".into());
        let short = |c: &String| if c.len() > 600 { format!("{}… (all of it with --json)", c.chars().take(600).collect::<String>()) } else { c.clone() };
        text.extend(commands.iter().map(|c| format!("  {}", short(c))));
    }
    if !unknown.is_empty() {
        let more = if unknown.len() > 5 { format!(" and {} more", unknown.len() - 5) } else { String::new() };
        text.push(format!("Not known what these change: {}{more}", unknown[..unknown.len().min(5)].join(", ")));
    }
    json!({"ok": true, "text": text.join("\n"), "data": {"tests": tests.len(), "of": total, "classes": data, "commands": commands, "unknown": unknown}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::sample;

    const SHOP: &str = "package a;
class §Shop {
  static int §limit = most();
  static int §most() { return 1; }
  int §total() { return tax(); }

  int §tax() { return 2; }
  int §other() { return 3; }
  @Override public String §toString() { return null; }
  static int §rate() { return 4; }
}
";
    const TEST: &str = "package a;
class §ShopTest {
  @Test void §near() { new Shop().tax(); }
  @Test void §far() { new Shop().total(); }
  @Test void §apart() { other(); }
  @Test void §rated() { rate(); }
}
";

    /// `class.test` for each, nearest first, and the commands.
    fn ask(files: &[(&str, &str)], build: &str, line: u32) -> (Vec<String>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        let g = sample::graph(&root, files);
        std::fs::write(root.join(build), "").unwrap();
        let v = tell(&Workspace::new(root.clone(), None), &g, &[(g.files[0].path.clone(), vec![(line - 1, line - 1)])], true, "it");
        let of = |c: &Value| -> Vec<String> { c["tests"].as_array().unwrap().iter().map(|t| format!("{}.{}", c["class"].as_str().unwrap(), t.as_str().unwrap())).collect() };
        (v["data"]["classes"].as_array().unwrap().iter().flat_map(of).collect(), v["data"]["commands"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_owned()).collect())
    }

    #[test]
    fn tests_are_found_through_all_that_calls_a_function() {
        let files = [("src/main/java/a/Shop.java", SHOP), ("src/test/java/a/ShopTest.java", TEST)];
        let (tests, commands) = ask(&files, "build.gradle", 7);
        assert_eq!(tests, ["ShopTest.near", "ShopTest.far"]);
        assert_eq!(commands, ["gradle test --tests a.ShopTest.near --tests a.ShopTest.far"]);
        assert_eq!(ask(&files, "pom.xml", 8), (vec!["ShopTest.apart".to_owned()], vec!["mvn test '-Dtest=a.ShopTest#apart'".to_owned()]));
        // Between two members it is the class that is meant.
        assert_eq!(ask(&files, "pom.xml", 6).0, ["ShopTest.near", "ShopTest.far"]);
    }

    #[test]
    fn what_runs_without_a_call_reaches_all_that_have_the_object() {
        let files = [("src/main/java/a/Shop.java", SHOP), ("src/test/java/a/ShopTest.java", TEST)];
        // `toString`, by whatever prints it.
        assert_eq!(ask(&files, "pom.xml", 9).0, ["ShopTest.near", "ShopTest.far"]);
        // What a static field is worked out with: also those that use only another static member.
        let mut all = ask(&files, "pom.xml", 4).0;
        all.sort();
        assert_eq!(all, ["ShopTest.far", "ShopTest.near", "ShopTest.rated"]);
    }

    #[test]
    fn tests_of_an_abstract_class_run_in_those_below_it() {
        let base = "package a;
abstract class §Base { @Test void §works() { new Shop().tax(); } }
class §OneTest extends Base { }
";
        let files = [("src/main/java/a/Shop.java", SHOP), ("src/test/java/a/Base.java", base)];
        assert_eq!(ask(&files, "build.gradle", 7), (vec!["OneTest.works".to_owned()], vec!["gradle test --tests a.OneTest.works".to_owned()]));
    }
}
