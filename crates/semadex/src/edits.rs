//! Changes to files: planned in memory, shown as a diff, and written all or nothing.

use crate::error::{Error, Result};
use crate::{session, text};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What each touched file held before and will hold after; `None` means it does not exist.
#[derive(Default, Debug)]
pub struct Plan {
    files: BTreeMap<PathBuf, (Option<String>, Option<String>)>,
    /// Files and folders that move once the files are written, and where to. `files` has the paths
    /// from before.
    moved: Vec<(PathBuf, PathBuf)>,
}

impl Plan {
    /// Moves a file or folder after the other changes.
    pub fn moving(mut self, from: &Path, to: &Path) -> Plan {
        self.moved.insert(0, (from.to_owned(), to.to_owned()));
        self
    }

    /// Where a file is once the plan is carried out.
    pub fn after(&self, p: &Path) -> PathBuf {
        let inside = self.moved.iter().find_map(|(from, to)| Some((p.strip_prefix(from).ok()?, to)));
        // Joining nothing would add a slash.
        inside.map_or_else(|| p.to_owned(), |(rest, to)| if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) })
    }

    fn load(&mut self, p: &Path) -> Result<&mut (Option<String>, Option<String>)> {
        if !self.files.contains_key(p) {
            let now = if p.exists() { Some(session::read(p)?) } else { None };
            self.files.insert(p.to_owned(), (now.clone(), now));
        }
        Ok(self.files.get_mut(p).unwrap())
    }

    pub fn edit(&mut self, p: &Path, edits: &[Value]) -> Result<()> {
        let f = self.load(p)?;
        let old = f.1.as_deref().ok_or_else(|| Error::internal(format!("cannot edit {}, it does not exist", p.display())))?;
        f.1 = Some(text::apply_edits(old, edits)?);
        Ok(())
    }

    /// Reads an LSP `WorkspaceEdit`.
    pub fn from_workspace_edit(e: &Value) -> Result<Plan> {
        let path = |u: &Value| {
            text::path_of(u.as_str().unwrap_or(""))
                .ok_or_else(|| Error::usage(format!("this would change {u}, which is not a file of the project")))
        };
        let mut plan = Plan::default();
        if let Some(changes) = e["documentChanges"].as_array() {
            for c in changes {
                match c["kind"].as_str() {
                    None => {
                        let edits = c["edits"].as_array().map_or(&[][..], Vec::as_slice);
                        plan.edit(&path(&c["textDocument"]["uri"])?, edits)?;
                    }
                    Some("create") => {
                        let p = path(&c["uri"])?;
                        let f = plan.load(&p)?;
                        if f.1.is_some() && c["options"]["overwrite"] != json!(true) {
                            if c["options"]["ignoreIfExists"] == json!(true) {
                                continue;
                            }
                            return Err(Error::usage(format!("{} already exists", p.display())));
                        }
                        f.1 = Some(String::new());
                    }
                    Some("delete") => plan.load(&path(&c["uri"])?)?.1 = None,
                    Some("rename") => plan.rename(&path(&c["oldUri"])?, &path(&c["newUri"])?)?,
                    Some(k) => return Err(Error::internal(format!("unknown change `{k}` from the engine"))),
                }
            }
        } else if let Some(changes) = e["changes"].as_object() {
            for (u, edits) in changes {
                plan.edit(&path(&json!(u))?, edits.as_array().map_or(&[][..], Vec::as_slice))?;
            }
        }
        plan.drop_unchanged();
        Ok(plan)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<()> {
        if from.is_dir() {
            self.moved.push((from.to_owned(), to.to_owned()));
            return Ok(());
        }
        if self.load(to)?.1.is_some() {
            return Err(Error::usage(format!("{} already exists", to.display())));
        }
        let f = self.load(from)?;
        let Some(content) = f.1.take() else {
            return Err(Error::internal(format!("cannot rename {}, it does not exist", from.display())));
        };
        self.load(to)?.1 = Some(content);
        Ok(())
    }

    pub fn drop_unchanged(&mut self) {
        self.files.retain(|_, (a, b)| a != b);
    }

    /// Takes over the files of a plan that shares none with this one.
    pub fn merge(&mut self, other: Plan) {
        self.files.extend(other.files);
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.moved.is_empty()
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.keys().map(PathBuf::as_path)
    }

    /// What a file holds once the plan is carried out.
    pub fn text_after(&self, p: &Path) -> Option<String> {
        self.files.get(p).map_or_else(|| session::read(p).ok(), |f| f.1.clone())
    }

    /// What moves, and where to.
    pub fn moved(&self) -> &[(PathBuf, PathBuf)] {
        &self.moved
    }

    pub fn diff(&self, root: &Path) -> String {
        let mut out = String::new();
        let shown = |p: &Path| crate::platform::slash(p.strip_prefix(root).unwrap_or(p));
        for (from, to) in &self.moved {
            out += &format!("rename from {}\nrename to {}\n", shown(from), shown(to));
        }
        for (p, (old, new)) in &self.files {
            let name = |side: &str, t: &Option<String>| match t {
                Some(_) => format!("{side}/{}", if side == "b" { shown(&self.after(p)) } else { shown(p) }),
                None => "/dev/null".to_owned(),
            };
            let (a, b) = (old.as_deref().unwrap_or(""), new.as_deref().unwrap_or(""));
            out += &similar::TextDiff::from_lines(a, b)
                .unified_diff()
                .context_radius(1)
                .header(&name("a", old), &name("b", new))
                .to_string();
        }
        out
    }

    /// Writes everything, or puts back what it had written and fails.
    pub fn apply(&self, root: &Path) -> Result<()> {
        let inside = |p: &Path| {
            let real = p.parent().and_then(|d| d.ancestors().find_map(|a| crate::platform::canonical(a).ok()));
            if real.is_some_and(|r| r.starts_with(root)) {
                return Ok(());
            }
            Err(Error::usage(format!("{} is outside the project; nothing was changed", p.display())))
        };
        for (from, to) in &self.moved {
            inside(from)?;
            inside(to)?;
            if to.exists() {
                return Err(Error::usage(format!("{} already exists; nothing was changed", to.display())));
            }
        }
        for (p, (old, _)) in &self.files {
            inside(p)?;
            let now = if p.exists() { Some(session::read(p)?) } else { None };
            if now != *old {
                return Err(Error::usage(format!("{} changed meanwhile; nothing was changed, ask again", p.display())));
            }
        }
        let mut done: Vec<(&PathBuf, &Option<String>)> = Vec::new();
        let undo = |done: &[(&PathBuf, &Option<String>)]| {
            for (q, before) in done.iter().rev() {
                let _ = put(q, before.as_deref());
            }
        };
        for (p, (old, new)) in &self.files {
            done.push((p, old));
            if let Err(e) = put(p, new.as_deref()) {
                undo(&done);
                return Err(Error::io(p.display(), format!("{e}; nothing was changed")));
            }
        }
        for (i, (from, to)) in self.moved.iter().enumerate() {
            let make = to.parent().map_or(Ok(()), std::fs::create_dir_all);
            if let Err(e) = make.and_then(|()| std::fs::rename(from, to)) {
                for (from, to) in self.moved[..i].iter().rev() {
                    let _ = std::fs::rename(to, from);
                }
                undo(&done);
                return Err(Error::io(to.display(), format!("{e}; nothing was changed")));
            }
        }
        Ok(())
    }
}

