//! `Cargo.toml`: what Cargo says about it, put where it belongs, and what Cargo doesn't say.

use crate::cargo::{self, Fix, Problem};
use crate::text;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use toml_edit::{Document, Item, TableLike};

pub mod ask;

pub const NAME: &str = "Cargo.toml";

pub fn is_manifest(f: &Path) -> bool {
    f.file_name().is_some_and(|n| n == NAME)
}

/// A key, or an element of an array.
#[derive(Debug, Clone)]
pub struct Entry {
    /// Names of the tables it is in and its own. An element has those of its array.
    pub path: Vec<String>,
    /// The key, or the element.
    pub at: Range<usize>,
    /// The whole entry with its value. `None` for a table with a header of its own.
    pub whole: Option<Range<usize>>,
    /// The value if it is a string.
    pub text: Option<String>,
    /// Where that string is, with its quotes.
    pub text_at: Range<usize>,
    pub element: bool,
    pub empty_array: bool,
}

impl Entry {
    pub fn name(&self) -> &str {
        self.path.last().map_or("", String::as_str)
    }

    /// Whether the entry is the line, or the table, of a dependency.
    pub fn is_dependency(&self) -> bool {
        let n = self.path.len();
        !self.element && n >= 2 && self.path[n - 2].ends_with("dependencies") && self.path[0] != "package" && self.path[0] != "patch"
    }

    pub fn is_feature(&self) -> bool {
        !self.element && self.path.len() == 2 && self.path[0] == "features"
    }
}

/// All keys of a manifest in the order of the file. Empty if it is not valid TOML.
pub fn entries(toml: &str) -> Vec<Entry> {
    let Ok(doc) = Document::parse(toml) else { return Vec::new() };
    let mut out = Vec::new();
    table(doc.as_table(), &mut Vec::new(), &mut out);
    out.sort_by_key(|e| (e.at.start, e.path.len()));
    out
}

fn table(t: &dyn TableLike, path: &mut Vec<String>, out: &mut Vec<Entry>) {
    for (name, item) in t.iter() {
        let Some(at) = t.get_key_value(name).and_then(|(k, _)| k.span()) else { continue };
        path.push(name.to_owned());
        let value = item.as_value().and_then(|v| v.span());
        out.push(Entry {
            path: path.clone(),
            whole: value.as_ref().map(|v| at.start..v.end),
            text: item.as_str().map(str::to_owned),
            text_at: value.unwrap_or(at.clone()),
            at,
            element: false,
            empty_array: item.as_array().is_some_and(|a| a.is_empty()),
        });
        match item {
            Item::ArrayOfTables(all) => all.iter().for_each(|t| table(t, path, out)),
            i if i.is_array() => {
                for v in i.as_array().into_iter().flatten() {
                    let Some(at) = v.span() else { continue };
                    out.push(Entry {
                        path: path.clone(),
                        whole: Some(at.clone()),
                        text: v.as_str().map(str::to_owned),
                        text_at: at.clone(),
                        at,
                        element: true,
                        empty_array: false,
                    });
                    if let Some(t) = v.as_inline_table() {
                        table(t, path, out);
                    }
                }
            }
            i => {
                if let Some(t) = i.as_table_like() {
                    table(t, path, out);
                }
            }
        }
        path.pop();
    }
}

pub fn range(toml: &str, at: &Range<usize>) -> Value {
    json!({"start": text::position(toml, at.start), "end": text::position(toml, at.end)})
}

/// One message of Cargo's, with all lines that belong to it.
struct Said<'a> {
    error: bool,
    lines: Vec<&'a str>,
    /// Lines in front of it that belong to no message.
    before: Vec<&'a str>,
}

/// How many lines of a compiler's last words are shown.
const TOLD: usize = 12;

/// `   Compiling serde v1.0.0`: the first word ends in column 12.
fn is_progress(l: &str) -> bool {
    let verb = l.get(..12).map(str::trim_start).unwrap_or("");
    l.as_bytes().get(12) == Some(&b' ') && verb.starts_with(char::is_uppercase) && verb.chars().all(char::is_alphabetic)
}

fn messages(stderr: &str) -> Vec<Said<'_>> {
    let mut out: Vec<Said> = Vec::new();
    // Text of the compiler or a macro that is no message: what comes after an empty line.
    let mut loose: Vec<&str> = Vec::new();
    for l in stderr.lines().filter(|l| !is_progress(l)) {
        let (error, rest) = match (l.strip_prefix("error: "), l.strip_prefix("warning: ")) {
            (Some(rest), _) => (true, rest),
            (_, Some(rest)) => (false, rest),
            _ => {
                if !loose.is_empty() || l.trim().is_empty() || out.is_empty() {
                    loose.push(l);
                }
                if let Some(s) = out.last_mut() {
                    s.lines.push(l);
                }
                continue;
            }
        };
        out.push(Said { error, lines: vec![rest], before: std::mem::take(&mut loose) });
    }
    out
}

