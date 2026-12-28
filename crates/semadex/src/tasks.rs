//! Project tasks: the build, tests and formatters the project already has, run with one name
//! and with their problems read out of the output.

use crate::error::{Error, Result};
use crate::platform;
use crate::plugin::TaskSpec;
use crate::text;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Lines of output kept when a task fails and none of its problems could be read.
const TAIL: usize = 40;

/// The same for a task that is run for its output.
const SHOWN: usize = 400;

/// How often the one who waits hears what a program printed last.
const NEWS: Duration = Duration::from_secs(30);

/// For a program that was asked to stop.
const GRACE: Duration = Duration::from_secs(5);

pub fn run(ws: &Workspace, t: &TaskSpec, extra: Vec<String>, within: Option<Duration>) -> Result<Value> {
    let begin = std::time::Instant::now();
    let program = &t.command[0];
    let dir = t.dir.as_ref().unwrap_or(&ws.root);
    let mut c = platform::command(program, Some(dir));
    c.args(&t.command[1..]).args(extra).current_dir(dir).env("NO_COLOR", "1").env("TERM", "dumb");
    let ran = execute(c, within, GRACE)?;
    let (ok, text) = (ran.code == Some(0) && !ran.stopped, ran.output);
    let (problems, rest) = parse(ws, t, &text);
    let mut v = json!({
        "task": t.name, "ok": ok, "code": ran.code.filter(|_| !ran.stopped),
        "seconds": (begin.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        "problems": problems,
    });
    if ran.stopped {
        v["stopped"] = json!(true);
    }
    if let Some(mut n) = count(&t.counts, &text) {
        n["of"] = json!(t.counted.as_deref().unwrap_or("tests"));
        v["counts"] = n;
    }
    // A failure that names no place, such as a panic in Go, is explained by what stands around it.
    let explained = problems.iter().any(|p| p["severity"] == "error" && p["path"].is_string());
    if t.show || (ran.stopped || !ok && !explained) {
        // Problems are listed on their own.
        let all = t.show && problems.iter().all(|p| p["severity"] != "error");
        let (lines, kept) = (if all { text.lines().collect() } else { rest }, if t.show { SHOWN } else { TAIL });
        let lines = without_repeats(&lines);
        v["output"] = json!(lines[lines.len().saturating_sub(kept)..].join("\n"));
    }
    Ok(v)
}

/// Lines that say the same one after the other, once and with their number.
fn without_repeats(lines: &[&str]) -> Vec<String> {
    lines.chunk_by(|a, b| a == b).flat_map(|same| match same.len() {
        n @ 3.. if !same[0].trim().is_empty() => vec![format!("{}  ({n} times)", same[0])],
        n => vec![same[0].to_owned(); n],
    }).collect()
}

/// How a program ended.
pub struct Ran {
    /// None if a signal ended it.
    pub code: Option<i32>,
    /// Whether its time was over.
    pub stopped: bool,
    pub output: String,
}

/// Runs a program to its end, or for so long, when it is asked to stop with all it started. Who waits for long is
/// told what it printed last, so that a test that hangs has a name.
pub fn execute(mut c: Command, limit: Option<Duration>, grace: Duration) -> Result<Ran> {
    let name = c.get_program().to_string_lossy().into_owned();
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if limit.is_some() {
        platform::isolate_process_group(&mut c);
    } else {
        platform::hide_window(&mut c);
    }
    let job = limit.and_then(|_| platform::Job::new());
    let mut child = c.spawn().map_err(|e| Error::io(name, e))?;
    if let Some(j) = &job {
        j.assign(&child);
    }
    let last: Arc<Mutex<String>> = Default::default();
    let read = |mut from: Box<dyn Read + Send>| {
        let last = last.clone();
        std::thread::spawn(move || {
            let (mut all, mut part) = (Vec::new(), [0; 8192]);
            while let Ok(n @ 1..) = from.read(&mut part) {
                all.extend_from_slice(&part[..n]);
                let end = &all[all.len().saturating_sub(400)..];
                if let Some(l) = String::from_utf8_lossy(end).lines().rev().find(|l| !l.trim().is_empty()) {
                    *last.lock().unwrap() = l.trim().to_owned();
                }
            }
            String::from_utf8_lossy(&all).into_owned()
        })
    };
    let (out, err) = (read(Box::new(child.stdout.take().expect("piped"))), read(Box::new(child.stderr.take().expect("piped"))));
    let pid = child.id();
    #[cfg(unix)]
    let signal = |s: i32| {
        // SAFETY: only sends a signal, to the group that was made for this program.
        unsafe { libc::kill(-(pid as i32), s) }
    };
    let begin = Instant::now();
    let (mut end, mut news) = (limit.map(|l| begin + l), begin + NEWS);
    let mut stopped = false;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| Error::io("wait", e))? {
            break s;
        }
        if end.is_some_and(|e| Instant::now() > e) {
            #[cfg(unix)]
            {
                signal(if stopped { libc::SIGKILL } else { libc::SIGTERM });
            }
            #[cfg(windows)]
            {
                if stopped {
                    if let Some(j) = &job {
                        j.terminate();
                    }
                    let _ = child.kill();
                } else {
                    platform::send_ctrl_break(pid);
                }
            }
            stopped = true;
            end = Some(Instant::now() + grace);
        }
        if Instant::now() > news {
            let said = last.lock().unwrap().clone();
            let said = if said.is_empty() { "nothing printed yet".to_owned() } else { format!("last printed: {said}") };
            eprintln!("running for {} s, {said}", begin.elapsed().as_secs());
            news += NEWS;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(30));
    };
    if stopped {
        #[cfg(unix)]
        {
            // What it started can need a moment longer.
            let until = Instant::now() + grace;
            while signal(0) == 0 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(30));
            }
            signal(libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            if let Some(j) = &job {
                j.terminate();
            }
        }
    }
    #[cfg(windows)]
    drop(job);
    let output = out.join().unwrap_or_default() + &err.join().unwrap_or_default();
    Ok(Ran { code: status.code(), stopped, output })
}

