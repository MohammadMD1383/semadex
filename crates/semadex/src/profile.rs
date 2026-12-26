//! Where a program of Java or Kotlin spends its time. Every JVM has Flight Recorder, which takes the samples;
//! this starts it from outside and tells what it saw in terms of the project's code.

use crate::affected;
use crate::coverage::{Scratch, gradle_tasks, jdk, percent, quoted};
use crate::error::{Error, Result};
use crate::session;
use crate::text;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Reads recordings with the JDK's own classes.
const READER: &str = include_str!("Profile.java");
/// So much is printed; the data has more.
const PRINTED: usize = 20;
const KEPT: usize = 200;
/// With fewer samples the shares are a matter of chance.
const FEW: u64 = 50;
/// A program is stopped after so long, if nothing else is said.
const LIMIT: u64 = 540;
/// So long a running program is watched.
const WATCHED: u64 = 10;
/// To write its recording, after it is asked to end.
const GRACE: Duration = Duration::from_secs(20);

const USAGE: &str = "usage: profile [--seconds N] COMMAND [ARGS..] | test [NAME] | PID";

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Function {
    /// Empty for code of a library.
    file: PathBuf,
    line: u32,
    name: String,
}

/// A place in a stack.
struct Frame {
    function: Function,
    /// 0 if it is not known.
    line: u32,
}

/// What a recording says of one kind of event: for each stack a sum.
struct Sum {
    kind: String,
    /// The class of new objects.
    of: String,
    n: u64,
    stack: Vec<usize>,
    /// By number, from 1.
    jvm: usize,
}

#[derive(Default)]
struct Seen {
    sums: Vec<Sum>,
    frames: HashMap<usize, (String, String, u32)>,
    programs: usize,
    collecting: u64,
    memory: u64,
}

impl Seen {
    fn read(text: &str) -> Seen {
        let mut seen = Seen::default();
        for l in text.lines() {
            let f: Vec<&str> = l.split('\t').collect();
            let n = |i: usize| f.get(i).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
            match f[..] {
                ["file", ..] => {
                    seen.programs += 1;
                    seen.collecting += n(1);
                    seen.memory = seen.memory.max(n(2));
                }
                ["sum", _, kind, of, stack] => seen.sums.push(Sum { kind: kind.into(), of: of.into(), n: n(1), stack: stack.split(' ').filter_map(|s| s.parse().ok()).collect(), jvm: seen.programs }),
                ["frame", _, class, method, _] => drop(seen.frames.insert(n(1) as usize, (class.into(), method.into(), n(4) as u32))),
                _ => {}
            }
        }
        seen
    }

    /// Without the JVMs that ran nothing of the project, such as Maven's own, if another did.
    fn of_project(&mut self, frames: &HashMap<usize, Frame>) {
        let own = |s: &&Sum| s.kind == "run" && s.stack.iter().any(|f| frames.get(f).is_some_and(|f| !f.function.file.as_os_str().is_empty()));
        let own: HashSet<usize> = self.sums.iter().filter(own).map(|s| s.jvm).collect();
        if !own.is_empty() {
            self.sums.retain(|s| own.contains(&s.jvm));
            self.programs = own.len();
        }
    }
}

