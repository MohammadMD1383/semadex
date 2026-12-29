//! Which lines the tests run. Only the project's own crates are built for it: cargo calls this
//! program in place of rustc for them, and it adds the flag that makes rustc count.

use crate::{Engine, cargo, child::Answer, failure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use syn::spanned::Spanned;

/// Set for the rustc calls that cargo makes through this program.
const WRAPPER: &str = "SEMADEX_COVERAGE";
/// The core waits ten minutes.
const LIMIT: Duration = Duration::from_secs(580);
/// So many files are printed; the data has all.
const PRINTED: usize = 40;
const RANGES: usize = 30;

/// Whether this process stands in for rustc; then it ends here.
pub fn stand_in() {
    if std::env::var_os(WRAPPER).is_none() {
        return;
    }
    let mut args = std::env::args_os().skip(1);
    // The tests get the setting too, and may start this program for something else.
    let Some(rustc) = args.next().filter(|p| Path::new(p).file_stem().is_some_and(|n| n.eq_ignore_ascii_case("rustc"))) else { return };
    let args: Vec<OsString> = args.collect();
    let mut c = Command::new(rustc);
    // Questions such as `rustc -vV` and build scripts stay as they are.
    let name = args.iter().position(|a| a == "--crate-name").and_then(|i| args.get(i + 1));
    let counts = name.is_some_and(|n| n != "___" && !n.to_string_lossy().starts_with("build_script_"));
    c.args(&args);
    if counts {
        c.args(["-C", "instrument-coverage"]);
    }
    let code = c.status().ok().and_then(|s| s.code()).unwrap_or(101);
    std::process::exit(code);
}

#[derive(Debug, Default, PartialEq)]
struct Asked {
    paths: Vec<PathBuf>,
    since: Option<String>,
    /// For `cargo test`, before and after its `--`.
    build: Vec<String>,
    tests: Vec<String>,
}

impl Asked {
    fn read(args: &[&str], cwd: &Path) -> Result<Asked, String> {
        let mut asked = Asked::default();
        let mut all = args.iter().peekable();
        while let Some(a) = all.next_if(|a| **a == "--since" || !a.starts_with('-')) {
            if *a == "--since" {
                asked.since = Some(all.next().ok_or("`--since` needs a commit, such as HEAD")?.to_string());
                continue;
            }
            let p = cwd.join(a);
            asked.paths.push(crate::text::canonical(&p).map_err(|e| format!("{}: {e}; what is for `cargo test` goes after `--`", p.display()))?);
        }
        all.next_if(|a| **a == "--");
        let rest: Vec<String> = all.map(|a| a.to_string()).collect();
        let cut = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
        asked.tests = rest[cut..].to_vec();
        asked.build = rest[..cut].to_vec();
        Ok(asked)
    }
}

/// Runs a program to its end, or until `end`, when it is stopped with all it started. Gives whether it succeeded,
/// its output and its errors.
pub fn finish(mut c: Command, end: Instant) -> Result<(bool, String, String), Value> {
    let name = Path::new(c.get_program()).file_name().unwrap_or_default().to_string_lossy().into_owned();
    // With what it starts it is one group, which can be stopped together.
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    c.process_group(0);
    let mut child = c.spawn().map_err(|e| failure(format!("could not run {name}: {e}")))?;
    fn read(mut from: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = from.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        })
    }
    let (out, err) = (read(child.stdout.take().expect("piped")), read(child.stderr.take().expect("piped")));
    let status = loop {
        if let Some(s) = child.try_wait().map_err(failure)? {
            break s;
        }
        if Instant::now() > end {
            #[cfg(unix)]
            let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())]).status();
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &child.id().to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = child.kill();
            }
            let _ = child.wait();
            return Err(failure(format!("{name} took too long; name fewer tests after `--`, such as `-p some-crate`")));
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    Ok((status.success(), out.join().unwrap_or_default(), err.join().unwrap_or_default()))
}

