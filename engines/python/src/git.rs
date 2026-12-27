//! What changed since a commit.

use ruff_db::system::{SystemPath, SystemPathBuf};
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

pub struct Changed {
    /// Lines that the commit doesn't have, by file; none for a file that git doesn't know at all.
    pub lines: BTreeMap<SystemPathBuf, Option<BTreeSet<usize>>>,
    pub gone: Vec<SystemPathBuf>,
}

/// The folder of the repository.
pub fn top(folder: &SystemPath) -> Option<SystemPathBuf> {
    let out = Command::new("git").arg("-C").arg(folder.as_std_path()).args(["rev-parse", "--show-toplevel"]).output().ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    (out.status.success() && !path.trim().is_empty()).then(|| SystemPathBuf::from(path.trim()))
}

/// `beside` adds the lines beside those that were taken out.
pub fn changed(root: &SystemPath, since: &str, beside: bool) -> Result<Changed, String> {
    let git = |args: &[&str]| -> Result<String, String> {
        let out = Command::new("git").arg("-C").arg(root.as_std_path()).args(["-c", "core.quotePath=false"]).args(args).output();
        let out = out.map_err(|e| format!("git can't be started: {e}"))?;
        if out.status.success() { Ok(String::from_utf8_lossy(&out.stdout).into_owned()) } else { Err(format!("git: {}", String::from_utf8_lossy(&out.stderr).trim())) }
    };
    if since.starts_with('-') {
        return Err(format!("`{since}` is no commit"));
    }
    let mut out = Changed { lines: BTreeMap::new(), gone: vec![] };
    let mut now: Option<SystemPathBuf> = None;
    let mut before = String::new();
    let diff = git(&["diff", "--relative", "-U0", "--no-ext-diff", "--no-color", "--no-renames", "--src-prefix=a/", "--dst-prefix=b/", since, "--"])?;
    for l in diff.lines() {
        if let Some(f) = l.strip_prefix("--- ") {
            before = f.strip_prefix("a/").unwrap_or("").trim_end_matches('\t').to_string();
        } else if let Some(f) = l.strip_prefix("+++ ") {
            now = f.strip_prefix("b/").map(|f| root.join(f.trim_end_matches('\t')));
            match &now {
                Some(p) => _ = out.lines.entry(p.clone()).or_insert_with(|| Some(BTreeSet::new())),
                None => out.gone.push(root.join(&before)),
            }
        } else if let (Some(at), Some(p)) = (l.strip_prefix("@@ -"), &now) {
            // @@ -10,2 +10,3 @@
            let new = at.split(" +").nth(1).and_then(|r| r.split(' ').next()).unwrap_or("");
            let (from, n) = new.split_once(',').unwrap_or((new, "1"));
            let (from, n): (usize, usize) = (from.parse().unwrap_or(0), n.parse().unwrap_or(0));
            if let Some(Some(lines)) = out.lines.get_mut(p) {
                lines.extend(from..from + if n == 0 && beside { 2 } else { n });
            }
        }
    }
    for f in git(&["ls-files", "--others", "--exclude-standard"])?.lines() {
        out.lines.insert(root.join(f), None);
    }
    Ok(out)
}