pub fn run(ws: &Workspace, cwd: &Path, args: &[String]) -> Result<Value> {
    let mut args = args;
    let mut seconds = None;
    if let [flag, n, rest @ ..] = args
        && flag == "--seconds"
    {
        seconds = Some(n.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| Error::usage(USAGE))?);
        args = rest;
    }
    if args.first().is_some_and(|a| a == "--") {
        args = &args[1..];
    }
    let Some(first) = args.first().filter(|a| !a.starts_with('-')) else { return Err(Error::usage(USAGE)) };
    let scratch = Scratch::new("profile")?;
    let records = scratch.0.join("records");
    std::fs::create_dir(&records).map_err(|e| Error::io(records.display(), e))?;

    let begin = Instant::now();
    let ran = if let (Ok(pid), 1) = (first.parse::<u32>(), args.len()) {
        watch(pid, seconds.unwrap_or(WATCHED), &records)?;
        Ran { code: Some(0), stopped: false, output: String::new() }
    } else {
        let words: Vec<String> = if first == "test" { tests(ws, &args[1..]) } else { args.to_vec() };
        let dir = if first == "test" { &ws.root } else { cwd };
        let c = started(&words, dir, &records, &scratch.0)?;
        execute(c, Duration::from_secs(seconds.unwrap_or(LIMIT)))?
    };
    let took = begin.elapsed().as_secs_f64();

    let files = session::walk_all(&records, |p| p.extension().is_some_and(|e| e == "jfr"));
    if files.is_empty() {
        let why = "no JVM wrote a recording; Flight Recorder needs Java 11 or newer";
        return Ok(json!({"ok": false, "text": format!("{why}:\n{}", tail(&ran.output, 25)), "data": {}}));
    }
    let reader = scratch.0.join("Profile.java");
    std::fs::write(&reader, READER).map_err(|e| Error::io(reader.display(), e))?;
    let out = Command::new(jdk("java")).arg("-Xmx512m").arg(&reader).args(&files).stdin(Stdio::null()).output().map_err(|e| Error::io("java", e))?;
    if !out.status.success() {
        return Err(Error::internal(format!("the recording could not be read: {}", tail(&String::from_utf8_lossy(&out.stderr), 8))));
    }
    let mut seen = Seen::read(&String::from_utf8_lossy(&out.stdout));
    let frames = Named::new(ws).all(&seen)?;
    seen.of_project(&frames);
    Ok(told(ws, &seen, &frames, &ran, took, seconds.is_some()))
}

/// All tests of the project or those of a name, as its build runs them.
fn tests(ws: &Workspace, names: &[String]) -> Vec<String> {
    if ws.root.join("pom.xml").exists() {
        let mut c = vec![affected::maven(ws), "-B".into(), "-q".into(), "test".into()];
        c.extend(names.first().map(|n| format!("-Dtest={}", n)));
        c.extend(names.first().map(|_| "-Dsurefire.failIfNoSpecifiedTests=false".into()));
        c.extend(names.iter().skip(1).cloned());
        return c;
    }
    let mut c = vec![affected::gradle(ws)];
    c.extend(gradle_tasks(ws));
    if let Some(n) = names.first() {
        c.extend(["--tests".into(), n.clone()]);
    }
    c.extend(names.iter().skip(1).cloned());
    c
}

fn started(words: &[String], dir: &Path, records: &Path, scratch: &Path) -> Result<Command> {
    // Its own lines would be among those of the program.
    let flags = ["-Xlog:jfr*=off".to_owned(), format!("-XX:StartFlightRecording=filename={},dumponexit=true,settings=profile", records.display())];
    let mut c = Command::new(&words[0]);
    let is_gradle = Path::new(&words[0]).file_name().is_some_and(|n| n == "gradle" || n == "gradlew");
    if is_gradle {
        // Not the build, only what it starts.
        let script = scratch.join("profile.gradle");
        let flags: Vec<String> = flags.iter().map(|f| quoted(f)).collect();
        let text = format!("gradle.taskGraph.whenReady {{ graph ->\n  graph.allTasks.findAll {{ it instanceof Test || it instanceof JavaExec }}.each {{ it.jvmArgs({}) }}\n}}\n", flags.join(", "));
        std::fs::write(&script, text).map_err(|e| Error::io(script.display(), e))?;
        c.arg("--init-script").arg(script).args(["--console=plain", "--no-configuration-cache", "-Dorg.gradle.daemon.idletimeout=600000"]);
    } else {
        let before = std::env::var("JAVA_TOOL_OPTIONS").unwrap_or_default();
        c.env("JAVA_TOOL_OPTIONS", format!("{before} {}", flags.join(" ")).trim());
    }
    c.args(&words[1..]).current_dir(dir);
    Ok(c)
}

struct Ran {
    /// None if a signal ended it.
    code: Option<i32>,
    stopped: bool,
    output: String,
}

