//! `run coverage`: which lines the project's PHPUnit or Pest never runs, counted by Xdebug or PCOV.

use crate::process::{Scratch, finish};
use serde_json::{Value, json};
use phpantom_lsp::Backend;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The core waits ten minutes.
const LIMIT: Duration = Duration::from_secs(580);
/// So many files are printed; the data has all.
const PRINTED: usize = 40;
const RANGES: usize = 30;

type Lines = BTreeMap<u32, u64>;

#[derive(Debug, Default, PartialEq)]
struct Asked {
    paths: Vec<PathBuf>,
    since: Option<String>,
    /// Run every test, also those that can't get to what is asked for.
    all: bool,
    /// For PHPUnit.
    rest: Vec<String>,
}

impl Asked {
    fn read(args: &[String], cwd: &Path) -> Result<Asked, String> {
        let mut asked = Asked::default();
        let mut all = args.iter().peekable();
        while let Some(a) = all.next_if(|a| ["--since", "--all"].contains(&a.as_str()) || !a.starts_with('-')) {
            if *a == "--all" {
                asked.all = true;
                continue;
            }
            if *a == "--since" {
                asked.since = Some(all.next().ok_or("`--since` needs a commit, such as HEAD")?.to_string());
                continue;
            }
            let p = cwd.join(a);
            asked.paths.push(crate::process::try_canonical(&p).map_err(|e| format!("{}: {e}; what is for PHPUnit goes after `--`", p.display()))?);
        }
        all.next_if(|a| *a == "--");
        asked.rest = all.cloned().collect();
        Ok(asked)
    }
}

/// Lines that a commit doesn't have, by file; none for a file that git doesn't know at all.
/// With `gaps`, also those around lines that are gone.
pub fn changed(root: &Path, since: &str, gaps: bool) -> Result<BTreeMap<PathBuf, Option<BTreeSet<u32>>>, String> {
    let git = |args: &[&str]| {
        let mut c = Command::new("git");
        c.arg("-C").arg(root).args(["-c", "core.quotePath=false"]).args(args);
        let said = finish(c, Instant::now() + Duration::from_secs(60))?;
        if said.ok { Ok(said.out) } else { Err(format!("git: {}", said.err.trim())) }
    };
    let mut all: BTreeMap<PathBuf, Option<BTreeSet<u32>>> = BTreeMap::new();
    let mut lines: Option<&mut BTreeSet<u32>> = None;
    let diff = git(&["diff", "--relative", "-U0", "--no-ext-diff", "--no-color", "--no-renames", "--dst-prefix=b/", since, "--", "*.php"])?;
    for l in diff.lines() {
        if let Some(f) = l.strip_prefix("+++ ") {
            lines = f.strip_prefix("b/").and_then(|f| all.entry(crate::process::canonical(&root.join(f))).or_insert_with(|| Some(BTreeSet::new())).as_mut());
        } else if let (Some(at), Some(lines)) = (l.strip_prefix("@@ -"), &mut lines) {
            // @@ -10,2 +10,3 @@
            let new = at.split(" +").nth(1).and_then(|r| r.split(' ').next()).unwrap_or("");
            let (from, n) = new.split_once(',').unwrap_or((new, "1"));
            let (from, n): (u32, u32) = (from.parse().unwrap_or(0), n.parse().unwrap_or(0));
            lines.extend(from..from + n);
            if gaps && n == 0 {
                lines.extend([from.max(1), from + 1]);
            }
        }
    }
    all.extend(git(&["ls-files", "--others", "--exclude-standard", "--", "*.php"])?.lines().map(|f| (crate::process::canonical(&root.join(f)), None)));
    Ok(all)
}

/// `3-5, 9` for the lines that never ran, joined over lines without code.
fn ranges(lines: &Lines) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    let mut open = false;
    for (&n, &times) in lines {
        match out.last_mut() {
            Some(r) if open && times == 0 => r.1 = n,
            _ if times == 0 => out.push((n, n)),
            _ => {}
        }
        open = times == 0;
    }
    out
}

