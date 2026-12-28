//! Other worktrees of the repository that lie inside the project, such as `.claude/worktrees/fix`. They are the same
//! project once more, and someone else works there: no answer is about them, and no change reaches them.

use crate::text;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Those inside of `root`, as git keeps them. Reads a few small files, so nothing is remembered.
pub fn inside(root: &Path) -> Vec<PathBuf> {
    let Some(git) = root.ancestors().map(|d| d.join(".git")).find(|g| g.exists()) else { return Vec::new() };
    let Ok(all) = std::fs::read_dir(common(git).join("worktrees")) else { return Vec::new() };
    let place = |of: std::fs::DirEntry| {
        let written = std::fs::read_to_string(of.path().join("gitdir")).ok()?;
        // Relative to the folder it is written in, if git was told so.
        crate::platform::canonical(of.path().join(written.trim_end()).parent()?).ok()
    };
    all.flatten().filter_map(place).filter(|w| w != root && w.starts_with(root)).collect()
}

/// The folder of the repository itself: a worktree only has a file that leads there.
fn common(git: PathBuf) -> PathBuf {
    let Ok(leads) = std::fs::read_to_string(&git) else { return git };
    let own = git.with_file_name(leads.trim_start_matches("gitdir:").trim());
    let shared = std::fs::read_to_string(own.join("commondir")).unwrap_or_default();
    own.join(shared.trim_end())
}

/// Takes what is about files in `others` out of an engine's answer. A question about a file in one of them is
/// answered for that one.
pub fn leave_out(answer: &mut Value, others: &[PathBuf], asked: &Value) {
    let about = asked["textDocument"]["uri"].as_str().or(asked["item"]["uri"].as_str()).and_then(text::path_of);
    let others: Vec<&PathBuf> = others.iter().filter(|w| !about.as_ref().is_some_and(|f| f.starts_with(w))).collect();
    if !others.is_empty() {
        strip(answer, &|uri| text::path_of(uri).is_some_and(|f| others.iter().any(|w| f.starts_with(w))));
    }
}

fn strip(v: &mut Value, gone: &impl Fn(&str) -> bool) {
    let is_gone = |x: &Value| {
        let nested = ["location", "textDocument", "from", "to"].iter().map(|k| &x[*k]["uri"]);
        ["uri", "targetUri", "oldUri"].iter().map(|k| &x[*k]).chain(nested).any(|u| u.as_str().is_some_and(gone))
    };
    match v {
        Value::Array(a) => {
            a.retain(|x| !is_gone(x));
            a.iter_mut().for_each(|x| strip(x, gone));
        }
        Value::Object(o) => {
            o.retain(|k, _| !(k.starts_with("file:") && gone(k)));
            o.values_mut().for_each(|x| strip(x, gone));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn worktrees_inside_are_found_from_either_side() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap().join("a");
        std::fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| crate::history::git(&root, args).unwrap();
        git(&["init", "-q"]);
        git(&["-c", "user.name=a", "-c", "user.email=a@example.com", "commit", "-q", "--allow-empty", "-m", "a"]);
        assert!(inside(&root).is_empty());
        git(&["worktree", "add", "-q", ".trees/one"]);
        git(&["worktree", "add", "-q", ".trees/one/two"]);
        git(&["worktree", "add", "-q", "../beside"]);
        let (one, two) = (root.join(".trees/one"), root.join(".trees/one/two"));
        let mut found = inside(&root);
        found.sort();
        assert_eq!(found, [one.clone(), two.clone()]);
        assert_eq!(inside(&one), [two]);
        assert!(inside(&crate::platform::canonical(&root.join("../beside")).unwrap()).is_empty());
    }

    #[test]
    fn answers_lose_what_is_in_them() {
        let (one, own) = ("file:///r/.trees/one/a.py", "file:///r/a.py");
        let mut v = json!({
            "changes": {one: [1], own: [2]},
            "documentChanges": [{"textDocument": {"uri": one}}, {"textDocument": {"uri": own}}, {"kind": "rename", "oldUri": one, "newUri": own}],
            "list": [{"uri": one}, {"location": {"uri": one}}, {"from": {"uri": one}}, {"targetUri": own, "name": one}],
        });
        let all = v.clone();
        leave_out(&mut v, &[PathBuf::from("/r/.trees/one")], &json!({"textDocument": {"uri": own}}));
        assert_eq!(v, json!({"changes": {own: [2]}, "documentChanges": [{"textDocument": {"uri": own}}], "list": [{"targetUri": own, "name": one}]}));
        let mut v = all.clone();
        leave_out(&mut v, &[PathBuf::from("/r/.trees/one")], &json!({"textDocument": {"uri": one}}));
        assert_eq!(v, all);
    }
}
