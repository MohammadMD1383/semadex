//! `semadex run coverage`: lines that no test runs.

use crate::graph::shown;
use crate::imports::ProjectFiles;
use crate::run::{Project, scripts};
use crate::{git, graph, packages, text};
use ruff_db::system::{SystemPath, SystemPathBuf};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use ty_project::{Db, ProjectDatabase};

const PRINTED: usize = 40;

/// A folder for what the processes of one run write down.
pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new(name: &str) -> Result<Folder, String> {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let path = std::env::temp_dir().join(format!("semadex-{name}-{}-{since}", std::process::id()));
        std::fs::create_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Folder(path))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Makes every Python that the command starts load `sitecustomize.py`.
pub fn watch(c: &mut Command) -> Result<(), String> {
    let site = scripts()?.join("site");
    let now = c.get_envs().find(|(k, _)| *k == "PYTHONPATH").and_then(|(_, v)| v.map(|v| v.to_os_string())).unwrap_or_default();
    let all = std::iter::once(site).chain(std::env::split_paths(&now).filter(|p| !p.as_os_str().is_empty()));
    c.env("PYTHONPATH", std::env::join_paths(all).map_err(|e| e.to_string())?);
    Ok(())
}

/// Failed tests, as our own reporters print them.
pub fn failures(out: &str) -> Vec<String> {
    out.lines().filter_map(|l| l.strip_prefix('@')).filter(|l| l.contains(": error: ")).map(str::to_string).collect()
}

struct Asked<'a> {
    paths: Vec<SystemPathBuf>,
    since: Option<String>,
    rest: Vec<&'a str>,
}

fn asked<'a>(args: &[&'a str], cwd: &SystemPath) -> Result<Asked<'a>, String> {
    let mut out = Asked { paths: vec![], since: None, rest: vec![] };
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match *a {
            "--" => out.rest = args.by_ref().copied().collect(),
            "--since" => out.since = Some(args.next().ok_or("`--since` needs a commit")?.to_string()),
            f if f.starts_with('-') => return Err(format!("`{f}` is not known; what is for the tests goes behind `--`")),
            f => {
                let p = SystemPath::absolute(f, cwd);
                if !p.as_std_path().exists() {
                    return Err(format!("{f} doesn't exist"));
                }
                out.paths.push(p);
            }
        }
    }
    Ok(out)
}

