//! Which lines of Java and Kotlin the tests run. The tests run as the project's own build runs them, with
//! JaCoCo's agent added from outside, so that nothing in the project has to be set up for it.

use crate::affected::{self, changed_lines, commands};
use crate::error::{Error, Result};
use crate::history::changed;
use crate::install::download;
use crate::session;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

/// So many files are printed; the data has all.
const PRINTED: usize = 40;
const RANGES: usize = 30;
/// Lines of a failed build that are shown.
const TAIL: usize = 30;
/// So many packages are named to the agent; for more it looks at all classes.
const PACKAGES: usize = 200;

/// The second has the same files, for when the first has had enough of this address.
const MAVEN_CENTRAL: [&str; 2] = ["https://repo.maven.apache.org/maven2", "https://maven-central.storage-download.googleapis.com/maven2"];
const AGENT: Jar = Jar { name: "org.jacoco.agent", of: "runtime", sum: "37ae2f374ad77e85c59c6e5b46565226c3ac3cb460ac19de0bcb844ac2f43e33" };
const READER: Jar = Jar { name: "org.jacoco.cli", of: "nodeps", sum: "1f2a806225623fbd9f53d1ee0e42a6975323de0adebe01c12fc464ed147d756a" };
const VERSION: &str = "0.8.16";

/// Where builds put compiled classes that are not of tests, in the folder of a module.
const CLASSES: &[&str] = &[
    "target/classes",
    "build/classes/java/main",
    "build/classes/kotlin/main",
    "build/classes/kotlin/jvm/main",
    "build/classes/java/jvmMain",
    "build/tmp/kotlin-classes/debug",
    "build/intermediates/built_in_kotlinc/debug/compileDebugKotlin/classes",
    "build/intermediates/javac/debug/compileDebugJavaWithJavac/classes",
];

const USAGE: &str = "usage: coverage [PATH..] [--since COMMIT] [--all] [-- GRADLE-OR-MAVEN-ARGS]";

/// How often each line ran.
type Lines = BTreeMap<u32, u64>;

struct Jar {
    name: &'static str,
    of: &'static str,
    sum: &'static str,
}

impl Jar {
    /// The file, from the cache of this user or Maven Central.
    fn get(&self) -> Result<PathBuf> {
        let cache = crate::platform::cache_dir().join("semadex").join("tools");
        let file = format!("{}-{VERSION}-{}.jar", self.name, self.of);
        let to = cache.join(&file);
        if self.is_right(&to) {
            return Ok(to);
        }
        std::fs::create_dir_all(&cache).map_err(|e| Error::io(cache.display(), e))?;
        let part = cache.join(format!(".{file}-{}", std::process::id()));
        let mut why = None;
        for from in MAVEN_CENTRAL {
            match download(&format!("{from}/org/jacoco/{}/{VERSION}/{file}", self.name), &part) {
                Ok(()) if self.is_right(&part) => {
                    std::fs::rename(&part, &to).map_err(|e| Error::io(to.display(), e))?;
                    return Ok(to);
                }
                Ok(()) => why = Some(Error::io(&file, format!("what {from} sent has the wrong checksum"))),
                Err(e) => why = Some(e),
            }
        }
        let _ = std::fs::remove_file(&part);
        Err(why.unwrap_or_else(|| Error::internal(file)))
    }

    fn is_right(&self, file: &Path) -> bool {
        let sum = |b: Vec<u8>| Sha256::digest(b).iter().map(|b| format!("{b:02x}")).collect::<String>();
        std::fs::read(file).is_ok_and(|b| sum(b) == self.sum)
    }
}

#[derive(Default)]
struct Asked {
    paths: Vec<PathBuf>,
    since: Option<String>,
    all: bool,
    build: Vec<String>,
}

