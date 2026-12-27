//! Looks whether a new name is taken where it would come to stand, so that code would go on compiling and mean
//! something else: `limit` for a parameter of a function that also uses a global `limit`, or a method's new name that a
//! subclass has for another one. Engines know this for some cases or none; asked about the text as it would be, each
//! of them can tell.
//!
//! Every changed place, and every place that has the new name already, must lead to the same declaration as before.

use crate::edits::text_edits;
use crate::error::{Error, Result};
use crate::session::{self, Session};
use crate::tokens::{self, Kind};
use crate::workspace::Workspace;
use crate::text;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A line and a UTF-16 column, both from 0.
type At = (u64, u64);
type Places = BTreeSet<(PathBuf, At)>;

/// More files or places take longer than the answer is worth.
const MOST_FILES: usize = 20;
const MOST_PLACES: usize = 200;
const LONGEST: Duration = Duration::from_secs(3);

/// The changes of one file that stay inside of their lines.
struct Changes(Vec<(At, At, String)>);

impl Changes {
    fn read(edits: &Value) -> Option<Changes> {
        let one = |e: &Value| {
            let (start, end) = (at(&e["range"]["start"]), at(&e["range"]["end"]));
            let new = e["newText"].as_str()?;
            (start.0 == end.0 && !new.contains('\n')).then(|| (start, end, new.to_owned()))
        };
        edits.as_array()?.iter().map(one).collect::<Option<_>>().map(Changes)
    }

    /// Where something is after the changes; `name` is what stands there then. None if it is gone.
    fn after(&self, place: At, name: &str) -> Option<At> {
        let mut column = place.1 as i64;
        for (start, end, new) in self.0.iter().filter(|(s, ..)| s.0 == place.0) {
            if end.1 <= place.1 {
                column += width(new) as i64 - (end.1 - start.1) as i64;
            } else if start.1 <= place.1 {
                column += width(&new[..new.rfind(name)?]) as i64 - (place.1 - start.1) as i64;
            }
        }
        Some((place.0, column as u64))
    }
}

fn width(text: &str) -> usize {
    text.encode_utf16().count()
}

fn at(p: &Value) -> At {
    (p["line"].as_u64().unwrap_or(0), p["character"].as_u64().unwrap_or(0))
}

