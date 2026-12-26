//! Project tasks: the build, tests and formatters the project already has, run with one name
//! and with their problems read out of the output.

use crate::error::{Error, Result};
use crate::plugin::TaskSpec;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::process::{Command, Stdio};

/// Lines of output kept when a task fails and none of its problems could be read.
const TAIL: usize = 40;

/// The same for a task that is run for its output.
const SHOWN: usize = 400;

pub fn run(ws: &Workspace, t: &TaskSpec, extra: Vec<String>) -> Result<Value> {
    let begin = std::time::Instant::now();
    let program = &t.command[0];
    let dir = t.dir.as_ref().unwrap_or(&ws.root);
    let out = Command::new(program)
        .args(&t.command[1..])
        .args(extra)
        .current_dir(dir)
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .output()
        .map_err(|e| Error::io(program, e))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let (problems, rest) = parse(ws, t, &text);
    let mut v = json!({
        "task": t.name, "ok": out.status.success(), "code": out.status.code(),
        "seconds": (begin.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        "problems": problems,
    });
    if t.show || !out.status.success() && !problems.iter().any(|p| p["severity"] == "error") {
        // Problems are listed on their own.
        let all = t.show && problems.iter().all(|p| p["severity"] != "error");
        let (lines, kept) = (if all { text.lines().collect() } else { rest }, if t.show { SHOWN } else { TAIL });
        v["output"] = json!(lines[lines.len().saturating_sub(kept)..].join("\n"));
    }
    Ok(v)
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
            o["path"] = json!(ws.shown(&dir.join(f)));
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