pub fn run(db: &ProjectDatabase, args: &[&str], cwd: &SystemPathBuf) -> Result<(bool, String, Value), String> {
    let a = asked(args, cwd)?;
    let root = db.project().root(db).to_path_buf();
    let p = Project::at(root.as_std_path());
    let changed = a.since.as_ref().map(|s| git::changed(&root, s, false)).transpose()?;
    let omitted = p.coverage_list("omit");
    let omitted = globs(&root, &omitted);
    let files: Vec<SystemPathBuf> = db.project_files().filter_map(|f| {
        let path = text::disk_path(db, f).filter(|p| p.extension() == Some("py"))?;
        let is_wanted = a.paths.is_empty() || a.paths.iter().any(|p| path.starts_with(p));
        let is_changed = changed.as_ref().is_none_or(|c| c.lines.contains_key(path));
        let is_own = !graph::is_test_file(path, "") && !matches!(path.file_name(), Some("setup.py" | "conftest.py" | "noxfile.py" | "conf.py" | "manage.py"));
        let is_left_out = omitted.matched_path_or_any_parents(path.as_std_path(), false).is_ignore();
        (is_wanted && is_changed && is_own && !is_left_out).then(|| path.to_path_buf())
    }).collect();
    if files.is_empty() {
        return Err(if changed.is_some() { "no code changed that tests could run".to_string() } else { "no Python files there, apart from tests".to_string() });
    }

    // Only the tests that can get there, each with the settings and environment of its own project.
    let mut notes = Vec::new();
    let mut groups: BTreeMap<SystemPathBuf, Vec<String>> = BTreeMap::new();
    let is_part = changed.is_some() || !a.paths.is_empty();
    if a.rest.is_empty() {
        let mut all: BTreeMap<SystemPathBuf, usize> = BTreeMap::new();
        for f in db.project_files().filter(|f| text::disk_path(db, *f).is_some_and(|p| graph::is_test_file(p, ""))) {
            *all.entry(packages::home(db, f).to_path_buf()).or_default() += 1;
        }
        let is_one = all.keys().all(|home| *home == root);
        if is_part && (!is_one || p.uses_pytest()) {
            let lines = files.iter().map(|f| (f.clone(), changed.as_ref().and_then(|c| c.lines.get(f).cloned().flatten()))).collect();
            let found = graph::tests_for(db, &lines, &root);
            if found.names.is_empty() {
                return Ok((true, "No test gets there, as far as the code shows, so none was run.".into(), json!({"files": [], "tests": 0})));
            }
            if found.count < found.all {
                notes.push(format!("Ran only the {} of {} tests that can get there.", found.count, found.all));
            }
            for name in found.names {
                let path = root.join(name.split("::").next().unwrap_or(""));
                let home = all.keys().filter(|h| path.starts_with(h)).max_by_key(|h| h.as_str().len()).unwrap_or(&root);
                let own = root.join(&name).strip_prefix(home).map_or(name.clone(), |n| n.to_string());
                groups.entry(home.clone()).or_default().push(own);
            }
            if found.count == found.all && is_one {
                groups.clear();
            }
        } else if !is_one {
            groups.extend(all.into_keys().map(|home| (home, vec![])));
        }
    }
    if groups.is_empty() {
        groups.insert(root.clone(), a.rest.iter().map(|s| s.to_string()).collect());
    }
    let out = Folder::new("coverage")?;
    let (mut failed, mut is_well, mut silent, mut ended) = (Vec::new(), true, Vec::new(), String::new());
    for (home, args) in &groups {
        let project = Project::at(home.as_std_path());
        // Other runners name tests in their own ways.
        let args = if is_part && !project.uses_pytest() { &vec![] } else { args };
        let done = project.test_command(args).and_then(|mut c| {
            watch(&mut c)?;
            c.env("SEMADEX_COVERAGE", &out.0).env("SEMADEX_ROOT", root.as_std_path()).stdin(Stdio::null()).output().map_err(|e| format!("the tests can't be started: {e}"))
        });
        let done = match done {
            Ok(done) => done,
            Err(e) if groups.len() == 1 => return Err(e),
            Err(e) => {
                silent.push((home, e));
                continue;
            }
        };
        let printed = String::from_utf8_lossy(&done.stdout).into_owned() + &String::from_utf8_lossy(&done.stderr);
        let mut found = failures(&printed);
        if groups.len() > 1 {
            // No test ran, as when a project has no environment.
            if !found.is_empty() && found.iter().all(|f| f.contains(": error: collecting ")) {
                silent.push((home, found[0].rsplit(": ").take(2).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(": ")));
                continue;
            }
            let at = shown(home, cwd);
            found.iter_mut().filter(|_| at != ".").for_each(|f| *f = format!("{at}/{f}"));
        }
        // pytest ends with 1 when tests fail, and with more when it can't run them.
        if !done.status.success() && found.is_empty() {
            let is_told = |l: &&str| if groups.len() == 1 { !l.trim().is_empty() } else { l.to_lowercase().contains("error") };
            let last: Vec<&str> = printed.lines().rev().filter(is_told).take(if groups.len() == 1 { 12 } else { 1 }).map(|l| l.trim_start_matches("E  ").trim()).collect();
            let last = last.into_iter().rev().collect::<Vec<_>>().join("\n");
            if done.status.code() != Some(1) {
                silent.push((home, last));
                continue;
            }
            ended = last;
        }
        is_well &= done.status.success();
        failed.extend(found);
    }

    let mut c = p.python();
    c.arg("-S").arg(scripts()?.join("semadex_coverage.py")).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| format!("Python can't be started: {e}"))?;
    let mut skipped = vec!["#.*pragma: *no *cover".to_string()];
    skipped.extend(p.coverage_list("exclude_lines").into_iter().chain(p.coverage_list("exclude_also")));
    let ask = json!({"out": out.0, "files": files, "skipped": skipped});
    let _ = child.stdin.take().expect("it is piped").write_all(ask.to_string().as_bytes());
    let read = child.wait_with_output().map_err(|e| e.to_string())?;
    let report: Vec<Value> = serde_json::from_slice(&read.stdout).map_err(|_| format!("what ran can't be read: {}", String::from_utf8_lossy(&read.stderr).trim()))?;
    if let Some((_, why)) = silent.first().filter(|_| silent.len() == groups.len()) {
        return Err(format!("the tests didn't run:\n{why}"));
    }
    if !ended.is_empty() && failed.is_empty() && !report.iter().any(|f| f["loaded"] == true) {
        return Err(format!("the tests didn't run:\n{ended}"));
    }

    let (mut rows, mut data, mut unloaded, mut all, mut ran) = (Vec::new(), Vec::new(), Vec::new(), 0, 0);
    for f in &report {
        let path = SystemPath::new(f["file"].as_str().unwrap_or(""));
        let only = changed.as_ref().and_then(|c| c.lines.get(path)).and_then(Option::as_ref);
        let mut own: Vec<(u64, u64, bool)> = Vec::new();
        for s in f["statements"].as_array().into_iter().flatten() {
            let (from, to) = (s[0].as_u64().unwrap_or(0), s[1].as_u64().unwrap_or(0));
            if only.is_none_or(|o| o.range(from as usize..=to as usize).next().is_some()) {
                own.push((from, to, s[2] == true));
            }
        }
        own.sort_unstable();
        let hit = own.iter().filter(|(.., r)| *r).count();
        all += own.len();
        ran += hit;
        if own.is_empty() || hit == own.len() {
            continue;
        }
        let gaps = joined(&own);
        data.push(json!({"file": path.as_str(), "statements": own.len(), "run": hit, "missing": gaps, "loaded": f["loaded"]}));
        if f["loaded"] != true {
            unloaded.push(format!("  {} ({} statements)", shown(path, cwd), own.len()));
            continue;
        }
        let gaps: Vec<String> = gaps.iter().map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect();
        let more = gaps.len().saturating_sub(20);
        let shown_gaps = gaps[..gaps.len().min(20)].join(", ") + &if more > 0 { format!(" and {more} more") } else { String::new() };
        rows.push((own.len() - hit, format!("  {:>3}%  {}: {shown_gaps}", percent(hit, own.len()), shown(path, cwd))));
    }
    rows.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    let what = if changed.is_some() { "changed statements" } else { "statements" };
    let mut text = vec![format!("Tests run {ran} of {all} {what}, {}%.", percent(ran, all))];
    text.append(&mut notes);
    if !failed.is_empty() {
        text.push(format!("{} tests failed, so more might run:", failed.len()));
        text.extend(failed.iter().take(10).map(|f| format!("  {f}")));
    } else if !is_well {
        text.push("The tests ended with an error; `semadex run test` shows it.".into());
    }
    if !silent.is_empty() {
        text.push("Not counted, because the tests of these projects didn't run:".into());
        text.extend(silent.iter().take(10).map(|(home, why)| format!("  {}: {}", shown(home, cwd), why.chars().take(160).collect::<String>())));
        if silent.len() > 10 {
            text.push(format!("  and {} more", silent.len() - 10));
        }
    }
    if !rows.is_empty() {
        text.push("Lines that no test runs:".into());
        let more = rows.len().saturating_sub(PRINTED);
        text.extend(rows.into_iter().take(PRINTED).map(|(_, r)| r));
        if more > 0 {
            text.push(format!("  and {more} more files; name a file or folder, or take `--json`"));
        }
    }
    if !unloaded.is_empty() {
        let more = unloaded.len().saturating_sub(PRINTED);
        text.push("Files that no test loads:".into());
        text.extend(unloaded.into_iter().take(PRINTED));
        if more > 0 {
            text.push(format!("  and {more} more"));
        }
    }
    Ok((is_well && silent.is_empty(), text.join("\n"), json!({"statements": all, "run": ran, "files": data, "failed": failed})))
}

