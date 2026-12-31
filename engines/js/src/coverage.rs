//! Which lines the tests run. Vitest and Jest count with their own means, Node and Deno in V8.

use crate::debug::source_map::SourceMap;
use crate::tasks::{Git, count, reaching};
use crate::testing::{self, Kind, Results, Runner};
use crate::{Answer, Engine, failure, pnp, v8};
use oxc_allocator::Allocator;
use oxc_ast::{AstKind, ast::*};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// So many files are printed; the data has all.
const PRINTED: usize = 40;
const RANGES: usize = 30;

type Lines = BTreeMap<u32, u64>;

/// Statements by the byte where each begins.
#[derive(Default)]
struct Statements {
    all: Vec<u32>,
    /// What `/* istanbul ignore next */` and its like say of the code that begins there.
    hints: HashMap<u32, &'static str>,
    ignored: Vec<(u32, u32)>,
}

impl Statements {
    fn read(comments: &[Comment], text: &str) -> Statements {
        let mut s = Statements::default();
        let mut open = None;
        for c in comments {
            let said = c.content_span().source_text(text).trim_start_matches(['*', '!']).trim_start();
            let Some(rest) = ["istanbul ignore ", "c8 ignore ", "v8 ignore ", "node:coverage "].iter().find_map(|w| said.strip_prefix(w)) else { continue };
            match rest.trim_start_matches("ignore ").split(|c: char| !c.is_alphabetic()).next().unwrap_or("") {
                "file" => s.ignored.push((0, u32::MAX)),
                "start" | "disable" => open = Some(c.span.start),
                "stop" | "enable" => s.ignored.extend(open.take().map(|o| (o, c.span.end))),
                "next" => drop(s.hints.insert(c.attached_to, "next")),
                "if" => drop(s.hints.insert(c.attached_to, "if")),
                "else" => drop(s.hints.insert(c.attached_to, "else")),
                _ => {}
            }
        }
        s.ignored.extend(open.map(|o| (o, u32::MAX)));
        s
    }
}

impl<'a> Visit<'a> for Statements {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        if self.hints.is_empty() || matches!(kind, AstKind::Program(_)) {
            return;
        }
        let Some(hint) = self.hints.remove(&kind.span().start) else { return };
        let part = match (hint, kind) {
            ("if", AstKind::IfStatement(i)) => Some(i.consequent.span()),
            ("else", AstKind::IfStatement(i)) => i.alternate.as_ref().map(GetSpan::span),
            _ => Some(kind.span()),
        };
        self.ignored.extend(part.map(|s| (s.start, s.end)));
    }

    fn visit_statement(&mut self, s: &Statement<'a>) {
        let none = matches!(s, Statement::BlockStatement(_) | Statement::EmptyStatement(_)) || s.is_declaration() || s.is_module_declaration();
        if !none {
            self.all.push(s.span().start);
        }
        walk::walk_statement(self, s);
    }

    fn visit_declaration(&mut self, d: &Declaration<'a>) {
        match d {
            Declaration::VariableDeclaration(v) if !v.declare => {
                let runs = v.declarations.iter().any(|d| d.init.is_some());
                self.all.extend(runs.then_some(v.span.start));
            }
            Declaration::TSImportEqualsDeclaration(i) if !i.import_kind.is_type() => self.all.push(i.span.start),
            Declaration::TSEnumDeclaration(e) if !e.declare => self.all.push(e.span.start),
            Declaration::FunctionDeclaration(_) | Declaration::ClassDeclaration(_) => {}
            Declaration::TSNamespaceDeclaration(n) if !n.declare => {}
            _ => return,
        }
        walk::walk_declaration(self, d);
    }

    fn visit_arrow_function_expression(&mut self, a: &ArrowFunctionExpression<'a>) {
        if !matches!(a.body, ArrowFunctionBody::FunctionBody(_)) {
            self.all.push(a.body.span().start);
        }
        walk::walk_arrow_function_expression(self, a);
    }

    fn visit_export_default_declaration(&mut self, d: &ExportDefaultDeclaration<'a>) {
        if let Some(e) = d.declaration.as_expression() {
            self.all.push(e.span().start);
        }
        walk::walk_export_default_declaration(self, d);
    }

    fn visit_property_definition(&mut self, p: &PropertyDefinition<'a>) {
        if let Some(v) = p.value.as_ref().filter(|_| !p.declare) {
            self.all.push(v.span().start);
        }
        walk::walk_property_definition(self, p);
    }
}

