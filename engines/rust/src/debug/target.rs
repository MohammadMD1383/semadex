//! From `cargo test some_name` to the program that runs it. Under a debugger, `cargo` itself is of no use.

use crate::{away, cargo};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// What to start under the debugger.
#[derive(Debug, Default, PartialEq)]
pub struct Target {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    /// Something to know about the choice.
    pub note: Option<String>,
}

/// The program of a process.
pub fn running(pid: u64) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
        let pid = u32::try_from(pid).ok()?;
        // SAFETY: OpenProcess/QueryFullProcessImageNameW with a valid writable UTF-16 buffer.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = vec![0u16; 32768];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(h);
            if !ok || len == 0 {
                return None;
            }
            let raw = std::ffi::OsString::from_wide(&buf[..len as usize]);
            let p = PathBuf::from(raw);
            let p = p.to_str().and_then(|s| s.strip_prefix(r"\\?\")).map(PathBuf::from).unwrap_or(p);
            p.is_file().then_some(p)
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(p) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            // It was built again since. What runs is still there under this name.
            return Some(if p.is_file() { p } else { format!("/proc/{pid}/exe").into() });
        }
        let o = std::process::Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().ok()?;
        let p = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
        p.is_file().then_some(p)
    }
}

/// Options of cargo that are followed by a value.
const VALUED: [&str; 24] = [
    "-p",
    "--package",
    "--bin",
    "--example",
    "--test",
    "--bench",
    "-F",
    "--features",
    "--target",
    "--profile",
    "--target-dir",
    "--manifest-path",
    "-j",
    "--jobs",
    "--color",
    "--config",
    "-Z",
    "-C",
    "--message-format",
    "--exclude",
    "--lockfile-path",
    "--artifact-dir",
    "--exec",
    "--runner",
];

/// A command line of cargo in parts.
#[derive(Debug, PartialEq)]
struct Asked {
    /// `+nightly`, and options before the command.
    before: Vec<String>,
    command: String,
    options: Vec<String>,
    /// Words that are no options: names of tests, or arguments of the program.
    words: Vec<String>,
    /// What follows `--`.
    rest: Vec<String>,
}

fn parse(args: &[String]) -> Result<Asked, String> {
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let rest = args.get(split + 1..).unwrap_or_default().to_vec();
    let mut a = Asked { before: Vec::new(), command: String::new(), options: Vec::new(), words: Vec::new(), rest };
    let mut all = args[..split].iter().cloned().peekable();
    while let Some(w) = all.next() {
        let to = if a.command.is_empty() { &mut a.before } else { &mut a.options };
        if w.starts_with('-') {
            let valued = VALUED.contains(&w.as_str());
            to.push(w);
            if valued {
                to.extend(all.next());
            }
        } else if a.command.is_empty() {
            if w.starts_with('+') { a.before.push(w) } else { a.command = w }
        } else {
            a.words.push(w);
            // Everything after the first word belongs to the program.
            if matches!(a.command.as_str(), "run" | "r") {
                a.words.extend(all.by_ref());
            }
        }
    }
    a.command = match a.command.as_str() {
        "r" | "run" => "run",
        "t" | "test" => "test",
        "bench" => "bench",
        c => return Err(format!("`cargo {c}` starts no program that can be debugged; use cargo run, test or bench, or name the program")),
    }
    .into();
    if a.options.iter().any(|o| o == "--doc") {
        return Err("tests in documentation can't be debugged; copy the code into a test".into());
    }
    Ok(a)
}

/// Settings that make Cargo keep what a debugger needs. Many projects save time with `debug = "line-tables-only"`, and
/// then there are no variables. Where it is the default already, nothing is built again.
fn whole(asked: &Asked) -> Vec<(String, &'static str)> {
    let o = &asked.options;
    let named = o.iter().zip(o.iter().skip(1)).find_map(|(a, b)| (a == "--profile").then_some(b.as_str()));
    let named = named.or_else(|| o.iter().find_map(|a| a.strip_prefix("--profile=")));
    let profiles = match named {
        _ if o.iter().any(|a| a == "--release" || a == "-r") => vec!["RELEASE".to_owned()],
        None | Some("dev" | "test") if asked.command != "bench" => vec!["DEV".into(), "TEST".into()],
        None | Some("bench") => vec!["BENCH".into()],
        Some(p) => vec![p.to_uppercase().replace('-', "_")],
    };
    profiles.iter().flat_map(|p| [(format!("CARGO_PROFILE_{p}_DEBUG"), "2"), (format!("CARGO_PROFILE_{p}_STRIP"), "none")]).collect()
}

