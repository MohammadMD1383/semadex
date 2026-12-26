//! Two languages that compile to the same classes, as Java and Kotlin do, see each other's
//! code. Their engines don't, so one engine writes its files down in the language of the
//! other: stubs, declarations without bodies. The other engine reads them as more source.
//!
//! The first line of a stub names the file it stands for, `//@ file:///p/A.kt`, and every
//! declaration's line ends with where its name is there, `//@ 3:6`, both counted from 0. That is
//! enough to lead from a stub to the source and back.

use crate::error::{Error, Result};
use crate::plugin::EngineSpec;
use crate::session::{self, Session};
use crate::text;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MARK: &str = "//@ ";
/// Says what the stubs in a folder were made from.
const STATE: &str = ".state";

/// What an engine that reads stubs knows of them.
#[derive(Default)]
pub struct State {
    /// The project's files when the stubs were last looked at.
    files: Option<u64>,
    /// Whether the project has files of the other language.
    pub any: bool,
    /// Why there are none although there should be.
    pub problem: Option<String>,
}

/// A name in a stub.
#[derive(Debug, PartialEq)]
pub struct StubName {
    pub path: PathBuf,
    pub line: usize,
    pub character: usize,
    pub name: String,
}

/// Where the stubs for the project at `root` go.
pub fn folder(root: &Path) -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|d| d.is_absolute());
    let cache = cache.or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache"))).unwrap_or_else(std::env::temp_dir);
    let mut h = DefaultHasher::new();
    root.hash(&mut h);
    let dir = cache.join(format!("semadex/stubs/{:016x}", h.finish()));
    let _ = std::fs::create_dir_all(&dir);
    dir.canonicalize().unwrap_or(dir)
}

fn mark(line: &str) -> Option<(&str, usize, usize)> {
    let (code, at) = line.rsplit_once(MARK)?;
    let (l, c) = at.split_once(':')?;
    Some((code.trim_end(), l.parse().ok()?, c.parse().ok()?))
}

/// The place a line of a stub stands for, 0-based.
pub fn source_of(stub: &Path, line: usize) -> Option<(PathBuf, usize, usize)> {
    let content = session::read(stub).ok()?;
    let lines: Vec<&str> = content.lines().take(line + 1).collect();
    let (_, l, c) = mark(lines.get(line)?)?;
    let file = lines.iter().rev().find_map(|l| l.strip_prefix(MARK))?;
    Some((text::path_of(file)?, l, c))
}

/// Every name in the stubs that stands for the one at a place of a source file.
pub fn names_for(dir: &Path, source: &Path, line: usize, character: usize) -> Vec<StubName> {
    let head = format!("{MARK}{}", text::uri(source));
    let tail = format!("{MARK}{line}:{character}");
    let mut out = Vec::new();
    for path in stubs_in(dir) {
        let Ok(content) = session::read(&path) else { continue };
        if !content.contains(&head) {
            continue;
        }
        let mut ours = false;
        for (n, l) in content.lines().enumerate() {
            if l.starts_with(MARK) {
                ours = l == head;
            } else if ours && l.ends_with(&tail)
                && let Some((code, ..)) = mark(l)
                && let Some((at, name)) = declared(code)
            {
                out.push(StubName { path: path.clone(), line: n, character: code[..at].encode_utf16().count(), name: name.to_owned() });
            }
        }
    }
    out
}

/// Where the stubs of a source file go when it moves and holds `text` then: they follow its
/// package, and those named after the file its name.
pub fn moved(dir: &Path, source: &Path, target: &Path, text: &str) -> Vec<(PathBuf, PathBuf)> {
    let head = format!("{MARK}{}", text::uri(source));
    let stem = |p: &Path| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let (old_stem, new_stem) = (stem(source), stem(target));
    let package = package_of(text);
    let mut out = Vec::new();
    for path in stubs_in(dir) {
        let Ok(content) = session::read(&path) else { continue };
        // One that is made of several files stays.
        let mut heads = content.lines().filter(|l| l.starts_with(MARK));
        if heads.next() != Some(&head) || heads.any(|l| l != head) {
            continue;
        }
        let depth = package_of(&content).split('.').filter(|p| !p.is_empty()).count();
        let Some(folder) = path.ancestors().nth(depth + 1) else { continue };
        let name = stem(&path);
        let name = if name == old_stem {
            new_stem.clone()
        } else if name == format!("{}Kt", capitalized(&old_stem)) {
            format!("{}Kt", capitalized(&new_stem))
        } else {
            name
        };
        let mut new = folder.to_owned();
        new.extend(package.split('.').filter(|p| !p.is_empty()));
        new.push(name + ".java");
        if new != path {
            out.push((path, new));
        }
    }
    out
}