/// Runs a program to its end, or for so long, when it is asked to stop with all it started.
fn execute(mut c: Command, limit: Duration) -> Result<Ran> {
    let name = c.get_program().to_string_lossy().into_owned();
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).spawn().map_err(|e| Error::io(name, e))?;
    fn read(mut from: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = from.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        })
    }
    let (out, err) = (read(child.stdout.take().expect("piped")), read(child.stderr.take().expect("piped")));
    let group = -(child.id() as i32);
    let signal = |s: i32| {
        // SAFETY: only sends a signal, to the group that was made for this program.
        unsafe { libc::kill(group, s) }
    };
    let mut end = Instant::now() + limit;
    let mut stopped = false;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| Error::io("wait", e))? {
            break s;
        }
        if Instant::now() > end {
            signal(if stopped { libc::SIGKILL } else { libc::SIGTERM });
            stopped = true;
            end = Instant::now() + GRACE;
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    if stopped {
        // What it started writes its recording a moment longer.
        let until = Instant::now() + GRACE;
        while signal(0) == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(30));
        }
        signal(libc::SIGKILL);
    }
    let output = out.join().unwrap_or_default() + &err.join().unwrap_or_default();
    Ok(Ran { code: status.code(), stopped, output })
}

/// Records a JVM that runs already, for so long.
fn watch(pid: u32, seconds: u64, records: &Path) -> Result<()> {
    let name = format!("semadex{}", std::process::id());
    let ask = |words: &[String]| -> Result<String> {
        let o = Command::new(jdk("jcmd")).arg(pid.to_string()).args(words).stdin(Stdio::null()).output().map_err(|e| Error::io("jcmd", e))?;
        let said = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
        // It also tells of errors with success.
        if o.status.success() && !said.contains("Exception") && !said.contains("Could not") { Ok(said) } else { Err(Error::usage(format!("{pid} could not be recorded: {}", tail(&said, 4)))) }
    };
    ask(&["JFR.start".into(), format!("name={name}"), "settings=profile".into()])?;
    std::thread::sleep(Duration::from_secs(seconds));
    let written = ask(&["JFR.dump".into(), format!("name={name}"), format!("filename={}", records.join("running.jfr").display())]);
    ask(&["JFR.stop".into(), format!("name={name}")])?;
    written.map(drop)
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.starts_with("Picked up ") && !l.starts_with("\tat ") && !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// A function in a file: its lines, from 1, and its name with the types around it.
type Declared = (u32, u32, String);

/// Finds the code of the project for what a JVM calls it.
struct Named<'a> {
    ws: &'a Workspace,
    /// The files of each package, with their text.
    packages: HashMap<String, Vec<(PathBuf, String)>>,
    files: HashMap<String, Option<PathBuf>>,
    functions: HashMap<PathBuf, Vec<Declared>>,
}