/// What stands between backticks.
fn quoted(t: &str) -> impl DoubleEndedIterator<Item = &str> {
    let parts: Vec<&str> = t.split('`').collect();
    parts.into_iter().skip(1).step_by(2)
}

/// The manifest that a text speaks of last.
fn named_manifest(t: &str) -> Option<PathBuf> {
    let paths = t.split(['`', '(', ')', ' ', '\n']).filter(|w| Path::new(w).is_absolute());
    let mut found = paths.filter_map(|w| {
        let p = Path::new(w.trim_end_matches([':', ',', '.']));
        let p = if is_manifest(p) { p.to_owned() } else { p.join(NAME) };
        p.is_file().then_some(p)
    });
    found.next_back()
}

/// The entry that words between backticks mean.
fn meant<'e>(all: &'e [Entry], words: &[&str]) -> Option<&'e Entry> {
    words.iter().find_map(|w| {
        // `itoa = "^99"`, `dependency.itoa`, `a/fast`
        let name = w.split(" = ").next().unwrap_or(w).split(' ').next().unwrap_or(w).trim();
        let last = name.rsplit(['.', ':']).next().unwrap_or(name);
        let dependency = |n: &str| all.iter().find(|e| e.is_dependency() && e.name() == n);
        all.iter()
            .find(|e| !e.element && e.path.len() > 1 && e.path.join(".") == name)
            .or_else(|| dependency(name))
            .or_else(|| all.iter().find(|e| !e.element && e.name() == name))
            .or_else(|| all.iter().find(|e| e.text.as_deref() == Some(name)))
            .or_else(|| dependency(last))
            .or_else(|| all.iter().find(|e| !e.element && last.len() > 1 && e.name() == last))
    })
}

pub fn problem(range: Value, error: bool, message: String, fixes: Vec<Fix>) -> Problem {
    let severity = if error { 1 } else { 2 };
    Problem::new(json!({"range": range, "severity": severity, "source": "cargo", "message": message}), message, fixes)
}

pub fn top() -> Value {
    json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}})
}

/// Problems that Cargo writes to its error output, by file. Compiler errors don't come that way.
pub fn said(stderr: &str, root: &Path, meta: &Value) -> BTreeMap<PathBuf, Vec<Problem>> {
    let mut out: BTreeMap<PathBuf, Vec<Problem>> = BTreeMap::new();
    let mut add = |f: PathBuf, p: Problem| {
        let of = out.entry(f).or_default();
        if !of.iter().any(|o| o.lsp == p.lsp) {
            of.push(p);
        }
    };
    let mut placed = false;
    for s in messages(stderr) {
        let head = s.lines[0];
        // `a` (manifest) generated 2 warnings
        let counts = head.contains(" generated ") && head.contains(" warning");
        if let Some((f, p)) = given_up(&s, meta) {
            placed = true;
            add(f, p);
            continue;
        }
        // The compiler has said why.
        if counts || head.starts_with("could not compile ") || head.starts_with("build failed, waiting") {
            continue;
        }
        let whole = s.lines.join("\n");
        if let Some((f, p)) = in_script(&s, &whole, meta) {
            placed |= s.error;
            add(f, p);
            continue;
        }
        if let Some((f, p)) = drawn(&s, root) {
            placed |= s.error;
            add(f, p);
            continue;
        }
        // `error: failed to load manifest for workspace member` after the error itself.
        if placed && s.error {
            continue;
        }
        if let Some((f, told)) = head.split_once("Cargo.toml: ").map(|(d, t)| (root.join(d).join(NAME), t)).filter(|(f, _)| f.is_file()) {
            add(f.clone(), about_key(&f, told, s.error));
            continue;
        }
        if let Some((f, p)) = about(&s, &whole, root) {
            placed |= s.error;
            add(f, p);
        }
    }
    out
}

/// The main files of targets whose compiler ended without an error message.
pub fn all_given_up(stderr: &str, meta: &Value) -> Vec<PathBuf> {
    messages(stderr).iter().filter_map(|s| Some(given_up(s, meta)?.0)).collect()
}

