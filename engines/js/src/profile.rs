//! Where a program spends its time. The JavaScript engine takes the samples itself: a small script starts that in
//! each process and worker of Node, and Bun and Deno have an option for it.

use crate::debug::source_map::SourceMap;
use crate::testing::{self, Kind};
use crate::{Answer, Engine, failure, pnp, v8};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HOOK: &str = include_str!("profile.cjs");
/// So much is printed; the data has more.
const PRINTED: usize = 20;
const KEPT: usize = 200;
/// The core waits ten minutes.
const LIMIT: u64 = 540;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame {
    #[serde(default)]
    function_name: String,
    #[serde(default)]
    script_id: Value,
    #[serde(default)]
    url: String,
    #[serde(default)]
    line_number: i64,
    #[serde(default)]
    column_number: i64,
}

#[derive(Deserialize)]
struct Tick {
    line: u32,
    ticks: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    id: u64,
    call_frame: Frame,
    #[serde(default)]
    children: Vec<u64>,
    #[serde(default)]
    position_ticks: Vec<Tick>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Samples {
    nodes: Vec<Node>,
    #[serde(default)]
    samples: Vec<u64>,
    /// In front of each sample, in millionths of a second.
    #[serde(default)]
    time_deltas: Vec<i64>,
}

/// What our script writes for one thread.
#[derive(Deserialize)]
struct Thread {
    profile: Samples,
    #[serde(default)]
    maps: HashMap<String, String>,
    #[serde(default)]
    memory: u64,
}

/// A function by its place in the sources.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Function {
    name: String,
    file: String,
    line: u32,
}

#[derive(Default)]
struct Seen {
    /// Time in it alone, and with all it calls, in millionths of a second.
    functions: HashMap<Function, (u64, u64)>,
    lines: HashMap<(String, u32), (u64, String)>,
    total: u64,
    collecting: u64,
    threads: usize,
    samples: usize,
    memory: u64,
    /// Time in code whose lines are packed into one.
    packed: u64,
}

impl Seen {
    fn add(&mut self, t: &Thread) {
        self.threads += 1;
        self.samples += t.profile.samples.len();
        self.memory = self.memory.max(t.memory);
        let nodes = &t.profile.nodes;
        let index: HashMap<u64, usize> = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
        let mut own = vec![0u64; nodes.len()];
        // What a sample shows is taken to go on until the next one.
        for (s, d) in t.profile.samples.iter().zip(t.profile.time_deltas.iter().skip(1).chain([&0])) {
            if let Some(i) = index.get(s) {
                own[*i] += u64::try_from(*d).unwrap_or(0);
            }
        }
        let mut maps: HashMap<String, Option<SourceMap>> = HashMap::new();
        let functions: Vec<Option<Function>> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let f = &n.call_frame;
                match f.function_name.as_str() {
                    "(root)" | "(idle)" => {
                        own[i] = 0;
                        return None;
                    }
                    "(garbage collector)" => self.collecting += own[i],
                    _ => {}
                }
                let script = v8::file(&f.url);
                let id = f.script_id.as_str().map_or_else(|| f.script_id.to_string(), str::to_owned);
                // Deno has functions in their places already, but not the lines. Its maps go by address.
                let placed = t.maps.contains_key(&f.url);
                let id = if placed { f.url.clone() } else { id };
                let map = &*maps.entry(id.clone()).or_insert_with(|| SourceMap::load(script.as_deref()?, t.maps.get(&id)?));
                let whole = f.function_name.is_empty() && f.line_number == 0 && f.column_number == 0;
                let name = match f.function_name.as_str() {
                    "" if whole => "(top level)",
                    "" | "anonymous" => "(anonymous)",
                    n => n,
                };
                let place = |p: &Path| p.display().to_string();
                let (line, column) = (u32::try_from(f.line_number).unwrap_or(0), u32::try_from(f.column_number).unwrap_or(0));
                let (file, at) = match (map.as_ref().filter(|_| !placed), &script) {
                    (Some(m), _) if !whole => m.original(line, column).map_or_else(|| (f.url.clone(), line), |(f, l, _)| (place(f), l)),
                    (Some(m), _) => (m.sources.first().map(|f| place(f)).unwrap_or_default(), 0),
                    (None, Some(p)) => (place(p), line),
                    (None, None) => (f.url.clone(), line),
                };
                let ticks: u64 = n.position_ticks.iter().map(|t| t.ticks).sum();
                for t in &n.position_ticks {
                    let time = own[i] * t.ticks / ticks.max(1);
                    let gen_line = t.line.saturating_sub(1);
                    let (file, line) = match map {
                        Some(m) => match m.line(gen_line) {
                            Some((f, l)) => (place(f), l),
                            None => {
                                self.packed += time;
                                continue;
                            }
                        },
                        None => (file.clone(), gen_line),
                    };
                    let l = self.lines.entry((file, line + 1)).or_insert_with(|| (0, name.to_owned()));
                    l.0 += time;
                }
                Some(Function { name: name.to_owned(), file, line: at + 1 })
            })
            .collect();
        self.total += own.iter().sum::<u64>();

        // From the bottom up, then once more to count a function that calls itself only once.
        let is_child: std::collections::HashSet<u64> = nodes.iter().flat_map(|n| n.children.iter().copied()).collect();
        let mut order: Vec<(usize, usize)> = Vec::new();
        let mut open: Vec<(usize, usize)> = nodes.iter().enumerate().filter(|(_, n)| !is_child.contains(&n.id)).map(|(i, _)| (i, 0)).collect();
        while let Some((i, depth)) = open.pop() {
            order.push((i, depth));
            open.extend(nodes[i].children.iter().filter_map(|c| index.get(c)).map(|c| (*c, depth + 1)));
        }
        let mut all = own.clone();
        for (i, _) in order.iter().rev() {
            all[*i] += nodes[*i].children.iter().filter_map(|c| index.get(c)).map(|c| all[*c]).sum::<u64>();
        }
        let mut path: Vec<Option<&Function>> = Vec::new();
        let mut active: HashMap<&Function, usize> = HashMap::new();
        for (i, depth) in order {
            for f in path.drain(depth..).flatten() {
                *active.entry(f).or_default() -= 1;
            }
            let f = functions[i].as_ref();
            if let Some(f) = f {
                let n = active.entry(f).or_default();
                let sum = self.functions.entry(f.clone()).or_default();
                sum.0 += own[i];
                if *n == 0 {
                    sum.1 += all[i];
                }
                *n += 1;
            }
            path.push(f);
        }
    }
}

