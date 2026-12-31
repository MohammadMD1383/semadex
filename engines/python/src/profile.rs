//! `semadex run profile`: where a program spends its time.

use crate::coverage::{Folder, failures, watch};
use crate::graph::shown;
use crate::run::Project;
use ruff_db::system::{SystemPath, SystemPathBuf};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::process::Stdio;
use std::time::{Duration, Instant};
use ty_project::{Db, ProjectDatabase};

/// How long a program runs when nothing else is said. The core waits ten minutes.
const SECONDS: u64 = 60;
const PRINTED: usize = 20;
const KEPT: usize = 200;

type Function = (String, u64, String);

pub fn run(db: &ProjectDatabase, args: &[&str], cwd: &SystemPathBuf) -> Result<(bool, String, Value), String> {
    let (mut seconds, mut args) = (SECONDS, args);
    if let ["--seconds", n, rest @ ..] = args {
        seconds = n.parse().map_err(|_| format!("`{n}` is not a number of seconds"))?;
        args = rest;
    }
    if args.is_empty() {
        return Err("name what to run: `FILE.py [ARGS]`, `-m MODULE [ARGS]`, `test [PYTEST-ARGS]` or a command of the environment".into());
    }
    let root = db.project().root(db).to_path_buf();
    let p = Project::at(root.as_std_path());
    let rest: Vec<String> = args[1..].iter().map(|s| s.to_string()).collect();
    let mut c = match args[0] {
        "test" => p.test_command(&rest)?,
        "-m" => {
            let mut c = p.python();
            c.args(args);
            c
        }
        f if f.ends_with(".py") => {
            let mut c = p.python();
            c.arg(SystemPath::absolute(f, cwd).as_std_path()).args(&rest);
            c
        }
        name => {
            let mut c = p.command(p.program(name).ok_or_else(|| format!("no `{name}` in the project's environment"))?);
            c.args(&rest);
            c
        }
    };
    if args[0] != "test" {
        c.current_dir(cwd.as_std_path());
    }
    let out = Folder::new("profile")?;
    watch(&mut c)?;
    let printed = out.0.join("printed.txt");
    let file = std::fs::File::create(&printed).map_err(|e| e.to_string())?;
    let copy = file.try_clone().map_err(|e| e.to_string())?;
    let mut child = c.env("SEMADEX_PROFILE", &out.0).stdin(Stdio::null()).stdout(file).stderr(copy).spawn().map_err(|e| format!("{} can't be started: {e}", args[0]))?;
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut was_ended = false;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(s);
        }
        if Instant::now() > end + Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        if Instant::now() > end && !was_ended {
            // Every process of the run looks for it.
            was_ended = true;
            let _ = std::fs::write(out.0.join("stop"), "");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = Vec::new();
    let _ = std::fs::File::open(&printed).map(|f| f.take(1 << 20).read_to_end(&mut said));
    let said = String::from_utf8_lossy(&said).into_owned();

    let mut runs: Vec<Value> = Vec::new();
    for e in std::fs::read_dir(&out.0).map_err(|e| e.to_string())?.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")) {
        runs.extend(std::fs::read(e.path()).ok().and_then(|t| serde_json::from_slice::<Value>(&t).ok()));
    }
    let is_ok = was_ended || status.is_some_and(|s| s.success());
    if runs.is_empty() {
        let last: Vec<&str> = said.lines().rev().filter(|l| !l.trim().is_empty()).take(12).collect();
        return Err(format!("it left nothing to look at:\n{}", last.into_iter().rev().collect::<Vec<_>>().join("\n")));
    }

    let root_norm = normalize_path(root.as_str());
    let is_own = |f: &str| {
        let norm = normalize_path(f);
        norm.starts_with(&root_norm) && !norm.contains("site-packages") && !norm[root_norm.len()..].contains("/.")
    };
    let (mut own, mut with): (HashMap<Function, f64>, HashMap<Function, f64>) = Default::default();
    let mut lines: BTreeMap<(String, u64, String), f64> = BTreeMap::new();
    let (mut total, mut waited) = (0.0, 0.0);
    for r in &runs {
        let codes: Vec<Function> = r["codes"].as_array().into_iter().flatten().map(|c| (c[0].as_str().unwrap_or("").to_string(), c[1].as_u64().unwrap_or(0), c[2].as_str().unwrap_or("").to_string())).collect();
        for s in r["stacks"].as_array().into_iter().flatten() {
            let time = s[0].as_f64().unwrap_or(0.0);
            let frames: Vec<(usize, u64)> = s[1].as_array().into_iter().flatten().map(|f| (f[0].as_u64().unwrap_or(0) as usize, f[1].as_u64().unwrap_or(0))).collect();
            let Some(top) = frames.first().and_then(|(c, _)| codes.get(*c)) else { continue };
            // Threads of a pool that have nothing to do.
            if waits(top) && !frames.iter().any(|(c, _)| codes.get(*c).is_some_and(|c| is_own(&c.0))) {
                waited += time;
                continue;
            }
            total += time;
            *own.entry(top.clone()).or_default() += time;
            let mut seen = HashSet::new();
            for (c, _) in &frames {
                if let Some(f) = codes.get(*c)
                    && seen.insert(*c)
                {
                    *with.entry(f.clone()).or_default() += time;
                }
            }
            // The project's own line that the time goes to, with what it calls elsewhere.
            if let Some((c, line)) = frames.iter().find(|(c, _)| codes.get(*c).is_some_and(|c| is_own(&c.0))) {
                *lines.entry((codes[*c].0.clone(), *line, codes[*c].2.clone())).or_default() += time;
            }
        }
    }
    let sum = |k: &str| runs.iter().filter_map(|r| r[k].as_f64()).sum::<f64>();
    let wall = runs.iter().filter_map(|r| r["wall"].as_f64()).fold(0.0, f64::max);
    let memory = runs.iter().filter_map(|r| r["memory"].as_u64()).max().unwrap_or(0);
    let total = if total > 0.0 { total } else { 1.0 };
    let share = |t: f64| format!("{:>5.1}% {:>8.3}s", t * 100.0 / total, t);
    let place = |f: &str| if f.starts_with('<') { f.to_string() } else { short(f, cwd) };
    let named = |f: &Function| if f.2 == "<module>" { place(&f.0) } else { format!("{}  {}:{}", f.2, place(&f.0), f.1) };
    let ordered = |m: &HashMap<Function, f64>, own_only: bool| {
        let mut all: Vec<(Function, f64)> = m.iter().filter(|(f, t)| **t > total * 0.001 && (!own_only || is_own(&f.0))).map(|(f, t)| (f.clone(), *t)).collect();
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        all
    };
    let (functions, all) = (ordered(&with, true), ordered(&own, false));
    let mut by_line: Vec<_> = lines.into_iter().filter(|(_, t)| *t > total * 0.001).collect();
    by_line.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut text = Vec::new();
    let processes = if runs.len() > 1 { format!(" in {} processes", runs.len()) } else { String::new() };
    text.push(format!("{wall:.2}s{processes}, {:.2}s of it on the processor; at most {} MB{}.", sum("cpu"), memory >> 20, if was_ended { format!("; ended after {seconds}s") } else { String::new() }));
    if !is_ok {
        let failed = failures(&said);
        text.push(if failed.is_empty() { format!("It failed: {}", said.trim().lines().last().unwrap_or("no reason given")) } else { format!("{} tests failed.", failed.len()) });
    }
    if waited > total * 0.05 {
        text.push(format!("Threads with nothing to do are left out ({waited:.1}s)."));
    }
    let mut section = |title: &str, rows: Vec<String>| {
        if !rows.is_empty() {
            text.push(String::new());
            text.push(title.to_string());
            text.extend(rows.into_iter().take(PRINTED).map(|r| format!("  {r}")));
        }
    };
    section("Functions of the project, with what they call:", functions.iter().map(|(f, t)| format!("{}  {}", share(*t), named(f))).collect());
    section("Lines of the project, with what they call elsewhere:", by_line.iter().map(|((f, l, name), t)| format!("{}  {}:{l}  in {name}", share(*t), place(f))).collect());
    section("All functions, without what they call:", all.iter().map(|(f, t)| format!("{}  {}", share(*t), named(f))).collect());
    let item = |(f, t): &(Function, f64)| json!({"file": f.0, "line": f.1, "name": f.2, "seconds": t});
    let data = json!({
        "wall": wall, "cpu": sum("cpu"), "memory": memory, "processes": runs.len(), "ended": was_ended,
        "functions": functions.iter().take(KEPT).map(item).collect::<Vec<_>>(),
        "lines": by_line.iter().take(KEPT).map(|((f, l, n), t)| json!({"file": f, "line": l, "name": n, "seconds": t})).collect::<Vec<_>>(),
        "own": all.iter().take(KEPT).map(item).collect::<Vec<_>>(),
    });
    Ok((is_ok, text.join("\n"), data))
}

fn normalize_path(path: &str) -> String {
    let s = path.replace('\\', "/");
    if cfg!(windows) { s.to_ascii_lowercase() } else { s }
}

/// Waiting for work, by where Python's own library does it.
fn waits(f: &Function) -> bool {
    let file = f.0.rsplit(['/', '\\']).next().unwrap_or("");
    let name = f.2.rsplit('.').next().unwrap_or("");
    matches!((file, name), ("threading.py", "wait" | "join" | "_wait_for_tstate_lock" | "acquire") | ("selectors.py", "select") | ("queue.py", "get") | ("connection.py", "_poll" | "wait" | "_recv") | ("thread.py", "_worker") | ("popen_fork.py", "poll") | ("subprocess.py", "_try_wait"))
}

/// Without the folders in front of a package that everybody knows.
fn short(path: &str, cwd: &SystemPath) -> String {
    let slash = path.replace('\\', "/");
    for mark in ["/site-packages/", "/lib/python3", "/Lib/"] {
        if let Some((_, rest)) = slash.split_once(mark) {
            return if mark.starts_with("/lib") { rest.split_once('/').map_or(rest, |(_, r)| r).to_string() } else { rest.to_string() };
        }
    }
    shown(SystemPath::new(path), cwd)
}