impl Asked {
    fn read(args: &[String], cwd: &Path) -> Result<Asked> {
        let mut asked = Asked::default();
        let mut left = args.iter();
        while let Some(a) = left.next() {
            match a.as_str() {
                "--since" => asked.since = Some(left.next().ok_or_else(|| Error::usage(USAGE))?.clone()),
                "--all" => asked.all = true,
                "--" => asked.build = left.by_ref().cloned().collect(),
                // The shell's own `--` is gone when nothing is before it.
                o if o.starts_with('-') => asked.build = std::iter::once(a).chain(left.by_ref()).cloned().collect(),
                p => asked.paths.push(crate::platform::canonical(&cwd.join(p)).map_err(|_| Error::not_found(format!("no such file: {p}")))?),
            }
        }
        Ok(asked)
    }
}

/// A file whose lines are counted.
struct Source {
    path: PathBuf,
    package: String,
    /// The lines that matter, from 0; all without.
    only: Option<Vec<(u32, u32)>>,
}

impl Source {
    /// The folder with its `src`.
    fn module(&self) -> PathBuf {
        let above = self.path.ancestors().filter(|a| a.file_name().is_some_and(|n| n == "src")).last();
        above.and_then(Path::parent).or(self.path.parent()).unwrap_or(&self.path).to_owned()
    }
}

/// A folder that goes away with this value.
pub struct Scratch(pub PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Scratch {
    pub fn new(what: &str) -> Result<Scratch> {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("semadex-{what}-{}-{now}", std::process::id()));
        std::fs::create_dir(&dir).map_err(|e| Error::io(dir.display(), e))?;
        Ok(Scratch(dir))
    }
}

/// The program `java`, of the JDK that is set or found.
pub fn jdk(program: &str) -> PathBuf {
    std::env::var_os("JAVA_HOME")
        .and_then(|h| crate::platform::existing_program(&Path::new(&h).join("bin").join(program)))
        .unwrap_or_else(|| program.into())
}

/// Quotes an argument for `JAVA_TOOL_OPTIONS` when it contains whitespace.
pub(crate) fn java_tool_arg(arg: &str) -> String {
    if arg.chars().any(char::is_whitespace) {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_owned()
    }
}

pub fn run(ws: &Workspace, cwd: &Path, args: &[String]) -> Result<Value> {
    let asked = Asked::read(args, cwd)?;
    let sources = sources(ws, &asked)?;
    let what = if asked.since.is_some() { "changed lines with code" } else { "lines with code" };
    if sources.is_empty() {
        return Ok(json!({"ok": true, "text": format!("no {what} in what was asked about"), "data": {"lines": 0, "ran": 0, "files": []}}));
    }
    let is_maven = ws.root.join("pom.xml").exists();
    let is_gradle = ["settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"].iter().any(|f| ws.root.join(f).exists());
    if !is_maven && !is_gradle {
        return Err(Error::usage("coverage needs a Gradle or Maven build in the project's root"));
    }

    let (agent, reader) = (AGENT.get()?, READER.get()?);
    let scratch = Scratch::new("coverage")?;
    let counts = scratch.0.join("counts.exec");
    let agent = format!("-javaagent:{}=destfile={},append=true{}", agent.display(), counts.display(), included(&sources));

    let some = !asked.all && (!asked.paths.is_empty() || asked.since.is_some());
    let mut to_run = if some {
        let changes: Vec<_> = sources.iter().map(|s| (s.path.clone(), s.only.clone().unwrap_or_else(|| vec![(0, u32::MAX)]))).collect();
        commands(ws, &changes)?
    } else if is_maven {
        vec![vec![affected::maven(ws), "test".into()]]
    } else {
        let mut all = vec![affected::gradle(ws)];
        all.extend(gradle_tasks(ws));
        vec![all]
    };
    let none = to_run.is_empty();
    if none {
        // Without classes nobody knows which lines have code.
        to_run.push(if is_maven { vec![affected::maven(ws), "compile".into()] } else { vec![affected::gradle(ws), "classes".into()] });
    }
    let begin = SystemTime::now();
    let mut output = String::new();
    let mut built = true;
    for c in &to_run {
        let mut p = if is_maven { maven(ws, c, &agent) } else { gradle(ws, c, &agent, &scratch.0)? };
        p.args(&asked.build).current_dir(&ws.root).stdin(Stdio::null()).env("NO_COLOR", "1").env("TERM", "dumb");
        let out = p.output().map_err(|e| Error::io(&c[0], e))?;
        built &= out.status.success();
        output += &String::from_utf8_lossy(&out.stdout);
        output += &String::from_utf8_lossy(&out.stderr);
    }
    if !built || (!none && !counts.exists()) {
        let lines: Vec<&str> = output.lines().filter(|l| !l.starts_with("Picked up ")).collect();
        let why = if built { "no test ran" } else { "the build failed, so there is nothing to tell" };
        let last = lines[lines.len().saturating_sub(TAIL)..].join("\n");
        return Ok(json!({"ok": false, "text": format!("{why}:\n{last}"), "data": {"files": []}}));
    }
    let files = count(&reader, &counts, &sources, &scratch.0)?;
    let failed = failed(&sources, ws, begin);
    let mut v = told(ws, &files, what, &failed);
    if none {
        v["text"] = json!(format!("No test can reach this.\n{}", v["text"].as_str().unwrap_or("")));
    }
    Ok(v)
}

