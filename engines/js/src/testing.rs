//! Runs tests with the project's own runner and tells what failed: the test, the place and the
//! message, in place of everything that runners print.

use crate::pnp;
use crate::graph::{TESTS, is_test_name};
use crate::tasks::{affected_files, count, options, place};
use crate::{Answer, Engine, failure};
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Vitest,
    Jest,
    Mocha,
    Node,
    Deno,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Vitest => "vitest",
            Kind::Jest => "jest",
            Kind::Mocha => "mocha",
            Kind::Node => "node",
            Kind::Deno => "deno",
        }
    }
}

/// How a package runs its tests.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Runner {
    pub kind: Kind,
    pub dir: PathBuf,
    env: Vec<(String, String)>,
    /// Options of the package's own script.
    pub flags: Vec<String>,
    /// What that script tests.
    paths: Vec<String>,
}

/// Options that take the next word as their value.
pub const VALUED: [&str; 15] = ["--require", "-r", "--config", "-c", "--ui", "-u", "--import", "--loader", "--project", "--timeout", "--environment", "--root", "--dir", "--extension", "--testTimeout"];
/// Options that change what is printed, or that never end.
const DROPPED: [&str; 14] = ["--junit-path", "--clean", "--watch", "--watchAll", "-w", "--coverage", "--ui", "--reporter", "--reporters", "-R", "--verbose", "--run", "--silent", "--outputFile"];

