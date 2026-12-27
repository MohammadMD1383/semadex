//! A second look at what an engine says of the usages of a member. An engine that doesn't know the type before a dot
//! leaves such a usage out of its answer, and "is not used" or a rename that misses one call then looks certain.

use std::collections::HashSet;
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
}

impl Missed {
    pub fn note(&self, ws: &Workspace, name: &str, done: &str) -> Option<String> {
        let shown: Vec<String> = self.unknown.iter().take(NAMED).map(|(f, l)| format!("{}:{l}", ws.shown(f))).collect();
        let more = if self.unknown.len() > NAMED { format!(" and {} more", self.unknown.len() - NAMED) } else { String::new() };
        (!shown.is_empty()).then(|| format!("not {done}, because the type before `.{name}` is unknown there: {}{more}", shown.join(", ")))
    }
}

/// What the answer about the member declared at `start` of `file` leaves out. `known` are the lines it has.
pub fn look(ws: &Workspace, file: &Path, start: (u64, u64), name: &str, known: &HashSet<Line>) -> Result<Missed> {
    let begin = Instant::now();
    let mut missed = Missed::default();
    let plain = name.trim_matches('`').trim_start_matches('$');
    if plain.len() < 2 || !is_member(ws, file, start, plain)? {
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
    let mut places = behind_dots(&files, plain, begin);
    places.retain(|(f, l, _)| !known.contains(&(f.clone(), l + 1)) && !(f == file && *l == start.0));
    if places.len() > MOST_PLACES {
        return Ok(missed);
    }
    let mut synced = Vec::new();
    for (f, line, character) in places {
        if begin.elapsed() > LONGEST {
            break;
        }
        let s = ws.session_for_known(&f, &mut synced)?;
        let p = json!({"textDocument": {"uri": text::uri(&f)}, "position": {"line": line, "character": character}});
        let Ok(found) = s.query("textDocument/definition", p) else { continue };
        let all = if found.is_array() { found } else { json!([found]) };
        let mut targets = all.as_array().into_iter().flatten().filter(|t| t.is_object()).peekable();
        if targets.peek().is_none() {
            missed.unknown.push((f, line + 1));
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

/// Whether what is declared there is used behind a dot: what is local to a function is not.
fn is_member(ws: &Workspace, file: &Path, start: (u64, u64), name: &str) -> Result<bool> {
    let s = ws.session_for(file)?;
    s.open(file)?;
    let tree = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(file)}}))?;
    let Some(d) = workspace::declaration_at(&tree, start) else { return Ok(false) };
    let is = |all: &[&str]| file.extension().and_then(|e| e.to_str()).is_some_and(|e| all.contains(&e));
    // Whatever a module of Python declares is used behind the module's name.
    let of_module = || is(&["py", "pyi"]) && tree.as_array().is_some_and(|all| all.iter().any(|t| t == d));
    // Methods, properties, fields, and Kotlin's extensions, which are functions.
    let fits = match d["kind"].as_u64() {
        Some(6..=8) => true,
        Some(12) if is(&["kt", "kts"]) => true,
        Some(5 | 12..=14) => !name.starts_with("__") && of_module(),
        _ => false,
    };
    Ok(fits && workspace::last_part(workspace::name_of(d)).trim_matches('`').trim_start_matches('$') == name)
}

/// Where the name stands behind a dot or what a language has for it, as line and UTF-16 column, both from 0.
fn behind_dots(files: &[PathBuf], name: &str, begin: Instant) -> Vec<(PathBuf, u64, u64)> {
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
            for w in all.windows(2) {
                let (before, word) = (&t[w[0].start..w[0].end], &t[w[1].start..w[1].end]);
                if w[1].kind == Kind::Constant || word.trim_matches('`') != name || !matches!(before, "." | "?." | "->" | "?->" | "::") {
                    continue;
                }
                let line = t[..w[1].start].rfind('\n').map_or(0, |n| n + 1);
                // The name of a package there, or something that is used below.
                if ["import ", "package ", "use ", "from "].iter().any(|w| t[line..].trim_start().starts_with(w)) {
                    continue;
                }
                let column = t[line..w[1].start].encode_utf16().count() as u64;
                out.push((f.clone(), u64::from(w[1].line) - 1, column));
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
        let found = behind_dots(std::slice::from_ref(&f), "go", Instant::now());
        assert_eq!(found.iter().map(|(_, l, c)| (*l, *c)).collect::<Vec<_>>(), [(2, 2), (2, 11), (3, 4)]);
    }
}