/// A target whose compiler ended without an error message: memory ran out, it broke down, or a macro ended it. Only then
/// Cargo tells how it was called.
fn given_up(s: &Said, meta: &Value) -> Option<(PathBuf, Problem)> {
    // could not compile `a` (test "b")
    let rest = s.lines[0].strip_prefix("could not compile `")?;
    let how = s.lines.iter().find(|l| l.contains("process didn't exit successfully"))?;
    let (name, target) = rest.split_once('`')?;
    let mut target = target.trim().trim_start_matches('(').split(')').next().unwrap_or("").split(['"', ' ']).filter(|w| !w.is_empty());
    let (kind, called) = (target.next().unwrap_or("lib"), target.next());
    let status = how.rsplit_once(" (").map_or("", |(_, st)| st.trim_end_matches(')'));
    let mut message = format!("the compiler ended without an error message ({status})");
    if status.contains("SIGKILL") {
        message.push_str(". Most likely memory ran out; `CARGO_BUILD_JOBS=1` needs less");
    }
    let told: Vec<&str> = s.before.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    for l in &told[told.len().saturating_sub(TOLD)..] {
        message.push_str(&format!("\n{l}"));
    }
    let ours = |p: &&Value| p["name"] == name && meta["workspace_members"].as_array().is_none_or(|m| m.contains(&p["id"]));
    let Some(package) = meta["packages"].as_array()?.iter().find(ours) else {
        let root = Path::new(meta["workspace_root"].as_str()?).join(NAME);
        return Some((root, problem(top(), true, format!("`{name}`: {message}"), Vec::new())));
    };
    let targets = package["targets"].as_array()?;
    let is = |t: &&Value| match kind {
        "lib" => !["bin", "test", "example", "bench", "custom-build"].iter().any(|k| t["kind"][0] == *k),
        k => t["kind"][0] == k && called.is_none_or(|n| t["name"] == n),
    };
    let src = targets.iter().find(is).or(targets.first())?["src_path"].as_str()?;
    Some((src.into(), problem(top(), true, message, Vec::new())))
}

/// What a build script of the workspace said or broke on.
fn in_script(s: &Said, whole: &str, meta: &Value) -> Option<(PathBuf, Problem)> {
    let head = s.lines[0];
    let failed = head.strip_prefix("failed to run custom build command for `");
    // `name@0.1.0: text` or `name v0.1.0 (/path)`
    let (name, told) = match failed {
        Some(of) => (of.split(' ').next()?, None),
        None => {
            let (id, told) = head.split_once(": ")?;
            let (name, version) = id.split_once('@')?;
            version.starts_with(|c: char| c.is_ascii_digit()).then_some((name, Some(told)))?
        }
    };
    if failed.is_some_and(|f| !f.contains(" (/")) {
        return None;
    }
    let package = meta["packages"].as_array()?.iter().find(|p| p["name"] == name)?;
    let script = package["targets"].as_array()?.iter().find(|t| t["kind"][0] == "custom-build")?["src_path"].as_str()?;
    if let Some(told) = told {
        return Some((script.into(), problem(top(), s.error, told.to_owned(), Vec::new())));
    }
    let mut at = top();
    let mut message = "the build script failed".to_owned();
    // thread 'main' (12) panicked at a/build.rs:3:5:
    if let Some((_, rest)) = whole.split_once(" panicked at ") {
        let mut lines = rest.lines();
        let mut place = lines.next().unwrap_or("").trim_end_matches(':').rsplitn(3, ':');
        let (col, line) = (place.next().and_then(|n| n.parse::<u64>().ok()), place.next().and_then(|n| n.parse::<u64>().ok()));
        let here = place.next().is_some_and(|f| Path::new(script).ends_with(f));
        if let (Some(c), Some(l), true) = (col, line, here) {
            let p = json!({"line": l.max(1) - 1, "character": c.max(1) - 1});
            at = json!({"start": p, "end": p});
        }
        let told: Vec<&str> = lines.map(str::trim).take_while(|l| !l.starts_with("note: ") && !l.is_empty()).collect();
        message.push_str(&format!(": {}", told.join("\n")));
    } else if let Some((_, err)) = whole.split_once("--- stderr") {
        let told: Vec<&str> = err.lines().map(str::trim).filter(|l| !l.is_empty()).take(8).collect();
        message.push_str(&format!(": {}", told.join("\n")));
    } else if let Some(status) = quoted(whole).last() {
        message.push_str(&format!(": {status}"));
    }
    Some((script.into(), problem(at, true, message, Vec::new())))
}