struct Ran {
    output: String,
    code: Option<i32>,
    /// It was still running when its time was over.
    stopped: bool,
    seconds: f64,
}

/// Runs a program and what it starts, for so long at most, and lets it write its samples then.
fn execute(mut c: Command, limit: Duration) -> Result<Ran, Value> {
    let name = c.get_program().to_string_lossy().into_owned();
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    crate::platform::isolate(&mut c);
    let job = crate::platform::Job::new();
    let mut child = c.spawn().map_err(|e| failure(format!("{name}: {e}")))?;
    if let Some(j) = &job {
        j.assign(&child);
    }
    let read = |mut from: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            // All is read, so that the program can go on, and the end is kept.
            let (mut kept, mut part) = (Vec::new(), [0; 8192]);
            while let Ok(n @ 1..) = from.read(&mut part) {
                kept.extend_from_slice(&part[..n]);
                if kept.len() > 64 << 10 {
                    kept.drain(..kept.len() - (32 << 10));
                }
            }
            String::from_utf8_lossy(&kept).into_owned()
        })
    };
    let out = read(Box::new(child.stdout.take().expect("piped")));
    let err = read(Box::new(child.stderr.take().expect("piped")));
    let begin = Instant::now();
    #[cfg(unix)]
    let group = -(child.id() as i32);
    let terminate = |hard: bool| {
        #[cfg(unix)]
        // SAFETY: the group was made for this program and what it starts.
        unsafe {
            libc::kill(group, if hard { libc::SIGKILL } else { libc::SIGTERM });
        }
        #[cfg(windows)]
        if hard && let Some(j) = &job {
            j.terminate();
        }
    };
    let mut asked = false;
    let (mut status, mut seconds) = (None, 0.0);
    while status.is_none() {
        status = child.try_wait().map_err(|e| failure(e.to_string()))?;
        seconds = begin.elapsed().as_secs_f64();
        if begin.elapsed() > limit + Duration::from_secs(5) {
            terminate(true);
            let _ = child.kill();
            status = child.wait().ok();
        } else if begin.elapsed() > limit && !asked {
            terminate(false);
            asked = true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // What it left running would keep the pipes open.
    terminate(true);
    #[cfg(windows)]
    drop(job);
    let output = format!("{}\n{}", out.join().unwrap_or_default().trim(), err.join().unwrap_or_default().trim());
    Ok(Ran { output, code: status.and_then(|s| s.code()), stopped: asked, seconds })
}

/// The program to run for the words of a call.
fn program(e: &Engine, cwd: &Path, words: &[&str]) -> Result<Command, Value> {
    let (first, rest) = words.split_first().ok_or_else(|| failure("name a file, a script of package.json or a program to run, or `test` for the tests"))?;
    let file = cwd.join(first);
    let text = |d: &Path| std::fs::read_to_string(d.join("package.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let mut c = if file.is_file() && file.extension().is_some() {
        let deno = file.ancestors().take_while(|d| d.starts_with(e.root())).any(|d| crate::deno::config_in(d).is_some() && text(d).is_none());
        let mut c = crate::platform::command(if deno { "deno" } else { "node" });
        c.args(deno.then_some(["run", "--allow-all"]).into_iter().flatten()).arg(&file);
        c
    } else if cwd.ancestors().find_map(text).is_some_and(|p| p["scripts"].get(first).is_some()) {
        let mut c = crate::platform::command("npm");
        c.args(["run", first, "--"]);
        c
    } else {
        pnp::program(e.root(), cwd, first).unwrap_or_else(|| crate::platform::command(first))
    };
    c.args(rest).current_dir(cwd);
    Ok(c)
}

/// Has the program measured, by the options that its runtime reads.
fn measured(c: &mut Command, dir: &Path, limit: Duration) -> Result<(), Value> {
    let hook = dir.join("profile.cjs");
    std::fs::write(&hook, HOOK).map_err(|e| failure(format!("{}: {e}", hook.display())))?;
    let before = |n: &str| std::env::var(n).unwrap_or_default();
    c.env("SEMADEX_PROFILE", dir).env("SEMADEX_PROFILE_SECONDS", limit.as_secs().to_string());
    c.env("NODE_OPTIONS", format!("{} --require \"{}\"", before("NODE_OPTIONS"), crate::platform::node_options_path(&hook)).trim());
    c.env("BUN_OPTIONS", format!("{} --cpu-prof --cpu-prof-dir={}", before("BUN_OPTIONS"), dir.display()).trim());
    // Deno takes no options from its environment.
    let is_deno = Path::new(c.get_program()).file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("deno"));
    if is_deno {
        let args: Vec<_> = c.get_args().map(ToOwned::to_owned).collect();
        let at = args.iter().position(|a| a == "run").map_or(0, |i| i + 1);
        let mut d = crate::platform::command("deno");
        d.args(&args[..at]).arg("--cpu-prof").arg(format!("--cpu-prof-dir={}", dir.display())).args(&args[at..]);
        d.current_dir(c.get_current_dir().unwrap_or(Path::new(".")));
        *c = d;
    }
    Ok(())
}

/// The source maps of what Deno made JavaScript of. It keeps that in a folder, with the map at the end.
fn deno_maps(p: &Samples) -> HashMap<String, String> {
    let out = crate::platform::command("deno").args(["info", "--json"]).stdin(Stdio::null()).output();
    let info: Value = out.ok().and_then(|o| serde_json::from_slice(&o.stdout).ok()).unwrap_or_default();
    let Some(made) = info["typescriptCache"].as_str().map(|d| Path::new(d).join("file")) else { return HashMap::new() };
    let one = |url: &str| {
        let file = v8::file(url)?;
        let rel = crate::platform::slash(&file).replace(':', "");
        let rel = rel.trim_start_matches('/');
        let text = std::fs::read_to_string(made.join(format!("{rel}.js"))).ok()?;
        Some((url.to_owned(), text.rsplit_once("//# sourceMappingURL=")?.1.lines().next()?.to_owned()))
    };
    let urls: std::collections::HashSet<&str> = p.nodes.iter().map(|n| n.call_frame.url.as_str()).collect();
    urls.into_iter().filter_map(one).collect()
}

pub fn run(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let (mut words, mut seconds) = (args, None);
    if let Some((_, rest)) = words.split_first().filter(|(f, _)| **f == "--seconds") {
        let (n, rest) = rest.split_first().ok_or_else(|| failure("--seconds needs a number"))?;
        seconds = Some(n.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| failure("--seconds needs a number"))?.min(LIMIT));
        words = rest;
    }
    if let Some(a) = words.first().filter(|a| a.starts_with('-') && **a != "--") {
        return Err(failure(if matches!(*a, "--json" | "--yaml") { format!("`{a}` goes before the task: `semadex {a} run ..`") } else { format!("no option `{a}`; there is --seconds, and what is for the program goes after its name") }));
    }
    words = words.strip_prefix(&["--"]).unwrap_or(words);
    let dir = tempdir()?;
    let limit = Duration::from_secs(seconds.unwrap_or(LIMIT));
    let is_test = words.first() == Some(&"test") && !cwd.join("test").is_file();
    let mut of_deno = false;
    let ran = if is_test {
        let mut near = cwd.to_owned();
        let (mut files, mut flags) = (Vec::new(), Vec::new());
        for a in &words[1..] {
            match crate::platform::canonical(&cwd.join(a)) {
                Ok(p) if !a.starts_with('-') => {
                    near.clone_from(&p);
                    files.push(p);
                }
                _ => flags.push((*a).to_owned()),
            }
        }
        let r = testing::runner(e.root(), &near).ok_or_else(|| failure("no package here says how to test it; Vitest, Jest, Mocha and node --test are known"))?;
        if r.kind == Kind::Deno {
            return Err(failure("Deno measures no tests; name a file to run"));
        }
        if r.kind == Kind::Jest {
            // Its helpers are killed before they can tell anything.
            flags.push("--runInBand".to_owned());
        }
        let mut c = testing::command(e.root(), &r, &files)?;
        c.args(flags);
        measured(&mut c, &dir, limit)?;
        execute(c, limit)
    } else {
        let mut c = program(e, cwd, words)?;
        of_deno = Path::new(c.get_program()).file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("deno"));
        measured(&mut c, &dir, limit)?;
        execute(c, limit)
    };
    let mut seen = Seen::default();
    for f in std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|f| f.path()) {
        let Ok(text) = std::fs::read(&f) else { continue };
        let thread = match f.extension().and_then(|x| x.to_str()) {
            Some("json") => serde_json::from_slice(&text).ok(),
            Some("cpuprofile") => serde_json::from_slice(&text).ok().map(|profile| {
                let maps = if of_deno { deno_maps(&profile) } else { HashMap::new() };
                Thread { profile, maps, memory: 0 }
            }),
            _ => None,
        };
        if let Some(t) = thread {
            seen.add(&t);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    let ran = ran?;
    if seen.threads == 0 {
        let why = if ran.stopped { "it was too busy to end when its time was over; let it end by itself" } else { "it ran nothing in Node, Bun or Deno, or was killed" };
        return Err(failure(format!("nothing was measured: {why}\n{}", testing::tail(&ran.output, 20)).trim()));
    }
    Ok(told(e.root(), &seen, &ran, seconds))
}

fn tempdir() -> Result<PathBuf, Value> {
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("semadex-profile-{}-{time}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| failure(format!("{}: {e}", dir.display())))?;
    Ok(dir)
}

fn told(root: &Path, seen: &Seen, ran: &Ran, asked: Option<u64>) -> Value {
    let own = |f: &str| {
        let s = crate::platform::slash(Path::new(f));
        Path::new(f).starts_with(root) && !s.contains("/node_modules/")
    };
    let short = |f: &str| -> String {
        let s = crate::platform::slash(Path::new(f));
        // The name of the package is enough of a path in node_modules.
        if let Some((_, r)) = s.rsplit_once("/node_modules/") {
            return r.to_owned();
        }
        Path::new(f).strip_prefix(root).map_or_else(|_| s, crate::platform::slash)
    };
    let share = |t: u64| format!("{:>5.1}%", t as f64 * 100.0 / seen.total.max(1) as f64);
    let ms = |t: u64| (t as f64 / 100.0).round() / 10.0;
    // Less than one in two hundred is noise.
    let least = seen.total / 200;
    let place = |f: &Function| if f.file.is_empty() { String::new() } else { format!("  {}:{}", short(&f.file), f.line) };
    let mut functions: Vec<(&Function, u64, u64)> = seen.functions.iter().map(|(f, (a, b))| (f, *a, *b)).collect();
    functions.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| (&a.0.file, a.0.line).cmp(&(&b.0.file, b.0.line))));
    let mut with: Vec<_> = functions.iter().filter(|(f, _, all)| own(&f.file) && *all > least).collect();
    with.sort_by_key(|(_, _, all)| std::cmp::Reverse(*all));
    let mut lines: Vec<_> = seen.lines.iter().filter(|((f, _), (t, _))| own(f) && *t > least).collect();
    lines.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(b.0)));

    let threads = if seen.threads == 1 { "1 thread".to_owned() } else { format!("{} processes and workers", seen.threads) };
    let memory = if seen.memory > 0 { format!("; at most {} MB of memory", seen.memory.div_ceil(1 << 20)) } else { String::new() };
    let mut text = vec![format!(
        "{:.2} s of work in {:.2} s, in {threads} ({} samples); {} of it to free memory{memory}",
        seen.total as f64 / 1e6,
        ran.seconds,
        seen.samples,
        share(seen.collecting).trim()
    )];
    let mut section = |title: &str, all: Vec<String>| {
        if !all.is_empty() {
            text.push(format!("\n{title}"));
            text.extend(all);
        }
    };
    section("Functions of the project, with what they call:", with.iter().take(PRINTED).map(|(f, _, all)| format!("{}  {}{}", share(*all), f.name, place(f))).collect());
    section("Lines of the project, without what they call:", lines.iter().take(PRINTED).map(|((f, l), (t, name))| format!("{}  {}:{l}  in {name}", share(*t), short(f))).collect());
    section("All functions, without what they call:", functions.iter().filter(|(_, o, _)| *o > least).take(PRINTED).map(|(f, o, _)| format!("{}  {}{}", share(*o), f.name, place(f))).collect());
    if seen.packed > seen.total / 20 {
        text.push(format!("\nFor {} of the time the line is unknown: a tool packed the code into long lines.", share(seen.packed).trim()));
    }
    let ok = ran.stopped && asked.is_some() || ran.code == Some(0);
    if ran.stopped {
        text.push(format!("\nIt was stopped after {:.0} s; `--seconds N` in front of the program changes that.", ran.seconds));
    } else if !ok {
        text.push(format!("\nIt ended with {}:\n{}", ran.code.map_or("a signal".to_owned(), |c| format!("code {c}")), testing::tail(&ran.output, 10)));
    }
    let data: Vec<Value> = functions.iter().filter(|(_, o, a)| o.max(a) > &0).take(KEPT).map(|(f, o, all)| json!({"name": f.name, "file": short(&f.file), "line": f.line, "own_ms": ms(*o), "ms": ms(*all)})).collect();
    let of_lines: Vec<Value> = lines.iter().take(KEPT).map(|((f, l), (t, name))| json!({"file": short(f), "line": l, "own_ms": ms(*t), "in": name})).collect();
    json!({"ok": ok, "text": text.join("\n"), "data": {"ms": ms(seen.total), "seconds": ran.seconds, "threads": seen.threads, "memory": seen.memory, "collecting_ms": ms(seen.collecting), "functions": data, "lines": of_lines, "code": ran.code}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_that_calls_itself_counts_once() {
        let frame = |name: &str, line: i64| json!({"functionName": name, "scriptId": "1", "url": "file:///p/a.js", "lineNumber": line, "columnNumber": 1});
        let t: Thread = serde_json::from_value(json!({"memory": 5, "profile": {
            "nodes": [
                {"id": 1, "callFrame": frame("(root)", -1), "children": [2, 5]},
                {"id": 2, "callFrame": frame("a", 0), "children": [3]},
                {"id": 3, "callFrame": frame("b", 4), "children": [4]},
                {"id": 4, "callFrame": frame("a", 0), "positionTicks": [{"line": 2, "ticks": 1}, {"line": 3, "ticks": 1}]},
                {"id": 5, "callFrame": frame("(idle)", -1)},
            ],
            "samples": [2, 3, 4, 5, 4], "timeDeltas": [0, 10, 20, 40, 100]
        }})).unwrap();
        let mut s = Seen::default();
        s.add(&t);
        let f = |name: &str, line| s.functions[&Function { name: name.into(), file: "/p/a.js".into(), line }];
        assert_eq!((f("a", 1), f("b", 5), s.total), ((50, 70), (20, 60), 70));
        assert_eq!(s.lines[&("/p/a.js".into(), 2)].0, 20);
    }
}