/// A place of a file where a statement begins.
struct Point {
    /// From the start of the file, in the units of JavaScript.
    offset: usize,
    line: u32,
    column: u32,
}

fn points(file: &Path, text: &str) -> Vec<Point> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, SourceType::from_path(file).unwrap_or_default()).parse();
    let mut s = Statements::read(&parsed.program.comments, text);
    s.visit_program(&parsed.program);
    let ignored = std::mem::take(&mut s.ignored);
    s.all.retain(|p| !ignored.iter().any(|(a, b)| a <= p && p < b));
    s.all.sort_unstable();
    s.all.dedup();
    let (mut out, mut starts) = (Vec::with_capacity(s.all.len()), s.all.iter().peekable());
    let (mut offset, mut line, mut begin) = (0, 0, 0);
    for (i, c) in text.char_indices() {
        if starts.next_if(|s| **s as usize == i).is_some() {
            out.push(Point { offset, line, column: (offset - begin) as u32 });
        }
        offset += c.len_utf16();
        if c == '\n' {
            (line, begin) = (line + 1, offset);
        }
    }
    out
}

/// Sums up what several processes counted.
#[derive(Default)]
struct Sum {
    files: HashMap<PathBuf, (Vec<Point>, Vec<Option<u64>>)>,
}

impl Sum {
    fn add(&mut self, file: &Path, time: impl Fn(&Point) -> Option<u64>) {
        let (points, all) = self.files.entry(file.to_owned()).or_insert_with(|| {
            let p = points(file, &std::fs::read_to_string(file).unwrap_or_default());
            let none = vec![None; p.len()];
            (p, none)
        });
        for (p, n) in points.iter().zip(all) {
            if let Some(t) = time(p) {
                *n.get_or_insert(0) += t;
            }
        }
    }

    fn lines(self) -> BTreeMap<PathBuf, Lines> {
        let one = |(points, all): (Vec<Point>, Vec<Option<u64>>)| {
            let mut lines = Lines::new();
            for (p, n) in points.iter().zip(all).filter_map(|(p, n)| Some((p, n?))) {
                let l = lines.entry(p.line + 1).or_default();
                *l = n.max(*l);
            }
            lines
        };
        self.files.into_iter().map(|(f, l)| (f, one(l))).collect()
    }
}

/// Reads what Node wrote for each process.
fn from_node(dir: &Path, wanted: &dyn Fn(&Path) -> bool) -> BTreeMap<PathBuf, Lines> {
    let mut sum = Sum::default();
    // The same map comes again with each process.
    let mut known: HashMap<String, Option<SourceMap>> = HashMap::new();
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Some(counts) = std::fs::read(f.path()).ok().and_then(|t| serde_json::from_slice::<v8::Counts>(&t).ok()) else { continue };
        for s in &counts.result {
            let Some(script) = v8::file(&s.url) else { continue };
            let Some(map) = counts.maps.get(&s.url).filter(|m| m.data.is_object()) else {
                if wanted(&script) {
                    let times = s.times();
                    sum.add(&script, |p| times.get(p.offset).copied());
                }
                continue;
            };
            let read = || SourceMap::in_folder(&map.data.to_string(), script.parent()?);
            let Some(mapped) = known.entry(s.url.clone()).or_insert_with(read) else { continue };
            if !mapped.sources.iter().any(|s| wanted(s)) {
                continue;
            }
            let begins: Vec<usize> = map.line_lengths.iter().scan(0, |at, n| Some(std::mem::replace(at, *at + n + 1))).collect();
            let times = s.times();
            for (n, source) in mapped.sources.iter().enumerate().filter(|(_, s)| wanted(s)) {
                let mut of: HashMap<u32, Vec<(u32, usize)>> = HashMap::new();
                for m in mapped.mappings.iter().filter(|m| m.source as usize == n) {
                    if let Some(b) = begins.get(m.line as usize) {
                        of.entry(m.source_line).or_default().push((m.source_column, b + m.column as usize));
                    }
                }
                of.values_mut().for_each(|l| l.sort_unstable());
                // What has no place in the generated code was left out of it, such as types.
                sum.add(source, |p| {
                    let l = of.get(&p.line)?;
                    let i = l.partition_point(|(c, _)| *c < p.column);
                    let (_, at) = l.get(i).or(l.last())?;
                    times.get(*at).copied()
                });
            }
        }
    }
    sum.lines()
}