/// The files that were asked about, those of tests left out.
fn sources(ws: &Workspace, asked: &Asked) -> Result<Vec<Source>> {
    let mut lines: HashMap<PathBuf, Vec<(u32, u32)>> = HashMap::new();
    if let Some(since) = &asked.since {
        for f in changed(&ws.root, since)? {
            let l = changed_lines(&ws.root, &f, since)?;
            lines.insert(f, l);
        }
    }
    let mut out = Vec::new();
    for path in ws.source_files() {
        let is_asked = asked.paths.is_empty() || asked.paths.iter().any(|p| path.starts_with(p));
        let is_code = path.extension().is_some_and(|e| e == "java" || e == "kt");
        let only = lines.remove(&path);
        if !is_asked || !is_code || crate::dependencies::of_tests(&ws.shown(&path)) || (asked.since.is_some() && only.is_none()) {
            continue;
        }
        let Ok(text) = session::read(&path) else { continue };
        out.push(Source { package: crate::stubs::package_of(&text), path, only });
    }
    Ok(out)
}

/// What the agent looks at: only the packages in question, not libraries and the build itself.
fn included(sources: &[Source]) -> String {
    let packages: BTreeSet<&str> = sources.iter().map(|s| s.package.as_str()).collect();
    let mut kept: Vec<&str> = Vec::new();
    for p in packages {
        if !kept.iter().any(|k| p.strip_prefix(k).is_some_and(|r| r.starts_with('.'))) {
            kept.push(p);
        }
    }
    if kept.contains(&"") || kept.len() > PACKAGES {
        return String::new();
    }
    format!(",includes={}", kept.iter().map(|p| format!("{p}.*")).collect::<Vec<_>>().join(":"))
}

/// `test`, and `jvmTest` of multiplatform modules.
pub fn gradle_tasks(ws: &Workspace) -> BTreeSet<String> {
    let of = |f: &PathBuf| {
        let shown = ws.shown(f);
        let task = affected::task_of(&shown);
        (crate::dependencies::of_tests(&shown) && matches!(task, "test" | "jvmTest")).then(|| task.to_owned())
    };
    let mut all: BTreeSet<String> = ws.source_files().iter().filter_map(of).collect();
    if all.is_empty() {
        all.insert("test".into());
    }
    all
}

