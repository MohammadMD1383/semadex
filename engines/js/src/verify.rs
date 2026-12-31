//! `verify` where no config of TypeScript lies in the root: the compiler of each package that has
//! one, and Node for JavaScript.

use crate::tasks::{answer, count};
use crate::{Answer, Engine, failure, syntax};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const READER: &str = include_str!("verify.cjs");

fn shown(root: &Path, f: &Path) -> String {
    crate::platform::slash(f.strip_prefix(root).unwrap_or(f))
}

/// Whether the nearest `package.json` says that its files are modules.
fn kind(f: &Path, root: &Path) -> &'static str {
    match f.extension().and_then(|x| x.to_str()) {
        Some("mjs") => return "module",
        Some("cjs") => return "script",
        _ => {}
    }
    let near = f.ancestors().skip(1).take_while(|d| d.starts_with(root)).find_map(|d| std::fs::read(d.join("package.json")).ok());
    let near: Value = near.and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
    // Without a word Node looks at the file. Bundlers read it as either.
    if near["type"] == "module" { "module" } else { "any" }
}

fn is_for_a_bundler(file: &Path, source: &str) -> bool {
    let allocator = oxc_allocator::Allocator::default();
    let plain = oxc_span::SourceType::from_path(file).unwrap_or_default().with_jsx(false).with_unambiguous(true);
    let reads = oxc_parser::Parser::new(&allocator, source, plain).parse().diagnostics.is_empty();
    !reads && syntax::errors(file, source).is_empty()
}

/// Problems that the compiler of a package prints.
fn compiled(root: &Path, dir: &Path) -> Result<Vec<Value>, String> {
    let bin = dir.ancestors().take_while(|d| d.starts_with(root)).find_map(|d| crate::platform::existing_bin(&d.join("node_modules/.bin/tsc")));
    let Some(bin) = bin else { return Err(String::new()) };
    let out = Command::new(bin).args(["--build", "--noEmit", "--pretty", "false"]).current_dir(dir).stdin(Stdio::null()).output().map_err(|e| format!("tsc: {e}"))?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut found = Vec::new();
    for l in said.lines() {
        let read = || {
            let (place, rest) = l.split_once("): ")?;
            let (file, at) = place.rsplit_once('(')?;
            let (line, col) = at.split_once(',')?;
            let (severity, message) = rest.split_once(' ')?;
            let (code, message) = message.split_once(": ")?;
            Some(json!({"file": shown(root, &dir.join(file)), "line": line.parse::<u32>().ok()?, "col": col.parse::<u32>().ok()?, "severity": severity, "code": code, "message": message}))
        };
        found.extend(read());
    }
    if found.is_empty() && !out.status.success() {
        let why: Vec<&str> = said.lines().take(4).collect();
        return Err(format!("{}: tsc failed: {}", shown(root, dir), why.join(" ")));
    }
    Ok(found)
}

pub fn run(e: &Engine) -> Answer {
    let root = e.root();
    let files = e.all_files();
    let ending = |f: &Path, all: &[&str]| f.extension().and_then(|x| x.to_str()).is_some_and(|x| all.contains(&x));
    // The outermost configs. Below them a config is a part or a sample.
    let typed: BTreeSet<PathBuf> = files.iter().filter(|f| ending(f, &["ts", "tsx", "mts", "cts"])).filter_map(|f| {
        f.ancestors().skip(1).take_while(|d| d.starts_with(root)).find(|d| d.join("tsconfig.json").is_file()).map(Path::to_owned)
    }).collect();
    let (mut problems, mut notes, mut told) = (Vec::new(), Vec::new(), Vec::new());
    let mut lacking = Vec::new();
    for dir in &typed {
        match compiled(root, dir) {
            Ok(found) => problems.extend(found),
            Err(why) if why.is_empty() => lacking.push(shown(root, &dir.join("tsconfig.json"))),
            Err(why) => notes.push(why),
        }
    }
    let checked = typed.len() - notes.len() - lacking.len();
    if let Some(first) = lacking.first() {
        let more = if lacking.len() > 1 { format!(" and {} more", lacking.len() - 1) } else { String::new() };
        notes.push(format!("not checked, because TypeScript is not installed: {first}{more}"));
    }
    if checked > 0 {
        told.push(format!("tsc checked {}", count(checked, "package")));
    }

    let (flow_problems, flow_notes, flow_checked) = crate::flow::verify_projects(root, &files);
    problems.extend(flow_problems);
    notes.extend(flow_notes);
    if flow_checked > 0 {
        told.push(format!("flow checked {}", count(flow_checked, "project")));
    }

    let under_flow = |f: &Path| f.ancestors().skip(1).take_while(|d| d.starts_with(root)).any(|d| d.join(".flowconfig").is_file());
    let plain: Vec<&PathBuf> = files.iter().filter(|f| ending(f, &["js", "mjs", "cjs"]) && !under_flow(f)).collect();
    if !plain.is_empty() {
        let asked: Vec<_> = plain.iter().map(|f| json!([f, kind(f, root)])).collect();
        let node = Command::new("node").args(["--experimental-vm-modules", "--no-warnings", "-e", READER]).current_dir(root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let mut node = node.map_err(|e| failure(format!("node: {e}")))?;
        if let Some(mut to) = node.stdin.take() {
            let _ = to.write_all(json!(asked).to_string().as_bytes());
        }
        let out = node.wait_with_output().map_err(|e| failure(format!("node: {e}")))?;
        if !out.status.success() {
            return Err(failure(format!("node: {}", String::from_utf8_lossy(&out.stderr).lines().rfind(|l| !l.is_empty()).unwrap_or("failed"))));
        }
        let mut compile = 0;
        for l in String::from_utf8_lossy(&out.stdout).lines() {
            let Ok(p) = serde_json::from_str::<Value>(l) else { continue };
            let file = Path::new(p["file"].as_str().unwrap_or(""));
            // JSX and types are for a bundler.
            if is_for_a_bundler(file, &std::fs::read_to_string(file).unwrap_or_default()) {
                compile += 1;
                continue;
            }
            problems.push(json!({"file": shown(root, file), "line": p["line"], "col": p["col"], "severity": "error", "message": p["message"]}));
        }
        told.push(format!("Node read {}", count(plain.len() - compile, "JavaScript file")));
        if compile > 0 {
            notes.push(format!("{} not JavaScript as Node knows it, such as JSX; `semadex check` read {}", if compile == 1 { "1 file is".to_owned() } else { format!("{compile} files are") }, if compile == 1 { "it" } else { "them" }));
        }
    }
    let line = |p: &Value| {
        let code = p["code"].as_str().map(|c| format!(" [{c}]")).unwrap_or_default();
        format!("{}:{}:{}: {}: {}{code}", p["file"].as_str().unwrap_or(""), p["line"], p["col"], p["severity"].as_str().unwrap_or("error"), p["message"].as_str().unwrap_or(""))
    };
    let mut text: Vec<String> = problems.iter().map(line).collect();
    let what = if told.is_empty() { "there is nothing that a compiler reads".to_owned() } else { told.join(", ") };
    text.push(if problems.is_empty() { format!("No problems: {what}.") } else { format!("{}: {what}.", count(problems.len(), "problem")) });
    text.extend(notes.iter().map(|n| format!("note: {n}")));
    let mut v = answer(text.join("\n"), json!({"problems": problems, "notes": notes}))?;
    v["ok"] = json!((!told.is_empty() || notes.is_empty()) && !problems.iter().any(|p| p["severity"] == "error"));
    Ok(v)
}
