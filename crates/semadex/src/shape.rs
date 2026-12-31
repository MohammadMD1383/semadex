//! `run find` and `run replace` of Java and Kotlin: code by its shape, however it is laid out, with names that
//! mean what they mean in the project. The engines know the code; here the question and the answers of both
//! come together.

use crate::edits::Plan;
use crate::error::{Error, Result};
use crate::session::{self, Session};
use crate::text;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const ASK: &str = "semadex/shape";

/// So many places are printed; the data has all.
const PRINTED: usize = 100;

/// What was asked for.
struct Asked<'a> {
    pattern: &'a str,
    new: Option<&'a str>,
    apply: bool,
    /// Placeholders and their types.
    types: Vec<(&'a str, &'a str)>,
    /// A file, and a line in it, where names mean what is wanted.
    at: Option<(PathBuf, Option<usize>)>,
    paths: Vec<PathBuf>,
}

impl<'a> Asked<'a> {
    fn read(ws: &Workspace, cwd: &Path, replaces: bool, args: &'a [String]) -> Result<Asked<'a>> {
        let example = if replaces { "'$a.equals(null)' '$a == null'" } else { "'$a.equals(null)'" };
        let mut q = Asked { pattern: "", new: None, apply: false, types: Vec::new(), at: None, paths: Vec::new() };
        let mut plain = Vec::new();
        let mut args = args.iter().map(String::as_str);
        while let Some(a) = args.next() {
            let (name, value) = a.split_once('=').filter(|(n, _)| n.starts_with("--")).map_or((a, None), |(n, v)| (n, Some(v)));
            let mut value = || value.or_else(|| args.next()).ok_or_else(|| Error::usage(format!("`{name}` needs a value")));
            match name {
                "--apply" if replaces => q.apply = true,
                "--at" => q.at = Some(place(ws, cwd, value()?)?),
                "--where" => {
                    let given = value()?;
                    let pair = given.split_once('=').map(|(a, t)| (a.trim().trim_start_matches('$'), t.trim()));
                    let pair = pair.filter(|(a, t)| !a.is_empty() && !t.is_empty());
                    q.types.push(pair.ok_or_else(|| Error::usage(format!("`--where {given}`: write a placeholder of the pattern and its type, such as `--where a=String`")))?);
                }
                n if n.starts_with("--") && n[2..].starts_with(|c: char| c.is_alphabetic()) => return Err(Error::usage(format!("there is no `{n}` here"))),
                _ => plain.push(a),
            }
        }
        let mut plain = plain.into_iter();
        q.pattern = plain.next().filter(|p| !p.trim().is_empty()).ok_or_else(|| Error::usage(format!("write a pattern in single quotes, such as {example}")))?;
        if replaces {
            q.new = Some(plain.next().ok_or_else(|| Error::usage(format!("write what replaces it, such as {example}; '' takes statements out")))?);
        }
        for p in plain {
            let found = crate::platform::canonical(&cwd.join(p)).or_else(|_| crate::platform::canonical(&ws.root.join(p)));
            q.paths.push(found.map_err(|_| Error::not_found(format!("no such file or folder: {p}; put a pattern in single quotes")))?);
        }
        Ok(q)
    }
}

fn place(ws: &Workspace, cwd: &Path, given: &str) -> Result<(PathBuf, Option<usize>)> {
    let line = given.rsplit_once(':').and_then(|(f, l)| Some((f, l.parse().ok()?)));
    let (file, line) = line.map_or((given, None), |(f, l)| (f, Some(l)));
    Ok((ws.resolve_path(file, cwd)?, line))
}

/// Code of the shape.
struct Hit {
    line: usize,
    column: usize,
    text: String,
    meanings: Vec<(String, String)>,
    new: Option<String>,
}

struct Found {
    path: PathBuf,
    hits: Vec<Hit>,
    left: Vec<(usize, String)>,
    edits: Vec<Value>,
    unknown: Vec<String>,
}

/// The files of one engine, and what it found in them.
struct Part {
    session: Arc<Session>,
    language: &'static str,
    files: Vec<PathBuf>,
    found: Vec<Found>,
}

fn all(parts: &[Part]) -> Vec<&Found> {
    parts.iter().flat_map(|p| &p.found).collect()
}

/// What `run replace` is about to do.
pub struct Change {
    pub plan: Plan,
    pub engines: Vec<Arc<Session>>,
    /// A file that changes.
    pub near: PathBuf,
}

pub struct Outcome {
    pub answer: Value,
    /// Only when it is to be written.
    pub change: Option<Change>,
}

pub fn run(ws: &Workspace, cwd: &Path, replaces: bool, args: &[String]) -> Result<Outcome> {
    let q = Asked::read(ws, cwd, replaces, args)?;
    let mut parts = parts(ws, &q)?;
    let mut chosen: Vec<(String, String)> = Vec::new();
    ask_all(&mut parts, &q, None, &chosen)?;

    // A name means what it means in one file, if that is asked for.
    if let Some((file, line)) = &q.at {
        let all = parts.iter().flat_map(|p| &p.found).filter(|f| f.path == *file).flat_map(|f| &f.hits);
        for (name, meaning) in all.filter(|h| line.is_none_or(|l| l == h.line)).flat_map(|h| &h.meanings) {
            match chosen.iter().find(|(n, _)| n == name) {
                Some((_, m)) if m != meaning => return Err(Error::usage(format!("`{name}` has several meanings in {}; write the line too: --at FILE:LINE", ws.shown(file)))),
                Some(_) => {}
                None => chosen.push((name.clone(), meaning.clone())),
            }
        }
        if chosen.is_empty() {
            return Err(Error::usage(format!("{} has no code like `{}` with a name in it", ws.shown(file), q.pattern)));
        }
        for f in parts.iter_mut().flat_map(|p| &mut p.found) {
            f.hits.retain(|h| h.meanings.iter().all(|(n, m)| chosen.iter().all(|(own, chosen)| own != n || chosen == m)));
        }
    }
    parts.iter_mut().for_each(|p| p.found.retain(|f| !f.hits.is_empty()));
    parts.retain(|p| !p.found.is_empty());
    if parts.is_empty() {
        let text = format!("no code like `{}`", q.pattern);
        return Ok(Outcome { answer: json!({"ok": false, "text": text, "data": {"count": 0, "files": 0, "matches": []}}), change: None });
    }
    let several: Vec<String> = ["Java", "Kotlin"].iter().flat_map(|l| {
        let own: Vec<&Found> = parts.iter().filter(|p| p.language == *l).flat_map(|p| &p.found).collect();
        several(ws, &own)
    }).collect();
    let Some(new) = q.new else { return Ok(Outcome { answer: listed(ws, &all(&parts), &several), change: None }) };
    if !several.is_empty() {
        return Err(Error::usage(format!("{}\nchoose one with --at", several.join("\n"))));
    }
    for p in &mut parts {
        p.files = p.found.drain(..).map(|f| f.path).collect();
    }
    ask_all(&mut parts, &q, Some(new), &chosen)?;
    let (answer, plan) = replaced(ws, q.apply, &all(&parts))?;
    let near = parts.iter().flat_map(|p| &p.found).find(|f| !f.edits.is_empty()).map(|f| f.path.clone());
    let engines = parts.iter().map(|p| p.session.clone()).collect();
    let change = near.filter(|_| q.apply).map(|near| Change { plan, engines, near });
    Ok(Outcome { answer, change })
}

fn parts(ws: &Workspace, q: &Asked) -> Result<Vec<Part>> {
    let mut parts: Vec<Part> = Vec::new();
    let mut synced = Vec::new();
    for path in ws.source_files() {
        let language = match path.extension().and_then(|e| e.to_str()) {
            Some("java") => "Java",
            Some("kt" | "kts") => "Kotlin",
            _ => continue,
        };
        if !q.paths.is_empty() && !q.paths.iter().any(|p| path.starts_with(p)) {
            continue;
        }
        let session = ws.session_for_known(&path, &mut synced)?;
        match parts.iter_mut().find(|p| Arc::ptr_eq(&p.session, &session)) {
            Some(p) => p.files.push(path),
            None => parts.push(Part { session, language, files: vec![path], found: Vec::new() }),
        }
    }
    if parts.is_empty() {
        return Err(Error::not_found("no Java or Kotlin code here"));
    }
    Ok(parts)
}

/// Asks each engine. A pattern may be code of only one language, but what replaces the code has to be right in
/// all that have such code.
fn ask_all(parts: &mut Vec<Part>, q: &Asked, new: Option<&str>, meanings: &[(String, String)]) -> Result<()> {
    let mut wrong: Vec<(&str, String)> = Vec::new();
    for p in parts.iter_mut() {
        let uris: Vec<String> = p.files.iter().map(|f| text::uri(f)).collect();
        let params = json!({"uris": uris, "pattern": q.pattern, "new": new, "types": q.types, "meanings": meanings});
        let answer = p.session.query_within(ASK, params, Duration::from_secs(p.session.spec.load_timeout))?;
        if let Some(error) = answer["error"].as_str() {
            wrong.push((p.language, error.to_owned()));
            continue;
        }
        for f in answer["files"].as_array().into_iter().flatten() {
            let Some(path) = f["uri"].as_str().and_then(text::path_of) else { continue };
            p.found.push(found(path, f)?);
        }
        p.found.sort_by(|a, b| a.path.cmp(&b.path));
    }
    wrong.sort();
    wrong.dedup();
    let failed = |l: &str| wrong.iter().any(|(own, _)| *own == l);
    if !wrong.is_empty() && (new.is_some() || parts.iter().all(|p| failed(p.language))) {
        let mut said: Vec<String> = wrong.iter().map(|(_, e)| e.clone()).collect();
        said.dedup();
        let text = match &said[..] {
            [one] if new.is_none() || parts.iter().all(|p| failed(p.language)) => one.clone(),
            _ => wrong.iter().map(|(l, e)| format!("as {l}: {e}")).collect::<Vec<_>>().join("\n"),
        };
        let other = if parts.iter().all(|p| failed(p.language)) { "" } else { "\nname files or folders to change only the other language" };
        return Err(Error::usage(text + other));
    }
    parts.retain(|p| !failed(p.language));
    Ok(())
}

fn found(path: PathBuf, f: &Value) -> Result<Found> {
    let content = session::read(&path)?;
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let line = |range: &Value| range["start"]["line"].as_u64().unwrap_or(0) as usize;
    let string = |v: &Value| v.as_str().unwrap_or("").to_owned();
    let hit = |p: &Value| {
        let at = line(&p["range"]);
        let column = p["range"]["start"]["character"].as_u64().unwrap_or(0) as usize;
        Hit {
            line: at + 1,
            column: text::from_utf16(text::line(&content, at).unwrap_or(""), column),
            text: text::between(&content, &p["range"]).unwrap_or_default(),
            meanings: list(&p["meanings"]).iter().map(|m| (string(&m[0]), string(&m[1]))).collect(),
            new: p["new"].as_str().map(str::to_owned),
        }
    };
    Ok(Found {
        hits: list(&f["places"]).iter().map(hit).collect(),
        left: list(&f["left"]).iter().map(|l| (line(&l[0]) + 1, string(&l[1]))).collect(),
        edits: list(&f["edits"]),
        unknown: list(&f["unknown"]).iter().map(string).collect(),
        path,
    })
}

/// Names of the pattern that mean different things. One class may have another name in each language, so each is
/// looked at by itself.
fn several(ws: &Workspace, found: &[&Found]) -> Vec<String> {
    let mut names: BTreeMap<&str, BTreeMap<&str, (usize, String)>> = BTreeMap::new();
    for f in found {
        for h in &f.hits {
            for (name, meaning) in &h.meanings {
                names.entry(name).or_default().entry(meaning).or_insert_with(|| (0, format!("{}:{}", ws.shown(&f.path), h.line))).0 += 1;
            }
        }
    }
    let shown = |(name, meanings): (&&str, &BTreeMap<&str, (usize, String)>)| {
        let all: Vec<String> = meanings.iter().map(|(m, (n, at))| format!("  {m}, in {}: --at {at}", count(*n, "place"))).collect();
        format!("`{name}` has {} meanings here:\n{}", meanings.len(), all.join("\n"))
    };
    names.iter().filter(|(_, m)| m.len() > 1).map(shown).collect()
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

fn listed(ws: &Workspace, found: &[&Found], several: &[String]) -> Value {
    let (mut lines, mut data, mut files) = (Vec::new(), Vec::new(), 0);
    for f in found {
        let file = ws.shown(&f.path);
        files += 1;
        for h in &f.hits {
            let mut all = h.text.lines();
            let first = all.next().unwrap_or("");
            lines.push(format!("{file}:{}:{}  {first}{}", h.line, h.column, if all.next().is_some() { " …" } else { "" }));
            let mut one = json!({"file": file, "line": h.line, "column": h.column, "text": h.text});
            if !h.meanings.is_empty() {
                one["meanings"] = h.meanings.iter().map(|(n, m)| (n.clone(), json!(m))).collect();
            }
            data.push(one);
        }
    }
    let mut out = cut(&lines);
    out += &format!("\n\n{} in {}", count(data.len(), "place"), count(files, "file"));
    for s in several {
        out += &format!("\n{s}");
    }
    json!({"ok": true, "text": out, "data": {"count": data.len(), "files": files, "matches": data}})
}

fn cut(lines: &[String]) -> String {
    let mut out = lines.iter().take(PRINTED).cloned().collect::<Vec<_>>().join("\n");
    if lines.len() > PRINTED {
        out += &format!("\n… and {} more; name a file or folder, or take --json", lines.len() - PRINTED);
    }
    out
}

fn replaced(ws: &Workspace, apply: bool, found: &[&Found]) -> Result<(Value, Plan)> {
    let (mut lines, mut data, mut left) = (Vec::new(), Vec::new(), Vec::new());
    let mut unknown: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut plan = Plan::default();
    let mut files = 0;
    for f in found {
        let file = ws.shown(&f.path);
        for h in &f.hits {
            let new = h.new.as_deref().unwrap_or("");
            let added = if new.is_empty() { String::new() } else { format!("\n+ {}", new.replace('\n', "\n+ ")) };
            lines.push(format!("{file}:{}:{}\n- {}{added}", h.line, h.column, h.text.replace('\n', "\n- ")));
            data.push(json!({"file": file, "line": h.line, "column": h.column, "text": h.text, "new": new}));
        }
        left.extend(f.left.iter().map(|(line, why)| format!("{file}:{line}: {why}")));
        for n in &f.unknown {
            unknown.entry(n).or_default().push(file.clone());
        }
        if !f.edits.is_empty() {
            files += 1;
            plan.edit(&f.path, &f.edits)?;
        }
    }
    let total = data.len();
    let mut out = cut(&lines);
    let places = format!("{} in {}", count(total, "place"), count(files, "file"));
    let applies = apply && total > 0;
    out += &match applies {
        true => format!("\n\nreplaced {places}"),
        false => format!("\n\n{places}{}", if total > 0 { "; `--apply` writes the changes" } else { "" }),
    };
    if !left.is_empty() {
        out += &format!("\nleft as they are:\n  {}", left.join("\n  "));
    }
    for (n, files) in &unknown {
        let more = if files.len() > 1 { format!(" and {} more", files.len() - 1) } else { String::new() };
        out += &format!("\n`{n}` is not known in {}{more}: nothing or more than one thing has this name; import it, or write it with its package", files[0]);
    }
    let data = json!({"count": total, "files": files, "matches": data, "left": left, "unknown": unknown, "applied": applies});
    Ok((json!({"ok": total > 0, "text": out.trim_start(), "data": data}), plan))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(all: &[&str]) -> Vec<String> {
        all.iter().map(|a| (*a).to_owned()).collect()
    }

    fn hit(line: usize, text: &str, meaning: &str, new: Option<&str>) -> Hit {
        let meanings = vec![("List".to_owned(), meaning.to_owned())];
        Hit { line, column: 1, text: text.into(), meanings, new: new.map(str::to_owned) }
    }

    #[test]
    fn arguments_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("A.java"), "").unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        let ws = Workspace::new(root.clone(), None);
        let all = args(&["--where", "$a=Map<String, B>", "--$x", "A.java", "--at=A.java:3"]);
        let q = Asked::read(&ws, &root, false, &all).unwrap();
        assert_eq!((q.pattern, &q.types[..], q.paths.len()), ("--$x", &[("a", "Map<String, B>")][..], 1));
        assert_eq!(q.at.unwrap(), (root.join("A.java"), Some(3)));
        let all = args(&["f($a)", "", "--apply"]);
        let q = Asked::read(&ws, &root, true, &all).unwrap();
        assert_eq!((q.new, q.apply), (Some(""), true));
        for (replaces, wrong, why) in [
            (false, &["f($a)", "--apply"][..], "no `--apply`"),
            (true, &["f($a)"], "what replaces it"),
            (false, &[], "single quotes"),
            (false, &["f($a)", "B.java"], "no such file"),
            (false, &["f($a)", "--where", "a"], "its type"),
            (false, &["f($a)", "--at"], "needs a value"),
        ] {
            let wrong = args(wrong);
            let e = Asked::read(&ws, &root, replaces, &wrong).err().unwrap();
            assert!(e.to_string().contains(why), "{e}");
        }
    }

