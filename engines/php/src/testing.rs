//! `run tests`: runs some of the project's tests, or those that a change can break, and tells only
//! what failed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::process::{Scratch, finish};

/// The core waits ten minutes.
const LIMIT: Duration = Duration::from_secs(580);
/// So many failures are told in full; the data has all.
const PRINTED: usize = 20;
/// Longer patterns for `--filter` name classes only, and none at all beyond it.
const LONGEST: usize = 30_000;

pub const TOOLS: [&str; 3] = ["vendor/bin/pest", "vendor/bin/phpunit", "vendor/bin/simple-phpunit"];

/// One test, as the project declares it.
pub struct Test {
    pub file: PathBuf,
    /// None for a test of Pest, and where other classes inherit it.
    pub class: Option<String>,
    pub name: String,
    pub is_pest: bool,
}

/// The tool that is nearest, and the folder of its project.
pub fn tool_near(near: &Path) -> Result<(&Path, &'static str), String> {
    let found = near.ancestors().find_map(|d| TOOLS.iter().find(|t| d.join(t).is_file()).map(|t| (d, *t)));
    found.ok_or_else(|| "there is no PHPUnit or Pest in vendor/bin here; `composer install` puts it there".into())
}

/// What makes the tool run only these tests. It may run a few more, never fewer.
pub fn only(root: &Path, tool: &str, tests: &[Test]) -> Vec<String> {
    let mut files: Vec<String> = tests.iter().map(|t| crate::process::slash(t.file.strip_prefix(root).unwrap_or(&t.file))).collect();
    files.sort();
    files.dedup();
    let mut args = Vec::new();
    let is_pest = tool.ends_with("pest");
    // A test that others inherit runs under their files, and PHPUnit takes one path only.
    let everywhere = tests.iter().any(|t| t.class.is_none() && !t.is_pest);
    if !everywhere && (is_pest && files.len() < 200 || files.len() == 1) {
        args.append(&mut files);
    }
    if tests.iter().any(|t| t.is_pest) {
        // Pest makes names of its own from the descriptions.
        if let [t] = tests {
            args.extend(["--filter".into(), escaped(&t.name)]);
        }
        return args;
    }
    let mut classes: BTreeMap<Option<&str>, Vec<&str>> = BTreeMap::new();
    tests.iter().for_each(|t| classes.entry(t.class.as_deref()).or_default().push(&t.name));
    let of = |with_names: bool| {
        let each = classes.iter().map(|(class, names)| match class {
            Some(c) if !with_names => format!("{}::", escaped(c)),
            _ => {
                let names: Vec<String> = names.iter().map(|n| escaped(n)).collect();
                format!("{}::({})( with data set .*|[#@].*)?$", class.map(escaped).unwrap_or_default(), names.join("|"))
            }
        });
        format!("/(^|\\\\)({})/s", each.collect::<Vec<_>>().join("|"))
    };
    let fits = |p: &String| p.len() < LONGEST;
    if let Some(p) = Some(of(true)).filter(fits).or_else(|| Some(of(false)).filter(fits)) {
        args.extend(["--filter".into(), p.replace("(^|\\\\)(::", "(::")]);
    }
    args
}

fn escaped(s: &str) -> String {
    let special = |c: char| r"\.+*?[^]$(){}=!<>|:-#/&~ ".contains(c) && c != ' ' && c != ':';
    s.chars().flat_map(|c| special(c).then_some('\\').into_iter().chain([c])).collect()
}

struct Failure {
    name: String,
    place: String,
    message: String,
}

#[derive(Default)]
struct Outcome {
    ran: usize,
    skipped: usize,
    failures: Vec<Failure>,
}

/// Reads the report that PHPUnit writes for other programs.
fn read(xml: &str, root: &Path) -> Result<Outcome, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("the report of the tests could not be read: {e}"))?;
    let mut all = Outcome::default();
    for case in doc.descendants().filter(|n| n.has_tag_name("testcase")) {
        all.ran += 1;
        if case.children().any(|c| c.has_tag_name("skipped")) {
            all.skipped += 1;
        }
        for bad in case.children().filter(|c| c.has_tag_name("failure") || c.has_tag_name("error") || c.has_tag_name("warning")) {
            let word = |k: &str| case.attribute(k).unwrap_or("");
            let shown = |f: &str| Path::new(f).strip_prefix(root).map_or_else(|_| f.to_owned(), crate::process::slash);
            let text = bad.text().unwrap_or("").trim();
            // The calls that led there come last, one a line, the innermost first.
            let is_place = |l: &&str| l.rsplit_once(':').is_some_and(|(f, n)| (f.starts_with('/') || f.ends_with(".php")) && n.parse::<u32>().is_ok());
            let file = word("file");
            // Pest writes `at tests/CartTest.php:6`.
            let place_of = |l: &'_ str| -> String { l.trim().trim_start_matches("at ").to_owned() };
            let calls: Vec<String> = text.lines().map(place_of).filter(|l| is_place(&l.as_str())).collect();
            let own = calls.iter().find(|l| !file.is_empty() && l.starts_with(file));
            let place = own.or(calls.last()).map(|l| shown(l)).unwrap_or_else(|| format!("{}:{}", shown(file), word("line")));
            let thrown = calls.first().map(|l| shown(l)).filter(|l| *l != place && !l.starts_with("vendor/"));
            let name = format!("{}::{}", word("class"), word("name"));
            let mut message: Vec<&str> = text.lines().filter(|l| !is_place(&place_of(l).as_str())).collect();
            // It begins with the name of the test.
            if let Some(first) = message.first_mut().filter(|_| !word("name").is_empty())
                && let Some((_, rest)) = first.split_once(word("name"))
            {
                *first = rest;
            }
            let mut message = message.join("\n").trim().to_owned();
            if let Some(at) = thrown {
                message.push_str(&format!("\nat {at}"));
            }
            all.failures.push(Failure { name, place, message });
        }
    }
    Ok(all)
}

