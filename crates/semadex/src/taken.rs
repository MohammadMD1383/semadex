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
use crate::workspace::{self, Workspace};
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
const LONGEST: Duration = Duration::from_millis(1500);

/// A file before and after its changes, and what is put where, by the bytes of the old text.
struct Changes {
    old: String,
    new: String,
    edits: Vec<(usize, usize, String)>,
}

impl Changes {
    fn read(old: String, edits: &[Value]) -> Result<Changes> {
        let new = text::apply_edits(&old, edits)?;
        // Written as the file has its lines.
        let windows = old.find('\n').is_some_and(|n| old[..n].ends_with('\r'));
        let one = |e: &Value| {
            let (range, put) = (&e["range"], e["newText"].as_str().unwrap_or(""));
            let put = if windows { put.replace("\r\n", "\n").replace('\n', "\r\n") } else { put.to_owned() };
            (text::offset(&old, &range["start"]), text::offset(&old, &range["end"]), put)
        };
        let edits = edits.iter().map(one).collect();
        Ok(Changes { old, new, edits })
    }

    /// Where something is after the changes; `name` is what stands there then. None if it is gone, or if more changes
    /// around it than can be told.
    fn after(&self, place: At, name: &str) -> Option<At> {
        let old = text::offset(&self.old, &text::position(place.0 as usize, place.1 as usize));
        let mut new = old as i64;
        for (start, end, put) in &self.edits {
            if *end <= old {
                new += put.len() as i64 - (end - start) as i64;
            } else if *start <= old {
                if self.old[*start..*end].contains('\n') || put.contains('\n') {
                    return None;
                }
                new += put.rfind(name)? as i64 - (old - start) as i64;
            }
        }
        let new = usize::try_from(new).ok().filter(|n| self.new.is_char_boundary(*n))?;
        let line = self.new[..new].rfind('\n').map_or(0, |n| n + 1);
        Some((self.new[..line].matches('\n').count() as u64, width(&self.new[line..new]) as u64))
    }

    /// Where something that begins with what is put there is, if it is taken to be behind that.
    fn behind(&self, place: At, name: &str) -> Option<At> {
        let old = text::offset(&self.old, &text::position(place.0 as usize, place.1 as usize));
        let put = &self.edits.iter().find(|(start, end, _)| start == end && *start == old)?.2;
        let after = self.after(place, name)?;
        (!put.contains('\n')).then(|| (after.0, after.1.saturating_sub(width(put) as u64)))
    }
}

fn width(text: &str) -> usize {
    text.encode_utf16().count()
}

fn at(p: &Value) -> At {
    (p["line"].as_u64().unwrap_or(0), p["character"].as_u64().unwrap_or(0))
}