fn percent(part: usize, all: usize) -> usize {
    // 100 only when it is all of it.
    (part * 100).checked_div(all).unwrap_or(100)
}

/// Lines from the first to the last statement that didn't run, without one between them that did.
fn joined(all: &[(u64, u64, bool)]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut is_open = false;
    for (from, to, ran) in all {
        match out.last_mut() {
            Some(last) if is_open && !ran => last.1 = last.1.max(*to),
            _ if !ran => out.push((*from, *to)),
            _ => {}
        }
        is_open = !ran;
    }
    out
}

fn globs(root: &SystemPath, all: &[String]) -> ignore::gitignore::Gitignore {
    let mut b = ignore::gitignore::GitignoreBuilder::new(root.as_std_path());
    for g in all {
        let _ = b.add_line(None, g.strip_prefix("*/").map_or(g.as_str(), |g| g));
    }
    b.build().unwrap_or_else(|_| ignore::gitignore::Gitignore::empty())
}

/// By file, for `tests_for`.
pub type Lines = BTreeMap<SystemPathBuf, Option<std::collections::BTreeSet<usize>>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_what_no_test_runs() {
        assert_eq!(joined(&[(1, 1, true), (2, 4, false), (6, 6, false), (7, 7, true), (9, 9, false)]), [(2, 6), (9, 9)]);
        assert_eq!(percent(999, 1000), 99);
    }
}