/// Lines that a commit doesn't have, by file; none for a file that git doesn't know at all. `gone` adds the lines
/// beside those that were taken out.
pub fn changed(root: &Path, since: &str, gone: bool) -> Result<BTreeMap<PathBuf, Option<BTreeSet<u32>>>, Value> {
    let git = |args: &[&str]| -> Result<String, Value> {
        let mut c = Command::new("git");
        c.arg("-C").arg(root).args(["-c", "core.quotePath=false"]).args(args);
        let (ok, out, err) = finish(c, Instant::now() + Duration::from_secs(60))?;
        if ok { Ok(out) } else { Err(failure(format!("git: {}", err.trim()))) }
    };
    let mut all: BTreeMap<PathBuf, Option<BTreeSet<u32>>> = BTreeMap::new();
    let mut lines: Option<&mut BTreeSet<u32>> = None;
    let diff = git(&["diff", "--relative", "-U0", "--no-ext-diff", "--no-color", "--no-renames", "--dst-prefix=b/", since, "--", "*.rs"])?;
    for l in diff.lines() {
        if let Some(f) = l.strip_prefix("+++ ") {
            lines = f.strip_prefix("b/").and_then(|f| all.entry(root.join(f)).or_insert_with(|| Some(BTreeSet::new())).as_mut());
        } else if let (Some(at), Some(lines)) = (l.strip_prefix("@@ -"), &mut lines) {
            // @@ -10,2 +10,3 @@
            let new = at.split(" +").nth(1).and_then(|r| r.split(' ').next()).unwrap_or("");
            let (from, n) = new.split_once(',').unwrap_or((new, "1"));
            let (from, n): (u32, u32) = (from.parse().unwrap_or(0), n.parse().unwrap_or(0));
            lines.extend(from..from + if n == 0 && gone { 2 } else { n });
        }
    }
    all.extend(git(&["ls-files", "--others", "--exclude-standard", "--", "*.rs"])?.lines().map(|f| (root.join(f), None)));
    Ok(all)
}

/// The lines of tests in a file: their own coverage says nothing.
fn lines_of_tests(text: &str) -> Vec<(u32, u32)> {
    fn walk(items: &[syn::Item], out: &mut Vec<(u32, u32)>) {
        for i in items {
            let (attrs, inside) = match i {
                syn::Item::Mod(m) => (&m.attrs, m.content.as_ref().map(|c| &c.1)),
                syn::Item::Fn(f) => (&f.attrs, None),
                syn::Item::Impl(x) => (&x.attrs, None),
                _ => continue,
            };
            let of_tests = |a: &syn::Attribute| {
                let text = quote::ToTokens::to_token_stream(a).to_string().replace(' ', "");
                text == "#[cfg(test)]" || a.path().segments.last().is_some_and(|s| s.ident == "test")
            };
            if attrs.iter().any(of_tests) {
                out.push((i.span().start().line as u32, i.span().end().line as u32));
            } else if let Some(items) = inside {
                walk(items, out);
            }
        }
    }
    let mut out = Vec::new();
    if let Ok(f) = syn::parse_file(text) {
        walk(&f.items, &mut out);
    }
    out
}

