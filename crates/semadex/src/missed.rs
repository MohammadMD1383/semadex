//! A second look at what an engine says of the usages of a member. An engine that doesn't know the type before a dot
//! leaves such a usage out of its answer, and "is not used" or a rename that misses one call then looks certain.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::Result;
use crate::tokens::{self, Kind};
use crate::workspace::{self, Workspace};
use crate::{session, text};

/// A name that stands behind a dot in more places than this is too common to look at each.
const MOST_PLACES: usize = 600;
/// The same for a name that stands alone.
const MOST_PLAIN: usize = 60;
/// More of the text of a project is not read for it.
const MOST_FILES: usize = 8000;
const LONGEST: Duration = Duration::from_millis(1500);
/// How many places a note names.
const NAMED: usize = 5;

/// A line, counted from 1, of a file.
pub type Line = (PathBuf, u64);

#[derive(Default)]
pub struct Missed {
    /// Usages of the very symbol, as locations of the protocol.
    pub used: Vec<Value>,
    /// Where no engine knows what the name means.
    pub unknown: Vec<Line>,
    /// The same in files with errors, such as those of a merge, where the name has no dot before it.
    pub broken: Vec<Line>,
}

impl Missed {
    pub fn notes(&self, ws: &Workspace, name: &str, done: &str) -> Vec<String> {
        let say = |lines: &[Line], why: String| {
            let shown: Vec<String> = lines.iter().take(NAMED).map(|(f, l)| format!("{}:{l}", ws.shown(f))).collect();
            let more = if lines.len() > NAMED { format!(" and {} more", lines.len() - NAMED) } else { String::new() };
            (!shown.is_empty()).then(|| format!("not {done}, because {why}: {}{more}", shown.join(", ")))
        };
        let unknown = say(&self.unknown, format!("the type before `.{name}` is unknown there"));
        let broken = say(&self.broken, format!("errors in the file hide what `{name}` is there"));
        unknown.into_iter().chain(broken).collect()
    }
}

/// What the answer about the symbol declared at `start` of `file` leaves out. `known` are the lines it has.
pub fn look(ws: &Workspace, file: &Path, start: (u64, u64), name: &str, known: &HashSet<Line>) -> Result<Missed> {
    let begin = Instant::now();
    let mut missed = Missed::default();
    let plain = name.trim_matches('`').trim_start_matches('$');
    let reach = if plain.len() < 2 { Reach::Local } else { reach(ws, file, start, plain)? };
    if reach == Reach::Local {
        return Ok(missed);
    }
    let engine = ws.session_for(file)?;
    let id = &engine.spec.id;
    // What scripts of Gradle call is the build's, whose types most engines don't know.
    let script = |f: &Path| f.to_string_lossy().ends_with(".gradle.kts");
    let files: Vec<PathBuf> = ws.source_files().into_iter().filter(|f| !script(f) && ws.engine_of(f).is_some_and(|(e, _)| e == *id)).collect();
    if files.len() > MOST_FILES {
        return Ok(missed);
    }
    let mut places = named(&files, plain, begin);
    places.retain(|(f, l, ..)| !known.contains(&(f.clone(), l + 1)) && !(f == file && *l == start.0));
    // What is no member has no type before it.
    places.retain(|p| !p.3 || reach == Reach::Member);
    // Another project may have such a name of its own.
    let root = |f: &Path| ws.engine_of(f).map(|(_, root)| root);
    let roots: HashSet<_> = known.iter().map(|(f, _)| f.as_path()).chain([file]).map(root).collect();
    places.retain(|p| p.3 || roots.contains(&root(&p.0)));
    if places.iter().filter(|p| !p.3).count() > MOST_PLAIN {
        places.retain(|p| p.3);
    }
    if places.len() > MOST_PLACES {
        return Ok(missed);
    }
    let mut synced = Vec::new();
    let mut errors: HashMap<PathBuf, bool> = HashMap::new();
    for (f, line, character, dotted) in places {
        if begin.elapsed() > LONGEST {
            break;
        }
        let s = ws.session_for_known(&f, &mut synced)?;
        let p = json!({"textDocument": {"uri": text::uri(&f)}, "position": {"line": line, "character": character}});
        let Ok(found) = s.query("textDocument/definition", p) else { continue };
        let all = if found.is_array() { found } else { json!([found]) };
        let mut targets = all.as_array().into_iter().flatten().filter(|t| t.is_object()).peekable();
        if targets.peek().is_none() && dotted {
            missed.unknown.push((f, line + 1));
        } else if targets.peek().is_none() {
            let has_errors = || s.diagnostics(&f).is_ok_and(|all| all.iter().any(|d| d["severity"].as_u64().is_none_or(|n| n == 1)));
            if *errors.entry(f.clone()).or_insert_with(has_errors) {
                missed.broken.push((f, line + 1));
            }
        } else if targets.any(|t| is_at(t, file, start)) {
            let end = character + plain.encode_utf16().count() as u64;
            missed.used.push(json!({"uri": text::uri(&f), "range": {"start": {"line": line, "character": character}, "end": {"line": line, "character": end}}}));
        }
    }
    Ok(missed)
}

