//! Finds and replaces code by its shape: `$a.unwrap()` is a call of `unwrap` on any expression, however it is
//! laid out. ridx matches it on syntax trees and looks up what the names in it mean.

use crate::{Engine, LIMIT, child::Answer, failure, text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// So many places are printed; the data has all.
const PRINTED: usize = 100;
/// So many files are asked what a name of the pattern means there.
const CONTEXTS: usize = 40;
/// And no more after so long.
const ENOUGH: Duration = Duration::from_secs(10);

/// What stands on the command line.
#[derive(Debug, Default, PartialEq)]
struct Asked {
    pattern: String,
    replacement: Option<String>,
    paths: Vec<PathBuf>,
    /// The file in which the names of the pattern are read.
    at: Option<PathBuf>,
    apply: bool,
    /// Placeholders and the types that they must have.
    types: Vec<(String, String)>,
}

impl Asked {
    fn read(args: &[&str], replaces: bool, cwd: &Path) -> Result<Asked, String> {
        let mut asked = Asked::default();
        let mut plain = Vec::new();
        let mut all = args.iter();
        while let Some(a) = all.next() {
            match *a {
                "--at" => asked.at = Some(cwd.join(all.next().ok_or("`--at` needs a file")?)),
                "--where" => {
                    let what = all.next().and_then(|w| w.split_once('='));
                    let (name, of) = what.ok_or("`--where` needs a placeholder and its type, such as `--where a=String`")?;
                    asked.types.push((name.trim_start_matches('$').to_owned(), of.to_owned()));
                }
                "--apply" if replaces => asked.apply = true,
                "--json" | "--yaml" => return Err(format!("`{a}` goes before the task: `semadex {a} run ..`")),
                a if a.starts_with("--") => return Err(format!("no option `{a}`")),
                a => plain.push(a),
            }
        }
        let mut plain = plain.into_iter();
        asked.pattern = plain.next().ok_or("write a pattern, such as '$a.unwrap()'")?.to_owned();
        if asked.pattern.contains("==>>") {
            return Err("write the pattern and what replaces it as two arguments, without `==>>`".into());
        }
        if let Some((n, _)) = asked.types.iter().find(|(n, _)| !has(&asked.pattern, n)) {
            return Err(format!("the pattern has no `${n}`"));
        }
        if replaces {
            asked.replacement = Some(plain.next().ok_or("write what replaces it, such as '$a?'")?.to_owned());
        }
        for p in plain {
            let p = cwd.join(p);
            asked.paths.push(text::canonical(&p).map_err(|e| format!("{}: {e}; put a pattern in single quotes", p.display()))?);
        }
        Ok(asked)
    }
}

/// Whether a pattern has a placeholder of this name.
fn has(pattern: &str, name: &str) -> bool {
    pattern.split('$').skip(1).any(|p| p.strip_prefix(name).is_some_and(|rest| !rest.starts_with(text::is_name_char)))
}

/// Whether a type is the one that was asked for. `Vec` is any `Vec<..>`, and unless a reference is asked for, one to
/// the type will do. Paths and lifetimes don't count.
fn is_type(found: &str, asked: &str) -> bool {
    let plain = |t: &str| -> String {
        let mut out = String::new();
        let mut rest = t.trim();
        while let Some(c) = rest.chars().next() {
            let end = match c {
                // `'a `
                '\'' => 1 + rest[1..].find(|c: char| !text::is_name_char(c)).unwrap_or(rest.len() - 1),
                c if text::is_name_char(c) => rest.find(|c: char| !text::is_name_char(c)).unwrap_or(rest.len()),
                c => c.len_utf8(),
            };
            let word = &rest[..end];
            rest = &rest[end..];
            if let Some(below) = rest.strip_prefix("::").filter(|_| c != '\'') {
                rest = below;
            } else if c == '\'' {
                rest = rest.trim_start_matches([',', ' ']);
            } else {
                // Spaces only part words, as in `dyn Error`.
                let parts = |s: &str| s.ends_with(text::is_name_char);
                if !c.is_whitespace() || parts(&out) && rest.starts_with(text::is_name_char) {
                    out += word;
                }
            }
        }
        out.replace("<>", "")
    };
    let (mut found, asked) = (plain(found), plain(asked));
    if !asked.starts_with('&') {
        while let Some(inner) = found.strip_prefix('&') {
            found = inner.strip_prefix("mut ").unwrap_or(inner).to_owned();
        }
    }
    found == asked || !asked.contains('<') && found.split_once('<').is_some_and(|(head, _)| head == asked)
}

/// The paths in a pattern, such as `Vec::new` in `Vec::new()`, without names of methods, fields and placeholders.
fn paths_in(pattern: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = pattern;
    let mut before = ' ';
    while let Some(c) = rest.chars().next() {
        let end = rest.find(|c: char| !text::is_name_char(c) && c != ':').unwrap_or(rest.len());
        if end == 0 || c.is_ascii_digit() || c == ':' {
            before = c;
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let word = rest[..end].trim_end_matches(':');
        const KEYWORDS: [&str; 14] =
            ["mut", "as", "move", "return", "if", "else", "match", "let", "true", "false", "ref", "dyn", "impl", "self"];
        if !matches!(before, '$' | '.' | '"' | '\'') && !KEYWORDS.contains(&word) {
            out.push(word.to_owned());
        }
        before = 'a';
        rest = &rest[end..];
    }
    out
}

fn first_line(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("").to_owned();
    if lines.next().is_some() { format!("{first} …") } else { first }
}

pub fn run(e: &Engine, p: &Value) -> Answer {
    let args: Vec<&str> = p["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let cwd = Path::new(p["cwd"].as_str().unwrap_or("/"));
    let asked = Asked::read(&args, p["task"] == "replace", cwd).map_err(failure)?;
    let somewhere = asked.at.as_ref().or(asked.paths.first()).cloned().unwrap_or_else(|| e.root().join("Cargo.toml"));
    let inside = if somewhere.is_dir() { somewhere.join("Cargo.toml") } else { somewhere };
    let w = e.workspace(&inside).ok_or_else(|| failure(format!("{} is in no Cargo project", inside.display())))?;
    let root = w.root.clone();

    let is_asked = |f: &Path| asked.paths.is_empty() || asked.paths.iter().any(|p| f.starts_with(p));
    let mut others = BTreeSet::new();
    let mut files: Vec<PathBuf> = text::files_below(&root)
        .filter(|f| f.extension().is_some_and(|e| e == "rs"))
        .filter(|f| {
            let owner = e.workspace(f).map(|o| o.root.clone());
            others.extend(owner.clone().filter(|o| *o != root));
            owner.as_ref() == Some(&root)
        })
        .collect();
    files.sort_by_key(|f| (!is_asked(f), !f.ends_with("lib.rs"), f.clone()));

    // A name means what it means in some file: one that writes it, if the project alone doesn't settle it.
    let names = paths_in(&asked.pattern);
    let writes = |f: &PathBuf| std::fs::read_to_string(f).is_ok_and(|t| names.iter().all(|n| t.contains(n.as_str())));
    let first = files.first().cloned().ok_or_else(|| failure("there is no Rust file here"))?;
    let contexts: Vec<PathBuf> = match &asked.at {
        Some(f) => vec![f.clone()],
        None => std::iter::once(first).chain(files.iter().filter(|f| !names.is_empty() && writes(f)).take(CONTEXTS).cloned()).collect(),
    };
    let rule = format!("{} ==>> {}", asked.pattern, asked.replacement.as_deref().unwrap_or(&asked.pattern));
    let ridx = e.ridx()?;
    let begin = Instant::now();
    let also: Vec<String> = files.iter().filter(|f| is_asked(f)).map(|f| text::uri(f)).collect();
    let mut found: Answer = Err(failure("nothing was asked"));
    // What was found with the names as they are in a file, where files differ.
    let mut readings: Vec<(PathBuf, Value)> = Vec::new();
    for (n, c) in contexts.into_iter().enumerate() {
        let ask = json!({"rule": rule, "scope": null, "matches": true, "types": asked.types.iter().map(|t| &t.0).collect::<Vec<_>>(), "also": also, "textDocument": {"uri": text::uri(&c)}});
        e.prepare(ridx, "ridx/structuralReplace", &ask)?;
        match ridx.request("ridx/structuralReplace", ask, LIMIT) {
            Ok(v) => {
                if readings.iter().all(|(_, known)| *known != v) {
                    readings.push((c, v));
                }
            }
            // The first reason is about the project as a whole.
            Err(x) if n == 0 => found = Err(x),
            Err(_) => {}
        }
        // The project as a whole knows one meaning.
        if n == 0 && !readings.is_empty() || begin.elapsed() > ENOUGH {
            break;
        }
    }
    let shown = |f: &Path| f.strip_prefix(e.root()).unwrap_or(f).display().to_string();
    let count = |v: &Value| v["matches"].as_array().map_or(0, Vec::len);
    readings.sort_by_key(|(_, v)| std::cmp::Reverse(count(v)));
    if readings.len() > 1 {
        let all: Vec<String> = readings.iter().take(8).map(|(f, v)| format!("--at {}: {} places", shown(f), count(v))).collect();
        return Err(failure(format!("{} can mean several things here; choose one\n{}", list(&names), all.join("\n"))));
    }
    let context = readings.first().map(|r| r.0.clone());
    if let Some((_, v)) = readings.pop() {
        found = Ok(v);
    }
    let mut found = found.map_err(|x| {
        let is_macro = asked.pattern.contains("!(") || asked.pattern.contains("![") || asked.pattern.contains("!{");
        let said = x["message"].as_str().unwrap_or("");
        if is_macro {
            failure(format!("{said}; a macro call can't be a pattern, but what stands in `assert!(..)` and the like is found"))
        } else {
            x.clone()
        }
    })?;

    let names_unknown: Vec<PathBuf> = found["unsure"].as_array().into_iter().flatten().filter_map(|u| text::path_of(u.as_str()?)).collect();
    let mut outside = BTreeSet::new();
    let mut untyped: Vec<String> = Vec::new();
    let mut by_file: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
    for m in found["matches"].as_array_mut().map(std::mem::take).unwrap_or_default() {
        if let Some(f) = m["uri"].as_str().and_then(text::path_of).filter(|f| is_asked(f)) {
            let known = |n: &str| m["types"][n].as_str().filter(|t| *t != "_" && *t != "{unknown}");
            if asked.types.iter().any(|(n, of)| known(n).is_some_and(|t| !is_type(t, of))) {
                continue;
            }
            if asked.types.iter().any(|(n, _)| known(n).is_none()) {
                untyped.push(format!("{}:{}", shown(&f), m["range"]["start"]["line"].as_u64().unwrap_or(0) + 1));
                continue;
            }
            if m["indexed"] == json!(false) {
                outside.insert(f.clone());
            }
            by_file.entry(f).or_default().push(m);
        }
    }
    let (mut lines, mut data) = (Vec::new(), Vec::new());
    for (f, all) in &by_file {
        for m in all {
            let (line, column) =
                (m["range"]["start"]["line"].as_u64().unwrap_or(0) + 1, m["range"]["start"]["character"].as_u64().unwrap_or(0) + 1);
            let place = format!("{}:{line}:{column}", shown(f));
            let old = m["text"].as_str().unwrap_or("");
            let mut item = json!({"file": shown(f), "line": line, "column": column, "text": old});
            if !asked.types.is_empty() {
                item["types"] = m["types"].clone();
            }
            if asked.replacement.is_none() {
                lines.push(format!("{place}  {}", first_line(old)));
            } else if m["inside"] == json!(true) {
                // The one around it has the new text of both.
                continue;
            } else {
                let new = m["newText"].as_str().unwrap_or("");
                item["new"] = json!(new);
                lines.push(format!("{place}\n- {}\n+ {}", old.replace('\n', "\n- "), new.replace('\n', "\n+ ")));
            }
            data.push(item);
        }
    }
    let count = data.len();
    let mut out = lines.iter().take(PRINTED).cloned().collect::<Vec<_>>().join("\n");
    if count > PRINTED {
        out += &format!("\n… and {} more; name a file or folder, or take --json", count - PRINTED);
    }
    if count == 0 {
        out = format!("no code like `{}`", asked.pattern);
    }
    let places = format!(
        "{count} place{} in {} file{}",
        if count == 1 { "" } else { "s" },
        by_file.len(),
        if by_file.len() == 1 { "" } else { "s" }
    );
    let mut answer = json!({"count": count, "files": by_file.len(), "matches": data});
    if asked.apply && count > 0 {
        // What was wrong before is not the fault of this.
        let _ = e.report(&w);
        for (f, all) in &by_file {
            let content = e.content(f)?;
            let mut new = content.clone();
            for m in all.iter().rev().filter(|m| m["inside"] != json!(true)) {
                let range = text::offset(&content, &m["range"]["start"])..text::offset(&content, &m["range"]["end"]);
                new.replace_range(range, m["newText"].as_str().unwrap_or(""));
            }
            let wrong = |x: std::io::Error| failure(format!("{}: {x}", f.display()));
            std::fs::write(f, &new).map_err(wrong)?;
            crate::away::get().map_or(Ok(()), |a| a.give_back(f, &new)).map_err(wrong)?;
        }
        let errors = e.after_writing(&w, &by_file.keys().collect::<Vec<_>>())?;
        out += &format!("\n\nreplaced {places}");
        out += &match &errors {
            None => "\nthe project could not be checked before, so whether this broke something is not known".to_owned(),
            Some(new) if new.is_empty() => "\nno new errors".to_owned(),
            Some(new) => format!("\nnew errors:\n{}", new.join("\n")),
        };
        answer["applied"] = json!(true);
        answer["new_errors"] = json!(errors);
    } else if count > 0 {
        out += &format!("\n\n{places}{}", if asked.replacement.is_some() { "; `--apply` writes the changes" } else { "" });
    }
    if let Some(c) = context.filter(|_| !names.is_empty() && asked.at.is_none() && count > 0) {
        answer["names_as_in"] = json!(shown(&c));
        out += &format!("\n{} as in {}; `--at FILE` reads names as another file does", list(&names), shown(&c));
    }
    let mut missed = "not searched: bodies of `macro_rules!`".to_owned();
    let few = |all: Vec<String>| match all.len() {
        0..=4 => all.join(", "),
        n => format!("{} and {} more files", all[..3].join(", "), n - 3),
    };
    if !untyped.is_empty() {
        let which = match untyped.len() {
            0..=6 => untyped.join(", "),
            n => format!("{} and {} more", untyped[..5].join(", "), n - 5),
        };
        missed += &format!(", and places where a type is not known: {which}");
        answer["type_unknown"] = json!(untyped);
    }
    if !names_unknown.is_empty() {
        let which = few(names_unknown.iter().map(|f| shown(f)).collect());
        missed += &format!(", and code like it in files that this build leaves out, where names can't be looked up: {which}");
    }
    if !outside.is_empty() && asked.replacement.is_some() {
        let which = few(outside.iter().map(|f| shown(f)).collect());
        missed += &format!("; this build leaves out {which}, so changes there are not compiled");
    }
    if !others.is_empty() {
        let names: Vec<String> = others.iter().map(|o| shown(o)).collect();
        missed += &format!("; nor the workspaces {}: name a path in one to search it", names.join(", "));
    }
    e.left_out(&missed);
    Ok(json!({"ok": count > 0, "text": out, "data": answer}))
}

fn list(names: &[String]) -> String {
    names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_has_names_to_look_up() {
        assert_eq!(paths_in("std::mem::replace(&mut $a, Vec::new())"), ["std::mem::replace", "Vec::new"]);
        assert_eq!(paths_in("$a.unwrap().b"), [""; 0]);
    }

    #[test]
    fn arguments_are_told_apart() {
        let a = Asked::read(&["$a.b()", "$a.c()", "--apply"], true, Path::new("/")).unwrap();
        assert_eq!((a.pattern.as_str(), a.replacement.as_deref(), a.apply), ("$a.b()", Some("$a.c()"), true));
        assert!(Asked::read(&["$a.b()", "$a.c()"], false, Path::new("/")).unwrap_err().contains("single quotes"));
        assert!(Asked::read(&["$a.b()", "--apply"], false, Path::new("/")).is_err());
        assert!(Asked::read(&["$ab.b()", "--where", "a=String"], false, Path::new("/")).is_err());
        assert_eq!(
            Asked::read(&["$ab.b()", "--where", "ab=String"], false, Path::new("/")).unwrap().types,
            [("ab".into(), "String".into())]
        );
    }

    #[test]
    fn types_are_compared_as_they_are_meant() {
        for (found, asked) in [
            ("alloc::string::String", "String"),
            ("&'a mut Vec<u32>", "Vec"),
            ("&Vec<alloc::string::String>", "std::vec::Vec<String>"),
            ("Box<dyn core::error::Error + Send>", "Box<dyn Error+Send>"),
            ("&str", "str"),
            ("&str", "&str"),
            ("Cow<'static, str>", "Cow<str>"),
            ("Token<'src>", "Token"),
        ] {
            assert!(is_type(found, asked), "{found} {asked}");
        }
        for (found, asked) in [("Option<String>", "String"), ("String", "&String"), ("Vec<u8>", "Vec<u32>"), ("&&str", "&str")] {
            assert!(!is_type(found, asked), "{found} {asked}");
        }
    }
}