/// Reads `cross-env A=1 mocha --require x test/` from a script.
fn from_script(script: &str) -> Option<Runner> {
    script.split(['&', ';', '|']).find_map(|part| {
        let words: Vec<String> = part.split_whitespace().map(|w| w.trim_matches(['"', '\'']).to_owned()).collect();
        let base = |w: &str| w.rsplit(['/', '\\']).next().unwrap_or(w).trim_end_matches(".js").to_owned();
        let found = words.iter().enumerate().find_map(|(i, w)| {
            let next = words.get(i + 1).map_or("", String::as_str);
            match (base(w).as_str(), next) {
                ("vitest", _) => Some((Kind::Vitest, i + 1)),
                ("vp", "test") => Some((Kind::Vitest, i + 2)),
                ("deno", "test") => Some((Kind::Deno, i + 2)),
                ("jest", _) => Some((Kind::Jest, i + 1)),
                ("mocha" | "_mocha", _) => Some((Kind::Mocha, i + 1)),
                ("node" | "tsx", _) if words[i + 1..].iter().any(|w| w == "--test") => Some((Kind::Node, i + 1)),
                _ => None,
            }
        })?;
        let (kind, from) = found;
        let env = words[..from].iter().filter(|w| !w.starts_with('-')).filter_map(|w| w.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
        let (mut flags, mut paths) = (Vec::new(), Vec::new());
        let mut rest = words[from..].iter().peekable();
        while let Some(w) = rest.next() {
            let name = w.split('=').next().unwrap_or(w);
            // `--ui tdd` is about the way tests are written in Mocha, and a web page in Vitest.
            let valued = VALUED.contains(&w.as_str()) && !(w == "--ui" && kind != Kind::Mocha);
            let value = if valued || matches!(w.as_str(), "--reporter" | "-R" | "--outputFile") { rest.next() } else { None };
            if DROPPED.contains(&name) && !(name == "--ui" && kind == Kind::Mocha) || name.starts_with("--coverage") || kind == Kind::Vitest && matches!(w.as_str(), "run" | "watch" | "dev") || w == "--test" {
                continue;
            }
            if w.starts_with('-') {
                flags.push(w.clone());
                flags.extend(value.cloned());
            } else {
                paths.push(w.clone());
            }
        }
        Some(Runner { kind, dir: PathBuf::new(), env, flags, paths })
    })
}

/// How tests are run for a file or folder: by the nearest package that says so.
pub fn runner(root: &Path, at: &Path) -> Option<Runner> {
    let mut deno = None;
    for dir in at.ancestors().take_while(|d| d.starts_with(root)) {
        if let Some(config) = crate::deno::config_in(dir) {
            let config = crate::deno::read(&config).unwrap_or_default();
            let tasks = config["tasks"].as_object();
            let text = |v: &Value| v.as_str().or(v["command"].as_str()).and_then(from_script).filter(|r| r.kind == Kind::Deno);
            let named = |n: &str| tasks.and_then(|t| t.get(n)).and_then(text);
            let found = named("test").or_else(|| tasks.into_iter().flatten().filter(|(n, _)| n.starts_with("test")).find_map(|(_, v)| text(v)));
            if let Some(r) = found {
                deno = Some(Runner { dir: dir.to_owned(), ..r });
            } else if deno.is_none() {
                deno = Some(Runner { kind: Kind::Deno, dir: dir.to_owned(), env: Vec::new(), flags: Vec::new(), paths: Vec::new() });
            }
        }
        let Some(package) = std::fs::read_to_string(dir.join("package.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
        let scripts = package["scripts"].as_object();
        let text = |n: &str| scripts.and_then(|s| s.get(n)).and_then(Value::as_str);
        let others = scripts.into_iter().flatten().filter(|(n, _)| n.starts_with("test")).filter_map(|(_, s)| s.as_str());
        let found = text("test").into_iter().chain(others).find_map(from_script);
        let installed = || {
            let has = |n: &str| ["dependencies", "devDependencies"].iter().any(|d| package[*d].get(n).is_some());
            let kind = [Kind::Vitest, Kind::Jest, Kind::Mocha].into_iter().find(|k| has(k.name()))?;
            Some(Runner { kind, dir: PathBuf::new(), env: Vec::new(), flags: Vec::new(), paths: Vec::new() })
        };
        if let Some(r) = found.or_else(installed) {
            return Some(Runner { dir: dir.to_owned(), ..r });
        }
        if deno.as_ref().is_some_and(|d| !d.flags.is_empty()) {
            break;
        }
    }
    deno
}

// One test by its line

struct Titles<'t> {
    at: usize,
    text: &'t str,
    found: Vec<String>,
    leaf: bool,
}

impl<'a> Visit<'a> for Titles<'_> {
    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        let span = c.span();
        let line = |at: u32| self.text[..at as usize].matches('\n').count() + 1;
        if line(span.start) > self.at || line(span.end) < self.at {
            return;
        }
        let mut callee = &c.callee;
        loop {
            callee = match callee {
                Expression::CallExpression(c) => &c.callee,
                Expression::StaticMemberExpression(m) => &m.object,
                Expression::TaggedTemplateExpression(t) => &t.tag,
                _ => break,
            };
        }
        if let Expression::Identifier(i) = callee
            && TESTS.contains(&i.name.as_str())
        {
            let title = match c.arguments.first() {
                Some(Argument::StringLiteral(s)) => s.value.as_str().map(str::to_owned),
                Some(Argument::ObjectExpression(o)) => o.properties.iter().find_map(|p| match p {
                    ObjectPropertyKind::ObjectProperty(p) if p.key.is_specific_static_name("name") => match &p.value {
                        Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                        _ => None,
                    },
                    _ => None,
                }),
                Some(Argument::FunctionExpression(f)) => f.id.as_ref().map(|i| i.name.to_string()),
                Some(Argument::TemplateLiteral(t)) => Some(t.quasis.iter().map(|q| q.value.cooked.as_ref().and_then(|c| c.as_str()).unwrap_or("")).collect::<Vec<_>>().join("%s")),
                _ => None,
            };
            if let Some(t) = title {
                self.found.push(t);
                self.leaf = !matches!(i.name.as_str(), "describe" | "suite" | "context");
            }
        }
        walk::walk_call_expression(self, c);
    }
}

/// A pattern for the full names of the tests around a line. Deno only knows the names of the
/// outermost ones, `steps`.
fn pattern_at(file: &Path, line: usize, steps: bool) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &text, SourceType::from_path(file).unwrap_or_default()).parse();
    let mut t = Titles { at: line, text: &text, found: Vec::new(), leaf: false };
    t.visit_program(&parsed.program);
    let all: Vec<String> = t.found.iter().map(|t| escaped(t)).collect();
    if steps {
        return all.first().map(|t| format!("^{t}$"));
    }
    // A title can begin the pattern of its siblings, such as `adds` and `adds more`.
    (!all.is_empty()).then(|| format!("{}{}", all.join(" "), if t.leaf { "$" } else { "" }))
}