/// The settings that make PHP count lines.
fn counting(root: &Path, end: Instant) -> Result<&'static str, String> {
    const ASK: &str = r#"echo "\n@", json_encode([PHP_VERSION, phpversion("xdebug"), phpversion("pcov"), ini_get("extension_dir"), PHP_BINARY]);"#;
    let mut c = Command::new("php");
    c.env("XDEBUG_MODE", "off").args(["-r", ASK]).current_dir(root);
    let said = finish(c, end)?;
    let v: Value = said.out.rsplit("\n@").next().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
    let word = |n: usize| v[n].as_str().unwrap_or("");
    if word(0).is_empty() {
        return Err(format!("php does not run: {}", said.err.lines().next().unwrap_or("")));
    }
    if !word(2).is_empty() {
        return Ok("pcov.enabled=1\n");
    }
    if !word(1).is_empty() {
        return Ok("");
    }
    if let Some(d) = crate::process::pcov_directive(word(3)) {
        return Ok(d);
    }
    if let Some(d) = crate::process::xdebug_directive(word(3)) {
        return Ok(d);
    }
    Err(format!(
        "coverage needs the PHP extension PCOV or Xdebug, and {} (PHP {}) has neither; `pecl install pcov` or the package php-xdebug adds one",
        word(4),
        word(0)
    ))
}

/// Whether the project's settings for PHPUnit say which files count.
fn says_what_counts(root: &Path, rest: &[String]) -> bool {
    let given = rest.iter().position(|a| a == "-c" || a == "--configuration").and_then(|i| rest.get(i + 1));
    let named = ["phpunit.xml", "phpunit.dist.xml", "phpunit.xml.dist"].map(String::from);
    let text = given.into_iter().chain(&named).find_map(|f| std::fs::read_to_string(root.join(f)).ok()).unwrap_or_default();
    let Ok(doc) = roxmltree::Document::parse(&text) else { return false };
    doc.descendants().any(|n| {
        let lists = |name: &str| n.children().any(|c| c.has_tag_name(name));
        n.has_tag_name("whitelist") || (n.has_tag_name("source") || n.has_tag_name("coverage")) && lists("include")
    })
}

/// The folders and files that `composer.json` loads the project's own code from.
pub fn own_code(root: &Path, key: &str) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(root.join("composer.json")).unwrap_or_default();
    let json: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    let mut found = BTreeSet::new();
    fn collect(v: &Value, root: &Path, found: &mut BTreeSet<PathBuf>) {
        match v {
            Value::String(s) => {
                found.insert(root.join(s.trim_end_matches('/')));
            }
            Value::Array(a) => a.iter().for_each(|v| collect(v, root, found)),
            Value::Object(o) => o.values().for_each(|v| collect(v, root, found)),
            _ => {}
        }
    }
    for part in ["psr-4", "psr-0", "classmap", "files"] {
        collect(&json[key][part], root, &mut found);
    }
    found.into_iter().filter(|p| p.exists()).collect()
}

/// The files that Composer loads for every program.
pub fn files_loaded_always(root: &Path) -> BTreeSet<PathBuf> {
    let text = std::fs::read_to_string(root.join("composer.json")).unwrap_or_default();
    let json: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    let listed = |key: &str| json[key]["files"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|f| root.join(f)).collect::<Vec<_>>();
    [listed("autoload"), listed("autoload-dev")].concat().into_iter().collect()
}

/// Lines with code, and how often each ran, by file.
fn counts(clover: &str) -> Result<BTreeMap<PathBuf, Lines>, String> {
    let doc = roxmltree::Document::parse(clover).map_err(|e| format!("the counts could not be read: {e}"))?;
    let mut files: BTreeMap<PathBuf, Lines> = BTreeMap::new();
    for file in doc.descendants().filter(|n| n.has_tag_name("file")) {
        let Some(name) = file.attribute("path").or(file.attribute("name")) else { continue };
        let path = Path::new(name);
        let key = if path.exists() { crate::process::canonical(path) } else { path.to_path_buf() };
        let lines = files.entry(key).or_default();
        for l in file.children().filter(|l| l.has_tag_name("line") && l.attribute("type") == Some("stmt")) {
            let number = |k: &str| l.attribute(k).and_then(|v| v.parse::<u64>().ok());
            if let (Some(n), Some(times)) = (number("num"), number("count")) {
                *lines.entry(n as u32).or_default() += times;
            }
        }
    }
    Ok(files)
}