    #[test]
    fn places_and_changes_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        let path = root.join("A.java");
        std::fs::write(&path, "f(\n1);\ng(2);\n").unwrap();
        let ws = Workspace::new(root, None);
        let mut f = Found { path, hits: vec![hit(1, "f(\n1)", "a.List", None), hit(3, "g(2)", "b.List", None)], left: vec![], edits: vec![], unknown: vec![] };
        let names = several(&ws, &[&f]);
        assert_eq!(names, ["`List` has 2 meanings here:\n  a.List, in 1 place: --at A.java:1\n  b.List, in 1 place: --at A.java:3"]);
        let v = listed(&ws, &[&f], &names[..0]);
        assert_eq!(v["text"], "A.java:1:1  f( …\nA.java:3:1  g(2)\n\n2 places in 1 file");
        assert_eq!(v["data"]["matches"][0]["meanings"]["List"], "a.List");
        f.hits = vec![hit(3, "g(2)", "", Some("h(2)"))];
        f.left = vec![(1, "why".into())];
        f.unknown = vec!["H".into()];
        let range = json!({"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 1}});
        f.edits = vec![json!({"range": range, "newText": "h"})];
        let (v, plan) = replaced(&ws, false, &[&f]).unwrap();
        let text = v["text"].as_str().unwrap();
        assert!(text.starts_with("A.java:3:1\n- g(2)\n+ h(2)\n\n1 place in 1 file; `--apply` writes the changes\nleft as they are:\n  A.java:1: why\n`H` is not known"), "{text}");
        assert!(plan.diff(&ws.root).contains("+h(2);"));
        assert_eq!(v["data"]["applied"], false);
    }
}
