//! Turns results into text for reading, or YAML. The text form is made to be short: an
//! agent pays for every word of it.

use serde_json::Value;
use std::fmt::Write;

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn place(v: &Value) -> String {
    let mut out = s(v, "path").to_owned();
    for k in ["line", "col"] {
        if let Some(n) = v[k].as_u64() {
            let _ = write!(out, ":{n}");
        }
    }
    out
}

fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v["items"].as_array().into_iter().flatten()
}

fn several(n: u64, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// How many tests a task ran, where its output tells.
fn counts(v: &Value) -> String {
    let n = |k: &str| v[k].as_u64().filter(|n| *n > 0).map(|n| format!("{n} {k}"));
    let all: Vec<String> = ["passed", "failed", "skipped"].into_iter().filter_map(n).collect();
    let of = v["of"].as_str().unwrap_or("tests");
    match (v.is_null(), all.is_empty()) {
        (true, _) => String::new(),
        (_, true) => ", but it ran no tests".to_owned(),
        _ if of == "tests" => format!(": {}", all.join(", ")),
        _ => format!(": {}, counted in {of}", all.join(", ")),
    }
}

/// `N of M shown` when a list was cut.
fn more(v: &Value, out: &mut String) {
    let shown = v["items"].as_array().map_or(0, Vec::len) as u64;
    if let Some(total) = v["total"].as_u64().filter(|t| *t > shown) {
        let _ = writeln!(out, "{shown} of {total} shown; --limit 0 shows all");
    }
}

pub fn text(op: &str, v: &Value) -> String {
    let mut o = String::new();
    match op {
        "outline" => {
            // The file is news only when a name was given.
            if crate::platform::is_absolute_any(s(v, "path")) || v.get("inherited").is_some() {
                let _ = writeln!(o, "{}", s(v, "path"));
            }
            outline(&v["symbols"], 0, &mut o);
            if let Some(total) = v["declarations"].as_u64() {
                let _ = writeln!(o, "not all of the {total} declarations; `{}#NAME` shows what is in one, --limit 0 all", s(v, "path"));
            }
            for t in v["inherited"].as_array().into_iter().flatten() {
                let _ = writeln!(o, "{}", s(t, "path"));
                outline(&t["symbols"], 0, &mut o);
            }
        }
        "def" | "typedef" | "impl" => {
            for i in items(v) {
                let _ = writeln!(o, "{}  {}", place(i), s(i, "text"));
            }
        }
        "flow" => {
            for (key, title) in [("from", "It comes from:"), ("to", "It goes to:")] {
                let Some(steps) = v[key].as_array() else { continue };
                let _ = writeln!(o, "{title}");
                if steps.is_empty() {
                    o.push_str("  nothing that can be followed\n");
                }
                flow(steps, 1, &mut o);
            }
            if v["more"] == Value::Bool(true) {
                o.push_str("there is more; --limit 0 shows all\n");
            }
        }
        "history" => {
            if v["uncommitted"] == Value::Bool(true) {
                o.push_str("has changes that are not committed\n");
            }
            let mut path = "";
            for i in items(v) {
                if s(i, "path") != path {
                    path = s(i, "path");
                    let _ = writeln!(o, "{path}");
                }
                let _ = writeln!(o, "  {} {} {}  {}", s(i, "commit"), s(i, "date"), s(i, "author"), s(i, "subject"));
                if !s(i, "patch").is_empty() {
                    let hunks = s(i, "patch").lines().skip_while(|l| !l.starts_with("@@"));
                    hunks.for_each(|l| o.extend([l, "\n"]));
                }
            }
            if v["more"] == Value::Bool(true) {
                o.push_str("there are older ones; --limit 0 shows all\n");
            }
        }
        "trace" => {
            for i in items(v) {
                let name = if s(i, "function").is_empty() { String::new() } else { format!("  in {}", s(i, "function")) };
                let code = if i["missing"] == Value::Bool(true) { "(no such line: inlined code, or the file has changed)" } else { s(i, "text") };
                let _ = writeln!(o, "{}  {code}{name}", place(i));
                for p in i["or"].as_array().into_iter().flatten() {
                    let _ = writeln!(o, "  or {}:{}", p.as_str().unwrap_or(""), i["line"]);
                }
            }
            if let Some(n) = v["others"].as_u64().filter(|n| *n > 0) {
                let _ = writeln!(o, "{n} call{} in code from elsewhere left out", if n == 1 { "" } else { "s" });
            }
        }
        "refs" => {
            let mut file = "";
            for i in items(v) {
                if s(i, "path") != file {
                    file = s(i, "path");
                    let _ = writeln!(o, "{file}");
                }
                let _ = writeln!(o, "  {}:{}  {}", i["line"], i["col"], s(i, "text"));
            }
        }
        "search" => {
            for i in items(v) {
                let within = if s(i, "container").is_empty() { String::new() } else { format!("  in {}", s(i, "container")) };
                let _ = writeln!(o, "{}  {} {}{within}", place(i), s(i, "kind"), s(i, "name"));
            }
        }
        "callers" | "callees" | "supers" | "subs" => {
            for i in items(v) {
                let _ = write!(o, "{}  {} {}", place(i), s(i, "kind"), s(i, "name"));
                if !s(i, "detail").is_empty() {
                    let _ = write!(o, "  {}", s(i, "detail"));
                }
                if let Some(c) = i["calls"].as_array() {
                    let c: Vec<String> = c.iter().map(Value::to_string).collect();
                    let _ = write!(o, "  at line {}", c.join(", "));
                }
                o.push('\n');
            }
        }
        "doc" => {
            let _ = writeln!(o, "{}", s(v, "doc"));
        }
        "body" => {
            let _ = writeln!(o, "{}:{}-{}\n{}", s(v, "path"), v["line"], v["end"], s(v, "code"));
        }
        "complete" => {
            for i in items(v) {
                let old = if i["deprecated"] == Value::Bool(true) { "  deprecated" } else { "" };
                let _ = writeln!(o, "{}", format!("{} {}  {}{old}", s(i, "kind"), s(i, "name"), s(i, "detail")).trim_end());
            }
        }
        "expand" => {
            let _ = writeln!(o, "{}", s(v, "expansion"));
        }
        "signature" => {
            for i in items(v) {
                let mark = if i["active"] == Value::Bool(true) { "* " } else { "" };
                let _ = writeln!(o, "{mark}{}", s(i, "signature"));
            }
            if let Some(p) = v["parameter"].as_u64() {
                let _ = writeln!(o, "at parameter {p}");
            }
        }
        "check" => {
            for p in items(v) {
                problem(p, &mut o);
                for f in p["fixes"].as_array().into_iter().flatten() {
                    let _ = writeln!(o, "  fix {}: {}", f["n"], s(f, "title"));
                }
                if let Some(n) = p["more_fixes"].as_u64() {
                    let _ = writeln!(o, "  {n} more fixes");
                }
            }
            more(v, &mut o);
            if let Some((p, n)) = items(v).find_map(|p| Some((p, p["fixes"][0]["n"].as_u64()?))) {
                let _ = writeln!(o, "To take a fix: fixes {} with pick {n} and apply", place(p));
            }
            let _ = write!(o, "{} in {}", several(v["errors"].as_u64().unwrap_or(0), "error"), several(v["files"].as_u64().unwrap_or(0), "file"));
            if v["complete"] == Value::Bool(false) {
                o.push_str("; certain errors only");
                if v["verify"] == Value::Bool(true) {
                    o.push_str(", `semadex verify` finds the rest");
                }
            }
            o.push('\n');
            notices(v, &mut o);
            if let Some(n) = v["ignored"].as_u64() {
                let _ = writeln!(o, "{n} files were left out, such as test data that the language's own tools ignore; name them to check them");
            }
            if let Some(n) = v["off"].as_u64() {
                let _ = writeln!(o, "{n} turned off in semadex.toml");
            }
            if let Some(u) = v["unchecked"].as_array() {
                let was = if u.len() == 1 { "has no working plugin and was" } else { "have no working plugin and were" };
                let _ = writeln!(o, "{} {was} not checked", several(u.len() as u64, "file"));
            }
            return o;
        }
        "fixes" if v.get("items").is_some() => {
            for i in items(v) {
                let _ = match i["refused"].as_str() {
                    Some(why) => writeln!(o, "-  {}: {why}", s(i, "title")),
                    None => writeln!(o, "{}  {}", i["n"], s(i, "title")),
                };
            }
            if let Some(n) = v["refused"].as_u64() {
                let _ = writeln!(o, "{n} more can't be done here; give a range, as in FILE:3:5-3:9, to see why");
            }
        }
        "fixes" | "rename" | "format" | "imports" => {
            let n = v["files"].as_array().map_or(0, Vec::len);
            let moved = v["moved"].as_array();
            if let Some(refused) = v["refused"].as_array() {
                for why in refused {
                    let _ = writeln!(o, "not formatted: {}", why.as_str().unwrap_or(""));
                }
                if n == 0 {
                    return o;
                }
            }
            if n == 0 && moved.is_none() {
                return "nothing to change\n".into();
            }
            if v["applied"] == Value::Bool(true) {
                for m in moved.into_iter().flatten() {
                    let _ = writeln!(o, "moved {} to {}", m["from"].as_str().unwrap_or(""), m["to"].as_str().unwrap_or(""));
                }
                for f in v["files"].as_array().into_iter().flatten() {
                    let _ = writeln!(o, "changed {}", f.as_str().unwrap_or(""));
                }
                if let Some(new) = v["new_errors"].as_array() {
                    let _ = match new.len() {
                        0 => writeln!(o, "no new errors"),
                        n => writeln!(o, "{}:", several(n as u64, "new error")),
                    };
                    new.iter().for_each(|p| problem(p, &mut o));
                }
                if let Some(new) = v["new_warnings"].as_array() {
                    let _ = writeln!(o, "{}:", several(new.len() as u64, "new warning"));
                    new.iter().take(5).for_each(|p| problem(p, &mut o));
                    if new.len() > 5 {
                        let _ = writeln!(o, "and {} more; `check --changed` shows them", new.len() - 5);
                    }
                }
            } else {
                let _ = writeln!(o, "{}{n} files would change; --apply writes them", s(v, "diff"));
            }
        }
        "tasks" => {
            for i in items(v) {
                let what = if s(i, "about").is_empty() { s(i, "command") } else { s(i, "about") };
                let _ = writeln!(o, "{}  {what}", s(i, "name"));
            }
            let folders: Vec<&Value> = v["folders"].as_array().into_iter().flatten().collect();
            if let Some(first) = folders.first() {
                let _ = writeln!(o, "\nIn folders, run as `{}:{}`:", s(first, "dir"), first["tasks"][0].as_str().unwrap_or(""));
                // Folders with the same tasks share a line.
                let mut kinds: Vec<(String, Vec<&str>)> = Vec::new();
                for f in &folders {
                    let names: Vec<&str> = f["tasks"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    let names = names.join(", ");
                    match kinds.iter_mut().find(|k| k.0 == names) {
                        Some(k) => k.1.push(s(f, "dir")),
                        None => kinds.push((names, vec![s(f, "dir")])),
                    }
                }
                for (names, dirs) in kinds {
                    let _ = writeln!(o, "{}  {names}", dirs.join(" "));
                }
                if let Some(more) = v["more_folders"].as_u64().filter(|n| *n > 0) {
                    let _ = writeln!(o, "({more} more folders; --limit 0 shows all)");
                }
            }
        }
        "run" if v.get("text").is_some() => {
            let _ = writeln!(o, "{}", s(v, "text"));
        }
        "run" => {
            v["problems"].as_array().into_iter().flatten().for_each(|p| problem(p, &mut o));
            if !s(v, "output").is_empty() {
                let _ = writeln!(o, "{}", s(v, "output"));
            }
            let end = match (v["ok"] == Value::Bool(true), v["code"].as_i64()) {
                (true, _) => "ok".to_owned(),
                _ if v["stopped"] == Value::Bool(true) => "was stopped, since its time was over,".to_owned(),
                (_, Some(c)) => format!("failed with exit code {c}"),
                _ => "was killed".to_owned(),
            };
            let _ = writeln!(o, "{} {end} in {}s{}", s(v, "task"), v["seconds"], counts(&v["counts"]));
        }
        "plugins" => {
            for i in items(v) {
                let files: Vec<&str> = i["files"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let _ = writeln!(o, "{} {}  {}: {}  {}", s(i, "id"), s(i, "version"), s(i, "name"), files.join(" "), s(i, "dir"));
                if !s(i, "from").is_empty() {
                    let _ = writeln!(o, "  from {}", s(i, "from"));
                }
            }
            let more: Vec<&str> = v["available"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if !more.is_empty() {
                let _ = writeln!(o, "to install: {}", more.join(", "));
            }
            let outside = v["outside"].as_array().map_or(&[][..], Vec::as_slice);
            if !outside.is_empty() {
                let _ = writeln!(o, "by others, not checked by semadex:");
            }
            for i in outside {
                let files: Vec<&str> = i["files"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let _ = writeln!(o, "  {}  {}: {}", s(i, "repository"), s(i, "about"), files.join(" "));
            }
            for p in v["problems"].as_array().into_iter().flatten() {
                let _ = writeln!(o, "note: {}", p.as_str().unwrap_or(""));
            }
        }
        "installed" => {
            let old = if s(v, "replaced").is_empty() { String::new() } else { format!(", was {}", s(v, "replaced")) };
            let from = if s(v, "from").is_empty() { String::new() } else { format!(" from {}", s(v, "from")) };
            let _ = writeln!(o, "installed {} {}{from}{old} in {}", s(v, "id"), s(v, "version"), s(v, "dir"));
            if !s(v, "unchecked").is_empty() {
                let _ = writeln!(o, "note: the download was not checked: {}", s(v, "unchecked"));
            }
            if !s(v, "hidden_by").is_empty() {
                let _ = writeln!(o, "note: the one in {} is found first and stays in use", s(v, "hidden_by"));
            }
        }
        "setup" => {
            for i in items(v) {
                let state = match (i["connected"] == Value::Bool(true), i["changed"].as_bool()) {
                    (true, Some(true)) => "connected now",
                    (true, _) => "connected",
                    (false, Some(true)) => "removed",
                    (false, _) => "not connected",
                };
                let skill = if s(i, "skill").is_empty() { String::new() } else { format!("  skill {}", s(i, "skill")) };
                let _ = writeln!(o, "{}  {state}  {}{skill}", s(i, "agent"), s(i, "file"));
                if !s(i, "own_skill").is_empty() {
                    let _ = writeln!(o, "note: the skill in {} is not from semadex and stays as it is", s(i, "own_skill"));
                }
            }
            if items(v).any(|i| i["changed"] == Value::Bool(true)) {
                o.push_str("restart the agent to use it\n");
            }
        }
        "skill" => {
            for (n, f) in v["files"].as_array().into_iter().flatten().enumerate() {
                let _ = write!(o, "{}{}", if n > 0 { "\n" } else { "" }, s(f, "text"));
            }
        }
        "skill_written" => {
            let what = match s(v, "state") {
                "changed" => "wrote",
                "current" => "up to date:",
                _ => "left alone, because it is not from semadex:",
            };
            let _ = writeln!(o, "{what} {}", s(v, "dir"));
        }
        "removed" => {
            let _ = writeln!(o, "removed {}", s(v, "removed"));
        }
        "debug" => debug(v, &mut o),
        "stop" => o.push_str(if v["stopped"] == Value::Bool(true) { "stopped\n" } else { "nothing was running\n" }),
        _ => return yaml(v),
    }
    more(v, &mut o);
    notices(v, &mut o);
    o
}

fn flow(steps: &[Value], depth: usize, o: &mut String) {
    for i in steps {
        let value = if s(i, "value").is_empty() { String::new() } else { format!(" `{}`", s(i, "value")) };
        let _ = writeln!(o, "{}{}  {}{value}  | {}", "  ".repeat(depth), place(i), s(i, "how"), s(i, "text"));
        flow(i["steps"].as_array().map_or(&[], Vec::as_slice), depth + 1, o);
    }
}

fn notices(v: &Value, o: &mut String) {
    for n in v["notices"].as_array().into_iter().flatten() {
        let _ = writeln!(o, "note: {}", n.as_str().unwrap_or(""));
    }
}

fn problem(p: &Value, o: &mut String) {
    let at = place(p);
    let at = if at.is_empty() { at } else { at + ": " };
    let code = if s(p, "code").is_empty() { String::new() } else { format!(" [{}]", s(p, "code")) };
    let _ = writeln!(o, "{at}{}: {}{code}", s(p, "severity"), s(p, "message"));
    for r in p["related"].as_array().into_iter().flatten() {
        let _ = writeln!(o, "  {}: {}", place(r), s(r, "message"));
    }
}

fn outline(v: &Value, depth: usize, o: &mut String) {
    for i in v.as_array().into_iter().flatten() {
        let (line, end) = (&i["line"], &i["end"]);
        let span = if line == end { line.to_string() } else { format!("{line}-{end}") };
        let detail = if s(i, "detail").is_empty() { String::new() } else { format!("  {}", s(i, "detail")) };
        let inside = i["inside"].as_u64().map_or(String::new(), |n| format!("  (+{n} inside)"));
        let _ = writeln!(o, "{}{span} {} {}{detail}{inside}", "  ".repeat(depth), s(i, "kind"), s(i, "name"));
        outline(&i["children"], depth + 1, o);
    }
}

fn debug(v: &Value, o: &mut String) {
    let list = |k: &str| v[k].as_array().into_iter().flatten();
    let left = |k: &str| v[k].as_u64().unwrap_or(0);
    if left("logsLeft") > 0 {
        let _ = writeln!(o, "({} older logs left out)", left("logsLeft"));
    }
    for l in list("logs") {
        let _ = writeln!(o, "{}  {}", place(l), s(l, "text"));
    }
    let output = |o: &mut String| {
        if left("outputLeft") > 0 {
            let _ = writeln!(o, "({} older lines of output left out)", left("outputLeft"));
        }
        for l in list("output") {
            let _ = writeln!(o, "| {}", l.as_str().unwrap_or(""));
        }
    };
    output(o);
    match s(v, "state") {
        "stopped" => {
            let _ = writeln!(o, "stopped at {} in {} ({})", place(v), s(v, "function"), s(v, "reason"));
            if !s(v, "text").is_empty() {
                let _ = writeln!(o, "{}", s(v, "text"));
            }
            let here = v["line"].to_string();
            for (n, l) in v["code"].as_object().into_iter().flatten() {
                let _ = writeln!(o, "{} {n:>4}  {}", if *n == here { '>' } else { ' ' }, l.as_str().unwrap_or(""));
            }
            for (scope, list) in v["variables"].as_object().into_iter().flatten() {
                let _ = writeln!(o, "{scope}:{}", if list.as_object().is_some_and(|l| l.is_empty()) { " none" } else { "" });
                for (n, value) in list.as_object().into_iter().flatten() {
                    let _ = writeln!(o, "  {n} = {}", value.as_str().unwrap_or("").replace('\n', "\n  "));
                }
            }
            let more: Vec<&str> = list("more").filter_map(Value::as_str).collect();
            if !more.is_empty() {
                let _ = writeln!(o, "({} variables: show --all)", more.join(", "));
            }
            o.push_str("Calls:\n");
            for f in list("stack") {
                let _ = writeln!(o, "  {}. {}  {}", f["n"], s(f, "function"), place(f));
            }
            if left("hidden") > 0 {
                let _ = writeln!(o, "  ({} more of libraries or further out)", left("hidden"));
            }
        }
        "running" => {
            let more = if v["evaluates"] == true { ", `debug eval` runs code in it" } else { "" };
            o.push_str(&format!("still running; `debug wait` waits on, `debug pause` stops it{more}\n"));
        }
        "ended" => {
            let _ = writeln!(o, "ended{}", v["exit"].as_i64().map_or(String::new(), |c| format!(" with exit code {c}")));
        }
        "" => {
            if v.get("value").is_some() {
                // An assignment has no value in Python.
                let _ = writeln!(o, "{}", if s(v, "value").is_empty() { "done" } else { s(v, "value") });
            } else if v["breakpoints"].as_array().is_some_and(|b| b.is_empty()) {
                o.push_str("no breakpoints are left\n");
            }
        }
        other => {
            let _ = writeln!(o, "{other}");
        }
    }
    for b in list("breakpoints").chain(list("missed")) {
        let _ = write!(o, "breakpoint {}: {}", place(b), s(b, "state"));
        for k in ["if", "log", "problem"] {
            if !s(b, k).is_empty() {
                let _ = write!(o, ", {k} {}", s(b, k));
            }
        }
        if let Some(n) = b["asked"].as_u64() {
            let _ = write!(o, ", moved from line {n}, which has no code");
        }
        o.push('\n');
    }
}

pub fn yaml(v: &Value) -> String {
    let mut o = String::new();
    block(v, 0, &mut o);
    o
}

/// Writes a value that starts at the beginning of a line.
fn block(v: &Value, depth: usize, o: &mut String) {
    let pad = "  ".repeat(depth);
    match v {
        Value::Object(m) if !m.is_empty() => {
            for (k, v) in m {
                let _ = write!(o, "{pad}{}:", scalar(k));
                nested(v, depth + 1, o);
            }
        }
        Value::Array(a) if !a.is_empty() => {
            for v in a {
                if matches!(v, Value::Object(m) if !m.is_empty()) {
                    // The first key goes on the dash's line, the rest line up below it.
                    let mut inner = String::new();
                    block(v, depth + 1, &mut inner);
                    let _ = write!(o, "{pad}- {}", &inner[pad.len() + 2..]);
                } else {
                    let _ = write!(o, "{pad}-");
                    nested(v, depth + 1, o);
                }
            }
        }
        _ => {
            let _ = writeln!(o, "{pad}{}", leaf(v));
        }
    }
}

/// Writes a value that follows `key:` or `-`.
fn nested(v: &Value, depth: usize, o: &mut String) {
    let empty = v.as_object().is_some_and(serde_json::Map::is_empty) || v.as_array().is_some_and(Vec::is_empty);
    if (v.is_object() || v.is_array()) && !empty {
        o.push('\n');
        return block(v, depth, o);
    }
    let _ = writeln!(o, " {}", leaf(v));
}

fn leaf(v: &Value) -> String {
    match v {
        Value::String(s) => scalar(s),
        v => v.to_string(),
    }
}

/// Plain where YAML can't misread it, else a JSON string, which is also valid YAML.
fn scalar(s: &str) -> String {
    let plain = s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '_')
        && !s.ends_with([' ', ':'])
        && !s.contains(": ")
        && !s.contains(" #")
        && !s.chars().any(char::is_control)
        && !["true", "false", "null", "yes", "no", "on", "off", "y", "n"].contains(&s.to_lowercase().as_str());
    if plain { s.to_owned() } else { Value::from(s).to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn yaml_quotes_only_what_could_be_misread() {
        let v = json!({"a": [{"b": 1, "c": "x: y"}, "no", []], "d": {}, "e": "3", "f": {"g": "plain text"}});
        assert_eq!(yaml(&v), "a:\n  - b: 1\n    c: \"x: y\"\n  - \"no\"\n  - []\nd: {}\ne: \"3\"\nf:\n  g: plain text\n");
    }

    #[test]
    fn a_cut_list_says_so() {
        let v = json!({"items": [{"path": "a", "line": 1, "col": 2, "text": "t"}], "total": 9});
        assert_eq!(text("def", &v), "a:1:2  t\n1 of 9 shown; --limit 0 shows all\n");
    }
}