/// Finds the program of a command, and builds it first when cargo starts it. `say` gets cargo's progress.
pub fn find(command: &[String], cwd: &Path, env: &[(String, String)], mut say: impl FnMut(&str)) -> Result<Target, String> {
    let is_cargo = Path::new(&command[0]).file_stem().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("cargo"));
    if !is_cargo {
        let given = Path::new(&command[0]);
        let here = cwd.join(given);
        let program = if given.components().count() > 1 || here.is_file() { here } else { in_path(given, env).unwrap_or(here) };
        if !program.is_file() {
            return Err(format!("there is no program {}", program.display()));
        }
        return Ok(Target { program, args: command[1..].to_vec(), cwd: cwd.to_owned(), ..Default::default() });
    }
    let away = if command.iter().any(|a| a.starts_with("--manifest-path")) { None } else { away::to_debug(cwd, &command[1..])? };
    let (args, more) = away.unwrap_or_else(|| (command[1..].to_vec(), Vec::new()));
    let asked = parse(&args)?;
    let run = asked.command == "run";
    let mut c = cargo::command("cargo");
    c.current_dir(cwd).envs(env.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("RUSTUP_TOOLCHAIN") && !k.eq_ignore_ascii_case("CARGO")).map(|(k, v)| (k, v)));
    c.envs(more);
    for (k, v) in whole(&asked) {
        if std::env::var_os(&k).is_none() && !env.iter().any(|(given, _)| given.eq_ignore_ascii_case(&k)) {
            c.env(k, v);
        }
    }
    c.args(&asked.before).arg(if run { "build" } else { asked.command.as_str() });
    if !run {
        c.arg("--no-run");
    }
    let mut child = c
        .args(&asked.options)
        .arg("--message-format=json")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cargo: {e}"))?;
    let (stdout, stderr) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let messages = std::thread::spawn(move || {
        let lines = BufReader::new(stdout).lines().map_while(Result::ok);
        lines.filter_map(|l| serde_json::from_str::<Value>(&l).ok()).collect::<Vec<_>>()
    });
    let mut last = String::new();
    for l in BufReader::new(stderr).lines().map_while(Result::ok) {
        say(&l);
        if l.starts_with("error") || !last.is_empty() {
            last.push_str(&l);
            last.push('\n');
        }
    }
    let messages = messages.join().unwrap_or_default();
    if !child.wait().is_ok_and(|s| s.success()) {
        let errors = messages.iter().filter(|m| m["message"]["level"] == "error").filter_map(|m| m["message"]["rendered"].as_str());
        let errors: Vec<&str> = errors.take(5).collect();
        return Err(format!("it does not build\n{}", if errors.is_empty() { last } else { errors.concat() }).trim_end().to_owned());
    }
    let built = messages.iter().filter(|m| m["executable"].is_string());
    // `cargo test` also builds the plain programs of a package, for its integration tests to start.
    let built: Vec<&Value> = built.filter(|m| run || m["profile"]["test"] == true).collect();
    let (chosen, note) = if run { (one_to_run(&built, cwd)?, None) } else { one_to_test(&built, &asked, cwd)? };

    let mut t = Target { program: chosen["executable"].as_str().unwrap_or("").into(), cwd: cwd.to_owned(), note, ..Default::default() };
    let package = Path::new(chosen["manifest_path"].as_str().unwrap_or("")).parent().unwrap_or(cwd);
    t.env.push(("CARGO_MANIFEST_DIR".into(), package.display().to_string()));
    if let Some(dir) = t.program.parent() {
        // For crates that are built as dynamic libraries.
        let mut dirs: Vec<PathBuf> = vec![dir.to_owned(), dir.join("deps")];
        if let Some(s) = sysroot(cwd) {
            if cfg!(windows) {
                dirs.push(s.join("bin"));
            }
            dirs.push(s.join("lib"));
        }
        let name = if cfg!(windows) {
            "PATH"
        } else if cfg!(target_os = "macos") {
            "DYLD_FALLBACK_LIBRARY_PATH"
        } else {
            "LD_LIBRARY_PATH"
        };
        if let Some((_, existing)) = env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
            dirs.extend(std::env::split_paths(existing));
        } else if cfg!(windows)
            && let Some(existing) = std::env::var_os(name)
        {
            dirs.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(&dirs) {
            t.env.push((name.into(), joined.to_string_lossy().into_owned()));
        }
    }
    if run {
        t.args = asked.words.into_iter().chain(asked.rest).collect();
    } else {
        t.cwd = package.to_owned();
        t.args = asked.words.into_iter().chain(asked.rest).collect();
        if chosen["target"]["kind"][0] != "bench" && !t.args.iter().any(|a| a == "--nocapture" || a == "--no-capture") {
            t.args.push("--nocapture".into());
        }
    }
    Ok(t)
}

fn in_path(name: &Path, env: &[(String, String)]) -> Option<PathBuf> {
    let path = env.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")).map(|(_, v)| v.clone()).or_else(|| std::env::var("PATH").ok())?;
    for d in std::env::split_paths(&path) {
        let p = d.join(name);
        if p.is_file() {
            return Some(p);
        }
        #[cfg(windows)]
        if p.extension().is_none() {
            for ext in ["exe", "cmd", "bat", "com"] {
                let with = p.with_extension(ext);
                if with.is_file() {
                    return Some(with);
                }
            }
        }
    }
    None
}

fn title(m: &Value) -> String {
    format!("{} {}", m["target"]["kind"][0].as_str().unwrap_or(""), m["target"]["name"].as_str().unwrap_or(""))
}