/// The package a file of Java or Kotlin is in.
/// `a.b` where the first line of code is `package a.b`.
pub fn package_of(text: &str) -> String {
    let line = text.lines().find_map(|l| l.trim_start().strip_prefix("package "));
    line.unwrap_or("").chars().take_while(|c| *c != ';' && *c != '/').filter(|c| !c.is_whitespace() && *c != '`').collect()
}

fn stubs_in(dir: &Path) -> Vec<PathBuf> {
    session::walk_all(dir, |p| p.file_name().is_some_and(|n| n != STATE))
}

/// The name a line of Java declares, and where it starts.
fn declared(code: &str) -> Option<(usize, &str)> {
    let word_before = |end: usize| {
        let head = code[..end].trim_end();
        let start = head.char_indices().rev().take_while(|(_, c)| c.is_alphanumeric() || matches!(c, '_' | '$')).last()?.0;
        Some((start, &head[start..]))
    };
    for keyword in ["class ", "interface ", "enum "] {
        // `@interface` too. A member's line has none of them as a word.
        if code.ends_with('{') && let Some(at) = code.find(keyword) {
            let start = at + keyword.len();
            let len = code[start..].find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$')))?;
            return Some((start, &code[start..start + len]));
        }
    }
    match (code.find('('), code.find(" = ")) {
        (Some(p), Some(e)) if e < p => word_before(e),
        (Some(p), _) => word_before(p),
        (None, Some(e)) => word_before(e),
        _ => word_before(code.trim_end_matches([',', ';']).len()),
    }
}

/// The parameters a method has in a stub when the ones its source calls `old` become `new`: each
/// a name, and how a new one is declared. `None` when nothing changes. The stub can have more, such
/// as a receiver, or leave out some that have a default value.
pub fn parameters(line: &str, old: &[&str], new: &[(&str, Option<&str>)]) -> Option<String> {
    let (code, ..) = mark(line)?;
    let inside = code.split_once('(')?.1;
    let mut depth = 1;
    let end = inside.find(|c| {
        depth += match c {
            '(' | '<' => 1,
            ')' | '>' => -1,
            _ => 0,
        };
        depth == 0
    })?;
    let mut depth = 0;
    let parts = inside[..end].split(|c| {
        depth += match c {
            '(' | '<' => 1,
            ')' | '>' => -1,
            _ => 0,
        };
        c == ',' && depth == 0
    });
    let have: Vec<&str> = parts.filter_map(|p| p.split_whitespace().last()).collect();
    let (first, last): (Vec<&str>, Vec<&str>) = have.iter().filter(|n| !old.contains(n)).partition(|n| **n != "$completion");
    let kept = new.iter().filter(|(name, declared)| have.contains(name) || !old.contains(name) && declared.is_some());
    let all = first.into_iter().chain(kept.map(|(name, declared)| declared.unwrap_or(name))).chain(last);
    let all: Vec<&str> = all.collect();
    (all != have).then(|| all.join(", "))
}

/// What `old` is called in the other language after its symbol is renamed from `from` to `to`.
/// `None` when the name does not follow the symbol's, as `component1` or `INSTANCE`.
pub fn renamed(old: &str, from: &str, to: &str) -> Option<String> {
    if old == from {
        return Some(to.to_owned());
    }
    [getter as fn(&str) -> String, setter].iter().find(|f| f(from) == old).map(|f| f(to))
}

fn is_question(property: &str) -> bool {
    property.strip_prefix("is").is_some_and(|r| r.chars().next().is_some_and(|c| !c.is_ascii_lowercase()))
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
}

fn getter(property: &str) -> String {
    if is_question(property) { property.to_owned() } else { format!("get{}", capitalized(property)) }
}

fn setter(property: &str) -> String {
    if is_question(property) { format!("set{}", &property[2..]) } else { format!("set{}", capitalized(property)) }
}

/// `name` for `getName` and `setName`, `isOpen` for `isOpen`: how the other side writes a use of
/// a getter or setter.
pub fn property_of(method: &str) -> Option<String> {
    if is_question(method) {
        return Some(method.to_owned());
    }
    let rest = method.strip_prefix("get").or_else(|| method.strip_prefix("set"))?;
    let first = rest.chars().next().filter(|c| c.is_ascii_uppercase())?;
    Some(first.to_ascii_lowercase().to_string() + &rest[1..])
}

fn hash_files(files: &[PathBuf], keep: impl Fn(&Path) -> bool) -> u64 {
    let mut h = DefaultHasher::new();
    let mut files: Vec<_> = files.iter().filter(|p| keep(p)).map(|p| (p, session::stamp(p))).collect();
    files.sort();
    files.hash(&mut h);
    h.finish()
}