/// `3-5, 9` for the lines that never ran, joined over lines without code.
fn ranges(lines: &BTreeMap<u32, u64>) -> Vec<(u32, u32)> {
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

fn percent(ran: usize, all: usize) -> String {
    (ran * 1000).checked_div(all).map_or("-".into(), |n| format!("{:.1}%", n as f64 / 10.0))
}

pub fn run(e: &Engine, p: &Value) -> Answer {
    let args: Vec<&str> = p["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let cwd = Path::new(p["cwd"].as_str().unwrap_or("/"));
    let asked = Asked::read(&args, cwd).map_err(failure)?;
    let end = Instant::now() + LIMIT;
    let near = asked.paths.first().map_or(cwd, PathBuf::as_path);
    let near = if near.is_dir() { near.join("Cargo.toml") } else { near.to_owned() };
    let w = e
        .workspace(&near)
        .or_else(|| e.workspace(&e.root().join("Cargo.toml")))
        .ok_or_else(|| failure("there is no Cargo project here"))?;
    let root = &w.root;
    let only = asked.since.as_deref().map(|s| changed(root, s, false)).transpose()?;

    // The counts are read by the tools of the compiler that wrote them.
    let mut c = cargo::command("rustc");
    c.args(["--print", "target-libdir"]).current_dir(root);
    let (_, libs, _) = finish(c, end)?;
    let tools = Path::new(libs.trim()).with_file_name("bin");
    let exe = std::env::consts::EXE_SUFFIX;
    let (profdata, cov) = (tools.join(format!("llvm-profdata{exe}")), tools.join(format!("llvm-cov{exe}")));
    if !cov.is_file() {
        let of = "in the project's folder, which adds them to its toolchain";
        return Err(failure(format!("coverage needs the LLVM tools of the project's Rust: `rustup component add llvm-tools` {of}")));
    }
    let me = std::env::current_exe().map_err(failure)?;
    let counts = tempfile::tempdir().map_err(failure)?;
    let cargo_test = || {
        let mut c = cargo::command("cargo");
        c.arg("test").args(w.settings().flags()).args(&asked.build).current_dir(root);
        if !asked.build.iter().any(|a| a.starts_with("-p") || a.starts_with("--package") || a.starts_with("--manifest-path")) {
            c.arg("--workspace");
        }
        // Programs that the tests start add their counts to those of others by the same file.
        c.env("RUSTC_WORKSPACE_WRAPPER", &me).env(WRAPPER, "1").env("LLVM_PROFILE_FILE", counts.path().join("%p-%8m.profraw"));
        c
    };
    let mut c = cargo_test();
    c.args(["--no-run", "--message-format=json-render-diagnostics"]);
    let (built, messages, errors) = finish(c, end)?;
    if !built {
        return Err(failure(format!("the tests do not build:\n{}", errors.trim())));
    }
    let programs: BTreeSet<String> = messages
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|m| m["executable"].as_str().map(str::to_owned))
        .collect();
    let Some(first) = programs.first() else { return Err(failure("there are no tests to run")) };
    let mut c = cargo_test();
    c.arg("--no-fail-fast");
    // Of a change, the tests that can get there.
    match &asked.since {
        Some(since) if asked.build.is_empty() && asked.tests.is_empty() => {
            let names = crate::graph::tests_since(e, root, since).ok().flatten().unwrap_or_default();
            c.args(if names.is_empty() { None } else { Some("--") }).args(names);
        }
        _ => drop(c.args(&asked.tests)),
    }
    let (passed, out, errors) = finish(c, end)?;

    let raw: Vec<PathBuf> = std::fs::read_dir(counts.path())
        .map_err(failure)?
        .flatten()
        .map(|f| f.path())
        .filter(|f| f.extension().is_some_and(|e| e == "profraw") && f.metadata().is_ok_and(|m| m.len() > 0))
        .collect();
    if raw.is_empty() {
        return Err(failure(format!("no test ran to its end:\n{}\n{}", out.trim(), errors.trim())));
    }
    let (list, merged) = (counts.path().join("list"), counts.path().join("all.profdata"));
    std::fs::write(&list, raw.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join("\n")).map_err(failure)?;
    let mut c = Command::new(profdata);
    c.args(["merge", "-sparse", "--failure-mode=all", "-f"]).arg(&list).arg("-o").arg(&merged);
    let (ok, _, errors) = finish(c, end)?;
    if !ok {
        return Err(failure(format!("the counts could not be read: {}", errors.trim())));
    }
    let mut c = Command::new(cov);
    c.args(["export", "--format=lcov", "--instr-profile"]).arg(&merged).arg(first);
    for p in programs.iter().skip(1) {
        c.args(["--object", p]);
    }
    let (ok, lcov, errors) = finish(c, end)?;
    if !ok {
        return Err(failure(format!("the counts could not be read: {}", errors.trim())));
    }

    let mut files: BTreeMap<PathBuf, BTreeMap<u32, u64>> = BTreeMap::new();
    let mut current = None;
    for l in lcov.lines() {
        if let Some(f) = l.strip_prefix("SF:") {
            let f = root.join(f);
            let of_tests =
                |f: &Path| f.strip_prefix(root).is_ok_and(|f| f.iter().any(|d| d == "tests" || d == "benches" || d == "examples"));
            let is_asked = asked.paths.is_empty() || asked.paths.iter().any(|p| f.starts_with(p));
            let is_ours = is_asked && !of_tests(&f) && e.workspace(&f).is_some_and(|o| o.root == *root) && f.is_file();
            current = (is_ours && only.as_ref().is_none_or(|o| o.contains_key(&f))).then_some(f);
        } else if let (Some(d), Some(f)) = (l.strip_prefix("DA:"), &current)
            && let Some((n, times)) = d.split_once(',')
            && let (Ok(n), Ok(times)) = (n.parse(), times.split(',').next().unwrap_or("").parse::<u64>())
        {
            *files.entry(f.clone()).or_default().entry(n).or_default() += times;
        }
    }
    for (f, lines) in &mut files {
        let tests = lines_of_tests(&std::fs::read_to_string(f).unwrap_or_default());
        lines.retain(|n, _| !tests.iter().any(|(a, b)| a <= n && n <= b));
        if let Some(Some(Some(new))) = only.as_ref().map(|o| o.get(f)) {
            lines.retain(|n, _| new.contains(n));
        }
    }
    files.retain(|_, l| !l.is_empty());
    Ok(told(e, &files, &asked, passed, &out))
}

fn told(e: &Engine, files: &BTreeMap<PathBuf, BTreeMap<u32, u64>>, asked: &Asked, passed: bool, out: &str) -> Value {
    let shown = |f: &Path| f.strip_prefix(e.root()).unwrap_or(f).display().to_string();
    let ran = |l: &BTreeMap<u32, u64>| l.values().filter(|n| **n > 0).count();
    let (all, good) = files.values().fold((0, 0), |(a, g), l| (a + l.len(), g + ran(l)));
    // Where most is missing comes first.
    let mut order: Vec<_> = files.iter().collect();
    order.sort_by_key(|(f, l)| (std::cmp::Reverse(l.len() - ran(l)), *f));
    let mut text = Vec::new();
    for (f, l) in order.iter().take(PRINTED) {
        let missing = ranges(l);
        let mut line = format!("{:>6}  {}", percent(ran(l), l.len()), shown(f));
        if !missing.is_empty() {
            let all: Vec<String> =
                missing.iter().take(RANGES).map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect();
            let more = if missing.len() > RANGES { format!(", and {} more places", missing.len() - RANGES) } else { String::new() };
            line += &format!("  never ran: {}{more}", all.join(", "));
        }
        text.push(line);
    }
    if order.len() > PRINTED {
        text.push(format!("… and {} more files; name a file or folder, or take --json", order.len() - PRINTED));
    }
    let what = if asked.since.is_some() { "changed lines with code" } else { "lines with code" };
    if all == 0 {
        text.push(format!("no {what} in what was asked about"));
    } else {
        text.push(format!("\n{} of {all} {what} ran in tests, {}", good, percent(good, all)));
    }
    let failed: Vec<&str> = out.lines().filter(|l| l.starts_with("test ") && l.ends_with("FAILED")).collect();
    if !passed {
        let list = if failed.is_empty() { String::new() } else { format!(":\n{}", failed.join("\n")) };
        text.push(format!("tests failed, so lines may be missing here{list}"));
    }
    e.left_out("examples in documentation are not counted, nor are the tests themselves");
    let data: Vec<Value> =
        order.iter().map(|(f, l)| json!({"file": shown(f), "lines": l.len(), "ran": ran(l), "never_ran": ranges(l)})).collect();
    json!({"ok": passed, "text": text.join("\n"), "data": {"lines": all, "ran": good, "tests_passed": passed, "failed": failed, "files": data}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_without_code_do_not_split_a_range() {
        assert_eq!(ranges(&[(1, 2), (3, 0), (5, 0), (6, 1), (9, 0)].into()), [(3, 5), (9, 9)]);
    }

    #[test]
    fn tests_are_told_apart() {
        let text = "fn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn b() {}\n}\n#[tokio::test]\nasync fn c() {\n}\n";
        assert_eq!(lines_of_tests(text), [(3, 6), (7, 9)]);
    }

    #[test]
    fn what_is_for_cargo_comes_last() {
        let a = Asked::read(&["--since", "HEAD", "/", "-p", "x", "--", "some_test"], Path::new("/")).unwrap();
        assert_eq!(a.since.as_deref(), Some("HEAD"));
        assert_eq!((a.paths.len(), a.build.len(), a.tests.len()), (1, 2, 2));
    }
}