pub async fn run(b: &Backend, args: Vec<String>, cwd: PathBuf) -> Result<Value, String> {
    let asked = Asked::read(&args, &cwd)?;
    let some = !asked.all && asked.rest.is_empty() && (asked.since.is_some() || !asked.paths.is_empty());
    if some && !b.project_ready().await {
        return Err("the engine is stopping".into());
    }
    tokio::task::block_in_place(|| {
        let near = asked.paths.first().map_or(cwd.as_path(), PathBuf::as_path);
        let tests = if some { crate::graph::tests_for(b, near, &asked.paths, asked.since.as_deref()).ok() } else { None };
        counted(&asked, near, tests)
    })
}

/// Counts with these tests, or with all.
fn counted(asked: &Asked, near: &Path, tests: Option<Vec<crate::testing::Test>>) -> Result<Value, String> {
    let end = Instant::now() + LIMIT;
    let (root, tool) = crate::testing::tool_near(near)?;
    // Without any, all lines are to be told as never run, which only a run of some test does.
    let chosen = tests.filter(|t| !t.is_empty()).map(|t| (t.len(), crate::testing::only(root, tool, &t)));
    let only = asked.since.as_deref().map(|s| changed(root, s, false)).transpose()?;

    let dir = Scratch::new()?;
    let settings = counting(root, end)?;
    let clover = dir.0.join("clover.xml");
    let ini = dir.0.join("ini");
    std::fs::create_dir(&ini).and_then(|()| std::fs::write(ini.join("semadex.ini"), settings)).map_err(|e| e.to_string())?;
    // An empty part stands for the folder PHP was built with.
    let before = std::env::var("PHP_INI_SCAN_DIR").unwrap_or_default();
    let count_with = |filter: &str| {
        let mut c = Command::new("php");
        c.current_dir(root).env("PHP_INI_SCAN_DIR", crate::process::ini_scan_dir(&before, &ini));
        c.env("XDEBUG_MODE", "coverage").env_remove("XDEBUG_CONFIG");
        c.args(["-d", "memory_limit=-1", tool, "--coverage-clover"]).arg(&clover);
        if !says_what_counts(root, &asked.rest) {
            for path in own_code(root, "autoload") {
                c.arg(filter).arg(path);
            }
        }
        c.args(chosen.iter().flat_map(|(_, args)| args)).args(&asked.rest);
        finish(c, end)
    };
    let mut said = count_with("--coverage-filter")?;
    if [&said.out, &said.err].iter().any(|s| s.contains("option --coverage-filter")) {
        // Its name before PHPUnit 9.3.
        said = count_with("--whitelist")?;
    }
    let said_all = format!("{}\n{}", said.out.trim(), said.err.trim());
    let text = std::fs::read_to_string(&clover).unwrap_or_default();
    if text.is_empty() {
        let last: Vec<&str> = said_all.lines().filter(|l| !l.trim().is_empty()).collect();
        return Err(format!("PHPUnit wrote no counts:\n{}", last[last.len().saturating_sub(20)..].join("\n")));
    }

    let mut files = counts(&text)?;
    files.retain(|f, lines| {
        let is_asked = asked.paths.is_empty() || asked.paths.iter().any(|p| f.starts_with(p));
        match only.as_ref().map(|o| o.get(f)) {
            Some(None) => return false,
            Some(Some(Some(new))) => lines.retain(|n, _| new.contains(n)),
            _ => {}
        }
        is_asked && !lines.is_empty()
    });
    let mut told = told(root, &files, asked, said.ok, &said_all);
    if let Some((n, _)) = chosen {
        let text = format!("{}\nran only the {n} tests that can get there; `--all` runs every test", told["text"].as_str().unwrap_or(""));
        told["text"] = text.into();
    }
    Ok(told)
}