impl Workspace {
    fn stub_writer(&self, reader: &EngineSpec) -> Option<&EngineSpec> {
        let from = &reader.stubs.as_ref()?.from;
        self.specs().find(|e| e.id == *from)
    }

    /// Brings the stubs `s` reads up to date with the disk and tells it what changed.
    pub(crate) fn refresh_stubs(&self, s: &Session) {
        let (Some(spec), Some(dir), Some(writer)) = (&s.spec.stubs, &s.stubs_dir, self.stub_writer(&s.spec)) else { return };
        let mut state = s.stubs.lock().unwrap();
        let mut files = session::followed(&s.root, writer);
        files.extend(session::followed(&s.root, &s.spec));
        files.sort();
        files.dedup();
        let now = hash_files(&files, |_| true);
        if state.files == Some(now) && state.problem.is_none() {
            return;
        }
        let is_source = |p: &Path| p.extension().and_then(|e| e.to_str()).is_some_and(|e| spec.files.iter().any(|f| f == e));
        state.any = files.iter().any(|p| is_source(p));
        // The writer is a second engine in memory. It is not started for stubs made earlier
        // when nothing but the reader's own files changed since.
        let made_from = format!("{:016x}", hash_files(&files, |p| s.spec.language_of(p).is_none()) ^ hash_files(&[(&writer.command[0]).into()], |_| true));
        let current = || std::fs::read_to_string(dir.join(STATE)).is_ok_and(|t| t == made_from);
        let changes = if !state.any {
            let old = stubs_in(dir);
            old.iter().for_each(|p| drop(std::fs::remove_file(p)));
            let _ = std::fs::remove_file(dir.join(STATE));
            Ok(old.into_iter().map(|p| (p, 3)).collect())
        } else if self.running(writer, &s.root).is_none() && current() {
            Ok(Vec::new())
        } else {
            let made = self.write_stubs(writer, &s.root, &spec.request, dir);
            if made.is_ok() {
                let _ = std::fs::write(dir.join(STATE), &made_from);
            }
            made
        };
        let told = changes.and_then(|c| s.tell_changed(&c));
        state.problem = told.err().map(|e| {
            format!("the {} engine gave no picture of its files, so errors about them may be wrong: {}", writer.id, e.message)
        });
        state.files = Some(now);
    }

    /// Changed files with the LSP number of the kind of change.
    fn write_stubs(&self, writer: &EngineSpec, root: &Path, request: &str, dir: &Path) -> Result<Vec<(PathBuf, u8)>> {
        let w = self.session(writer, root)?;
        let r = w.client.request_within(request, json!({"dir": dir}), Duration::from_secs(writer.load_timeout))?;
        if r["loaded"] == json!(false) {
            return Err(Error::internal("it has not loaded the project"));
        }
        let list = |key: &str, kind: u8| {
            let paths = r[key].as_array().cloned().unwrap_or_default();
            paths.into_iter().filter_map(move |p| Some((PathBuf::from(p.as_str()?), kind))).collect::<Vec<_>>()
        };
        Ok([list("created", 1), list("changed", 2), list("deleted", 3)].concat())
    }

    /// The engine that reads stubs and the one that writes them, when `s` is one of the two and
    /// the project has files of both languages.
    pub fn pair(&self, s: &Arc<Session>) -> Result<Option<(Arc<Session>, Arc<Session>)>> {
        if s.spec.stubs.is_some() {
            let (true, Some(writer)) = (s.stubs.lock().unwrap().any, self.stub_writer(&s.spec)) else { return Ok(None) };
            return Ok(Some((s.clone(), self.session(writer, &s.root)?)));
        }
        let Some(reader) = self.specs().find(|e| e.stubs.as_ref().is_some_and(|t| t.from == s.spec.id)) else { return Ok(None) };
        if session::walk(&s.root, |p| reader.language_of(p).is_some()).is_empty() {
            return Ok(None);
        }
        Ok(Some((self.session(reader, &s.root)?, s.clone())))
    }

    /// The source a place in a stub stands for. Any other place is returned as it is.
    pub fn unstub(&self, path: PathBuf, line: usize, character: usize) -> (PathBuf, usize, usize) {
        if !self.is_stub(&path) {
            return (path, line, character);
        }
        source_of(&path, line).unwrap_or((path, line, character))
    }

    pub fn is_stub(&self, path: &Path) -> bool {
        self.sessions().iter().any(|s| s.stubs_dir.as_ref().is_some_and(|d| path.starts_with(d)))
    }