fn maven(ws: &Workspace, command: &[String], agent: &str) -> Command {
    let mut c = crate::platform::command(&command[0], Some(&ws.root));
    // Tests get the agent wherever they are started; what the project sets for them stays as it is.
    c.args(&command[1..]).args(["-B", "-q", "-Dmaven.test.failure.ignore=true"]);
    let before = std::env::var("JAVA_TOOL_OPTIONS").unwrap_or_default();
    c.env("JAVA_TOOL_OPTIONS", format!("{before} {}", java_tool_arg(agent)).trim());
    // Two of them would count for each other. Without its own, the project may have no `argLine` to refer to.
    let poms = session::walk(&ws.root, |p| p.ends_with("pom.xml"));
    let texts: Vec<String> = poms.iter().filter_map(|p| session::read(p).ok()).collect();
    if texts.iter().any(|t| t.contains("jacoco-maven-plugin")) {
        c.arg("-Djacoco.skip=true");
        if !texts.iter().any(|t| t.split("<properties>").skip(1).any(|p| p.split("</properties>").next().is_some_and(|p| p.contains("<argLine>")))) {
            c.arg("-DargLine=");
        }
    }
    c
}

fn gradle(ws: &Workspace, command: &[String], agent: &str, scratch: &Path) -> Result<Command> {
    let script = scratch.join("coverage.gradle");
    // The project's own JaCoCo would count the same classes a second time.
    let text = format!(
        "gradle.taskGraph.whenReady {{ graph ->\n  graph.allTasks.findAll {{ it instanceof Test }}.each {{ t ->\n    \
         t.extensions.findByName('jacoco')?.enabled = false\n    t.jvmArgs({})\n    t.ignoreFailures = true\n  }}\n}}\n",
        quoted(agent)
    );
    std::fs::write(&script, text).map_err(|e| Error::io(script.display(), e))?;
    let mut c = crate::platform::command(&command[0], Some(&ws.root));
    c.arg("--init-script").arg(&script).args(["--console=plain", "--continue", "--no-configuration-cache", "-Dorg.gradle.daemon.idletimeout=600000"]).args(&command[1..]);
    Ok(c)
}