/// A message with a drawing: ` --> a/Cargo.toml:6:1`, or an older Cargo's `TOML parse error at line 6, column 1`.
fn drawn(s: &Said, root: &Path) -> Option<(PathBuf, Problem)> {
    let arrow = s.lines.iter().position(|l| l.trim_start().starts_with("--> "));
    let older = s.lines.iter().position(|l| l.trim_start().starts_with("TOML parse error at line "));
    let (file, line, col, from) = match (arrow, older) {
        (Some(i), _) => {
            let place = s.lines[i].trim_start().strip_prefix("--> ")?;
            let mut parts = place.rsplitn(3, ':');
            let mut number = || parts.next().and_then(|n| n.trim().parse::<usize>().ok());
            match (number(), number()) {
                (Some(col), Some(line)) => (root.join(parts.next()?), line, col, i),
                // Something is missing in the whole file.
                _ => (Some(root.join(place.trim())).filter(|f| f.is_file())?, 1, 1, i),
            }
        }
        (_, Some(i)) => {
            let mut numbers = s.lines[i].split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse::<usize>().ok());
            let line = numbers.next()?;
            (named_manifest(&s.lines[..i].join("\n"))?, line, numbers.next()?, i)
        }
        _ => return None,
    };
    let toml = std::fs::read_to_string(&file).ok()?;
    let start: usize = toml.split_inclusive('\n').take(line.max(1) - 1).map(str::len).sum();
    let at = toml.get(start..)?.char_indices().nth(col.max(1) - 1).map_or(toml.len(), |(i, _)| start + i);
    let is_drawing = |l: &str| {
        let l = l.trim_start();
        let code = l.trim_start_matches(|c: char| c.is_ascii_digit());
        l.starts_with(['|', '^', '-']) || code.len() < l.len() && code.trim_start().starts_with(['|', '~', '+', '-'])
    };
    let wide = s.lines[from..].iter().find_map(|l| l.contains('^').then(|| l.matches('^').count())).unwrap_or(0);
    let end = toml[at..].char_indices().nth(wide).map_or(toml.len(), |(i, _)| at + i);
    let mut code = None;
    let mut message = if arrow.is_some() { s.lines[0].to_owned() } else { String::new() };
    for l in &s.lines[from + 1..] {
        // `31 + [lints]`: a line to write.
        if let Some((n, new)) = l.trim_start().split_once(" + ")
            && n.parse::<usize>().is_ok()
        {
            message.push_str(&format!(" `{}`", new.trim()));
        }
        if is_drawing(l) {
            continue;
        }
        let l = l.trim().trim_start_matches("= ");
        if let Some(c) = quoted(l).next().filter(|c| c.starts_with("cargo::"))
            && l.ends_with("by default")
        {
            code = Some(c.to_owned());
        } else if !l.is_empty() {
            message.push_str(if message.is_empty() { "" } else { "\n" });
            message.push_str(l);
        }
    }
    let mut fixes = Vec::new();
    let all = entries(&toml);
    if s.lines.iter().any(|l| l.starts_with("help: consider removing"))
        && let Some(e) = all.iter().find(|e| e.at.start == at)
    {
        // Cargo doesn't count tests as use.
        fixes.extend(match s.lines.iter().any(|l| l.contains("move to `dev-dependencies`")) {
            true => to_tests(&file, &toml, &all, e),
            false => removal(&file, &toml, e),
        });
    }
    let mut p = problem(range(&toml, &(at..end)), s.error, message, fixes);
    if let Some(c) = code {
        p.lsp["code"] = json!(c);
    }
    Some((file, p))
}

/// `unused manifest key: package.licence`
fn about_key(file: &Path, told: &str, error: bool) -> Problem {
    let toml = std::fs::read_to_string(file).unwrap_or_default();
    let all = entries(&toml);
    let Some(key) = told.strip_prefix("unused manifest key: ") else {
        let words: Vec<&str> = quoted(told).collect();
        let at = meant(&all, &words).map_or_else(top, |e| range(&toml, &e.at));
        return problem(at, error, told.to_owned(), Vec::new());
    };
    // Cargo writes `a.0.b` for tables in a list.
    let bare =
        |p: &str| p.split('.').filter(|p| p.parse::<usize>().is_err()).map(|p| p.trim_matches(['"', '\''])).collect::<Vec<_>>().join(".");
    let e = all.iter().find(|e| !e.element && (e.path.join(".") == key || bare(&e.path.join(".")) == bare(key)));
    let mut message = format!("Cargo doesn't know the key `{key}`, so it does nothing");
    let mut fixes = Vec::new();
    if let Some(e) = e
        && let Some(right) = likely_key(&e.path)
    {
        message.push_str(&format!("\nhelp: did you mean `{right}`?"));
        fixes.push(Fix {
            title: format!("Rename the key to `{right}`"),
            sure: false,
            edits: vec![(file.to_owned(), range(&toml, &e.at), right.to_owned())],
        });
    }
    problem(e.map_or_else(top, |e| range(&toml, &e.at)), error, message, fixes)
}