/// Refuses a rename to `to` that would change what a name means. `edit` is what the engine wants to change.
pub fn refuse(ws: &Workspace, s: &Session, edit: &Value, to: &str) -> Result<()> {
    let mut files: HashMap<PathBuf, (String, Changes)> = HashMap::new();
    let mut places: Vec<(PathBuf, At)> = Vec::new();
    let mut taken = false;
    // The file of a module that is renamed as well can't be asked about before it is there.
    if edit["documentChanges"].as_array().is_some_and(|all| all.iter().any(|c| c.get("kind").is_some())) {
        return Ok(());
    }
    for (uri, edits) in text_edits(edit) {
        let Some(path) = uri.as_str().and_then(text::path_of) else { return Ok(()) };
        let (Ok(content), Some(changes)) = (session::read(&path), Changes::read(edits)) else { return Ok(()) };
        if files.contains_key(&path) || files.len() == MOST_FILES {
            return Ok(());
        }
        let there = named(&content, &path, to);
        taken |= !there.is_empty();
        places.extend(there.into_iter().map(|p| (path.clone(), p)));
        places.extend(changes.0.iter().filter(|(.., new)| new.trim_matches('`') == to).map(|(start, ..)| (path.clone(), *start)));
        files.insert(path, (text::apply_edits(&content, edits.as_array().map_or(&[], Vec::as_slice))?, changes));
    }
    if !taken || places.len() > MOST_PLACES || !s.client.supports("definitionProvider") {
        return Ok(());
    }
    places.sort();
    places.dedup();
    let begin = Instant::now();
    let leads_to = |path: &Path, place: At| -> Option<Places> {
        if begin.elapsed() > LONGEST {
            return None;
        }
        let p = json!({"textDocument": {"uri": text::uri(path)}, "position": text::position(place.0 as usize, place.1 as usize)});
        let answer = s.query("textDocument/definition", p).ok()?;
        let all = answer.as_array().cloned().unwrap_or_else(|| if answer.is_null() { Vec::new() } else { vec![answer] });
        let one = |l: &Value| {
            let uri = l.get("targetUri").unwrap_or(&l["uri"]).as_str().and_then(text::path_of)?;
            Some((ws.real(uri), at(&l.get("targetSelectionRange").unwrap_or(&l["range"])["start"])))
        };
        Some(all.iter().filter_map(one).collect::<Places>()).filter(|p| !p.is_empty())
    };
    let moved = |(path, place): &(PathBuf, At)| match files.get(path) {
        Some((_, changes)) => changes.after(*place, to).map(|p| (path.clone(), p)),
        None => Some((path.clone(), *place)),
    };
    // `import "x"` that becomes `import y "x"` is declared where it was, or behind the new name.
    let inserted = |(path, place): &(PathBuf, At)| {
        let new = &files.get(path)?.1.0.iter().find(|(start, end, _)| start == end && start == place)?.2;
        let (path, end) = moved(&(path.clone(), *place))?;
        Some((path, (end.0, end.1 - width(new) as u64)))
    };
    // What each place leads to now, told as it is after the changes.
    let mut before = Vec::new();
    for (path, place) in &places {
        s.open(path)?;
        let Some(now) = leads_to(path, *place) else { continue };
        let (Some((_, new)), Some(should)) = (moved(&(path.clone(), *place)), now.iter().map(moved).collect::<Option<Places>>()) else { continue };
        let should = should.into_iter().chain(now.iter().filter_map(inserted)).collect();
        before.push((path, *place, new, should));
    }
    let drafts: Vec<(&Path, &str)> = files.iter().map(|(p, (t, _))| (p.as_path(), t.as_str())).collect();
    let other = s.with_drafts(&drafts, || {
        let differs = |(path, place, new, should): &(&PathBuf, At, At, Places)| {
            let does = leads_to(path, *new)?;
            // To lead to less than before is no other meaning: `{ p: limit }` has parted the two that `{ p }` stood for.
            let wrong = does.iter().find(|d| !should.contains(*d))?;
            Some((path.to_path_buf(), *place, wrong.clone()))
        };
        Ok(before.iter().find_map(differs))
    })?;
    let Some((path, place, (there, line))) = other else { return Ok(()) };
    let shown = |p: &Path, at: At| format!("{}:{}", ws.shown(p), at.0 + 1);
    let was = session::read(&path)?;
    let now = text::word_at(&was, place.0 as usize, place.1 as usize).unwrap_or(to);
    Err(Error::usage(format!(
        "nothing was changed: the name `{to}` is taken. `{now}` at {}:{} would mean something else then, see {}",
        shown(&path, place),
        place.1 + 1,
        shown(&there, line)
    )))
}

/// Where a file has the name already.
fn named(content: &str, path: &Path, name: &str) -> Vec<At> {
    if !content.contains(name) {
        return Vec::new();
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let words = tokens::read(content, ext).into_iter().filter(|t| t.kind != Kind::Constant && content[t.start..t.end].trim_matches('`') == name);
    let place = |t: tokens::Token| {
        let line = content[..t.start].rfind('\n').map_or(0, |n| n + 1);
        (u64::from(t.line) - 1, width(&content[line..t.start]) as u64)
    };
    words.map(place).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_move_with_the_changes_before_them() {
        let edit = |from: u64, to: u64, new: &str| json!({"range": {"start": {"line": 0, "character": from}, "end": {"line": 0, "character": to}}, "newText": new});
        // `p + limit + p` with `p` renamed, and what engines put in front of a name that would be hidden.
        let c = Changes::read(&json!([edit(0, 1, "limit"), edit(4, 9, "K.limit"), edit(12, 13, "limit")])).unwrap();
        assert_eq!([0, 4, 12].map(|n| c.after((0, n), "limit")), [Some((0, 0)), Some((0, 10)), Some((0, 18))]);
        assert_eq!(c.after((1, 4), "limit"), Some((1, 4)));
        assert!(Changes::read(&json!([edit(0, 1, "a\nb")])).is_none());
    }
}