/// Plain text as a regular expression, where `%s` and `$name` stand for anything.
fn escaped(title: &str) -> String {
    let mut out = String::new();
    let mut chars = title.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '%' if chars.peek().is_some_and(|c| c.is_ascii_alphabetic() || *c == '#' || *c == '$') => {
                chars.next();
                out += ".*";
            }
            '$' if chars.peek().is_some_and(|c| c.is_alphabetic()) => {
                while chars.peek().is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '_')) {
                    chars.next();
                }
                out += ".*";
            }
            c if ".*+?^${}()|[]\\/".contains(c) => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

// Results

#[derive(Debug, Default)]
pub struct Failure {
    pub name: String,
    /// Its own, without those of the groups around it.
    title: String,
    pub file: PathBuf,
    message: String,
    stack: String,
}

#[derive(Debug, Default)]
pub struct Results {
    pub passed: usize,
    skipped: usize,
    files: usize,
    pub failed: Vec<Failure>,
}

fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('\u{1b}') {
        out += &rest[..i];
        let end = rest[i..].find(|c: char| c.is_ascii_alphabetic()).map_or(rest.len(), |e| i + e + 1);
        rest = &rest[end..];
    }
    out + rest
}

/// The message in front of the stack, and the stack.
fn split(text: &str) -> (String, String) {
    let text = plain(text);
    let lines: Vec<&str> = text.lines().collect();
    let is_frame = |l: &str| l.trim_start().starts_with("at ") && (l.contains(':') || l.contains('<'));
    let at = lines.iter().position(|l| is_frame(l)).unwrap_or(lines.len());
    (lines[..at].join("\n").trim().to_owned(), lines[at..].join("\n"))
}

/// The files and lines of a stack.
fn frames(stack: &str) -> Vec<(PathBuf, usize)> {
    let one = |l: &str| {
        let l = l.trim().trim_end_matches(')');
        let raw = l.rsplit(['(', ' ']).next()?;
        let mut parts = raw.rsplitn(3, ':');
        let (_, line, file) = (parts.next()?.parse::<usize>().ok()?, parts.next()?.parse().ok()?, parts.next()?);
        let file = file.split('?').next().unwrap_or(file);
        let path = if file.starts_with("file://") {
            crate::text::path_of(file)?
        } else {
            PathBuf::from(file)
        };
        Some((path, line))
    };
    stack.lines().filter_map(one).collect()
}