fn from_lcov(text: &str, dir: &Path, wanted: &dyn Fn(&Path) -> bool) -> BTreeMap<PathBuf, Lines> {
    let mut files: BTreeMap<PathBuf, Lines> = BTreeMap::new();
    let mut current = None;
    for l in text.lines() {
        if let Some(f) = l.strip_prefix("SF:") {
            let f = v8::file(f).unwrap_or_else(|| dir.join(f));
            current = wanted(&f).then_some(f);
        } else if let (Some(d), Some(f)) = (l.strip_prefix("DA:"), &current)
            && let Some((n, times)) = d.split_once(',')
            && let (Ok(n), Ok(times)) = (n.parse(), times.split(',').next().unwrap_or("").parse::<u64>())
        {
            *files.entry(f.clone()).or_default().entry(n).or_default() += times;
        }
    }
    files
}

/// The lines that never ran, joined over lines without code.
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

fn percent(ran: usize, all: usize) -> String {
    (ran * 1000).checked_div(all).map_or("-".into(), |n| format!("{:.1}%", n as f64 / 10.0))
}

/// Whether a file is about tests, by its name or its folder.
fn of_tests(root: &Path, f: &Path) -> bool {
    let dirs = f.strip_prefix(root).unwrap_or(f).parent().unwrap_or(Path::new(""));
    crate::graph::is_test_name(f) || dirs.iter().any(|d| matches!(d.to_str(), Some("test" | "tests" | "__tests__" | "__mocks__" | "e2e" | "fixtures" | "__fixtures__")))
}

#[derive(Default)]
struct Asked<'a> {
    paths: Vec<PathBuf>,
    since: Option<&'a str>,
    /// Run all tests, and not only those that can reach what was asked about.
    all: bool,
    limit: u64,
    /// For the runner: its options, and the tests to run.
    flags: Vec<String>,
    tests: Vec<PathBuf>,
}