const PACKAGE: &[&str] = &[
    "name",
    "version",
    "authors",
    "edition",
    "rust-version",
    "description",
    "documentation",
    "readme",
    "homepage",
    "repository",
    "license",
    "license-file",
    "keywords",
    "categories",
    "workspace",
    "build",
    "links",
    "exclude",
    "include",
    "publish",
    "metadata",
    "default-run",
    "autolib",
    "autobins",
    "autoexamples",
    "autotests",
    "autobenches",
    "resolver",
];
const TARGET: &[&str] = &[
    "name",
    "path",
    "test",
    "doctest",
    "bench",
    "doc",
    "plugin",
    "proc-macro",
    "harness",
    "edition",
    "crate-type",
    "required-features",
    "doc-scrape-examples",
];
const DEPENDENCY: &[&str] = &[
    "version",
    "path",
    "git",
    "branch",
    "tag",
    "rev",
    "registry",
    "features",
    "optional",
    "default-features",
    "package",
    "workspace",
    "artifact",
    "public",
];
const PROFILE: &[&str] = &[
    "opt-level",
    "debug",
    "split-debuginfo",
    "strip",
    "debug-assertions",
    "overflow-checks",
    "lto",
    "panic",
    "incremental",
    "codegen-units",
    "rpath",
    "inherits",
    "build-override",
    "package",
];
const WORKSPACE: &[&str] = &["resolver", "members", "exclude", "default-members", "package", "dependencies", "lints", "metadata"];
const TOP: &[&str] = &[
    "package",
    "lib",
    "bin",
    "example",
    "test",
    "bench",
    "dependencies",
    "dev-dependencies",
    "build-dependencies",
    "target",
    "badges",
    "features",
    "lints",
    "patch",
    "replace",
    "profile",
    "workspace",
];

/// The key that was meant by one Cargo doesn't know.
fn likely_key(path: &[String]) -> Option<&'static str> {
    let (last, above) = path.split_last()?;
    let above: Vec<&str> = above.iter().map(String::as_str).collect();
    let known = match above.as_slice() {
        [] => TOP,
        ["package"] | ["workspace", "package"] => PACKAGE,
        ["workspace"] => WORKSPACE,
        ["lib" | "bin" | "example" | "test" | "bench"] => TARGET,
        ["profile", ..] => PROFILE,
        [.., d, _] if d.ends_with("dependencies") => DEPENDENCY,
        ["target", _] => &TOP[5..8],
        _ => return None,
    };
    let dashed = last.replace('_', "-");
    let near = known.iter().map(|k| (distance(&dashed, k), *k)).min()?;
    (near.0 <= if near.1.len() > 11 { 3 } else { 2 } && near.0 < near.1.len().div_ceil(2)).then_some(near.1)
}

/// How many letters have to change; two that swapped places count as one.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut d = vec![vec![0; b.len() + 1]; a.len() + 1];
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            d[i][j] = if i == 0 || j == 0 {
                i + j
            } else {
                let swapped = i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1];
                let one = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]));
                if swapped { one.min(d[i - 2][j - 2] + 1) } else { one }
            };
        }
    }
    d[a.len()][b.len()]
}

/// Any other message, if it speaks of a manifest or of something in the main one.
fn about(s: &Said, whole: &str, root: &Path) -> Option<(PathBuf, Problem)> {
    // From the outermost cause to the innermost.
    let mut causes: Vec<String> = vec![String::new()];
    for l in &s.lines {
        if l.trim() == "Caused by:" {
            causes.push(String::new());
        } else if !l.starts_with("referenced by workspace at ") && !l.starts_with("workspace: ") {
            let c = causes.last_mut()?;
            c.push_str(if c.is_empty() { "" } else { "\n" });
            c.push_str(if causes_indent(l) { &l[2..] } else { l });
        }
    }
    let named = named_manifest(&causes.join("\n"));
    let file = named.clone().unwrap_or_else(|| root.join(NAME));
    let toml = std::fs::read_to_string(&file).ok()?;
    let all = entries(&toml);
    let words: Vec<&str> = causes
        .iter()
        .rev()
        .flat_map(|c| quoted(c))
        .filter_map(|w| match Path::new(w).strip_prefix(root) {
            // `members = ["a"]`
            Ok(below) => below.to_str(),
            Err(_) => Some(w).filter(|w| !Path::new(w).is_absolute()),
        })
        .filter(|w| !w.is_empty())
        .collect();
    let mut e = meant(&all, &words);
    if whole.starts_with("profiles for the non root package will be ignored") {
        e = all.iter().find(|e| e.path[0] == "profile");
    }
    if e.is_none() && named.is_none() {
        return None;
    }
    let is_frame =
        |c: &String| c.starts_with("failed to load manifest for workspace member") || c.starts_with("failed to parse manifest at");
    let told: Vec<&str> = causes.iter().filter(|c| causes.len() == 1 || !is_frame(c)).map(|c| c.trim_end()).collect();
    let mut message = told.join(": ").replace("\n\n\n", "\n\n");
    if message.len() > 1500 {
        let cut = (0..=1500).rev().find(|i| message.is_char_boundary(*i)).unwrap_or(0);
        message.truncate(cut);
        message.push('…');
    }
    if let Some((first, _)) = message.split_once("\npackage: ") {
        message = first.trim_end_matches(':').to_owned();
    }
    let at = e.map_or_else(top, |e| range(&toml, &e.at));
    Some((file, problem(at, s.error, message, Vec::new())))
}