/// How many tests ran, so that a filter that fits none doesn't look like a success.
fn count(patterns: &[String], output: &str) -> Option<Value> {
    const GROUPS: [&str; 4] = ["passed", "failed", "skipped", "total"];
    let patterns: Vec<_> = patterns.iter().filter_map(|p| regex_lite::Regex::new(p).ok()).collect();
    let mut sums = [0u64; 4];
    let mut any = false;
    for c in output.lines().filter_map(|l| patterns.iter().find_map(|p| p.captures(l))) {
        any = true;
        for (sum, g) in sums.iter_mut().zip(GROUPS) {
            *sum += c.name(g).map_or(0, |m| m.as_str().parse::<u64>().unwrap_or(1));
        }
    }
    let [passed, failed, skipped, total] = sums;
    any.then(|| json!({"passed": passed + total.saturating_sub(failed + skipped), "failed": failed, "skipped": skipped}))
}

/// The problems in what a program printed, and the lines that are about something else.
fn parse<'a>(ws: &Workspace, t: &TaskSpec, output: &'a str) -> (Vec<Value>, Vec<&'a str>) {
    let dir = t.dir.as_ref().unwrap_or(&ws.root);
    let patterns: Vec<_> = t.problems.iter().filter_map(|p| regex_lite::Regex::new(p).ok()).collect();
    let (mut out, mut rest): (Vec<Value>, Vec<&str>) = Default::default();
    let mut lines = output.lines().peekable();
    while let Some(l) = lines.next() {
        let find = |l| patterns.iter().find_map(|p| p.captures(l));
        let Some(c) = find(l) else {
            rest.push(l);
            continue;
        };
        let get = |n: &str| c.name(n).map(|m| m.as_str());
        let num = |n: &str| get(n).and_then(|v| v.parse::<u64>().ok());
        let severity = match get("severity").unwrap_or("error").to_lowercase() {
            s if s.starts_with('w') => "warning",
            s if s.starts_with('i') => "info",
            _ => "error",
        };
        let mut o = json!({});
        if let Some(f) = get("file") {
            let path = if f.starts_with("file://") {
                text::path_of(f).unwrap_or_else(|| dir.join(f))
            } else if cfg!(windows) && f.starts_with('/') && platform::has_drive_prefix(&f[1..]) {
                platform::normalize_path(std::path::PathBuf::from(&f[1..]))
            } else {
                platform::normalize_path(dir.join(f))
            };
            o["path"] = json!(ws.shown(&path));
        }
        for k in ["line", "col"] {
            if let Some(n) = num(k) {
                o[k] = json!(n);
            }
        }
        o["severity"] = json!(severity);
        if let Some(c) = get("code") {
            o["code"] = json!(c);
        }
        let mut message = get("message").unwrap_or(l).trim().to_owned();
        for _ in 0..if severity == "error" { t.details } else { 0 } {
            let Some(more) = lines.next_if(|l| !l.trim().is_empty() && find(l).is_none()) else { break };
            message.push('\n');
            message.push_str(more.trim_end());
        }
        o["message"] = json!(message);
        // Maven prints each error twice.
        if !out.contains(&o) {
            out.push(o);
        }
    }
    (out, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn a_line_that_repeats_is_shown_once() {
        assert_eq!(without_repeats(&["a", "b", "b", "b", "c", "c", "", "", ""]), ["a", "b  (3 times)", "c", "c", "", "", ""]);
    }

    #[test]
    fn tests_are_counted_in_the_output_of_each_runner() {
        let plugin = |text: &str, task: &str| {
            let all = crate::plugin::parse(text, Path::new("")).unwrap().tasks;
            all.into_iter().find(|t| t.name == task && !t.counts.is_empty()).unwrap().counts
        };
        let rust = plugin(include_str!("../../../plugins/rust/plugin.toml"), "test");
        let go = plugin(include_str!("../../../plugins/go/plugin.toml"), "test");
        let php = plugin(include_str!("../../../plugins/php/plugin.toml"), "test");
        let js = plugin(include_str!("../../../plugins/js/plugin.toml"), "{script}");
        let cargo = "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 9 filtered out; finished in 0.00s\n\
            test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s";
        for (patterns, output, expected) in [
            (&rust, cargo, Some([4, 2, 1])),
            (&rust, "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.00s", Some([0, 0, 0])),
            (&rust, "error: could not compile", None),
            (&go, "ok  \ta.b/c\t0.003s\nok  \ta.b/d\t(cached)\nFAIL\ta.b/e\t0.1s\nFAIL\n?   \ta.b/f\t[no test files]", Some([2, 1, 0])),
            (&go, "ok  \ta.b/c\t0.003s [no tests to run]", Some([0, 0, 0])),
            (&php, "##teamcity[testCount count='5' flowId='1']\n##teamcity[testFailed name='a' message='no']\n##teamcity[testIgnored name='b']", Some([3, 1, 1])),
            (&php, "No tests executed!", Some([0, 0, 0])),
            (&js, "Tests:       1 failed, 2 skipped, 12 passed, 15 total", Some([12, 1, 2])),
            (&js, "      Tests  1 failed | 7 passed (8)", Some([7, 1, 0])),
            (&js, ". test:spec:       Tests  298 passed (298)", Some([298, 0, 0])),
            (&js, "      Tests  7 passed | 1 skipped (8)", Some([7, 0, 1])),
            (&js, "  12 passing (30ms)\n  2 failing", Some([12, 2, 0])),
            (&js, " 4 pass\n 0 fail\n 9 expect() calls", Some([4, 0, 0])),
            (&js, "# tests 3\n# pass 2\n# fail 1\n# skipped 0", Some([2, 1, 0])),
            (&js, "webpack compiled in 30 ms", None),
        ] {
            let expected = expected.map(|[p, f, s]| json!({"passed": p, "failed": f, "skipped": s}));
            assert_eq!(count(patterns, output), expected, "{output}");
        }
    }
}