/// A text of Groovy that means itself.
pub fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Has JaCoCo compare the counts with the classes, module by module: a class may be in several.
fn count(reader: &Path, counts: &Path, sources: &[Source], scratch: &Path) -> Result<BTreeMap<PathBuf, Lines>> {
    let mut modules: BTreeMap<PathBuf, Vec<&Source>> = BTreeMap::new();
    for s in sources {
        modules.entry(s.module()).or_default().push(s);
    }
    let java = jdk("java");
    let mut files: BTreeMap<PathBuf, Lines> = BTreeMap::new();
    let xml = scratch.join("report.xml");
    for (module, sources) in modules {
        let classes: Vec<PathBuf> = CLASSES.iter().map(|c| module.join(c)).filter(|c| c.is_dir()).collect();
        if classes.is_empty() {
            continue;
        }
        let mut c = crate::platform::command(&java.to_string_lossy(), None);
        c.arg("-jar").arg(reader).arg("report");
        if counts.exists() {
            c.arg(counts);
        }
        for dir in &classes {
            c.arg("--classfiles").arg(dir);
        }
        c.arg("--xml").arg(&xml).arg("--quiet").stdin(Stdio::null());
        let out = c.output().map_err(|e| Error::io(java.display(), e))?;
        if !out.status.success() {
            return Err(Error::internal(format!("JaCoCo: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        let all = read(&session::read(&xml)?);
        for s in sources {
            let name = s.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let Some(lines) = all.get(&(s.package.clone(), name)) else { continue };
            let wanted = |n: &u32| s.only.as_ref().is_none_or(|o| o.iter().any(|(a, b)| (*a..=*b).contains(&(n - 1))));
            let lines: Lines = lines.iter().filter(|(n, _)| wanted(n)).map(|(n, t)| (*n, *t)).collect();
            if !lines.is_empty() {
                files.insert(s.path.clone(), lines);
            }
        }
    }
    Ok(files)
}

/// The lines in a report of JaCoCo, by package and name of the file.
fn read(xml: &str) -> HashMap<(String, String), Lines> {
    let mut all: HashMap<(String, String), Lines> = HashMap::new();
    let (mut package, mut file) = (String::new(), None);
    for tag in xml.split('<').skip(1) {
        if let Some(t) = tag.strip_prefix("package ") {
            package = attribute(t, "name").unwrap_or_default().replace('/', ".");
        } else if let Some(t) = tag.strip_prefix("sourcefile ") {
            file = attribute(t, "name");
        } else if let (Some(t), Some(f)) = (tag.strip_prefix("line "), &file) {
            let n = |name| attribute(t, name).and_then(|n| n.parse::<u64>().ok());
            if let (Some(line @ 1..), Some(ran)) = (n("nr"), n("ci")) {
                *all.entry((package.clone(), f.clone())).or_default().entry(line as u32).or_default() += ran;
            }
        }
    }
    all
}

/// The value of `name="…"` in a tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let tag = tag.split('>').next()?;
    let at = tag.match_indices(name).find(|(i, _)| (*i == 0 || tag[..*i].ends_with(char::is_whitespace)) && tag[i + name.len()..].starts_with("=\""))?.0;
    let value = tag[at + name.len() + 2..].split('"').next()?;
    Some(value.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&"))
}

/// The tests that failed since then, as the reports of the build name them.
fn failed(sources: &[Source], ws: &Workspace, since: SystemTime) -> BTreeSet<String> {
    let mut modules: HashSet<PathBuf> = sources.iter().map(Source::module).collect();
    modules.extend(ws.source_files().into_iter().map(|path| Source { path, package: String::new(), only: None }.module()));
    let mut all = BTreeSet::new();
    for m in modules {
        for dir in ["build/test-results", "target/surefire-reports"] {
            for f in session::walk_all(&m.join(dir), |p| p.extension().is_some_and(|e| e == "xml")) {
                if f.metadata().and_then(|m| m.modified()).is_ok_and(|t| t >= since) {
                    all.extend(session::read(&f).iter().flat_map(|t| failures(t)));
                }
            }
        }
    }
    all
}

fn failures(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut test = None;
    for tag in xml.split('<').skip(1) {
        if let Some(t) = tag.strip_prefix("testcase ") {
            test = attribute(t, "classname").zip(attribute(t, "name")).map(|(c, n)| format!("{c}.{n}"));
        } else if tag.starts_with("failure") || tag.starts_with("error") {
            out.extend(test.take());
        }
    }
    out
}

/// `3-5, 9` for the lines that never ran, joined over lines without code.
fn ranges(lines: &Lines) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    let mut open = false;
    for (&n, &times) in lines {
        match out.last_mut() {
            Some(r) if open && times == 0 => r.1 = n,
            _ if times == 0 => out.push((n, n)),
            _ => {}
        }
        open = times == 0;
    }
    out
}

pub fn percent(ran: usize, all: usize) -> String {
    (ran * 1000).checked_div(all).map_or("-".into(), |n| format!("{:.1}%", n as f64 / 10.0))
}

fn told(ws: &Workspace, files: &BTreeMap<PathBuf, Lines>, what: &str, failed: &BTreeSet<String>) -> Value {
    let ran = |l: &Lines| l.values().filter(|n| **n > 0).count();
    let (all, good) = files.values().fold((0, 0), |(a, g), l| (a + l.len(), g + ran(l)));
    // Where most is missing comes first.
    let mut order: Vec<_> = files.iter().collect();
    order.sort_by_key(|(f, l)| (std::cmp::Reverse(l.len() - ran(l)), *f));
    let mut text = Vec::new();
    for (f, l) in order.iter().take(PRINTED) {
        let missing = ranges(l);
        let mut line = format!("{:>6}  {}", percent(ran(l), l.len()), ws.shown(f));
        if !missing.is_empty() {
            let some: Vec<String> = missing.iter().take(RANGES).map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect();
            let more = if missing.len() > RANGES { format!(", and {} more places", missing.len() - RANGES) } else { String::new() };
            line += &format!("  never ran: {}{more}", some.join(", "));
        }
        text.push(line);
    }
    if order.len() > PRINTED {
        text.push(format!("… and {} more files; name a file or folder, or take --json", order.len() - PRINTED));
    }
    if all == 0 {
        text.push(format!("no {what} in what was asked about"));
    } else {
        text.push(format!("\n{good} of {all} {what} ran in tests, {}", percent(good, all)));
    }
    if !failed.is_empty() {
        let some: Vec<&str> = failed.iter().take(RANGES).map(String::as_str).collect();
        let more = if failed.len() > RANGES { format!("\n… and {} more", failed.len() - RANGES) } else { String::new() };
        text.push(format!("{} tests failed, so lines may be missing here:\n{}{more}", failed.len(), some.join("\n")));
    }
    let data: Vec<Value> = order.iter().map(|(f, l)| json!({"file": ws.shown(f), "lines": l.len(), "ran": ran(l), "never_ran": ranges(l)})).collect();
    json!({"ok": failed.is_empty(), "text": text.join("\n"), "data": {"lines": all, "ran": good, "tests_passed": failed.is_empty(), "failed": failed, "files": data}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_is_read_by_package_and_file() {
        let xml = r#"<?xml version="1.0"?><report name="x"><package name="a/b"><class name="a/b/Cart" sourcefilename="Cart.kt"><method name="total" desc="()I" line="3"/></class><sourcefile name="Cart.kt"><line nr="3" mi="0" ci="4" mb="0" cb="0"/><line nr="4" mi="2" ci="0" mb="0" cb="0"/><line nr="6" mi="1" ci="0" mb="0" cb="0"/><line nr="9" mi="1" ci="1" mb="0" cb="0"/><line nr="0" mi="1" ci="1" mb="0" cb="0"/></sourcefile></package><package name=""><sourcefile name="Main.java"><line nr="1" mi="1" ci="0"/></sourcefile></package></report>"#;
        let all = read(xml);
        let cart = &all[&("a.b".to_owned(), "Cart.kt".to_owned())];
        assert_eq!(cart, &Lines::from([(3, 4), (4, 0), (6, 0), (9, 1)]));
        assert_eq!(ranges(cart), [(4, 6)]);
        assert_eq!(all[&(String::new(), "Main.java".to_owned())], Lines::from([(1, 0)]));
    }

    #[test]
    fn what_is_not_for_this_goes_to_the_build() {
        let of = |args: &[&str]| Asked::read(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(), Path::new("/")).unwrap();
        let a = of(&["--since", "main", "--all", "--", "-x", "lint"]);
        assert_eq!((a.since.as_deref(), a.all, a.build), (Some("main"), true, vec!["-x".to_owned(), "lint".to_owned()]));
        assert_eq!(of(&["-Dx=1", "--all"]).build, ["-Dx=1", "--all"]);
    }

    #[test]
    fn failed_tests_are_named() {
        let xml = r#"<testsuite name="s"><testcase name="adds &quot;1&quot;" classname="a.CartTest" time="0"><failure message="no">x</failure></testcase><testcase name="ok" classname="a.CartTest"/><testcase classname="a.B" name="broke"><error/></testcase></testsuite>"#;
        assert_eq!(failures(xml), ["a.CartTest.adds \"1\"", "a.B.broke"]);
    }

    #[test]
    fn the_agent_looks_at_the_packages_in_question() {
        let of = |package: &str| Source { path: "/p/src/main/java/X.java".into(), package: package.into(), only: None };
        assert_eq!(included(&[of("a.b.c"), of("a.b"), of("a.bc"), of("d")]), ",includes=a.b.*:a.bc.*:d.*");
        assert_eq!(included(&[of("a.b"), of("")]), "");
        assert_eq!(of("a").module(), Path::new("/p"));
    }
}