/// What Jest writes, and Vitest after it.
fn from_jest(v: &Value) -> Results {
    let mut out = Results::default();
    for f in v["testResults"].as_array().into_iter().flatten() {
        let file = PathBuf::from(f["name"].as_str().unwrap_or(""));
        let tests = f["assertionResults"].as_array().map_or(&[][..], Vec::as_slice);
        if tests.iter().any(|t| t["status"] == "passed" || t["status"] == "failed") {
            out.files += 1;
        }
        let mut told = false;
        for t in tests {
            match t["status"].as_str().unwrap_or("") {
                "passed" => out.passed += 1,
                "failed" => {
                    let all: Vec<&str> = t["failureMessages"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    let (message, stack) = split(all.first().unwrap_or(&""));
                    let mut names: Vec<&str> = t["ancestorTitles"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|t| !t.is_empty()).collect();
                    names.extend(t["title"].as_str());
                    let title = t["title"].as_str().unwrap_or("").to_owned();
                    out.failed.push(Failure { name: names.join(" > "), title, file: file.clone(), message, stack });
                    told = true;
                }
                _ => out.skipped += 1,
            }
        }
        if f["status"] == "failed" && !told {
            let (message, stack) = split(f["message"].as_str().unwrap_or(""));
            out.failed.push(Failure { file, message, stack, ..Default::default() });
        }
    }
    out
}

fn from_mocha(v: &Value) -> Results {
    let list = |k: &str| v[k].as_array().map_or(&[][..], Vec::as_slice);
    let file = |t: &Value| PathBuf::from(t["file"].as_str().unwrap_or(""));
    let mut files: Vec<PathBuf> = list("tests").iter().map(file).collect();
    files.sort();
    files.dedup();
    let failed = list("failures").iter().map(|t| {
        let err = &t["err"];
        let (mut message, stack) = split(err["stack"].as_str().or(err["message"].as_str()).unwrap_or(""));
        let text = |k: &str| err[k].as_str().filter(|s| s.len() < 600);
        if let (Some(e), Some(a)) = (text("expected"), text("actual"))
            && !(message.contains(e) && message.contains(a))
        {
            message += &format!("\nexpected: {e}\nreceived: {a}");
        }
        Failure { name: t["fullTitle"].as_str().unwrap_or("").to_owned(), title: t["title"].as_str().unwrap_or("").to_owned(), file: file(t), message, stack }
    });
    Results { passed: list("passes").len(), skipped: list("pending").len(), files: files.len(), failed: failed.collect() }
}

/// Node's own reporters leave out the file or the message, so it gets one of ours.
const NODE_REPORTER: &str = r#"
export default async function* (source) {
  const names = [], printed = {};
  for await (const { type, data } of source) {
    if (type === "test:stderr") printed[data.file] = (printed[data.file] ?? "") + data.message;
    if (type === "test:start") names.length = data.nesting, names.push(data.name);
    if ((type !== "test:pass" && type !== "test:fail") || data.details?.type === "suite") continue;
    const e = data.details?.error?.cause ?? data.details?.error;
    yield JSON.stringify({
      ok: type === "test:pass", skipped: data.skip !== undefined || data.todo !== undefined, file: data.file,
      names: [...names.slice(0, data.nesting), data.name],
      // A file that did not load only says so there.
      error: e && (e === "test failed" && printed[data.file] || String(e.stack ?? e.message ?? e)),
    }) + "\n";
  }
}
"#;

fn from_node(text: &str) -> Results {
    let mut out = Results::default();
    let mut files: Vec<PathBuf> = Vec::new();
    for v in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        let file = PathBuf::from(v["file"].as_str().unwrap_or(""));
        files.push(file.clone());
        if v["skipped"] == true {
            out.skipped += 1;
        } else if v["ok"] == true {
            out.passed += 1;
        } else {
            let mut names: Vec<&str> = v["names"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            // A file that ends with an error is a test of that name.
            names.retain(|n| !file.ends_with(n));
            let (message, stack) = split(v["error"].as_str().unwrap_or(""));
            out.failed.push(Failure { name: names.join(" > "), title: names.last().unwrap_or(&"").to_string(), file, message, stack });
        }
    }
    files.sort();
    files.dedup();
    out.files = files.len();
    out
}

fn from_deno(xml: &str, printed: &str, dir: &Path) -> Results {
    let text = |t: &str| ["&lt;<", "&gt;>", "&quot;\"", "&apos;'", "&#39;'", "&amp;&"].iter().fold(t.to_owned(), |t, r| t.replace(&r[..r.len() - 1], &r[r.len() - 1..]));
    let value = |tag: &str, name: &str| tag.split_once(&format!(" {name}=\"")).and_then(|(_, r)| r.split_once('"')).map(|(v, _)| text(v)).unwrap_or_default();
    let path = |p: &str| {
        if p.starts_with("file://") {
            crate::text::path_of(p).unwrap_or_else(|| dir.join(p))
        } else {
            dir.join(p.trim_start_matches("./"))
        }
    };
    let mut out = Results::default();
    // The steps of a test can be listed under the library that made them.
    let mut of: BTreeMap<String, PathBuf> = BTreeMap::new();
    let cases: Vec<&str> = xml.split("<testcase ").skip(1).map(|c| c.split("</testcase>").next().unwrap_or(c)).collect();
    let outer = |name: &str| name.split(" > ").next().unwrap_or("").to_owned();
    for c in &cases {
        let (tag, name) = (format!(" {c}"), value(&format!(" {c}"), "name"));
        let class = value(&tag, "classname");
        if !class.contains(':') || class.starts_with("file:") {
            of.entry(outer(&name)).or_insert_with(|| path(&class));
        }
    }
    out.files = of.values().collect::<std::collections::BTreeSet<_>>().len();
    for c in &cases {
        let name = value(&format!(" {c}"), "name");
        let failed = c.split_once("<failure ").and_then(|(_, f)| f.split_once("\">")).map(|(_, f)| text(f.split("</failure>").next().unwrap_or(f)));
        match failed {
            // What failed in it is listed too.
            Some(f) if f.contains(" test step") && f.ends_with("failed.") => {}
            Some(f) => {
                let (message, stack) = split(&f);
                let title = name.rsplit(" > ").next().unwrap_or("").to_owned();
                out.failed.push(Failure { file: of.get(&outer(&name)).cloned().unwrap_or_default(), message: without_source(&message), stack, name, title });
            }
            None if c.contains("<skipped") => out.skipped += 1,
            None => out.passed += 1,
        }
    }
    // Of a file that did not load only the printed text tells.
    let mut rest = printed;
    while let Some((before, after)) = rest.split_once(" (uncaught error)\n") {
        let file = before.lines().last().unwrap_or("");
        let said = after.split("\nThis error was not caught").next().filter(|s| s.len() < after.len() && s.starts_with("error:"));
        if let Some(said) = said {
            let (message, stack) = split(said);
            out.failed.push(Failure { file: path(file), message: without_source(&message), stack, ..Default::default() });
        }
        rest = after;
    }
    out
}

/// Without the line of code that Deno puts under a message, and the mark below it.
fn without_source(message: &str) -> String {
    let mut lines: Vec<&str> = message.lines().collect();
    if lines.last().is_some_and(|l| l.trim_matches([' ', '~', '^']).is_empty() && l.contains(['~', '^'])) {
        lines.truncate(lines.len().saturating_sub(2));
    }
    lines.retain(|l| !l.trim().is_empty());
    lines.join("\n")
}

/// The line that names a test, for a failure that has no line of its own.
fn declared(file: &Path, title: &str) -> Option<usize> {
    let text = std::fs::read_to_string(file).ok().filter(|_| !title.is_empty())?;
    let at = ['\'', '"', '`'].iter().find_map(|q| text.find(&format!("{q}{title}{q}")))?;
    Some(text[..at].matches('\n').count() + 1)
}

// Running

pub struct Ran {
    pub results: Option<Results>,
    pub output: String,
    ok: bool,
    pub late: bool,
}

fn runs(root: &Path, r: &Runner) -> Result<Command, Value> {
    Ok(match r.kind {
        Kind::Node => crate::platform::command("node"),
        Kind::Deno => crate::platform::command("deno"),
        k => pnp::program(root, &r.dir, k.name()).ok_or_else(|| failure(format!("{} is not installed; `semadex run install` does it", k.name())))?,
    })
}

/// What runs these tests, or all of the package.
pub fn command(root: &Path, r: &Runner, files: &[PathBuf]) -> Result<Command, Value> {
    let mut c = runs(root, r)?;
    match r.kind {
        Kind::Vitest => c.arg("run").args(&r.flags),
        Kind::Node => c.arg("--test").args(&r.flags),
        Kind::Deno => c.arg("test").args(&r.flags),
        Kind::Jest if !files.is_empty() => c.args(&r.flags).arg("--runTestsByPath"),
        Kind::Jest | Kind::Mocha => c.args(&r.flags),
    };
    if files.is_empty() { c.args(&r.paths) } else { c.args(files) };
    c.envs(r.env.iter().map(|(k, v)| (k, v))).env("CI", "true").current_dir(&r.dir);
    Ok(c)
}

/// Runs tests. With `counts` the runner puts there how often each line ran.
pub fn execute(root: &Path, r: &Runner, files: &[PathBuf], pattern: Option<&str>, limit: Duration, counts: Option<(&Path, &[String])>) -> Result<Ran, Value> {
    let dir = std::env::temp_dir().join(format!("semadex-tests-{}-{:?}", std::process::id(), std::thread::current().id()).replace(['(', ')'], ""));
    std::fs::create_dir_all(&dir).map_err(|e| failure(format!("{}: {e}", dir.display())))?;
    let report = dir.join("report");
    let to = report.display();
    let reporter = dir.join("reporter.mjs");
    if r.kind == Kind::Node {
        std::fs::write(&reporter, NODE_REPORTER).map_err(|e| failure(format!("{}: {e}", reporter.display())))?;
    }
    let reporter_arg = if cfg!(windows) { crate::text::uri(&reporter) } else { reporter.display().to_string() };
    let mut c = runs(root, r)?;
    match r.kind {
        Kind::Vitest => c.args(["run", "--reporter=json", &format!("--outputFile={to}")]).args(&r.flags),
        Kind::Jest => c.args(["--json", &format!("--outputFile={to}")]).args(&r.flags),
        Kind::Mocha => c.args(["--reporter", "json", "--reporter-option", &format!("output={to}")]).args(&r.flags),
        Kind::Node => c.args(["--test", &format!("--test-reporter={reporter_arg}"), &format!("--test-reporter-destination={to}")]).args(&r.flags),
        Kind::Deno => c.args(["test", "--no-prompt", &format!("--junit-path={to}")]).args(&r.flags),
    };
    if let Some((d, of)) = counts {
        let to = d.display();
        match r.kind {
            // Limits for the whole project say nothing about some of its tests.
            Kind::Vitest => c.args(["--coverage.enabled=true", "--coverage.reporter=lcovonly", "--coverage.reportOnFailure=true", "--coverage.thresholds.autoUpdate=false", &format!("--coverage.reportsDirectory={to}")]),
            Kind::Jest => c.args(["--coverage", "--coverageReporters=lcovonly", "--coverageThreshold={}", &format!("--coverageDirectory={to}")]),
            Kind::Deno => c.arg(format!("--coverage={to}")),
            Kind::Mocha | Kind::Node => c.env("NODE_V8_COVERAGE", d),
        };
        // What the project leaves out would look as if no test ran it.
        match r.kind {
            _ if of.is_empty() => {}
            Kind::Vitest => {
                c.args(of.iter().map(|g| format!("--coverage.include={g}"))).arg("--coverage.exclude=**/node_modules/**");
            }
            Kind::Jest => {
                c.args(of.iter().map(|g| format!("--collectCoverageFrom={g}"))).arg("--coveragePathIgnorePatterns=/node_modules/");
            }
            Kind::Deno | Kind::Mocha | Kind::Node => {}
        }
    }
    if let Some(p) = pattern {
        match r.kind {
            Kind::Vitest | Kind::Jest => c.args(["-t", p]),
            Kind::Mocha => c.args(["--grep", p]),
            Kind::Node => c.arg(format!("--test-name-pattern={p}")),
            Kind::Deno => c.arg(format!("--filter=/{p}/")),
        };
    }
    if r.kind == Kind::Jest && !files.is_empty() {
        c.arg("--runTestsByPath");
    }
    if files.is_empty() { c.args(&r.paths) } else { c.args(files) };
    c.envs(r.env.iter().map(|(k, v)| (k, v))).env("CI", "true");
    if r.kind == Kind::Node && let Some(o) = pnp::node_options(&r.dir) {
        let before = std::env::var("NODE_OPTIONS").unwrap_or_default();
        c.env("NODE_OPTIONS", format!("{o} {before}").trim());
    }
    c.current_dir(&r.dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    crate::platform::isolate(&mut c);
    let job = crate::platform::Job::new();
    let mut child = c.spawn().map_err(|e| failure(format!("{}: {e}", r.kind.name())))?;
    if let Some(j) = &job {
        j.assign(&child);
    }
    let read = |mut from: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = from.read_to_end(&mut all);
            String::from_utf8_lossy(&all).into_owned()
        })
    };
    let out = read(Box::new(child.stdout.take().expect("piped")));
    let err = read(Box::new(child.stderr.take().expect("piped")));
    let begin = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| failure(e.to_string()))? {
            break Some(s);
        }
        if begin.elapsed() > limit {
            // With all that it started, so that nobody keeps its output open.
            #[cfg(unix)]
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            if let Some(j) = &job {
                j.terminate();
            }
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    #[cfg(windows)]
    drop(job);
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    let text = std::fs::read_to_string(&report).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    let results = match r.kind {
        Kind::Node => (!text.is_empty()).then(|| from_node(&text)),
        Kind::Deno => (!text.is_empty()).then(|| from_deno(&text, &plain(&format!("{out}\n")), &r.dir)),
        k => {
            // An older Mocha only prints it.
            let printed = || out.find("{\n  \"stats\"").and_then(|i| serde_json::Deserializer::from_str(&out[i..]).into_iter::<Value>().next()?.ok());
            let v = serde_json::from_str::<Value>(&text).ok().or_else(printed);
            v.map(|v| if k == Kind::Mocha { from_mocha(&v) } else { from_jest(&v) })
        }
    };
    Ok(Ran { results, output: plain(&format!("{out}\n{err}")), ok: status.is_some_and(|s| s.success()), late: status.is_none() })
}

