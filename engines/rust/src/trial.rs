//! Compiles a change before it is made.
//!
//! The project is mirrored in Cargo's target folder with links to its files, and only what the change
//! touches is written there. Cargo tells the mirror's crates from the project's by the wrapper that compiles
//! them, and shares everything else with it, so mostly only the changed crates are compiled.

use crate::cargo::{self, Report, Workspace};
use crate::child::failure;
use crate::coverage::finish;
use crate::text;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Set for the rustc calls that cargo makes through this program so Cargo separates trial builds from normal ones.
const WRAPPER: &str = "SEMADEX_TRIAL";
/// A change is shown without having been compiled when that takes longer.
const LIMIT: Duration = Duration::from_secs(120);
/// So many times something is added to a change to make it compile.
const ROUNDS: usize = 8;

/// Whether this process stands in for rustc during a trial compile; then it ends here.
pub fn stand_in() {
    if std::env::var_os(WRAPPER).is_none() {
        return;
    }
    let mut args = std::env::args_os().skip(1);
    let Some(rustc) = args.next().filter(|p| Path::new(p).file_stem().is_some_and(|n| n.eq_ignore_ascii_case("rustc"))) else {
        return;
    };
    let mut c = std::process::Command::new(rustc);
    c.args(args);
    std::process::exit(c.status().ok().and_then(|s| s.code()).unwrap_or(101));
}

/// Mends a file with these problems: its path, its text and what the compiler says.
pub type Mend<'a> = &'a dyn Fn(&Path, &str, &[&cargo::Problem]) -> Option<String>;

/// Files with the text they are to have.
pub type Texts = BTreeMap<PathBuf, String>;

pub enum Outcome {
    /// It compiles as well as the project did before. The files, with what had to be added.
    Good(Texts, Box<Report>),
    /// What it breaks.
    Bad(Vec<String>),
    /// It could not be compiled, for this reason.
    Unknown(String),
}

/// The text of every file that an LSP edit changes or makes. `None` if it does more than that.
pub fn texts(edit: &Value, content: impl Fn(&Path) -> Option<String>) -> Option<Texts> {
    let mut out = Texts::new();
    let mut take = |uri: &str, edits: &Value| {
        let f = text::path_of(uri)?;
        let old = out.get(&f).cloned().or_else(|| content(&f)).unwrap_or_default();
        out.insert(f, applied(&old, edits.as_array()?));
        Some(())
    };
    for c in edit["documentChanges"].as_array().into_iter().flatten() {
        match c["kind"].as_str() {
            None => take(c["textDocument"]["uri"].as_str()?, &c["edits"])?,
            Some("create") => {}
            Some(_) => return None,
        }
    }
    for (uri, edits) in edit["changes"].as_object().into_iter().flatten() {
        take(uri, edits)?;
    }
    Some(out)
}

fn applied(old: &str, edits: &[Value]) -> String {
    let mut all: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let r = &e["range"];
            (text::offset(old, &r["start"]), text::offset(old, &r["end"]), e["newText"].as_str().unwrap_or(""))
        })
        .collect();
    // Stable: what is inserted at one place stays in its order.
    all.sort_by_key(|e| (e.0, e.1));
    let (mut out, mut done) = (String::with_capacity(old.len()), 0);
    for (from, to, new) in all {
        out.push_str(old.get(done..from).unwrap_or(""));
        out.push_str(new);
        done = to.max(done);
    }
    out + old.get(done..).unwrap_or("")
}

/// The single edits of a change, each with the file it is in.
pub fn edits(edit: &Value) -> Vec<(String, Value)> {
    let of = |uri: &str, all: &Value| all.as_array().into_iter().flatten().map(|e| (uri.to_owned(), e.clone())).collect::<Vec<_>>();
    let documents = edit["documentChanges"].as_array().into_iter().flatten();
    let mut out: Vec<_> = documents.flat_map(|c| of(c["textDocument"]["uri"].as_str().unwrap_or(""), &c["edits"])).collect();
    out.extend(edit["changes"].as_object().into_iter().flatten().flat_map(|(uri, all)| of(uri, all)));
    out
}

/// `edit`, but leading to these texts.
pub fn leading_to(edit: &Value, texts: &Texts, content: impl Fn(&Path) -> Option<String>) -> Value {
    let made = edit["documentChanges"].as_array().into_iter().flatten().filter(|c| c["kind"] == json!("create"));
    let mut changes: Vec<Value> = made.cloned().collect();
    for (f, new) in texts {
        let old = content(f).unwrap_or_default();
        let e = json!({"range": {"start": {"line": 0, "character": 0}, "end": text::position(&old, old.len())}, "newText": new});
        changes.push(json!({"textDocument": {"uri": text::uri(f), "version": null}, "edits": [e]}));
    }
    json!({"documentChanges": changes})
}