impl<'a> Named<'a> {
    fn new(ws: &'a Workspace) -> Named<'a> {
        let mut packages: HashMap<String, Vec<(PathBuf, String)>> = HashMap::new();
        for f in ws.source_files().into_iter().filter(|f| f.extension().is_some_and(|e| e == "java" || e == "kt")) {
            if let Ok(text) = session::read(&f) {
                packages.entry(crate::stubs::package_of(&text)).or_default().push((f, text));
            }
        }
        Named { ws, packages, files: HashMap::new(), functions: HashMap::new() }
    }

    fn all(mut self, seen: &Seen) -> Result<HashMap<usize, Frame>> {
        // `a.Cart$$Lambda.0x00007f` only calls the code of a lambda in `a.Cart`.
        let real = seen.frames.iter().filter(|(_, (class, ..))| !class.contains("$$Lambda"));
        real.map(|(i, (class, method, line))| Ok((*i, self.frame(class, method, *line)?))).collect()
    }

    /// The file of `a.b.Cart$Item` or `a.b.CartKt`.
    fn file(&mut self, class: &str) -> Option<PathBuf> {
        let (package, name) = class.rsplit_once('.').unwrap_or(("", class));
        let outer = name.split('$').next().unwrap_or(name);
        let key = format!("{package}.{outer}");
        if let Some(known) = self.files.get(&key) {
            return known.clone();
        }
        let of = self.packages.get(package);
        let stem = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let by_name = |(p, _): &&(PathBuf, String)| stem(p) == outer;
        // The class that stands for the functions of a file.
        let by_facade = |(p, text): &&(PathBuf, String)| {
            let own = stem(p);
            let mut first = own.chars();
            let own = first.next().map_or(String::new(), |c| c.to_uppercase().chain(first).collect());
            p.extension().is_some_and(|e| e == "kt") && (outer == format!("{own}Kt") || text.contains(&format!("@file:JvmName(\"{outer}\")")))
        };
        let by_text = |(_, text): &&(PathBuf, String)| {
            ["class", "interface", "object", "enum", "record"].iter().any(|k| {
                let declared = format!("{k} {outer}");
                text.match_indices(&declared).any(|(i, _)| !text[i + declared.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_'))
            })
        };
        let found = of.and_then(|all| all.iter().find(by_name).or_else(|| all.iter().find(by_facade)).or_else(|| all.iter().find(by_text))).map(|(p, _)| p.clone());
        self.files.insert(key, found.clone());
        found
    }

    fn frame(&mut self, class: &str, method: &str, line: u32) -> Result<Frame> {
        let Some(file) = self.file(class) else {
            let name = format!("{class}.{method}");
            return Ok(Frame { function: Function { file: PathBuf::new(), line: 0, name }, line });
        };
        if !self.functions.contains_key(&file) {
            let tree = self.ws.session_for(&file)?.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(&file)}})).unwrap_or_default();
            let mut all = Vec::new();
            functions(&tree, "", &mut all);
            self.functions.insert(file.clone(), all);
        }
        let all = &self.functions[&file];
        let around = all.iter().filter(|(a, b, _)| *a <= line && line <= *b).max_by_key(|(a, b, _)| (*a, std::cmp::Reverse(*b)));
        if let Some((from, _, name)) = around {
            return Ok(Frame { function: Function { file, line: *from, name: name.clone() }, line });
        }
        // Lines of inlined code are numbered after the last one of the file.
        let plain = method.split(['$', '-']).find(|p| !p.is_empty() && *p != "lambda").unwrap_or(method);
        let named = all.iter().find(|(_, _, n)| n.rsplit('.').next() == Some(plain));
        let simple = class.rsplit('.').next().unwrap_or(class).replace('$', ".");
        let (from, name) = named.map_or_else(|| (line, format!("{simple}.{method}")), |(a, _, n)| (*a, n.clone()));
        let known = self.packages.values().flatten().find(|(p, _)| *p == file).is_some_and(|(_, t)| line as usize <= t.lines().count());
        Ok(Frame { function: Function { file, line: from, name }, line: if known { line } else { 0 } })
    }
}

fn functions(symbols: &Value, above: &str, out: &mut Vec<Declared>) {
    for s in symbols.as_array().into_iter().flatten() {
        // Java's have their parameters with them.
        let name = s["name"].as_str().unwrap_or("").split('(').next().unwrap_or("");
        let name = if above.is_empty() { name.to_owned() } else { format!("{above}.{name}") };
        let line = |k: &str| s["range"][k]["line"].as_u64().unwrap_or(0) as u32 + 1;
        if matches!(s["kind"].as_u64(), Some(6..=9 | 12 | 13 | 14)) {
            let first = s["selectionRange"]["start"]["line"].as_u64().map_or(line("start"), |l| l as u32 + 1);
            out.push((first.min(line("end")), line("end"), name.clone()));
        }
        functions(&s["children"], &name, out);
    }
}

/// Of one kind of sum: each function without and with what it calls, and the lines of the project where it happens.
#[derive(Default)]
struct Shares {
    total: u64,
    functions: BTreeMap<Function, (u64, u64)>,
    lines: BTreeMap<(PathBuf, u32), (u64, String)>,
}

impl Shares {
    fn of<'a>(sums: impl Iterator<Item = &'a Sum>, frames: &HashMap<usize, Frame>) -> Shares {
        let mut all = Shares::default();
        for s in sums {
            all.total += s.n;
            // One that calls itself counts once.
            let mut met = HashSet::new();
            let stack: Vec<&Frame> = s.stack.iter().filter_map(|f| frames.get(f)).collect();
            for (i, f) in stack.iter().enumerate() {
                if i == 0 {
                    all.functions.entry(f.function.clone()).or_default().0 += s.n;
                }
                if met.insert(&f.function) {
                    all.functions.entry(f.function.clone()).or_default().1 += s.n;
                }
            }
            if let Some(f) = stack.iter().find(|f| !f.function.file.as_os_str().is_empty()).filter(|f| f.line > 0) {
                let e = all.lines.entry((f.function.file.clone(), f.line)).or_insert_with(|| (0, f.function.name.clone()));
                e.0 += s.n;
            }
        }
        all
    }

    /// The lines with most, those with less than one in two hundred left out.
    fn top(&self) -> Vec<(&(PathBuf, u32), u64, &str)> {
        let mut top: Vec<_> = self.lines.iter().filter(|(_, (n, _))| *n > self.total / 200).map(|(at, (n, name))| (at, *n, name.as_str())).collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        top
    }
}