fn percent(ran: usize, all: usize) -> String {
    (ran * 1000).checked_div(all).map_or("-".into(), |n| format!("{:.1}%", n as f64 / 10.0))
}

fn told(root: &Path, files: &BTreeMap<PathBuf, Lines>, asked: &Asked, passed: bool, out: &str) -> Value {
    let root = crate::process::canonical(root);
    let shown = |f: &Path| crate::process::slash(f.strip_prefix(&root).unwrap_or(f));
    let ran = |l: &Lines| l.values().filter(|n| **n > 0).count();
    let (all, good) = files.values().fold((0, 0), |(a, g), l| (a + l.len(), g + ran(l)));
    // Where most is missing comes first.
    let mut order: Vec<_> = files.iter().collect();
    order.sort_by_key(|(f, l)| (std::cmp::Reverse(l.len() - ran(l)), *f));
    let mut text = Vec::new();
    let missing: Vec<_> = order.iter().filter(|(_, l)| ran(l) < l.len()).collect();
    for (f, l) in missing.iter().take(PRINTED) {
        let never = ranges(l);
        let list: Vec<String> =
            never.iter().take(RANGES).map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect();
        let more = if never.len() > RANGES { format!(", and {} more places", never.len() - RANGES) } else { String::new() };
        let line = format!("{:>6}  {}  never ran: {}{more}", percent(ran(l), l.len()), shown(f), list.join(", "));
        text.push(line);
    }
    if missing.len() > PRINTED {
        text.push(format!("… and {} more files; name a file or folder, or take --json", missing.len() - PRINTED));
    }
    let what = if asked.since.is_some() { "changed lines with code" } else { "lines with code" };
    if all == 0 {
        text.push(format!("no {what} in what was asked about"));
    } else {
        text.push(format!("\n{good} of {all} {what} ran in tests, {}; all of them in {} files", percent(good, all), order.len() - missing.len()));
    }
    // `1) App\Tests\CartTest::testTotal`
    let is_failed = |l: &&str| l.split_once(") ").is_some_and(|(n, t)| n.parse::<u32>().is_ok() && t.contains("::"));
    let failed: Vec<&str> = out.lines().filter(is_failed).filter_map(|l| l.split_once(") ")).map(|(_, t)| t).collect();
    if !passed {
        let why = || out.lines().find(|l| l.contains("rror:") || l.contains("xception:")).map(|l| format!(": {}", l.trim()));
        let list = if failed.is_empty() { why().unwrap_or_default() } else { format!(":\n{}", failed.join("\n")) };
        text.push(format!("PHPUnit failed, so lines may be missing here{list}"));
    }
    let data: Vec<Value> =
        order.iter().map(|(f, l)| json!({"file": shown(f), "lines": l.len(), "ran": ran(l), "never_ran": ranges(l)})).collect();
    json!({"ok": passed, "text": text.join("\n"), "data": {"lines": all, "ran": good, "tests_passed": passed, "failed": failed, "files": data}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_come_from_clover() {
        let xml = r#"<coverage><project><package name="App"><file name="/p/A.php"><class name="A"/><line num="3" type="method" name="f" count="0"/>
            <line num="4" type="stmt" count="2"/><line num="6" type="stmt" count="0"/><line num="8" type="stmt" count="0"/><line num="9" type="stmt" count="1"/></file></package></project></coverage>"#;
        let files = counts(xml).unwrap();
        let lines = &files[Path::new("/p/A.php")];
        assert_eq!((lines.len(), ranges(lines)), (4, vec![(6, 8)]));
    }

    #[test]
    fn what_is_for_phpunit_comes_last() {
        let of = |a: &[&str]| -> Vec<String> { a.iter().map(|a| a.to_string()).collect() };
        let dir = std::env::temp_dir();
        let a = Asked::read(&of(&["--since", "HEAD", ".", "--", "--filter", "x"]), &dir).unwrap();
        assert_eq!((a.since.as_deref(), a.paths.len(), a.rest.len()), (Some("HEAD"), 1, 2));
        assert!(Asked::read(&of(&["no-such-file"]), &dir).is_err());
    }
}