impl<'a> Asked<'a> {
    fn read(args: &[&'a str], cwd: &Path) -> Result<Asked<'a>, Value> {
        let cut = args.iter().position(|a| *a == "--").unwrap_or(args.len());
        let all = args[..cut].contains(&"--all");
        let own: Vec<&str> = args[..cut].iter().copied().filter(|a| *a != "--all").collect();
        let (named, paths) = crate::tasks::options(&own, &["--since", "--timeout"])?;
        let last = |n: &str| named.iter().rfind(|(k, _)| *k == n).map(|(_, v)| *v);
        let limit = last("--timeout").map_or(Ok(540), |t| t.parse().map_err(|_| failure("--timeout takes seconds")))?;
        let real = |p: &str| crate::platform::canonical(&cwd.join(p)).map_err(|e| failure(format!("{p}: {e}")));
        let mut asked = Asked { paths: paths.into_iter().map(real).collect::<Result<_, _>>()?, since: last("--since"), all, limit, ..Asked::default() };
        let mut before = "";
        for a in args[cut..].iter().skip(1) {
            // `--project x`: what is no file belongs to the option in front of it.
            let value = before.starts_with('-') && (testing::VALUED.contains(&before) || !cwd.join(a).exists());
            if a.starts_with('-') || value {
                asked.flags.push((*a).to_owned());
            } else {
                asked.tests.push(real(a)?);
            }
            before = a;
        }
        Ok(asked)
    }
}

struct Measured {
    files: BTreeMap<PathBuf, Lines>,
    results: Option<Results>,
    problem: Option<String>,
}

/// Runs the tests of one package and gives what they ran.
fn measure(e: &Engine, r: &Runner, tests: &[PathBuf], of: &[String], left: Duration, wanted: &dyn Fn(&Path) -> bool) -> Result<Measured, Value> {
    let dir = std::env::temp_dir().join(format!("semadex-coverage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| failure(format!("{}: {e}", dir.display())))?;
    let ran = testing::execute(e.root(), r, tests, None, left, Some((&dir, of)));
    let files = match r.kind {
        Kind::Node | Kind::Mocha => from_node(&dir, wanted),
        Kind::Vitest | Kind::Jest => from_lcov(&std::fs::read_to_string(dir.join("lcov.info")).unwrap_or_default(), &r.dir, wanted),
        Kind::Deno => {
            let out = Command::new("deno").args(["coverage", "--lcov"]).arg(&dir).current_dir(&r.dir).env("NO_COLOR", "1").output();
            from_lcov(&out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default(), &r.dir, wanted)
        }
    };
    let _ = std::fs::remove_dir_all(&dir);
    let ran = ran?;
    let name = r.kind.name();
    if ran.output.contains("Cannot find dependency '@vitest/coverage-") {
        return Err(failure("Vitest counts with a package of its own, which is not installed: add `@vitest/coverage-v8` in the version of `vitest`"));
    }
    let problem = if ran.late {
        Some(format!("{name} was stopped after {} s; --timeout gives it longer, and tests after `--` make it shorter", left.as_secs()))
    } else if ran.results.is_none() {
        Some(format!("{name} failed without naming a test:\n{}", testing::tail(&ran.output, 25)))
    } else {
        None
    };
    Ok(Measured { files, results: ran.results, problem })
}

pub fn run(e: &Engine, cwd: &Path, args: &[&str]) -> Answer {
    let mut asked = Asked::read(args, cwd)?;
    let root = e.root();
    let only = asked.since.map(|s| Git::at(root)?.lines(root, s)).transpose()?;
    let g = e.graph();
    // A test is not asked about but run.
    let (tests, paths) = std::mem::take(&mut asked.paths).into_iter().partition(|p| g.at(p).is_some_and(|i| g.files[i].test));
    asked.paths = paths;
    asked.tests.extend::<Vec<PathBuf>>(tests);
    let is_asked = |f: &Path| asked.paths.is_empty() || asked.paths.iter().any(|p| f.starts_with(p));
    let wanted = |f: &Path| {
        let known = g.at(f).is_some_and(|i| g.files[i].code && !g.files[i].test);
        known && is_asked(f) && !of_tests(root, f) && only.as_ref().is_none_or(|o| o.contains_key(f))
    };

    let said = only.is_some() || !asked.paths.is_empty();
    // By the packages of what was asked about, or of the tests.
    let mut runners: BTreeMap<Runner, Vec<PathBuf>> = BTreeMap::new();
    let none = |p: &Path| failure(format!("no package around {} says how to test it; Vitest, Jest, Mocha, node --test and deno test are known", p.display()));
    let mut add = |near: &Path, test: Option<&PathBuf>| -> Result<(), Value> {
        let mut r = testing::runner(root, near).ok_or_else(|| none(near))?;
        r.flags.extend(asked.flags.iter().cloned());
        runners.entry(r).or_default().extend(test.cloned());
        Ok(())
    };
    let chosen = said && !asked.all && asked.tests.is_empty();
    let tests: Vec<PathBuf> = match &only {
        _ if !chosen => asked.tests.clone(),
        Some(o) => reaching(&g, o.keys().map(PathBuf::as_path).filter(|f| is_asked(f))),
        None => reaching(&g, g.files.iter().map(|f| f.path.as_path()).filter(|f| wanted(f))),
    };
    if !tests.is_empty() {
        tests.iter().try_for_each(|t| add(t, Some(t)))?;
    } else if asked.paths.is_empty() && !chosen {
        add(cwd, None)?;
    } else if !chosen {
        asked.paths.iter().try_for_each(|p| add(p, None))?;
    }

    // The files asked about below the folder of a runner, or the folders of all of them.
    let globs = |dir: &Path| -> Vec<String> {
        let below = g.files.iter().map(|f| f.path.as_path()).filter(|f| wanted(f)).filter_map(|f| f.strip_prefix(dir).ok());
        let files: BTreeSet<&Path> = below.collect();
        let escaped = |p: &Path| globset::escape(&p.to_string_lossy());
        if said && files.len() <= 100 {
            return files.into_iter().map(escaped).collect();
        }
        let tops: BTreeSet<String> = files.into_iter().map(|f| {
            let mut parts = f.components();
            let first = escaped(Path::new(parts.next().map_or("".as_ref(), |c| c.as_os_str())));
            if parts.next().is_some() { format!("{first}/**") } else { first }
        }).collect();
        tops.into_iter().collect()
    };
    let begin = Instant::now();
    let (mut files, mut failed, mut problems): (BTreeMap<PathBuf, Lines>, _, _) = (BTreeMap::new(), Vec::new(), Vec::new());
    let mut passed = 0;
    for (r, tests) in &runners {
        let left = Duration::from_secs(asked.limit).saturating_sub(begin.elapsed());
        let Measured { files: found, results, problem } = measure(e, r, tests, &globs(&r.dir), left, &wanted)?;
        for (f, lines) in found {
            let all = files.entry(f).or_default();
            lines.into_iter().for_each(|(n, t)| *all.entry(n).or_default() += t);
        }
        problems.extend(problem);
        if let Some(r) = results {
            passed += r.passed;
            failed.extend(r.failed.into_iter().map(|f| if f.name.is_empty() { format!("{} did not load", short(root, &f.file)) } else { format!("{}  {}", short(root, &f.file), f.name) }));
        }
    }
    if passed + failed.len() == 0 && !runners.is_empty() {
        return Err(failure(if problems.is_empty() { "no test ran".to_owned() } else { problems.join("\n") }));
    }

    if !said {
        // Runners give a file that nothing loads as one of which nothing ran.
        files.retain(|_, l| l.values().any(|n| *n > 0));
    }
    // Files that no test loads. Their lines count where someone asked about them.
    let mut unloaded = Vec::new();
    for f in g.files.iter().map(|f| &f.path).filter(|f| wanted(f) && !files.contains_key(*f)) {
        if pnp::real(f) != **f || crate::graph::parse::is_mixed(f) || crate::graph::is_config(f) || !said && !testing::runner(root, f).is_some_and(|r| runners.keys().any(|o| o.dir == r.dir)) {
            continue;
        }
        let text = std::fs::read_to_string(f).unwrap_or_default();
        let lines: Lines = points(f, &text).iter().map(|p| (p.line + 1, 0)).collect();
        if !lines.is_empty() {
            unloaded.push((f.clone(), lines));
        }
    }
    let left_out: BTreeSet<String> = unloaded.iter().map(|(f, _)| short(root, f)).collect();
    if said {
        files.extend(unloaded);
    }
    if let Some(o) = &only {
        for (f, lines) in &mut files {
            if let Some(Some(new)) = o.get(f) {
                lines.retain(|n, _| new.contains(n));
            }
        }
    }
    files.retain(|_, l| !l.is_empty());
    let mut v = told(root, &files, &asked, &failed, &problems, if said { None } else { Some(&left_out) });
    if chosen {
        let which = if tests.is_empty() { "No test can reach this".to_owned() } else { format!("{} that can reach this ran", count(tests.len(), "test file")) };
        v["text"] = format!("{}\n{which}; --all runs all tests.", v["text"].as_str().unwrap_or("")).into();
        v["data"]["test_files"] = tests.iter().map(|t| short(root, t)).collect();
    }
    Ok(v)
}

fn short(root: &Path, f: &Path) -> String {
    crate::platform::slash(f.strip_prefix(root).unwrap_or(f))
}

fn told(root: &Path, files: &BTreeMap<PathBuf, Lines>, asked: &Asked, failed: &[String], problems: &[String], unloaded: Option<&BTreeSet<String>>) -> Value {
    let ran = |l: &Lines| l.values().filter(|n| **n > 0).count();
    let (all, good) = files.values().fold((0, 0), |(a, g), l| (a + l.len(), g + ran(l)));
    // Where most is missing comes first.
    let mut order: Vec<_> = files.iter().collect();
    order.sort_by_key(|(f, l)| (std::cmp::Reverse(l.len() - ran(l)), *f));
    let mut text = Vec::new();
    let whole = order.iter().filter(|(_, l)| ran(l) == l.len()).count();
    let lacking = order.len() - whole;
    for (f, l) in order.iter().take(PRINTED.min(lacking)) {
        let missing = ranges(l);
        let mut line = format!("{:>6}  {}", percent(ran(l), l.len()), short(root, f));
        if !missing.is_empty() {
            let some: Vec<String> = missing.iter().take(RANGES).map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect();
            let more = if missing.len() > RANGES { format!(", and {} more places", missing.len() - RANGES) } else { String::new() };
            line += &format!("  never ran: {}{more}", some.join(", "));
        }
        text.push(line);
    }
    if lacking > PRINTED {
        text.push(format!("… and {} more files; name a file or folder, or take --json", lacking - PRINTED));
    }
    if whole > 0 {
        text.push(format!("{} ran whole", count(whole, "file")));
    }
    let what = if asked.since.is_some() { "changed lines with code" } else { "lines with code" };
    text.push(if all == 0 { format!("no {what} in what was asked about") } else { format!("\n{good} of {all} {what} ran in tests, {}", percent(good, all)) });
    let unloaded: Vec<&String> = unloaded.into_iter().flatten().collect();
    if !unloaded.is_empty() {
        let some: Vec<String> = unloaded.iter().take(PRINTED).map(|f| format!("  {f}")).collect();
        let more = if unloaded.len() > PRINTED { format!("\n  … and {} more; --json lists them", unloaded.len() - PRINTED) } else { String::new() };
        text.push(format!("No test loads {}, not counted above:\n{}{more}", count(unloaded.len(), "file"), some.join("\n")));
    }
    if !failed.is_empty() {
        let some: Vec<String> = failed.iter().take(PRINTED).map(|f| format!("  {f}")).collect();
        text.push(format!("{} failed, so lines may be missing here:\n{}", count(failed.len(), "test"), some.join("\n")));
    }
    text.extend(problems.iter().cloned());
    let ok = failed.is_empty() && problems.is_empty();
    let data: Vec<Value> = order.iter().map(|(f, l)| json!({"file": short(root, f), "lines": l.len(), "ran": ran(l), "never_ran": ranges(l)})).collect();
    json!({"ok": ok, "text": text.join("\n"), "data": {"lines": all, "ran": good, "tests_passed": ok, "failed": failed, "problems": problems, "files": data, "never_loaded": unloaded}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_with_code_are_those_of_statements() {
        let text = "import a from 'a';\ninterface I { a: 1 }\nexport type T = 1;\n\nexport function f(x = 1) {\n  // Why.\n  if (x)\n    return 1;\n  let y: string;\n}\nexport const g = () =>\n  f();\nexport class K {\n  a = 1;\n  b: string;\n  m() { return 1 }\n}\ndeclare const z: 1;\n'😀'; f();\nexport default f;\nenum E { A }\n";
        let p = points(Path::new("/a.ts"), text);
        assert_eq!(p.iter().map(|p| p.line + 1).collect::<Vec<_>>(), [7, 8, 11, 12, 14, 16, 19, 19, 20, 21]);
        assert_eq!(p[7].column, 6);
    }

    #[test]
    fn lines_that_comments_leave_out_do_not_count() {
        let text = "/* istanbul ignore next */\nif (a) {\n  b();\n}\n/* v8 ignore else */\nif (a) {\n  c();\n} else {\n  d();\n}\n// c8 ignore start\ne();\n// c8 ignore stop\nexport const f = () => 1;\n/* istanbul ignore next */\nexport function g() {\n  h();\n}\n";
        let p = points(Path::new("/a.js"), text);
        assert_eq!(p.iter().map(|p| p.line + 1).collect::<Vec<_>>(), [6, 7, 14, 14]);
        assert!(points(Path::new("/a.js"), "/* istanbul ignore file */\na();\n").is_empty());
    }

    #[test]
    fn lines_that_never_ran_are_joined() {
        let l = |all: &[(u32, u64)]| ranges(&all.iter().copied().collect());
        assert_eq!(l(&[(1, 0), (3, 0), (4, 1), (6, 0)]), [(1, 3), (6, 6)]);
        let all = from_lcov("SF:src/a.ts\nDA:1,2\nDA:2,0\nend_of_record\nSF:/x/b.ts\nDA:1,1\n", Path::new("/p"), &|f| f.starts_with("/p"));
        assert_eq!(all, BTreeMap::from([("/p/src/a.ts".into(), Lines::from([(1, 2), (2, 0)]))]));
    }
}
