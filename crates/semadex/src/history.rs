//! The commits that changed one declaration, through renames and moves of it and of its file.

use crate::error::{Error, Result};
use crate::text;
use serde_json::{Value, json};
use similar::{Algorithm, DiffOp, capture_diff_slices};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Runs git in a folder and gives what it prints.
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(["-c", "core.quotePath=false", "--literal-pathspecs"]).args(args).stdin(std::process::Stdio::null());
    crate::platform::hide_window(&mut cmd);
    let o = cmd.output().map_err(|e| Error::io("git", e))?;
    if !o.status.success() {
        let mut check = Command::new("git");
        check.arg("-C").arg(dir).args(["rev-parse", "--git-dir"]).stdin(std::process::Stdio::null());
        crate::platform::hide_window(&mut check);
        let inside = check.output().is_ok_and(|o| o.status.success());
        if !inside {
            return Err(Error::usage(format!("{} is in no git repository, so there is nothing to compare with", dir.display())));
        }
        return Err(Error::usage(format!("git: {}", String::from_utf8_lossy(&o.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// What to compare with. Before the first commit, all is new.
pub fn base_of(root: &Path, base: &str) -> Result<String> {
    if base == "HEAD" && git(root, &["rev-parse", "--verify", "-q", "HEAD"]).is_err() && git(root, &["rev-parse", "--git-dir"]).is_ok() {
        return Ok(git(root, &["hash-object", "-t", "tree", "--stdin"])?.trim().to_owned());
    }
    Ok(base.to_owned())
}

/// The files that differ from a revision, new ones too.
pub fn changed(root: &Path, base: &str) -> Result<Vec<PathBuf>> {
    if base.starts_with('-') {
        return Err(Error::usage(format!("`{base}` is not a git revision")));
    }
    let base = base_of(root, base)?;
    let mut names = git(root, &["diff", "--name-only", "--relative", "-z", "--diff-filter=d", &base, "--"])?;
    names += &git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    Ok(names.split('\0').filter(|n| !n.is_empty()).map(|n| root.join(n)).collect())
}

/// A commit, with the lines of the declaration in it.
struct Commit {
    id: String,
    shown: Value,
    /// From the top of the repository.
    path: String,
    lines: Range<usize>,
    /// Nothing of it was there before.
    added: bool,
    patch: String,
}

/// The history of `lines` (from 0) of a file with this text, newest first.
pub fn of(root: &Path, path: &Path, content: &str, lines: Range<usize>, limit: usize, patches: bool) -> Result<Value> {
    let dir = path.parent().unwrap_or(root);
    // In a submodule, the history is there.
    let top_raw = git(dir, &["rev-parse", "--show-toplevel"])?;
    let top = crate::platform::canonical(Path::new(top_raw.trim_end())).unwrap_or_else(|_| PathBuf::from(top_raw.trim_end()));
    let prefix = |p: &str| top.join(p).strip_prefix(root).map_or_else(|_| p.to_owned(), crate::platform::slash);
    let mut file = crate::platform::slash(path.strip_prefix(&top).map_err(|_| Error::usage(format!("{} is not in this repository", path.display())))?);
    let committed = git(&top, &["show", &format!("HEAD:{file}")]).ok();
    let old = committed.as_deref().map(|c| before(c, content, lines.clone()));
    let mut items: Vec<Value> = Vec::new();
    let (mut at, changed) = match old {
        Some((r, changed)) => (r, changed),
        None => (None, true),
    };
    let (mut from, mut more) = ("HEAD".to_owned(), false);
    while let Some(range) = at.take() {
        let left = limit.saturating_sub(items.len());
        let found = log(&top, &from, &file, &range, left.saturating_add(1))?;
        more = found.len() > left;
        let last = found.last().filter(|_| !more).map(|c| (c.id.clone(), c.path.clone(), c.lines.clone(), c.added));
        for c in found.into_iter().take(left) {
            let mut i = c.shown;
            i["path"] = json!(prefix(&c.path));
            i["line"] = json!(c.lines.start + 1);
            if patches {
                i["patch"] = json!(c.patch);
            }
            items.push(i);
        }
        let Some((id, path, lines, true)) = last else { break };
        if let Some((old, range)) = origin(&top, &id, &path, lines) {
            if let Some(i) = items.last_mut() {
                i["moved_from"] = json!(prefix(&old));
            }
            (from, file, at) = (format!("{id}^"), old, Some(range));
        }
    }
    Ok(json!({"items": items, "more": more, "uncommitted": changed}))
}

/// Where lines of the new text were in the old one, and whether anything in them differs.
fn before(old: &str, new: &str, lines: Range<usize>) -> (Option<Range<usize>>, bool) {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let (mut start, mut end, mut changed) = (usize::MAX, 0, false);
    for op in capture_diff_slices(Algorithm::Patience, &a, &b) {
        let (o, n) = (op.old_range(), op.new_range());
        let equal = matches!(op, DiffOp::Equal { .. });
        let removed_inside = n.is_empty() && lines.start < n.start && n.start < lines.end;
        if !removed_inside && (n.end <= lines.start || n.start >= lines.end) {
            continue;
        }
        changed |= !equal;
        // Of a replaced block that begins or ends outside, the same share.
        let clamp = |x: usize| o.start + x.min(o.len());
        start = start.min(clamp(lines.start.saturating_sub(n.start)));
        end = end.max(if lines.end >= n.end { o.end } else { clamp(lines.end - n.start) });
    }
    (Some(start..end).filter(|r| r.start < r.end), changed)
}

fn log(top: &Path, from: &str, file: &str, lines: &Range<usize>, limit: usize) -> Result<Vec<Commit>> {
    let range = format!("-L{},{}:{file}", lines.start + 1, lines.end);
    let count = format!("-n{}", limit.min(100_000));
    let out = git(top, &["log", &range, &count, "-M", "--no-color", "--no-ext-diff", "--format=%x1e%H%x1f%h%x1f%an%x1f%as%x1f%s", from])?;
    let mut all = Vec::new();
    for one in out.split('\x1e').skip(1) {
        let (head, patch) = one.split_once('\n').unwrap_or((one, ""));
        let [id, short, author, date, subject] = head.split('\x1f').collect::<Vec<_>>()[..] else { continue };
        let patch = patch.trim_start_matches('\n').trim_end();
        let name = |mark: &str| patch.lines().find_map(|l| l.strip_prefix(mark)).map(|p| p.trim_end_matches('\t').to_owned());
        let path = name("+++ b/").or_else(|| name("--- a/")).unwrap_or_else(|| file.to_owned());
        let (old, new): (Vec<_>, Vec<_>) = patch.lines().filter_map(hunk).unzip();
        all.push(Commit {
            id: id.to_owned(),
            shown: json!({"commit": short, "date": date, "author": author, "subject": subject}),
            path,
            lines: span(&new),
            added: !old.is_empty() && span(&old).is_empty(),
            patch: patch.to_owned(),
        });
    }
    Ok(all)
}

/// From the first line of all ranges to the last.
fn span(all: &[Range<usize>]) -> Range<usize> {
    let full = || all.iter().filter(|r| !r.is_empty());
    full().map(|r| r.start).min().unwrap_or(0)..full().map(|r| r.end).max().unwrap_or(0)
}

/// `@@ -1,2 +3,4 @@` as ranges from 0.
fn hunk(line: &str) -> Option<(Range<usize>, Range<usize>)> {
    let mut parts = line.strip_prefix("@@ -")?.split(' ');
    let range = |s: &str| {
        let (at, n) = s.split_once(',').unwrap_or((s, "1"));
        let (at, n): (usize, usize) = (at.parse().ok()?, n.parse().ok()?);
        Some(at.saturating_sub(1)..at.saturating_sub(1) + n)
    };
    Some((range(parts.next()?)?, range(parts.next()?.strip_prefix('+')?)?))
}

/// Lines that say something; braces and blank lines are in every function.
fn telling(l: &str) -> Option<&str> {
    Some(l.trim()).filter(|l| l.chars().filter(|c| c.is_alphanumeric()).count() > 1)
}

/// Where a commit took lines from that it added: the place it removed most of them at, in any file
/// with the same extension.
fn origin(top: &Path, id: &str, path: &str, lines: Range<usize>) -> Option<(String, Range<usize>)> {
    let content = git(top, &["show", &format!("{id}:{path}")]).ok()?;
    let mut wanted: HashMap<&str, i64> = HashMap::new();
    for l in content.lines().skip(lines.start).take(lines.len()).filter_map(telling) {
        *wanted.entry(l).or_default() += 1;
    }
    let total: i64 = wanted.values().sum();
    if total == 0 {
        return None;
    }
    let ending = Path::new(path).extension();
    let changed = git(top, &["diff-tree", "-r", "-z", "--no-renames", "--name-only", "--diff-filter=DM", &format!("{id}^"), id]).ok()?;
    let mut best: Option<(i64, String, Range<usize>)> = None;
    for file in changed.split('\0').filter(|f| !f.is_empty() && Path::new(f).extension() == ending) {
        let Ok(old) = git(top, &["show", &format!("{id}^:{file}")]) else { continue };
        let new = git(top, &["show", &format!("{id}:{file}")]).unwrap_or_default();
        let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
        let mut gone = vec![false; a.len()];
        for op in capture_diff_slices(Algorithm::Patience, &a, &b).iter().filter(|o| !matches!(o, DiffOp::Equal { .. })) {
            gone[op.old_range()].fill(true);
        }
        let matching: Vec<Option<&str>> = a.iter().zip(&gone).map(|(l, g)| telling(l).filter(|l| *g && wanted.contains_key(l))).collect();
        // A window of the same length, moved down line by line.
        let (mut has, mut n): (HashMap<&str, i64>, i64) = (HashMap::new(), 0);
        for end in 0..a.len() {
            if let Some(l) = matching[end] {
                let h = has.entry(l).or_default();
                *h += 1;
                n += i64::from(*h <= wanted[l]);
            }
            let start = (end + 1).saturating_sub(lines.len());
            if let Some(l) = start.checked_sub(1).and_then(|s| matching[s]) {
                let h = has.get_mut(l)?;
                n -= i64::from(*h <= wanted[l]);
                *h -= 1;
            }
            if n * 5 >= total * 3 && best.as_ref().is_none_or(|b| n > b.0) {
                let first = (start..=end).find(|i| matching[*i].is_some())?;
                // Its end is seldom a telling line.
                let last = if end + 1 < a.len() && telling(a[end + 1]).is_none() && !a[end + 1].trim().is_empty() { end + 2 } else { end + 1 };
                best = Some((n, file.to_owned(), first..last));
            }
        }
    }
    best.map(|(_, file, range)| (file, range))
}

/// A word on why there is nothing, for a declaration that is not in any commit.
pub fn or_none(v: Value, at: &str) -> Result<Value> {
    if v["items"].as_array().is_some_and(Vec::is_empty) {
        return Err(Error::not_found(format!("`{}` is not in any commit yet", text::line(at, 0).unwrap_or(at))));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repository(tempfile::TempDir);

    impl Repository {
        fn new() -> Repository {
            let r = Repository(tempfile::tempdir().unwrap());
            r.git(&["init", "-q"]);
            r
        }

        fn root(&self) -> std::path::PathBuf {
            crate::platform::canonical(self.0.path()).unwrap()
        }

        fn git(&self, args: &[&str]) {
            let who = ["-c", "user.name=Dana", "-c", "user.email=d@example.com", "-c", "commit.gpgsign=false"];
            git(&self.root(), &[&who[..], args].concat()).unwrap();
        }

        fn commit(&self, subject: &str, files: &[(&str, &str)]) {
            for (name, text) in files {
                let p = self.root().join(name);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                if text.is_empty() { std::fs::remove_file(p).unwrap() } else { std::fs::write(p, text).unwrap() }
            }
            self.git(&["add", "-A"]);
            self.git(&["commit", "-qm", subject]);
        }

        /// Subject, and where it was moved from; `*` when there are changes without a commit.
        fn history(&self, file: &str, content: &str, first: usize, last: usize) -> Vec<String> {
            let v = of(&self.root(), &self.root().join(file), content, first - 1..last, 50, false).unwrap();
            let one = |i: &Value| i["subject"].as_str().unwrap().to_owned() + &i["moved_from"].as_str().map_or(String::new(), |m| format!(" < {m}"));
            let mut out: Vec<String> = v["items"].as_array().unwrap().iter().map(one).collect();
            if v["uncommitted"] == json!(true) {
                out.insert(0, "*".into());
            }
            out
        }
    }

    const TOTAL: &str = "fn total() {\n    let sum = 0;\n    add(sum);\n    sum\n}\n";

    #[test]
    fn only_commits_of_the_declaration_count() {
        let r = Repository::new();
        r.commit("one", &[("a.rs", &format!("fn a() {{}}\n\n{TOTAL}"))]);
        r.commit("two", &[("a.rs", &format!("fn a() {{ b() }}\n\n{TOTAL}"))]);
        let new = format!("fn a() {{ b() }}\n\n{}", TOTAL.replace("total", "sum_of"));
        r.commit("three", &[("a.rs", &new)]);
        assert_eq!(r.history("a.rs", &new, 3, 7), ["three", "one"]);
        assert_eq!(r.history("a.rs", &new, 1, 1), ["two", "one"]);
        // Lines above that are not committed move it, a change inside is one of it.
        assert_eq!(r.history("a.rs", &format!("// x\n// y\n{new}"), 5, 9), ["three", "one"]);
        assert_eq!(r.history("a.rs", &new.replace("add(sum)", "add(sum + 1)"), 3, 7), ["*", "three", "one"]);
        assert_eq!(r.history("a.rs", &format!("{new}fn z() {{}}\n"), 8, 8), ["*"]);
    }

    #[test]
    fn it_is_followed_into_other_files() {
        let r = Repository::new();
        r.commit("one", &[("a.rs", &format!("fn a() {{}}\n\n{TOTAL}\nfn b() {{}}\n"))]);
        r.commit("two", &[("a.rs", &format!("fn a() {{}}\n\n{}\nfn b() {{}}\n", TOTAL.replace("add(sum)", "add(&sum)")))]);
        let moved = format!("pub {}", TOTAL.replace("add(sum)", "add(&sum)"));
        r.commit("three", &[("a.rs", "fn a() {}\n\nfn b() {}\n"), ("x/c.rs", &format!("use y;\n\n{moved}"))]);
        r.commit("four", &[("x/c.rs", ""), ("x/d.rs", &format!("use y;\n\n{moved}"))]);
        assert_eq!(r.history("x/d.rs", &format!("use y;\n\n{moved}"), 3, 7), ["three < a.rs", "two", "one"]);
        // Down in the same file.
        r.commit("five", &[("x/d.rs", &format!("use y;\n\nfn q() {{\n    one();\n    two();\n    three();\n    four();\n    five();\n    six();\n    seven();\n}}\n\n{moved}"))]);
        let long = r.root().join("x/d.rs");
        let (q, t) = (session_text(&long), moved.clone());
        let swapped = q.replace("use y;\n\n", &format!("use y;\n\n{t}\n")).trim_end().strip_suffix(t.trim_end()).unwrap().to_owned();
        r.commit("six", &[("x/d.rs", &swapped)]);
        assert_eq!(r.history("x/d.rs", &swapped, 3, 7)[..].last().unwrap(), "one");
    }

    fn session_text(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }
}