/// Refuses a rename to `to`, or something else that brings this name, if it would change what a name means. `edit` is
/// what the engine wants to change. In a rename the changed places have to mean what they did, too.
pub fn refuse(ws: &Workspace, s: &Session, edit: &Value, to: &str, renames: bool) -> Result<()> {
    let mut files: HashMap<PathBuf, Changes> = HashMap::new();
    let mut places: Vec<(PathBuf, At)> = Vec::new();
    let mut own: BTreeSet<(PathBuf, At)> = BTreeSet::new();
    let mut taken = false;
    // The file of a module that is renamed as well can't be asked about before it is there.
    if edit["documentChanges"].as_array().is_some_and(|all| all.iter().any(|c| c.get("kind").is_some())) {
        return Ok(());
    }
    for (uri, edits) in text_edits(edit) {
        let Some(path) = uri.as_str().and_then(text::path_of) else { return Ok(()) };
        // Words of a document are no names.
        if s.spec.language_of(&path).is_none() {
            continue;
        }
        let Ok(content) = session::read(&path) else { return Ok(()) };
        if files.contains_key(&path) || files.len() == MOST_FILES {
            return Ok(());
        }
        let there = named(&content, &path, to);
        taken |= !there.is_empty();
        places.extend(there.into_iter().map(|p| (path.clone(), p)));
        let edits = edits.as_array().map_or(&[][..], Vec::as_slice);
        let renamed = |e: &&Value| renames && e["newText"].as_str().is_some_and(|n| n.trim_matches('`') == to);
        own.extend(edits.iter().filter(renamed).map(|e| (path.clone(), at(&e["range"]["start"]))));
        files.insert(path, Changes::read(content, edits)?);
    }
    if !taken || places.len() + own.len() > MOST_PLACES || !s.client.supports("definitionProvider") {
        return Ok(());
    }
    places.extend(own.iter().cloned());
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
        Some(changes) => changes.after(*place, to).map(|p| (path.clone(), p)),
        None => Some((path.clone(), *place)),
    };
    // `import "x"` that becomes `import y "x"` is declared where it was, or behind the new name.
    let inserted = |(path, place): &(PathBuf, At)| Some((path.clone(), files.get(path)?.behind(*place, to)?));
    // Engines go from a declaration to the definition and back, each of them renamed.
    let own_after: Places = own.iter().filter_map(moved).collect();
    // What each place leads to now, told as it is after the changes.
    let mut before = Vec::new();
    for (path, place) in &places {
        s.open(path)?;
        let Some(now) = leads_to(path, *place) else { continue };
        let (Some((_, new)), Some(should)) = (moved(&(path.clone(), *place)), now.iter().map(moved).collect::<Option<Places>>()) else { continue };
        let mut should: Places = should.into_iter().chain(now.iter().filter_map(inserted)).collect();
        if own.contains(&(path.clone(), *place)) {
            should.extend(own_after.iter().cloned());
        }
        before.push((path, *place, new, should));
    }
    let drafts: Vec<(&Path, &str)> = files.iter().map(|(p, c)| (p.as_path(), c.new.as_str())).collect();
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

/// Members of other types that would be one with the member declared at `start` of `file` if it were called `to`: those
/// of the types above, which it would override, and those of the types below, which would override it. As places with
/// their type's name.
#[derive(Default)]
pub struct Overrides {
    pub above: Vec<String>,
    pub below: Vec<String>,
}

pub fn overrides(ws: &Workspace, s: &Session, file: &Path, start: At, to: &str) -> Result<Overrides> {
    /// Of a type with more relatives the nearest have to do.
    const MOST_TYPES: usize = 80;
    let begin = Instant::now();
    let mut found = Overrides::default();
    let symbols = |f: &Path| -> Result<Value> {
        s.open(f)?;
        s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(f)}}))
    };
    let tree = symbols(file)?;
    let around = workspace::declarations_at(&tree, start);
    let [.., owner, own] = around[..] else { return Ok(found) };
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
    let member = |m: &Value| match m["kind"].as_u64() {
        Some(6) => true,
        // Java's fields hide each other, which the looks at usages find.
        Some(7 | 8) => ext != "java",
        _ => false,
    };
    // Classes, enums and interfaces.
    if !s.client.supports("typeHierarchyProvider") || !member(own) || !matches!(owner["kind"].as_u64(), Some(5 | 10 | 11 | 23)) {
        return Ok(found);
    }
    let private = |f: &Path, m: &Value| {
        let content = session::read(f).unwrap_or_default();
        text::line(&content, at(&m["selectionRange"]["start"]).0 as usize).is_some_and(|l| l.split_whitespace().any(|w| w == "private"))
    };
    let overloads = matches!(ext, "java" | "kt" | "kts");
    if overloads && private(file, own) {
        return Ok(found);
    }
    let types = overloads.then(|| types_of(own));
    let ask = json!({"textDocument": {"uri": text::uri(file)}, "position": owner["selectionRange"]["start"]});
    let first = s.query("textDocument/prepareTypeHierarchy", ask)?;
    for (step, out) in [("typeHierarchy/supertypes", &mut found.above), ("typeHierarchy/subtypes", &mut found.below)] {
        let mut queue: Vec<Value> = first.as_array().into_iter().flatten().take(1).cloned().collect();
        let mut next = 0;
        while next < queue.len() && queue.len() < MOST_TYPES && begin.elapsed() < LONGEST {
            for t in s.query(step, json!({"item": queue[next]}))?.as_array().into_iter().flatten() {
                let place = |t: &Value| (t["uri"].clone(), at(&t["selectionRange"]["start"]));
                if queue.len() >= MOST_TYPES || begin.elapsed() > LONGEST || queue.iter().any(|q| place(q) == place(t)) {
                    continue;
                }
                queue.push(t.clone());
                let (uri, start) = place(t);
                let Some(f) = uri.as_str().and_then(text::path_of).filter(|f| f.is_file()) else { continue };
                let tree = symbols(&f)?;
                let Some(ty) = workspace::declaration_at(&tree, start) else { continue };
                let same = |m: &&Value| {
                    member(m)
                        && workspace::last_part(workspace::name_of(m)).trim_matches('`').trim_start_matches('$') == to
                        && types.as_ref().is_none_or(|t| *t == types_of(m) && !private(&f, m))
                };
                if let Some(m) = ty["children"].as_array().into_iter().flatten().find(same) {
                    let line = at(&m["selectionRange"]["start"]).0 + 1;
                    out.push(format!("`{to}` of `{}`, {}:{line}", workspace::last_part(workspace::name_of(ty)), ws.shown(&f)));
                }
            }
            next += 1;
        }
    }
    Ok(found)
}