/// Every file a `WorkspaceEdit` edits, with the edits.
pub fn text_edits(e: &Value) -> impl Iterator<Item = (Value, &Value)> {
    let new = e["documentChanges"].as_array().into_iter().flatten().filter(|c| c.get("kind").is_none());
    let old = e["changes"].as_object().filter(|_| !e["documentChanges"].is_array()).into_iter().flatten();
    new.map(|c| (c["textDocument"]["uri"].clone(), &c["edits"])).chain(old.map(|(u, e)| (json!(u), e)))
}

/// The answers of several engines to one question, put together. All of them speak of the files
/// as they are on disk, so the edits of one file are applied at once.
#[derive(Default, Clone)]
pub struct Merged {
    edits: BTreeMap<String, Vec<Value>>,
    files: Vec<Value>,
}

impl Merged {
    /// Takes over the changes to files `keep` accepts.
    pub fn add(&mut self, e: &Value, keep: impl Fn(&Value) -> bool) -> Result<()> {
        for (uri, edits) in text_edits(e).filter(|(u, _)| keep(u)) {
            let have = self.edits.entry(uri.as_str().unwrap_or("").to_owned()).or_default();
            // One answer may put several things in one place, such as imports.
            let from_others = have.len();
            for new in edits.as_array().into_iter().flatten() {
                match have.iter().position(|h| h["range"] == new["range"] && (h["newText"] == new["newText"] || !is_insertion(new))) {
                    Some(i) if have[i]["newText"] == new["newText"] => {}
                    Some(i) if i < from_others => return Err(Error::internal(format!("two engines disagree on a change to {uri}; nothing was changed"))),
                    _ => have.push(new.clone()),
                }
            }
        }
        for c in e["documentChanges"].as_array().into_iter().flatten().filter(|c| c.get("kind").is_some()) {
            if keep(c.get("uri").unwrap_or(&c["oldUri"])) && !self.files.contains(c) {
                self.files.push(c.clone());
            }
        }
        Ok(())
    }