    pub fn is_stub_uri(&self, uri: &Value) -> bool {
        uri.as_str().and_then(text::path_of).is_some_and(|p| self.is_stub(&p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found_in_every_kind_of_line() {
        for (code, name) in [
            ("public abstract class Base<T extends a.B> implements a.Shape {", "Base"),
            ("public @interface Marked {", "Marked"),
            ("RED,", "RED"),
            ("public static final int LIMIT = 10;", "LIMIT"),
            ("public static final java.lang.String T = \"f(x) = 1\";", "T"),
            ("public final short S = (short) (3);", "S"),
            ("public java.lang.String getName() { throw null; }", "getName"),
            ("public Base(int id) {}", "Base"),
            ("int size() default 0;", "size"),
            ("public abstract void draw(int times);", "draw"),
        ] {
            let (at, found) = declared(code).unwrap();
            assert_eq!(found, name, "{code}");
            assert_eq!(&code[at..at + name.len()], name);
        }
    }

    #[test]
    fn a_stub_leads_to_its_source_and_back() {
        let dir = std::env::temp_dir().join(format!("semadex-stubs-{}", std::process::id()));
        let stub = dir.join("w/src/main/a/A.java");
        std::fs::create_dir_all(stub.parent().unwrap()).unwrap();
        std::fs::write(&stub, "//@ file:///w/A.kt\npackage a;\npublic class A { //@ 1:6\npublic A(int x) {} //@ 1:6\n//@ file:///w/B.kt\npublic int getX() { throw null; } //@ 1:6\n}\n").unwrap();
        assert_eq!(source_of(&stub, 2), Some(("/w/A.kt".into(), 1, 6)));
        assert_eq!(source_of(&stub, 5), Some(("/w/B.kt".into(), 1, 6)));
        assert_eq!(source_of(&stub, 1), None);
        let names = names_for(&dir, Path::new("/w/A.kt"), 1, 6);
        assert_eq!(names.iter().map(|n| (n.line, n.character, n.name.as_str())).collect::<Vec<_>>(), [(2, 13, "A"), (3, 7, "A")]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stubs_follow_the_package_and_the_name_of_their_file() {
        let dir = std::env::temp_dir().join(format!("semadex-moved-{}", std::process::id()));
        let stubs = dir.join("w/src/main/a/b");
        std::fs::create_dir_all(&stubs).unwrap();
        for (name, source) in [("Shop", "shop"), ("ShopKt", "shop"), ("Till", "shop"), ("Other", "other")] {
            std::fs::write(stubs.join(format!("{name}.java")), format!("//@ file:///w/{source}.kt\npackage a.b;\n")).unwrap();
        }
        std::fs::write(stubs.join("Joined.java"), "//@ file:///w/shop.kt\npackage a.b;\n//@ file:///w/other.kt\n").unwrap();
        let mut found = moved(&dir, Path::new("/w/shop.kt"), Path::new("/w/c/store.kt"), "// new\npackage c.`in` // here\n");
        found.sort();
        let names = found.iter().map(|(old, new)| (old.file_stem().unwrap().to_str().unwrap(), new.strip_prefix(&dir).unwrap().to_str().unwrap()));
        assert_eq!(
            names.collect::<Vec<_>>(),
            [("Shop", "w/src/main/c/in/Shop.java"), ("ShopKt", "w/src/main/c/in/StoreKt.java"), ("Till", "w/src/main/c/in/Till.java")]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_method_of_a_stub_gets_the_parameters_of_its_source() {
        let line = "public static java.lang.Object walk(java.lang.String $this$walk, java.util.Map<A, B> steps, int by, Continuation<? super X> $completion) { throw null; } //@ 2:8";
        let new = [("by", None), ("name", Some("String name = \"\"")), ("steps", None)];
        let after = parameters(line, &["steps", "by"], &new);
        assert_eq!(after.as_deref(), Some("$this$walk, by, String name = \"\", steps, $completion"));
        assert_eq!(parameters(line, &["steps", "by"], &[("steps", None), ("by", None)]), None);
        let short = "public Box(int by) {} //@ 2:8";
        assert_eq!(parameters(short, &["steps", "by"], &new[..2]).as_deref(), Some("by, String name = \"\""));
        assert_eq!(parameters(short, &["by"], &[]).as_deref(), Some(""));
    }

    #[test]
    fn accessors_follow_their_property() {
        for (old, new) in [("size", Some("count")), ("getSize", Some("getCount")), ("setSize", Some("setCount")), ("component1", None)] {
            assert_eq!(renamed(old, "size", "count").as_deref(), new);
        }
        assert_eq!(renamed("setOpen", "isOpen", "isShut").as_deref(), Some("setShut"));
        assert_eq!(property_of("getName").as_deref(), Some("name"));
        assert_eq!(property_of("isOpen").as_deref(), Some("isOpen"));
        assert_eq!(property_of("getter"), None);
    }
}
