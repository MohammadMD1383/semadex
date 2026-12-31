//! `run typescript`: turns the JavaScript of a folder, or of the whole project, into TypeScript.
//! It goes file by file, each after those that it imports, so that each finds their types. What is
//! known of a project changes with every step, so the files are written along the way.

use crate::refactor::{self, prototype, typescript};
use crate::tasks::{answer, count, place};
use crate::{Answer, Engine, failure, moves, text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub fn run(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let apply = args.contains(&"--apply");
    if let Some(o) = args.iter().find(|a| a.starts_with("--") && **a != "--apply") {
        return Err(failure(format!("no option `{o}`; there is --apply")));
    }
    let mut asked = Vec::new();
    for a in args.iter().filter(|a| !a.starts_with("--")) {
        asked.push(place(cwd, a)?.0);
    }
    if asked.is_empty() {
        asked.push(e.root().to_owned());
    }
    let files = in_order(e, &asked);
    if files.is_empty() {
        return answer("there is no JavaScript to turn into TypeScript".into(), json!({"files": []}));
    }
    if apply { all(e, &files) } else { preview(e, &files) }
}

/// The JavaScript files in some places, each after those it imports.
fn in_order(e: &Engine, asked: &[PathBuf]) -> Vec<PathBuf> {
    let g = e.graph();
    let wanted = |p: &Path| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let script = [".js", ".jsx", ".mjs", ".cjs"].iter().any(|x| name.ends_with(x));
        // Tools read their settings by name, and not all can read TypeScript.
        let settings = name.starts_with('.') || name.contains(".config.") || name.contains(".min.");
        let compiled = ["ts", "tsx", "mts", "cts"].iter().any(|x| p.with_extension(x).exists());
        script && !settings && !compiled && asked.iter().any(|a| p.starts_with(a))
    };
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for start in 0..g.files.len() {
        // The next import to look at, for each file on the way.
        let mut way = Vec::new();
        if seen.insert(start) {
            way.push((start, 0));
        }
        while let Some((i, next)) = way.last_mut() {
            match g.files[*i].links.get(*next) {
                Some(l) => {
                    *next += 1;
                    if seen.insert(l.target) {
                        way.push((l.target, 0));
                    }
                }
                None => {
                    out.push(*i);
                    way.pop();
                }
            }
        }
    }
    out.into_iter().map(|i| g.files[i].path.clone()).filter(|p| wanted(p)).collect()
}

fn shown(e: &Engine, p: &Path) -> String {
    crate::platform::slash(p.strip_prefix(e.root()).unwrap_or(p))
}

fn preview(e: &Engine, files: &[PathBuf]) -> Answer {
    let (mut yes, mut no) = (Vec::new(), Vec::new());
    let mut names = Vec::new();
    for f in files {
        let at = shown(e, f);
        let (found, new) = refactor::with_file(e, &text::uri(f), |f| (prototype::all(f), typescript::extension(f)))?;
        names.push(json!({"from": at, "to": shown(e, &f.with_extension(new))}));
        for c in found {
            match c.why {
                None => yes.push(format!("{at}:{} {}", c.line, c.name)),
                Some(why) => no.push(format!("{at}:{} {}: {why}", c.line, c.name)),
            }
        }
    }
    let mut out = format!("{} would become TypeScript; --apply does it\n", count(files.len(), "file"));
    list(&mut out, "functions that would become classes", &yes);
    list(&mut out, "functions that build objects and stay, with `this: any`", &no);
    answer(out, json!({"files": names, "classes": yes, "left": no}))
}

fn list(out: &mut String, title: &str, all: &[String]) {
    if all.is_empty() {
        return;
    }
    *out += &format!("\n{title}:\n");
    for l in all.iter().take(20) {
        *out += &format!("  {l}\n");
    }
    if all.len() > 20 {
        *out += &format!("  and {} more\n", all.len() - 20);
    }
}