/// Whether a target of a definition is the declaration itself.
fn is_at(target: &Value, file: &Path, start: (u64, u64)) -> bool {
    let uri = target.get("targetUri").unwrap_or(&target["uri"]);
    let range = target.get("targetSelectionRange").unwrap_or(&target["range"]);
    let at = &range["start"];
    (at["line"].as_u64(), at["character"].as_u64()) == (Some(start.0), Some(start.1)) && uri.as_str().and_then(text::path_of).is_some_and(|p| p == file)
}

#[derive(PartialEq, Clone, Copy)]
enum Reach {
    /// Used behind a dot.
    Member,
    /// Used by its name alone, anywhere.
    Global,
    /// Known only where it is declared.
    Local,
}

fn reach(ws: &Workspace, file: &Path, start: (u64, u64), name: &str) -> Result<Reach> {
    let s = ws.session_for(file)?;
    s.open(file)?;
    let tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(file)}}))?;
    let Some(d) = workspace::declaration_at(&tree, start) else { return Ok(Reach::Local) };
    let is = |all: &[&str]| file.extension().and_then(|e| e.to_str()).is_some_and(|e| all.contains(&e));
    let top = tree.as_array().is_some_and(|all| all.iter().any(|t| t == d));
    // Methods, properties, fields, and Kotlin's extensions, which are functions.
    let reach = match d["kind"].as_u64() {
        Some(6..=8) => Reach::Member,
        Some(12) if is(&["kt", "kts"]) => Reach::Member,
        // Whatever a module of Python declares is used behind the module's name.
        Some(5 | 12..=14) if top && !name.starts_with("__") && is(&["py", "pyi"]) => Reach::Member,
        _ if top => Reach::Global,
        _ => Reach::Local,
    };
    let same = workspace::last_part(workspace::name_of(d)).trim_matches('`').trim_start_matches('$') == name;
    Ok(if same { reach } else { Reach::Local })
}

/// Where the name stands, as line and UTF-16 column, both from 0, and whether behind a dot or what a language has for it.
fn named(files: &[PathBuf], name: &str, begin: Instant) -> Vec<(PathBuf, u64, u64, bool)> {
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(4);
    let read = || {
        let mut out = Vec::new();
        while let Some(f) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            if begin.elapsed() > LONGEST {
                break;
            }
            let Ok(t) = session::read(f) else { continue };
            if !t.contains(name) {
                continue;
            }
            let ext = f.extension().and_then(|e| e.to_str()).unwrap_or("");
            let all = tokens::read(&t, ext);
            for (i, w) in all.iter().enumerate() {
                if w.kind == Kind::Constant || t[w.start..w.end].trim_matches('`') != name {
                    continue;
                }
                let dotted = i > 0 && matches!(&t[all[i - 1].start..all[i - 1].end], "." | "?." | "->" | "?->" | "::");
                let line = t[..w.start].rfind('\n').map_or(0, |n| n + 1);
                // The name of a package there, or something that is used below.
                if dotted && ["import ", "package ", "use ", "from "].iter().any(|w| t[line..].trim_start().starts_with(w)) {
                    continue;
                }
                let column = t[line..w.start].encode_utf16().count() as u64;
                out.push((f.clone(), u64::from(w.line) - 1, column, dotted));
            }
        }
        out
    };
    let mut found: Vec<_> = std::thread::scope(|s| {
        let all: Vec<_> = (0..threads).map(|_| s.spawn(read)).collect();
        all.into_iter().flat_map(|t| t.join().unwrap_or_default()).collect()
    });
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_behind_a_dot_are_found_but_not_those_in_texts_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.kt");
        std::fs::write(&f, "import a.go // x.go()\nval go = \"x.go\"\né.go(); y?.go; go()\nEl::go\n1..go\n").unwrap();
        let found = named(std::slice::from_ref(&f), "go", Instant::now());
        assert_eq!(found.iter().filter(|p| p.3).map(|(_, l, c, _)| (*l, *c)).collect::<Vec<_>>(), [(2, 2), (2, 11), (3, 4)]);
    }
}