fn causes_indent(l: &str) -> bool {
    l.starts_with("  ") && !l.starts_with("   ")
}

/// Whole lines of an entry with what follows it on the line.
fn lines_of(toml: &str, e: &Entry) -> Option<Range<usize>> {
    let whole = e.whole.as_ref()?;
    let start = toml[..whole.start].rfind('\n').map_or(0, |i| i + 1);
    let end = toml[whole.end..].find('\n').map_or(toml.len(), |i| whole.end + i + 1);
    let alone =
        toml[start..whole.start].trim().is_empty() && toml[whole.end..end].trim_start().trim_end().chars().next().is_none_or(|c| c == '#');
    alone.then_some(start..end)
}

fn removal(file: &Path, toml: &str, e: &Entry) -> Option<Fix> {
    let lines = lines_of(toml, e)?;
    Some(Fix { title: format!("Remove `{}`", e.name()), sure: true, edits: vec![(file.to_owned(), range(toml, &lines), String::new())] })
}

/// Moves a dependency to those of the tests.
fn to_tests(file: &Path, toml: &str, all: &[Entry], e: &Entry) -> Option<Fix> {
    let lines = lines_of(toml, e)?;
    let mut line = toml[lines.clone()].to_owned();
    if !line.ends_with('\n') {
        line.push('\n');
    }
    let header = all.iter().find(|e| e.path == ["dev-dependencies"] && e.whole.is_none());
    let (at, new) = match header {
        Some(h) => (toml[h.at.end..].find('\n').map_or(toml.len(), |i| h.at.end + i + 1), line),
        None => (toml.len(), format!("{}\n[dev-dependencies]\n{line}", if toml.ends_with('\n') { "" } else { "\n" })),
    };
    let edits = vec![(file.to_owned(), range(toml, &lines), String::new()), (file.to_owned(), range(toml, &(at..at)), new)];
    Some(Fix { title: format!("Move `{}` to `[dev-dependencies]`", e.name()), sure: true, edits })
}

/// Mistakes that Cargo accepts, in all manifests of a workspace.
pub fn own(root: &Path) -> BTreeMap<PathBuf, Vec<Problem>> {
    let mut out: BTreeMap<PathBuf, Vec<Problem>> = BTreeMap::new();
    let packages = cargo::packages(root);
    let paths = packages.iter().filter_map(|p| Some((PathBuf::from(p["manifest_path"].as_str()?), Some(p))));
    let mut manifests: BTreeMap<PathBuf, Option<&Value>> = paths.collect();
    manifests.entry(root.join(NAME)).or_insert(None);
    let read: BTreeMap<&PathBuf, (String, Vec<Entry>)> = manifests
        .keys()
        .filter_map(|m| {
            let t = std::fs::read_to_string(m).ok()?;
            let all = entries(&t);
            Some((m, (t, all)))
        })
        .collect();
    let mut say = |f: &Path, toml: &str, at: &Range<usize>, severity: u8, code: &str, message: String, fixes: Vec<Fix>| {
        let lsp = json!({"range": range(toml, at), "severity": severity, "source": "semadex", "code": code, "message": message});
        out.entry(f.to_owned()).or_default().push(Problem::new(lsp, message, fixes));
    };
    for (file, (toml, all)) in &read {
        let folder = file.parent().unwrap_or(root);
        for e in all.iter().filter(|e| !e.element && ["readme", "license-file"].contains(&e.name())) {
            let of_package = matches!(
                e.path[..e.path.len() - 1].iter().map(String::as_str).collect::<Vec<_>>()[..],
                ["package"] | ["workspace", "package"]
            );
            if let Some(f) = e.text.as_deref().filter(|f| of_package && !folder.join(f).is_file()) {
                say(
                    file,
                    toml,
                    &e.text_at,
                    2,
                    "missing-file",
                    format!("there is no file `{f}`; `cargo publish` fails on this"),
                    Vec::new(),
                );
            }
        }
        if let Some(p) = manifests[*file] {
            unpublishable(p, all, &mut |at, m| say(file, toml, at, 3, "publish", m, Vec::new()));
        }
        for e in all.iter().filter(|e| e.is_feature() && e.empty_array && e.name() != "default") {
            if !feature_is_used(folder, e.name(), manifests[*file].and_then(|p| p["name"].as_str()).unwrap_or(""), &read) {
                let m = format!(
                    "the feature `{}` turns nothing on: no code of the package asks for it, and no other feature or package",
                    e.name()
                );
                say(file, toml, &e.at, 3, "unused-feature", m, Vec::new());
            }
        }
    }
    for d in cargo::unnamed_dependencies(root) {
        let Some((toml, all)) = read.get(&d.manifest) else { continue };
        let Some(e) =
            all.iter().find(|e| e.is_dependency() && e.name() == d.name && toml[..e.at.start].matches('\n').count() + 1 == d.line)
        else {
            continue;
        };
        if d.only_tests {
            let m = format!(
                "only tests, benchmarks or examples name `{}`, so it belongs in `[dev-dependencies]`: programs that use this package compile it for nothing",
                d.name
            );
            say(&d.manifest, toml, &e.at, 2, "test-dependency", m, to_tests(&d.manifest, toml, all, e).into_iter().collect());
        } else if d.features {
            let m = format!("no code of the package names `{}`; it may be there for the features it turns on", d.name);
            say(&d.manifest, toml, &e.at, 3, "unused-dependency", m, Vec::new());
        } else {
            let m = format!("no code of the package names `{}`", d.name);
            say(&d.manifest, toml, &e.at, 2, "unused-dependency", m, removal(&d.manifest, toml, e).into_iter().collect());
        }
    }
    out
}