fn one_to_run<'a>(built: &[&'a Value], cwd: &Path) -> Result<&'a Value, String> {
    match built {
        [] => return Err("nothing that can run was built; is there a binary?".into()),
        [one] => return Ok(one),
        _ => {}
    }
    // `default-run` of the package.
    let named = |m: &&&Value| {
        let text = std::fs::read_to_string(m["manifest_path"].as_str().unwrap_or("")).unwrap_or_default();
        let name = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("default-run")?.trim().strip_prefix('='))
            .map(|n| n.trim().trim_matches(['"', '\'']).to_owned());
        name.as_deref() == m["target"]["name"].as_str()
    };
    let here = built.iter().filter(|m| Path::new(m["manifest_path"].as_str().unwrap_or("")).parent().is_some_and(|p| cwd.starts_with(p)));
    let here: Vec<&&Value> = here.collect();
    if let Some(m) = built.iter().find(named) {
        return Ok(m);
    }
    match here[..] {
        [one] => Ok(one),
        _ => Err(format!(
            "there are several programs, so choose one with --bin: {}",
            built.iter().map(|m| m["target"]["name"].as_str().unwrap_or("")).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// The program with the tests asked for. A debugger can follow only one.
fn one_to_test<'a>(built: &[&'a Value], asked: &Asked, cwd: &Path) -> Result<(&'a Value, Option<String>), String> {
    let mut with: Vec<(&Value, usize)> = Vec::new();
    for m in built {
        let mut c = cargo::command(m["executable"].as_str().unwrap_or(""));
        c.args(&asked.words).args(&asked.rest).arg("--list").current_dir(cwd);
        if let Some(s) = sysroot(cwd) {
            if cfg!(windows) {
                let mut dirs = vec![s.join("bin"), s.join("lib")];
                if let Some(existing) = std::env::var_os("PATH") {
                    dirs.extend(std::env::split_paths(&existing));
                }
                if let Ok(joined) = std::env::join_paths(&dirs) {
                    c.env("PATH", joined);
                }
            } else {
                c.env("LD_LIBRARY_PATH", s.join("lib")).env("DYLD_FALLBACK_LIBRARY_PATH", s.join("lib"));
            }
        }
        let count = match c.stderr(Stdio::null()).output() {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| l.ends_with(": test") || l.ends_with(": benchmark") || l.ends_with(": bench"))
                .count(),
            _ => 0,
        };
        if count > 0 {
            with.push((m, count));
        }
    }
    // Cargo names them in the order in which they got ready.
    let place = |m: &Value| ["lib", "bin", "test"].iter().position(|k| m["target"]["kind"][0] == **k).unwrap_or(9);
    with.sort_by_key(|(m, _)| (place(m), title(m)));
    match (&with[..], built) {
        ([], [one]) => Ok((one, None)),
        ([], []) => Err("nothing to test was built".into()),
        ([], _) => Err(format!("no test is called like `{}`", asked.words.join(" "))),
        ([(one, 1)], _) => Ok((one, None)),
        ([(one, n)], _) => Ok((one, Some(format!("{n} tests run, on several threads; name one to follow only that")))),
        ([(one, _), rest @ ..], _) => {
            let others: Vec<String> = rest.iter().map(|(m, _)| title(m)).collect();
            Ok((one, Some(format!("only {} runs; more tests of this name are in {}", title(one), others.join(", ")))))
        }
    }
}

/// Where the toolchain of a project is.
pub fn sysroot(cwd: &Path) -> Option<PathBuf> {
    let o = cargo::command("rustc").args(["--print", "sysroot"]).current_dir(cwd).stderr(Stdio::null()).output().ok()?;
    let s = String::from_utf8(o.stdout).ok()?;
    (!s.trim().is_empty()).then(|| PathBuf::from(s.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(line: &str) -> Asked {
        parse(&line.split(' ').map(str::to_owned).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn options_and_words_are_told_apart() {
        let a = asked("+nightly t -p shop --release sums -F a,b -- --exact");
        assert_eq!(
            (a.before, a.command.as_str(), a.words, a.rest),
            (vec!["+nightly".into()], "test", vec!["sums".into()], vec!["--exact".into()])
        );
        assert_eq!(a.options, ["-p", "shop", "--release", "-F", "a,b"]);
        let a = asked("run --bin x file --release");
        assert_eq!((a.options, a.words), (vec!["--bin".into(), "x".into()], vec!["file".into(), "--release".into()]));
        let keys = |line| whole(&asked(line)).into_iter().map(|(k, _)| k).filter(|k| k.ends_with("DEBUG")).collect::<Vec<_>>();
        assert_eq!(keys("test sums"), ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"]);
        assert_eq!(keys("run --profile=quick-dev"), ["CARGO_PROFILE_QUICK_DEV_DEBUG"]);
        assert_eq!(keys("run -r"), ["CARGO_PROFILE_RELEASE_DEBUG"]);
        assert_eq!(keys("bench"), ["CARGO_PROFILE_BENCH_DEBUG"]);
        assert!(parse(&["build".into()]).is_err());
        assert!(parse(&["test".into(), "--doc".into()]).is_err());
    }
}