fn all(e: &Engine, files: &[PathBuf]) -> Answer {
    let classes = to_classes(e, files)?;
    let mut done = Vec::new();
    let mut notes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut failed = Vec::new();
    for f in files {
        let at = shown(e, f);
        let new = f.with_extension(refactor::with_file(e, &text::uri(f), |f| typescript::extension(f))?);
        let (edit, said) = e.collecting(|| moves::rename_files(e, &json!({"files": [{"oldUri": text::uri(f), "newUri": text::uri(&new)}]})));
        let result = edit.and_then(|edit| write(e, &edit)).and_then(|mut changed| {
            std::fs::rename(f, &new).map_err(|x| failure(format!("{at}: {x}")))?;
            changed.retain(|c| c["uri"] != text::uri(f).as_str());
            changed.push(json!({"uri": text::uri(f), "type": 3}));
            changed.push(json!({"uri": text::uri(&new), "type": 1}));
            e.files_changed(&changed);
            Ok(())
        });
        match result {
            Ok(()) => done.push(json!({"from": at, "to": shown(e, &new)})),
            Err(why) => failed.push(format!("{at}: {}", why["message"].as_str().unwrap_or("it failed"))),
        }
        for n in said {
            notes.entry(n).or_default().push(at.clone());
        }
    }
    let mut out = format!("{} became TypeScript\n", count(done.len(), "file"));
    list(&mut out, "functions that became classes", &classes);
    list(&mut out, "files that did not", &failed);
    let mut said = Vec::new();
    for (n, places) in &notes {
        let more = if places.len() > 3 { format!(" and {} more", places.len() - 3) } else { String::new() };
        said.push(format!("{}{more}: {n}", places[..places.len().min(3)].join(", ")));
    }
    list(&mut out, "to look at", &said);
    out += "\n`semadex check --all` shows what TypeScript says now\n";
    let mut a = answer(out, json!({"files": done, "classes": classes, "failed": failed, "notes": said}))?;
    a["ok"] = json!(failed.is_empty());
    Ok(a)
}

/// Turns functions that build objects into classes. One that inherits from another has to come
/// first, so this goes on until nothing changes.
fn to_classes(e: &Engine, files: &[PathBuf]) -> Result<Vec<String>, Value> {
    let mut out = Vec::new();
    loop {
        let before = out.len();
        for f in files {
            let uri = text::uri(f);
            let mut refused = HashSet::new();
            // Places move with every change, so one at a time.
            loop {
                let found = refactor::with_file(e, &uri, prototype::all)?;
                let Some(c) = found.into_iter().find(|c| c.why.is_none() && !refused.contains(&c.name)) else { break };
                match refactor::to_class(e, &uri, &c.at).and_then(|edit| write(e, &edit)) {
                    Ok(changed) => {
                        e.files_changed(&changed);
                        out.push(format!("{}:{} {}", shown(e, f), c.line, c.name));
                    }
                    Err(_) => _ = refused.insert(c.name),
                }
            }
        }
        if out.len() == before {
            return Ok(out);
        }
    }
}

/// Writes the changes of an edit, and says which files they are in.
pub fn write(e: &Engine, edit: &Value) -> Result<Vec<Value>, Value> {
    let docs = edit["documentChanges"].as_array().into_iter().flatten().map(|d| (d["textDocument"]["uri"].as_str().unwrap_or("").to_owned(), &d["edits"]));
    let simple = edit["changes"].as_object().into_iter().flatten().map(|(u, edits)| (u.clone(), edits));
    let mut texts: BTreeMap<PathBuf, String> = BTreeMap::new();
    for (uri, edits) in docs.chain(simple) {
        let Some(path) = text::path_of(&uri) else { continue };
        let old = match texts.get(&path) {
            Some(t) => t.clone(),
            None => std::fs::read_to_string(&path).map_err(|x| failure(format!("{}: {x}", shown(e, &path))))?,
        };
        let mut all: Vec<_> = edits.as_array().into_iter().flatten().map(|x| (text::offset(&old, &x["range"]["start"])..text::offset(&old, &x["range"]["end"]), x["newText"].as_str().unwrap_or(""))).collect();
        all.sort_by_key(|(r, _)| (r.start, r.end));
        if all.windows(2).any(|w| w[1].0.start < w[0].0.end) {
            return Err(failure(format!("two changes in {} go against each other", shown(e, &path))));
        }
        let mut new = String::with_capacity(old.len());
        let mut from = 0;
        for (r, t) in all {
            new += &old[from..r.start];
            new += t;
            from = r.end;
        }
        new += &old[from..];
        texts.insert(path, new);
    }
    let mut changed = Vec::new();
    for (path, t) in texts {
        std::fs::write(&path, t).map_err(|x| failure(format!("{}: {x}", shown(e, &path))))?;
        changed.push(json!({"uri": text::uri(&path), "type": 2}));
    }
    Ok(changed)
}