/// The types of the parameters, from `(int a, String... b): int` or `(a: Int, b: String)`; for a property nothing.
fn types_of(member: &Value) -> Vec<String> {
    let detail = member["detail"].as_str().unwrap_or("");
    let Some(inside) = detail.strip_prefix('(') else { return Vec::new() };
    let (mut depth, mut one, mut all) = (0, String::new(), Vec::new());
    // The arrow of a function's type closes nothing.
    for c in inside.replace("->", "→").chars() {
        depth += match c {
            '(' | '<' | '[' => 1,
            ')' | '>' | ']' => -1,
            _ => 0,
        };
        if depth < 0 {
            break;
        }
        if c == ',' && depth == 0 { all.push(std::mem::take(&mut one)) } else { one.push(c) }
    }
    all.push(one);
    let of = |p: String| {
        let ty = match p.split_once(": ") {
            Some((_, ty)) => ty,
            None => p.trim().rsplit_once(' ').map_or(p.as_str(), |(ty, _)| ty),
        };
        ty.trim().rsplit('.').find(|w| !w.is_empty()).unwrap_or("").replace('→', "->")
    };
    all.into_iter().filter(|p| !p.trim().is_empty()).map(of).collect()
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
    fn types_of_parameters_are_read_from_what_outlines_say() {
        let of = |d: &str| types_of(&json!({"detail": d}));
        assert_eq!(of("(int a, java.util.Map<K, V> b): int"), ["int", "Map<K, V>"]);
        assert_eq!(of("(a: Int, f: (Int) -> Unit)"), ["Int", "(Int) -> Unit"]);
        assert!(of("(): int").is_empty() && of("int").is_empty());
    }

    #[test]
    fn places_move_with_the_changes_before_them() {
        let edit = |from: u64, to: u64, new: &str| json!({"range": {"start": {"line": 0, "character": from}, "end": {"line": 0, "character": to}}, "newText": new});
        // `p + limit + p` with `p` renamed, and what engines put in front of a name that would be hidden.
        let edits = [edit(0, 1, "limit"), edit(4, 9, "K.limit"), edit(12, 13, "limit")];
        let c = Changes::read("p + limit + p\né limit".into(), &edits).unwrap();
        assert_eq!([0, 4, 12].map(|n| c.after((0, n), "limit")), [Some((0, 0)), Some((0, 10)), Some((0, 18))]);
        assert_eq!(c.after((1, 2), "limit"), Some((1, 2)));
        // A line more above.
        let c = Changes::read("a(z)\nz".into(), &[edit(0, 0, "let z = 1;\n"), edit(2, 3, "z")]).unwrap();
        assert_eq!((c.after((0, 2), "z"), c.after((1, 0), "z")), (Some((1, 2)), Some((2, 0))));
        let c = Changes::read("import \"x\"".into(), &[edit(7, 7, "y ")]).unwrap();
        assert_eq!((c.after((0, 7), "x"), c.behind((0, 7), "x")), (Some((0, 9)), Some((0, 7))));
    }
}