/// Compiles the project with these texts. What only lacks an import gets it.
pub fn compile(w: &Workspace, before: &Report, root: &Path, mut texts: Texts, mend: Mend) -> Outcome {
    let end = Instant::now() + LIMIT;
    let mut left = usize::MAX;
    let mut broken = Vec::new();
    let (mut seen, mut mended) = (Vec::new(), false);
    let mut tidy: Option<(Texts, Report)> = None;
    for round in 0..=ROUNDS {
        let now = match run(w, root, &texts, end) {
            Ok(r) => r,
            Err(why) => {
                return match tidy {
                    Some((texts, report)) => Outcome::Good(texts, Box::new(report)),
                    None => Outcome::Unknown(why),
                };
            }
        };
        let new = now.errors_since(before);
        if new.is_empty() {
            // An import or a `mut` that nothing needs is left out, once.
            let better = if tidy.is_none() { tidied(&now, before, &texts) } else { None };
            let Some(better) = better.filter(|_| round < ROUNDS) else { return Outcome::Good(texts, Box::new(now)) };
            tidy = Some((std::mem::replace(&mut texts, better), now));
            continue;
        }
        if let Some((texts, report)) = tidy {
            return Outcome::Good(texts, Box::new(report));
        }
        // What was added has to help.
        let said = told(&new, root);
        if new.len() >= left && round > 0 && (!mended || seen.contains(&said)) {
            break;
        }
        seen.push(said.clone());
        // The first words are the ones about what was asked for.
        if broken.is_empty() || new.len() < left {
            broken = said;
        }
        left = new.len();
        let mut missing: BTreeMap<&Path, Vec<Value>> = BTreeMap::new();
        for (f, p) in &new {
            // Only code that came into a file can lack something there.
            if let Some((at, range, line)) = p.import().filter(|i| i.0 == *f && texts.contains_key(f)) {
                // What stood there keeps its indentation.
                let indent = range["start"]["character"].as_u64().unwrap_or(0) as usize;
                let line = if line.ends_with('\n') { format!("{line}{}", " ".repeat(indent)) } else { line.clone() };
                let edit = json!({"range": range, "newText": line});
                let of_file = missing.entry(at).or_default();
                if !of_file.contains(&edit) {
                    of_file.push(edit);
                }
            }
        }
        let mut better = Texts::new();
        for (f, now) in &texts {
            let of_file: Vec<&cargo::Problem> = new.iter().filter(|(n, _)| n == f).map(|(_, p)| p).collect();
            if let Some(t) = mend(f, now, &of_file).filter(|_| !of_file.is_empty()) {
                better.insert(f.clone(), t);
            }
        }
        mended = !better.is_empty();
        if missing.is_empty() && !mended {
            break;
        }
        // The places of what is missing are those of the text before it was mended.
        if mended {
            texts.extend(better);
            continue;
        }
        for (f, edits) in missing {
            if let Some(t) = texts.get_mut(f) {
                *t = applied(t, &edits);
            }
        }
    }
    Outcome::Bad(broken)
}

/// The texts without what the compiler finds needless in them since the change.
fn tidied(now: &Report, before: &Report, texts: &Texts) -> Option<Texts> {
    let needless = |p: &cargo::Problem| ["unused_imports", "unused_mut"].iter().any(|c| p.lsp["code"] == json!(c));
    let mut edits: BTreeMap<&PathBuf, Vec<Value>> = BTreeMap::new();
    let all = now.new_since(before, needless);
    for (_, p) in &all {
        let Some(fix) = p.fixes.first().filter(|f| f.sure && f.edits.iter().all(|e| texts.contains_key(&e.0))) else { continue };
        for (f, range, new) in &fix.edits {
            edits.entry(f).or_default().push(json!({"range": range, "newText": new}));
        }
    }
    let mut out = texts.clone();
    for (f, edits) in &edits {
        out.insert((*f).clone(), applied(&texts[*f], edits));
    }
    (!edits.is_empty()).then_some(out)
}

fn told(new: &[(PathBuf, cargo::Problem)], root: &Path) -> Vec<String> {
    let line = |(f, p): &(PathBuf, cargo::Problem)| {
        let at = &p.lsp["range"]["start"];
        let n = |k: &str| at[k].as_u64().unwrap_or(0) + 1;
        let f = f.strip_prefix(root).unwrap_or(f).display();
        format!("{f}:{}:{}: {}", n("line"), n("character"), p.lsp["message"].as_str().unwrap_or("").lines().next().unwrap_or(""))
    };
    new.iter().map(line).collect()
}