    pub fn into_workspace_edit(self) -> Value {
        let edits = self.edits.into_iter().map(|(u, e)| json!({"textDocument": {"uri": u}, "edits": e}));
        // A new file has to be there before its text, and one that moves is edited where it was.
        let (new, others): (Vec<Value>, Vec<Value>) = self.files.into_iter().partition(|f| f["kind"] == "create");
        json!({"documentChanges": new.into_iter().chain(edits).chain(others).collect::<Vec<_>>()})
    }
}

fn is_insertion(edit: &Value) -> bool {
    edit["range"]["start"] == edit["range"]["end"]
}

/// Writes through a temporary file, so a reader never sees half a file.
fn put(p: &Path, content: Option<&str>) -> std::io::Result<()> {
    let Some(content) = content else {
        return match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    // A link stays a link: the file it points to is the one that changes.
    let target = crate::platform::canonical(p).unwrap_or_else(|_| p.to_owned());
    let dir = target.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.semadex-{}", std::process::id()));
    let write = || {
        std::fs::write(&tmp, text::encode(content))?;
        if let Ok(m) = std::fs::metadata(&target) {
            std::fs::set_permissions(&tmp, m.permissions())?;
        }
        std::fs::rename(&tmp, &target)
    };
    write().inspect_err(|_| drop(std::fs::remove_file(&tmp)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(d.path()).unwrap();
        (d, root)
    }

    fn edit(p: &Path, new: &str) -> Value {
        json!({"textDocument": {"uri": text::uri(p)}, "edits": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": new}]})
    }

    #[test]
    fn a_folder_moves_after_the_files_in_it_are_written() {
        let (_d, root) = dir();
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::write(root.join("a/x"), "one\n").unwrap();
        std::fs::write(root.join("a/raw"), [0xff, 0]).unwrap();
        let edit = json!({"changes": {text::uri(&root.join("a/x")): [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}, "newText": "two"}]}});
        let plan = Plan::from_workspace_edit(&edit).unwrap().moving(&root.join("a"), &root.join("b/c"));
        let diff = plan.diff(&root);
        assert!(diff.starts_with("rename from a\nrename to b/c\n--- a/a/x\n+++ b/b/c/x\n"), "{diff}");
        plan.apply(&root).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("b/c/x")).unwrap(), "two\n");
        assert_eq!(std::fs::read(root.join("b/c/raw")).unwrap(), [0xff, 0]);
        assert!(!root.join("a").exists());
    }

    #[test]
    fn renaming_a_file_and_editing_it_is_one_change() {
        let (_d, root) = dir();
        let (a, b) = (root.join("A.java"), root.join("sub/B.java"));
        std::fs::write(&a, "A\n").unwrap();
        let plan = Plan::from_workspace_edit(&json!({"documentChanges": [
            edit(&a, "B"), {"kind": "rename", "oldUri": text::uri(&a), "newUri": text::uri(&b)}]}))
        .unwrap();
        assert!(plan.diff(&root).contains("+++ b/sub/B.java"));
        plan.apply(&root).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "B\n");
    }

    #[test]
    fn a_new_file_comes_before_its_text() {
        let (_d, root) = dir();
        let (new, old) = (text::uri(&root.join("new")), text::uri(&root.join("old")));
        std::fs::write(root.join("old"), "x\n").unwrap();
        let mut all = Merged::default();
        let write = |uri: &str| json!({"textDocument": {"uri": uri}, "edits": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}, "newText": "y"}]});
        let changes = json!([{"kind": "create", "uri": new}, write(&new), write(&old), {"kind": "rename", "oldUri": old, "newUri": text::uri(&root.join("moved"))}]);
        all.add(&json!({"documentChanges": changes}), |_| true).unwrap();
        Plan::from_workspace_edit(&all.into_workspace_edit()).unwrap().apply(&root).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("new")).unwrap(), "y");
        assert_eq!(std::fs::read_to_string(root.join("moved")).unwrap(), "yx\n");
    }

    #[test]
    fn nothing_is_written_when_one_file_cannot_be() {
        let (_d, root) = dir();
        let (a, z) = (root.join("a"), root.join("z"));
        std::fs::write(&a, "x\n").unwrap();
        std::fs::write(&z, "x\n").unwrap();
        let plan = |_: ()| Plan::from_workspace_edit(&json!({"documentChanges": [edit(&a, "1"), edit(&z, "2")]})).unwrap();
        let p = plan(());
        std::fs::write(&z, "changed\n").unwrap();
        assert!(p.apply(&root).is_err());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "x\n");
        // Outside the root is refused too.
        assert!(plan(()).apply(&root.join("sub")).is_err());
    }
}