/// What crates.io refuses, for a package that is meant for it: it has a description.
fn unpublishable(p: &Value, all: &[Entry], say: &mut dyn FnMut(&Range<usize>, String)) {
    let meant_for_others = p["description"].is_string() && p["publish"].as_array().is_none_or(|l| !l.is_empty());
    let Some(package) = all.iter().find(|e| e.path == ["package"]).filter(|_| meant_for_others) else { return };
    if p["license"].is_null() && p["license_file"].is_null() {
        say(&package.at, "crates.io refuses a package without `license` or `license-file`".into());
    }
    for d in p["dependencies"].as_array().into_iter().flatten().filter(|d| d["kind"] != "dev") {
        let name = d["rename"].as_str().or(d["name"].as_str()).unwrap_or("");
        let Some(e) = all.iter().find(|e| e.is_dependency() && e.name() == name) else { continue };
        // Cargo gives one without a version as `*` too.
        if d["req"] == "*" {
            let m = match d["path"].is_string() || d["source"].as_str().is_some_and(|s| s.starts_with("git+")) {
                true => format!("crates.io refuses a package whose dependency `{name}` has no `version`"),
                false => format!("crates.io refuses a package with a dependency on any version (`{name} = \"*\"`)"),
            };
            say(&e.at, m);
        }
    }
}

type Manifests<'a> = BTreeMap<&'a PathBuf, (String, Vec<Entry>)>;

fn feature_is_used(folder: &Path, name: &str, package: &str, all: &Manifests) -> bool {
    let own = folder.join(NAME);
    let by_manifest = all.iter().any(|(f, (_, entries))| {
        entries.iter().filter(|e| e.element || e.name() == "required-features").any(|e| {
            let Some(t) = e.text.as_deref() else { return false };
            // In its own features, or in what others ask of it.
            t == name && (**f == own || e.name() == "features")
                || t.rsplit_once('/').is_some_and(|(p, n)| n == name && p.trim_end_matches('?') == package)
        })
    });
    by_manifest || !feature_places(folder, name).is_empty()
}

/// Where the Rust code of a package writes `feature = "name"`: file and the place of the name.
pub fn feature_places(folder: &Path, name: &str) -> Vec<(PathBuf, String, Range<usize>)> {
    let mut out = Vec::new();
    let quoted = format!("\"{name}\"");
    for f in text::files_below(folder).filter(|f| f.extension().is_some_and(|e| e == "rs")) {
        if f.ancestors().skip(1).find(|d| d.join(NAME).is_file()) != Some(folder) {
            continue;
        }
        let Ok(t) = std::fs::read_to_string(&f) else { continue };
        let places: Vec<usize> = t.match_indices(&quoted).map(|(i, _)| i).filter(|i| asks_feature(&t[..*i])).collect();
        out.extend(places.into_iter().map(|i| (f.clone(), t.clone(), i + 1..i + 1 + name.len())));
    }
    out
}