/// What Cargo says about the project with these texts, with the project's own paths.
fn run(w: &Workspace, root: &Path, texts: &Texts, end: Instant) -> Result<Report, String> {
    let said = |e: Value| e["message"].as_str().unwrap_or("cargo failed").to_owned();
    let meta = w.metadata()?;
    // Crates outside the workspace's folder are mirrored with it where they belong to the project.
    let base = if w.root.starts_with(root) { root } else { &w.root };
    let target = PathBuf::from(meta["target_directory"].as_str().ok_or("cargo names no target folder")?);
    let place = target.join("semadex/trial");
    std::fs::create_dir_all(&place).map_err(|e| format!("{}: {e}", place.display()))?;
    // One at a time, also of several engines.
    let lock = std::fs::File::create(place.with_extension("lock")).map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    let mirror = Mirror { base, place: &place };
    mirror.fill(texts).map_err(|e| format!("the project could not be mirrored: {e}"))?;

    let there = place.join(w.root.strip_prefix(base).unwrap_or(Path::new("")));
    let mut c = cargo::command("cargo");
    c.args(["metadata", "--no-deps", "--format-version=1"]).current_dir(&there);
    let (_, mirrored, _) = finish(c, end).map_err(said)?;
    let mirrored = serde_json::from_str(&mirrored).unwrap_or(Value::Null);
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let one = |settings: &cargo::Settings| {
        let run = |fresh: bool| {
            let mut c = w.check_command(settings, &there);
            c.env("RUSTC_WORKSPACE_WRAPPER", &me).env(WRAPPER, "1").env("CARGO_TARGET_DIR", &target).env("GIT_OPTIONAL_LOCKS", "0");
            if fresh {
                c.env("CARGO_INCREMENTAL", "0");
            }
            finish(c, end).map_err(|_| failure("compiling it takes too long"))
        };
        let (mut ok, mut out, mut err) = run(false)?;
        if out.lines().any(cargo::is_crash) {
            (ok, out, err) = run(true)?;
        }
        cargo::read_report(&there, &mirrored, out.lines(), ok, &err)
    };
    let r = w.every_build(&meta, one).map_err(said)?;
    if let Some((_, why)) = &r.stopped {
        return Err(why.clone());
    }
    Ok(r.moved(&place, base))
}

struct Mirror<'a> {
    base: &'a Path,
    place: &'a Path,
}

impl Mirror<'_> {
    fn fill(&self, texts: &Texts) -> std::io::Result<()> {
        // Folders with files of the project become folders. Everything else, such as what git ignores, is one link.
        let mut own: HashSet<PathBuf> = HashSet::from([self.base.to_owned()]);
        let files = text::files_below(self.base).chain(texts.keys().cloned());
        for f in files {
            let inside = f.ancestors().skip(1).take_while(|d| d.starts_with(self.base));
            for d in inside {
                if !own.insert(d.to_owned()) {
                    break;
                }
            }
        }
        self.folder(self.base, self.place, &own, texts)
    }

    fn folder(&self, from: &Path, to: &Path, own: &HashSet<PathBuf>, texts: &Texts) -> std::io::Result<()> {
        if let Ok(m) = to.symlink_metadata()
            && !m.is_dir()
        {
            remove(to, Some(&m))?;
        }
        std::fs::create_dir_all(to)?;
        let mut names: HashSet<OsString> = HashSet::new();
        // A change may make files, and folders for them.
        let made = texts.keys().filter_map(|f| f.strip_prefix(from).ok()?.iter().next()).map(OsString::from);
        let there = std::fs::read_dir(from).into_iter().flatten().flatten().map(|e| e.file_name());
        for name in there.chain(made) {
            let (a, b) = (from.join(&name), to.join(&name));
            if self.left_out(&a, own) || !names.insert(name) {
                continue;
            }
            if own.contains(&a) {
                self.folder(&a, &b, own, texts)?;
            } else {
                self.file(&a, &b, texts)?;
            }
        }
        for e in std::fs::read_dir(to)?.flatten() {
            if !names.contains(&e.file_name()) {
                let p = e.path();
                remove(&p, p.symlink_metadata().ok().as_ref())?;
            }
        }
        Ok(())
    }

    fn left_out(&self, p: &Path, own: &HashSet<PathBuf>) -> bool {
        // Cargo finds the settings of all folders above the mirror by itself; twice they would mean something else.
        let settings = p.file_name().is_some_and(|n| n == ".cargo") && p.parent().is_some_and(|d| self.place.starts_with(d));
        // The mirror of a workspace inside of the project lies below a folder that belongs in it.
        let mirror = self.place.starts_with(p) && !own.contains(p);
        settings || mirror || p.join("CACHEDIR.TAG").is_file()
    }

    fn file(&self, a: &Path, b: &Path, texts: &Texts) -> std::io::Result<()> {
        let old = b.symlink_metadata().ok();
        let changed = texts.get(a);
        // Cargo goes by the time of a file. One that was changed here before stays a file of its own, whose time
        // says when it became what it was before. Cargo itself may write to its lock file.
        let own = changed.is_some() || old.as_ref().is_some_and(|m| m.is_file()) || a.file_name().is_some_and(|n| n == "Cargo.lock");
        if own && !a.is_dir() {
            let new = match changed {
                Some(t) => t.clone().into_bytes(),
                None => std::fs::read(a)?,
            };
            if old.as_ref().is_some_and(|m| m.is_file()) {
                if std::fs::read(b)? == new {
                    return Ok(());
                }
            } else {
                remove(b, old.as_ref())?;
            }
            return std::fs::write(b, new);
        }
        if old.as_ref().is_some_and(|m| m.is_symlink()) && std::fs::read_link(b)? == a {
            return Ok(());
        }
        remove(b, old.as_ref())?;
        link_or_copy(a, b)
    }
}