/// The last lines, where runners say why they stopped.
pub fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

const SHOWN: usize = 20;

pub fn run(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    // The one option without a value.
    let affected = args.contains(&"--affected");
    let args: Vec<&str> = args.iter().copied().filter(|a| *a != "--affected").collect();
    let (named, files) = options(&args, &["--since", "--name", "--timeout"])?;
    let last = |n: &str| named.iter().rfind(|(k, _)| *k == n).map(|(_, v)| *v);
    let limit = match last("--timeout") {
        Some(t) => t.parse().map_err(|_| failure("--timeout takes seconds"))?,
        None => 540,
    };
    let mut by_runner: BTreeMap<Runner, Vec<PathBuf>> = BTreeMap::new();
    let mut patterns: Vec<String> = last("--name").map(escaped).into_iter().collect();
    let none = |p: &Path| failure(format!("no package around {} says how to test it; Vitest, Jest, Mocha, node --test and deno test are known", p.display()));
    let mut add = |p: PathBuf| -> Result<(), Value> {
        let r = runner(e.root(), &p).ok_or_else(|| none(&p))?;
        by_runner.entry(r).or_default().push(p);
        Ok(())
    };
    if affected || last("--since").is_some() {
        let all = affected_files(e, last("--since").unwrap_or("HEAD"))?;
        if all.is_empty() {
            return Ok(json!({"ok": true, "text": "No test can notice what changed.", "data": {"passed": 0, "failed": []}}));
        }
        all.into_iter().try_for_each(&mut add)?;
    }
    for f in &files {
        let (p, lines) = place(cwd, f)?;
        if let Some((line, _)) = lines {
            let steps = runner(e.root(), &p).is_some_and(|r| r.kind == Kind::Deno);
            patterns.push(pattern_at(&p, line, steps).ok_or_else(|| failure(format!("no test around {f}")))?);
        }
        if p.is_file() && !is_test_name(&p) && lines.is_none() && !p.components().any(|c| matches!(c.as_os_str().to_str(), Some("test" | "tests" | "__tests__"))) {
            return Err(failure(format!("{f} is no test; `semadex run affected-tests {f}` names the ones it can break")));
        }
        add(p)?;
    }
    if by_runner.is_empty() {
        let r = runner(e.root(), cwd).ok_or_else(|| none(cwd))?;
        by_runner.insert(r, Vec::new());
    }
    let pattern = (!patterns.is_empty()).then(|| patterns.join("|"));
    let begin = Instant::now();
    let (mut text, mut all, mut broken, mut names) = (String::new(), Results::default(), Vec::new(), Vec::new());
    for (i, (r, files)) in by_runner.iter().enumerate() {
        let left = Duration::from_secs(limit).saturating_sub(begin.elapsed());
        if left.is_zero() {
            let dirs: Vec<String> = by_runner.keys().skip(i).map(|r| crate::platform::slash(r.dir.strip_prefix(e.root()).unwrap_or(&r.dir))).collect();
            broken.push(format!("Not started any more: the tests of {}", dirs.join(", ")));
            break;
        }
        let ran = execute(e.root(), r, files, pattern.as_deref(), left, None)?;
        if !names.contains(&r.kind.name()) {
            names.push(r.kind.name());
        }
        let whole = ran.results.as_ref().is_some_and(|x| ran.ok || !x.failed.is_empty());
        if ran.late {
            broken.push(format!("{} was stopped after {limit} s; --timeout gives it longer. It said last:\n{}", r.kind.name(), tail(&ran.output, 15)));
        } else if !whole {
            broken.push(format!("{} failed without naming a test:\n{}", r.kind.name(), tail(&ran.output, 25)));
        }
        if let Some(x) = ran.results {
            all.passed += x.passed;
            all.skipped += x.skipped;
            all.files += x.files;
            all.failed.extend(x.failed);
        }
    }
    let seconds = (begin.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    let ran = all.passed + all.failed.len();
    let skipped = if all.skipped > 0 { format!(", {} skipped", all.skipped) } else { String::new() };
    text += &match all.failed.len() {
        0 if ran == 0 && broken.is_empty() => format!("No test ran{skipped} ({}).\n", names.join(", ")),
        0 if ran == 0 => String::new(),
        0 => format!("{} passed in {}{skipped} ({}, {seconds} s).\n", count(ran, "test"), count(all.files, "file"), names.join(", ")),
        n => format!("{n} of {} failed{skipped} ({}, {seconds} s).\n", count(ran, "test"), names.join(", ")),
    };
    let short = |p: &Path| crate::platform::slash(p.strip_prefix(e.root()).unwrap_or(p));
    let mut data = Vec::new();
    for (i, f) in all.failed.iter().enumerate() {
        let own = |p: &PathBuf| p.starts_with(e.root()) && !p.components().any(|c| c.as_os_str() == "node_modules");
        let places: Vec<(PathBuf, usize)> = frames(&f.stack).into_iter().filter(|(p, _)| own(p)).collect();
        // Where it broke, and which line of the test led there.
        let thrown = places.first();
        let in_test = places.iter().find(|(p, _)| *p == f.file);
        let at = |(p, l): &(PathBuf, usize)| format!("{}:{l}", short(p));
        let begins = || declared(&f.file, &f.title).map(|l| (f.file.clone(), l));
        let test = in_test.cloned().or_else(begins).map_or_else(|| short(&f.file), |p| at(&p));
        let from = thrown.filter(|t| Some(*t) != in_test).map(at);
        if i < SHOWN {
            let name = if f.name.is_empty() { "the file did not load" } else { &f.name };
            text += &format!("\n{test}  {name}\n");
            if let Some(t) = &from {
                text += &format!("  thrown at {t}\n");
            }
            let lines: Vec<&str> = f.message.lines().collect();
            for l in lines.iter().take(24) {
                let cut: String = l.chars().take(300).collect();
                text += format!("  {cut}").trim_end();
                text.push('\n');
            }
            if lines.len() > 24 {
                text += &format!("  and {} more lines\n", lines.len() - 24);
            }
        }
        data.push(json!({"name": f.name, "file": short(&f.file), "at": test, "thrown_at": from, "message": f.message.chars().take(4000).collect::<String>()}));
    }
    if all.failed.len() > SHOWN {
        text += &format!("\nand {} more, which JSON output lists\n", all.failed.len() - SHOWN);
    }
    for b in &broken {
        text += &format!("\n{b}\n");
    }
    let ok = all.failed.is_empty() && broken.is_empty();
    Ok(json!({"ok": ok, "text": text.trim(), "data": {"passed": all.passed, "skipped": all.skipped, "files": all.files, "failed": data, "problems": broken}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_tells_the_runner_and_its_options() {
        let r = from_script("npm run build && cross-env NODE_ENV=test mocha --require test/env --reporter spec --check-leaks test/ test/acceptance/").unwrap();
        assert_eq!((r.kind, r.flags, r.paths), (Kind::Mocha, vec!["--require".into(), "test/env".into(), "--check-leaks".into()], vec!["test/".into(), "test/acceptance/".into()]));
        assert_eq!(r.env, [("NODE_ENV".to_owned(), "test".to_owned())]);
        let r = from_script("vitest run --no-file-parallelism --coverage --config a.ts").unwrap();
        assert_eq!((r.kind, r.flags), (Kind::Vitest, vec!["--no-file-parallelism".into(), "--config".into(), "a.ts".into()]));
        assert_eq!(from_script("node --import tsx --test 'test/*.ts'").map(|r| (r.kind, r.paths)), Some((Kind::Node, vec!["test/*.ts".into()])));
        assert_eq!(from_script("tsc -p . && eslint ."), None);
    }

    #[test]
    fn titles_with_values_match_anything_there() {
        assert_eq!(escaped("adds %i to $a.b (1+1)"), "adds .* to .* \\(1\\+1\\)");
    }

    #[test]
    fn places_are_read_from_a_stack() {
        let (message, stack) = split("AssertionError: \u{1b}[31mno\u{1b}[39m\n- 1\n+ 2\n    at f (/p/a.ts:3:4)\n    at file:///p/b.ts:5:6");
        assert_eq!(message, "AssertionError: no\n- 1\n+ 2");
        assert_eq!(frames(&stack), [(PathBuf::from("/p/a.ts"), 3), (PathBuf::from("/p/b.ts"), 5)]);
    }
}