/// Whether a string that follows is the name of a feature.
fn asks_feature(before: &str) -> bool {
    let eq = before.trim_end().strip_suffix('=').map(str::trim_end);
    let word = |t: &str| t.strip_suffix("feature").is_some_and(|t| !t.ends_with(text::is_name_char));
    // `cfg(feature = "x")`, `cfg!(feature = "x")`, `CARGO_FEATURE_X` is written otherwise.
    eq.is_some_and(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOML: &str = r#"[package]
name = "a"
licence = "MIT"

[dependencies]
itoa = "1" # numbers
serde = { version = "1", features = ["derive"] }

[dependencies.big]
version = "2"

[target.'cfg(unix)'.dependencies]
libc = "0.2"

[[bin]]
name = "q"

[features]
fast = []
all = ["fast", "dep:itoa"]
"#;

    #[test]
    fn a_compiler_that_gives_up_is_an_error_of_its_target() {
        let meta = json!({"workspace_root": "/w", "packages": [{"name": "a", "id": "a", "targets": [
            {"name": "a", "kind": ["lib"], "src_path": "/w/src/lib.rs"},
            {"name": "b", "kind": ["test"], "src_path": "/w/tests/b.rs"}
        ]}]});
        let killed = "    Checking a v0.1.0 (/w)\nwarning: unused manifest key: x\n\nLast words\n  of it\n\n\
            error: could not compile `a` (test \"b\")\n\nCaused by:\n  process didn't exit successfully: `rustc --x (y)` (signal: 9, SIGKILL: kill)\n";
        let (f, l) = said(killed, Path::new("/w"), &meta).pop_last().unwrap();
        assert_eq!(f, Path::new("/w/tests/b.rs"));
        let m = l[0].lsp["message"].as_str().unwrap();
        assert!(m.starts_with("the compiler ended without an error message (signal: 9, SIGKILL: kill)"), "{m}");
        assert!(m.contains("memory") && m.ends_with("\nLast words\nof it"), "{m}");
        let plain = "error: could not compile `a` (lib) due to 1 previous error\n";
        assert!(said(plain, Path::new("/w"), &meta).is_empty());
    }

    #[test]
    fn entries_know_their_place() {
        let all = entries(TOML);
        let names: Vec<&str> = all.iter().filter(|e| e.is_dependency()).map(Entry::name).collect();
        assert_eq!(names, ["itoa", "serde", "big", "libc"]);
        assert!(all.iter().filter(|e| !e.element).all(|e| TOML[e.at.clone()].contains(e.name())), "{all:?}");
        let fast: Vec<&Entry> = all.iter().filter(|e| e.text.as_deref() == Some("fast")).collect();
        assert_eq!((fast.len(), &TOML[fast[0].at.clone()]), (1, "\"fast\""));
    }

    #[test]
    fn cargos_words_lead_to_an_entry() {
        let all = entries(TOML);
        for (words, at) in
            [("itoa = \"^99\"", "itoa"), ("dependency.serde", "serde"), ("q", "name"), ("package.licence", "licence"), ("fast", "fast")]
        {
            assert_eq!(meant(&all, &[words]).map(|e| &TOML[e.at.clone()]), Some(at), "{words}");
        }
        assert!(meant(&all, &["nothing", "a v0.1.0 (/x)"]).is_none_or(|e| e.name() == "name"));
    }

    #[test]
    fn misspelt_keys_are_guessed() {
        let guess = |p: &str| likely_key(&p.split('.').map(str::to_owned).collect::<Vec<_>>());
        assert_eq!(guess("package.licence"), Some("license"));
        assert_eq!(guess("dependencies.serde.feature"), Some("features"));
        assert_eq!(guess("dependencies.serde.default_feature"), Some("default-features"));
        assert_eq!(guess("dependancies"), Some("dependencies"));
        assert_eq!(guess("package.color"), None);
    }

    #[test]
    fn a_dependency_moves_to_the_tests() {
        let all = entries(TOML);
        let itoa = all.iter().find(|e| e.name() == "itoa").unwrap();
        let fix = to_tests(Path::new("/x"), TOML, &all, itoa).unwrap();
        assert_eq!(fix.edits[1].2, "\n[dev-dependencies]\nitoa = \"1\" # numbers\n");
        assert_eq!(fix.edits[0].1["end"], json!({"line": 6, "character": 0}));
    }

    #[test]
    fn progress_is_not_a_message() {
        let all = messages("    Checking a v0.1.0\nwarning: x\n  detail\n   Compiling b v1\nerror: y\n");
        assert_eq!(
            all.iter().map(|s| (s.error, s.lines.join("|"))).collect::<Vec<_>>(),
            [(false, "x|  detail".into()), (true, "y".into())]
        );
    }
}