fn link_or_copy(a: &Path, b: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(a, b)
    }
    #[cfg(windows)]
    {
        if a.is_dir() {
            if std::os::windows::fs::symlink_dir(a, b).is_ok() {
                return Ok(());
            }
            return copy_dir(a, b);
        }
        if std::os::windows::fs::symlink_file(a, b).is_ok() {
            return Ok(());
        }
        std::fs::hard_link(a, b).or_else(|_| std::fs::copy(a, b).map(|_| ()))
    }
}

#[cfg(windows)]
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

fn remove(p: &Path, old: Option<&std::fs::Metadata>) -> std::io::Result<()> {
    #[cfg(windows)]
    if let Some(m) = old
        && std::os::windows::fs::FileTypeExt::is_symlink_dir(&m.file_type())
    {
        return std::fs::remove_dir(p);
    }
    match old {
        Some(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Some(_) => std::fs::remove_file(p),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_lead_to_a_text_and_back() {
        let at = |a: u32, b: u32| json!({"start": {"line": 0, "character": a}, "end": {"line": 0, "character": b}});
        let f = Path::new("/p/a.rs");
        let edits = json!([{"range": at(2, 3), "newText": "x"}, {"range": at(0, 0), "newText": "1"}, {"range": at(0, 0), "newText": "2"}]);
        let edit = json!({"documentChanges": [{"textDocument": {"uri": "file:///p/a.rs"}, "edits": edits}]});
        let content = |p: &Path| (p == f).then(|| "abcd".to_owned());
        let t = texts(&edit, content).unwrap();
        assert_eq!(t[f], "12abxd");
        assert_eq!(texts(&leading_to(&edit, &t, content), content).unwrap(), t);
        assert!(texts(&json!({"documentChanges": [{"kind": "delete", "uri": "file:///p/a.rs"}]}), content).is_none());
    }

    #[test]
    fn a_mirror_follows_its_project() {
        let d = tempfile::tempdir().unwrap();
        let (base, place) = (d.path().join("p"), d.path().join("p/target/semadex/trial"));
        for (f, t) in [
            ("src/a.rs", "a"),
            ("src/b.rs", "b"),
            ("Cargo.toml", ""),
            ("Cargo.lock", ""),
            (".gitignore", "made"),
            ("made/x", ""),
            (".cargo/config.toml", ""),
        ] {
            std::fs::create_dir_all(base.join(f).parent().unwrap()).unwrap();
            std::fs::write(base.join(f), t).unwrap();
        }
        std::fs::create_dir_all(&place).unwrap();
        let m = Mirror { base: &base, place: &place };
        let texts = Texts::from([(base.join("src/a.rs"), "new".to_owned()), (base.join("src/sub/c.rs"), "c".to_owned())]);
        m.fill(&texts).unwrap();
        let read = |f: &str| std::fs::read_to_string(place.join(f)).ok();
        let link = |f: &str| place.join(f).is_symlink();
        assert_eq!((read("src/a.rs").as_deref(), read("src/sub/c.rs").as_deref()), (Some("new"), Some("c")));
        assert_eq!(read("src/b.rs").as_deref(), Some("b"));
        assert!(place.join("made/x").is_file() && place.join("Cargo.toml").is_file() && !link("Cargo.lock") && !link("src"));
        #[cfg(unix)]
        assert!(link("src/b.rs") && link("made") && link("Cargo.toml"));
        assert!(!place.join(".cargo").exists() && !place.join("target").exists());
        assert_eq!(std::fs::read_to_string(base.join("src/a.rs")).unwrap(), "a");

        std::fs::remove_file(base.join("src/b.rs")).unwrap();
        m.fill(&Texts::new()).unwrap();
        assert_eq!(read("src/a.rs").as_deref(), Some("a"));
        // Written anew, so that Cargo sees that it changed back.
        assert!(!link("src/a.rs") && !place.join("src/b.rs").exists() && !place.join("src/sub").exists());
        assert!(base.join("made/x").is_file());
    }
}