/// Runs the tests and tells what failed.
pub fn run(near: &Path, tests: &[Test], rest: &[String]) -> Result<Value, String> {
    if tests.is_empty() {
        return Ok(json!({"ok": true, "text": "no test uses what changed, so none ran", "data": {"ran": 0, "failed": []}}));
    }
    let (root, tool) = tool_near(near)?;
    let dir = Scratch::new()?;
    let report = dir.0.join("tests.xml");
    let mut c = Command::new("php");
    c.current_dir(root).env("XDEBUG_MODE", "off").args([tool, "--log-junit"]).arg(&report);
    c.args(only(root, tool, tests)).args(rest);
    let said = finish(c, Instant::now() + LIMIT)?;
    let said_all = format!("{}\n{}", said.out.trim(), said.err.trim());
    let last = || {
        let lines: Vec<&str> = said_all.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(20)..].join("\n")
    };
    let text = std::fs::read_to_string(&report).unwrap_or_default();
    if text.trim().is_empty() {
        return Err(format!("{tool} ended before it told what ran:\n{}", last()));
    }
    let all = read(&text, root)?;
    let mut lines = Vec::new();
    for f in all.failures.iter().take(PRINTED) {
        lines.push(format!("{}: {}\n  {}", f.place, f.name, f.message.replace('\n', "\n  ")));
    }
    if all.failures.len() > PRINTED {
        lines.push(format!("… and {} more; --json has all", all.failures.len() - PRINTED));
    }
    if all.ran == 0 {
        lines.push(format!("no test ran:\n{}", last()));
    } else {
        let skipped = if all.skipped > 0 { format!(", {} skipped", all.skipped) } else { String::new() };
        lines.push(format!("{} tests ran, {} failed{skipped}", all.ran, all.failures.len()));
        if !said.ok && all.failures.is_empty() {
            lines.push(format!("{tool} failed for another reason:\n{}", last()));
        }
    }
    let failed: Vec<Value> = all.failures.iter().map(|f| json!({"name": f.name, "at": f.place, "message": f.message})).collect();
    let ok = said.ok && all.ran > 0;
    Ok(json!({"ok": ok, "text": lines.join("\n"), "data": {"ran": all.ran, "skipped": all.skipped, "failed": failed}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test(class: Option<&str>, name: &str) -> Test {
        Test { file: "/p/tests/A.php".into(), class: class.map(str::to_owned), name: name.into(), is_pest: false }
    }

    #[test]
    fn a_pattern_for_the_tests() {
        let of = |t: &[Test]| only(Path::new("/p"), "vendor/bin/phpunit", t);
        assert_eq!(of(&[test(Some(r"A\BTest"), "testOne"), test(Some(r"A\BTest"), "two")]), ["tests/A.php", "--filter", r"/(^|\\)(A\\BTest::(testOne|two)( with data set .*|[#@].*)?$)/s"]);
        assert_eq!(of(&[test(None, "testOne")]), ["--filter", r"/(::(testOne)( with data set .*|[#@].*)?$)/s"]);
    }

    #[test]
    fn failures_are_read() {
        let xml = r#"<?xml version="1.0"?><testsuites><testsuite><testcase name="testA" class="T" file="/p/tests/T.php" line="7"/>
<testcase name="testB with data set #0" class="T" file="/p/tests/T.php" line="9"><failure type="E">T::testB with data set #0
Failed asserting that 2 matches expected 1.

/p/vendor/x.php:3
/p/src/C.php:4
/p/tests/T.php:11
</failure></testcase><testcase name="c" class="T"><skipped/></testcase></testsuite></testsuites>"#;
        let all = read(xml, Path::new("/p")).unwrap();
        assert_eq!((all.ran, all.skipped, all.failures.len()), (3, 1, 1));
        assert_eq!(all.failures[0].place, "tests/T.php:11");
        assert_eq!(all.failures[0].message, "Failed asserting that 2 matches expected 1.");
    }
}