fn told(ws: &Workspace, seen: &Seen, frames: &HashMap<usize, Frame>, ran: &Ran, took: f64, asked: bool) -> Value {
    let of = |kind: &'static str| Shares::of(seen.sums.iter().filter(move |s| s.kind == kind), frames);
    let (work, new, wait) = (of("run"), of("new"), of("wait"));
    let share = |n: u64, all: u64| format!("{:>6}", percent(n as usize, all.max(1) as usize));
    let place = |f: &Function| if f.file.as_os_str().is_empty() { String::new() } else { format!("  {}:{}", ws.shown(&f.file), f.line) };
    let least = work.total / 200;
    let mut functions: Vec<(&Function, u64, u64)> = work.functions.iter().map(|(f, (a, b))| (f, *a, *b)).collect();
    functions.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut with: Vec<_> = functions.iter().filter(|(f, _, all)| !f.file.as_os_str().is_empty() && *all > least).collect();
    with.sort_by_key(|(_, _, all)| std::cmp::Reverse(*all));

    let mb = |n: u64| n.div_ceil(1 << 20);
    let programs = if seen.programs == 1 { String::new() } else { format!(" in {} JVMs", seen.programs) };
    let mut text = vec![format!("{} samples of running code in {took:.1} s{programs}; {:.2} s of pauses to free memory, at most {} MB of it in use", work.total, seen.collecting as f64 / 1e9, mb(seen.memory))];
    if work.total < FEW {
        text.push("So few samples tell little: run it longer, or with more to do.".into());
    }
    let mut section = |title: String, all: Vec<String>| {
        if !all.is_empty() {
            text.push(format!("\n{title}"));
            text.extend(all);
        }
    };
    let lines = |s: &Shares, n: usize| -> Vec<String> { s.top().iter().take(n).map(|((f, l), t, name)| format!("{}  {}:{l}  in {name}", share(*t, s.total), ws.shown(f))).collect() };
    section("Functions of the project, with what they call:".into(), with.iter().take(PRINTED).map(|(f, _, all)| format!("{}  {}{}", share(*all, work.total), f.name, place(f))).collect());
    section("Lines of the project, with the library code they call:".into(), lines(&work, PRINTED));
    section("All functions, without what they call:".into(), functions.iter().filter(|(_, o, _)| *o > least).take(PRINTED).map(|(f, o, _)| format!("{}  {}{}", share(*o, work.total), f.name, place(f))).collect());
    section(format!("Lines that make new objects, about {} MB in all:", mb(new.total)), lines(&new, PRINTED / 2));
    section(format!("Lines that wait for a lock, {:.2} s in all:", wait.total as f64 / 1e9), lines(&wait, PRINTED / 2));
    let ok = ran.stopped && asked || ran.code == Some(0);
    if ran.stopped {
        text.push("\nIt was stopped; `--seconds N` in front of the program says after how long.".into());
    } else if !ok {
        text.push(format!("\nIt ended with {}:\n{}", ran.code.map_or("a signal".to_owned(), |c| format!("code {c}")), tail(&ran.output, 10)));
    }
    let data: Vec<Value> = functions.iter().take(KEPT).map(|(f, own, all)| json!({"name": f.name, "file": ws.shown(&f.file), "line": f.line, "own": own, "samples": all})).collect();
    let of_lines = |s: &Shares| -> Vec<Value> { s.top().iter().take(KEPT).map(|((f, l), n, name)| json!({"file": ws.shown(f), "line": l, "n": n, "in": name})).collect() };
    let mut classes: BTreeMap<&str, u64> = BTreeMap::new();
    for s in seen.sums.iter().filter(|s| s.kind == "new") {
        *classes.entry(&s.of).or_default() += s.n;
    }
    let mut classes: Vec<_> = classes.into_iter().collect();
    classes.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let classes: Vec<Value> = classes.iter().take(KEPT / 4).map(|(c, n)| json!({"class": c, "bytes": n})).collect();
    json!({"ok": ok, "text": text.join("\n"), "data": {
        "samples": work.total, "seconds": (took * 10.0).round() / 10.0, "jvms": seen.programs, "collecting_ms": seen.collecting / 1_000_000, "memory": seen.memory, "code": ran.code,
        "functions": data, "lines": of_lines(&work), "new_bytes": of_lines(&new), "new_classes": classes, "waits_ns": of_lines(&wait)}})
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAID: &str = "Picked up JAVA_TOOL_OPTIONS: x
file\t2000000000\t1048577\ta.Main
sum\t3\trun\t\t1 0 0 2
sum\t1\trun\t\t0 2
sum\t2048\tnew\tjava.lang.String\t1 0 2
file\t0\t0\torg.maven.Main
sum\t9\trun\t\t1
frame\t0\ta.Cart\ttotal\t5
frame\t1\tjava.util.List\tget\t90
frame\t2\ta.MainKt\tmain\t3
";

    #[test]
    fn one_that_calls_itself_counts_once_and_a_line_has_the_library_code_it_calls() {
        let mut seen = Seen::read(SAID);
        assert_eq!((seen.programs, seen.collecting, seen.frames.len(), seen.sums.len()), (2, 2_000_000_000, 3, 4));
        let frames: HashMap<usize, Frame> = seen
            .frames
            .iter()
            .map(|(i, (c, m, l))| {
                let file = if c.starts_with("a.") { format!("/{c}").into() } else { PathBuf::new() };
                (*i, Frame { function: Function { file, line: 1, name: m.clone() }, line: *l })
            })
            .collect();
        seen.of_project(&frames);
        assert_eq!((seen.programs, seen.sums.len()), (1, 3));
        let work = Shares::of(seen.sums.iter().filter(|s| s.kind == "run"), &frames);
        let of = |name: &str| *work.functions.iter().find(|(f, _)| f.name == name).unwrap().1;
        assert_eq!((work.total, of("total"), of("get"), of("main")), (4, (1, 4), (3, 3), (0, 4)));
        assert_eq!(work.top(), [(&("/a.Cart".into(), 5), 4, "total")]);
    }

    #[test]
    fn functions_have_the_names_of_the_types_around_them() {
        let at = |a: u64, b: u64| json!({"start": {"line": a}, "end": {"line": b}});
        let tree = json!([{"name": "Cart", "kind": 5, "range": at(0, 9), "selectionRange": at(0, 0), "children": [{"name": "total(int)", "kind": 6, "range": at(1, 5), "selectionRange": at(2, 2)}]}]);
        let mut out = Vec::new();
        functions(&tree, "", &mut out);
        assert_eq!(out, [(3, 6, "Cart.total".to_owned())]);
    }

    #[test]
    fn classes_of_the_jvm_lead_to_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (name, text) in [("cart.kt", "package a\nfun total() = 1\n"), ("Shop.java", "package a;\nclass Shop {}\nclass Shelf {}\nclass Shelves {}\n"), ("Named.kt", "@file:JvmName(\"Tools\")\npackage a\n")] {
            std::fs::write(root.join(name), text).unwrap();
        }
        let ws = Workspace::new(root.clone(), None);
        let packages = HashMap::from([("a".to_owned(), ["cart.kt", "Shop.java", "Named.kt"].map(|f| (root.join(f), session::read(&root.join(f)).unwrap())).to_vec())]);
        let mut named = Named { ws: &ws, packages, files: HashMap::new(), functions: HashMap::new() };
        let mut of = |class: &str| named.file(class).map(|f| f.file_name().unwrap().to_string_lossy().into_owned());
        assert_eq!(["a.CartKt", "a.Shop$Item$1", "a.Shelf", "a.Tools", "a.Shel", "b.Shop"].map(&mut of), [Some("cart.kt".into()), Some("Shop.java".into()), Some("Shop.java".into()), Some("Named.kt".into()), None, None]);
    }
}
