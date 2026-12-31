//! The libraries of a Gradle or Maven build: which there are, who needs one, newer versions and known vulnerabilities.
//! The build itself says what it uses, so versions are the ones it chose.

use crate::advisories::{self, Advisory, Known, compare};
use crate::affected;
use crate::coverage::Scratch;
use crate::error::{Error, Kind, Result};
use crate::session;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SCRIPT: &str = include_str!("libraries.gradle");
/// So many lines of a list, unless all are asked for.
const PRINTED: usize = 80;
/// So many lines of a build that failed.
const TAIL: usize = 30;
/// Versions that Maven shall not name, as in the script for Gradle.
const UNSTABLE: &str = r"(?i).*[.-](alpha|beta|b|rc|cr|m|milestone|eap|snapshot|dev|preview|pre|ea|pr|incubating)[.-]?\d*([.-].*)?";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    Packages,
    Why,
    Outdated,
    Audit,
}

#[derive(Debug, Default)]
struct Asked {
    pattern: Option<String>,
    module: Option<String>,
    plugins: bool,
    all: bool,
    severity: usize,
    build: Vec<String>,
}

impl Asked {
    fn read(question: Question, args: &[String]) -> Result<Asked> {
        let mut a = Asked::default();
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            let mut value = || rest.next().cloned().ok_or_else(|| Error::usage(format!("{arg} needs a value")));
            match arg.as_str() {
                "--" => {
                    a.build = rest.cloned().collect();
                    break;
                }
                "--module" => a.module = Some(value()?),
                "--plugins" => a.plugins = true,
                "--all" => a.all = true,
                "--severity" if question == Question::Audit => {
                    let s = value()?;
                    a.severity = advisories::weight(&s);
                    if a.severity == 0 {
                        return Err(Error::usage(format!("--severity is low, moderate, high or critical, not `{s}`")));
                    }
                }
                _ if arg.starts_with('-') => return Err(Error::usage(format!("unknown option {arg}; arguments for Gradle or Maven follow `--`"))),
                _ if a.pattern.is_some() => return Err(Error::usage("only one library or part of a name at once")),
                _ => a.pattern = Some(arg.clone()),
            }
        }
        if question == Question::Why && a.pattern.is_none() {
            return Err(Error::usage("why needs a library, such as `why guava` or `why com.google.guava:guava`"));
        }
        Ok(a)
    }

    fn wants(&self, name: &str) -> bool {
        self.pattern.as_ref().is_none_or(|p| name == p || (!p.contains(':') || p.ends_with(':') || p.starts_with(':')) && name.to_lowercase().contains(&p.to_lowercase()))
    }

    /// `app` stands for `:app`.
    fn takes(&self, module: &str) -> bool {
        self.module.as_ref().is_none_or(|m| module.trim_start_matches(':') == m.trim_start_matches(':'))
    }
}

/// One library that needs another; the module itself without `from`.
#[derive(Debug, Clone, PartialEq)]
struct Need {
    module: String,
    scope: String,
    from: String,
    to: String,
    version: String,
    asked: String,
}

#[derive(Debug, Default)]
struct Build {
    needs: Vec<Need>,
    /// Libraries that the build could not find.
    failed: BTreeMap<String, String>,
    /// By library and version, with whether it is a plugin.
    newest: BTreeMap<(String, String), (String, bool)>,
}

type Library<'a> = (&'a str, &'a str);

pub fn run(ws: &Workspace, question: Question, args: &[String]) -> Result<Value> {
    let asked = Asked::read(question, args)?;
    let mut build = if ws.root.join("pom.xml").exists() && !is_gradle(&ws.root) { maven(ws, question, &asked)? } else { gradle(ws, question, &asked)? };
    build.needs.retain(|n| asked.takes(&n.module));
    if let Some(m) = asked.module.as_ref().filter(|_| build.needs.is_empty()) {
        return Err(Error::not_found(format!("no module `{m}` with libraries")));
    }
    let named = Named::read(&ws.root);
    let mut answer = match question {
        Question::Packages => packages(&build, &asked),
        Question::Why => why(&build, &asked, &named)?,
        Question::Outdated => outdated(&build, &asked, &named),
        Question::Audit => audit(&build, &asked, &named)?,
    };
    if !build.failed.is_empty() {
        let lines: Vec<String> = build.failed.iter().map(|(name, why)| format!("  {name}: {}", why.lines().next().unwrap_or(""))).collect();
        let text = format!("{}\n\nnot found, so what they need is missing here:\n{}", answer["text"].as_str().unwrap_or(""), cut(&lines, asked.all));
        answer["text"] = json!(text);
        with_failed(&mut answer["data"], &build.failed);
    }
    Ok(answer)
}

/// Some answers are a list of libraries, and those not found are in it with the reason.
fn with_failed(data: &mut Value, failed: &BTreeMap<String, String>) {
    match data {
        Value::Array(all) => all.extend(failed.iter().map(|(name, why)| json!({"name": name, "not_found": why}))),
        data => data["not_found"] = json!(failed),
    }
}

fn is_gradle(root: &Path) -> bool {
    ["settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"].iter().any(|f| root.join(f).exists())
}

fn count(n: usize, one: &str, more: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { more })
}

fn cut(lines: &[String], all: bool) -> String {
    let shown = if all { lines.len() } else { PRINTED };
    let mut out = lines.iter().take(shown).cloned().collect::<Vec<_>>().join("\n");
    if lines.len() > shown {
        out += &format!("\n  … and {} more; give a part of a name, or --all", lines.len() - shown);
    }
    out
}

fn joined<'a>(all: impl IntoIterator<Item = &'a str>) -> String {
    let all: Vec<&str> = all.into_iter().map(|m| if m == ":" { "the root" } else { m.trim_start_matches(':') }).collect();
    if all.len() > 6 { format!("{} and {} more", all[..5].join(", "), all.len() - 5) } else { all.join(", ") }
}

/// Where each library is used: `compile` before `runtime`, as what is compiled against also runs.
fn scopes<'a>(all: &BTreeSet<&'a str>) -> Vec<&'a str> {
    let order = ["compile", "runtime", "provided", "system", "processor", "test", "plugin"];
    let hidden = |s: &str| matches!(s, "runtime" | "test") && all.contains("compile") || s == "test" && all.contains("runtime");
    let mut kept: Vec<&str> = all.iter().copied().filter(|s| !hidden(s)).collect();
    kept.sort_by_key(|s| order.iter().position(|o| o == s));
    kept
}

/// What is known of one library, over all modules.
#[derive(Default)]
struct Use<'a> {
    /// The modules whose build names it.
    direct: BTreeSet<&'a str>,
    scopes: BTreeSet<&'a str>,
}

fn uses(build: &Build) -> BTreeMap<Library<'_>, Use<'_>> {
    let mut all: BTreeMap<Library, Use> = BTreeMap::new();
    for n in build.needs.iter().filter(|n| !n.version.is_empty()) {
        let u = all.entry((&n.to, &n.version)).or_default();
        if n.from.is_empty() {
            u.direct.insert(&n.module);
        }
        u.scopes.insert(&n.scope);
    }
    all
}

fn packages(build: &Build, asked: &Asked) -> Value {
    let all = uses(build);
    let of_plugins = |u: &Use| u.scopes.iter().all(|s| *s == "plugin");
    let (plugins, own): (Vec<_>, Vec<_>) = all.iter().filter(|((name, _), _)| asked.wants(name)).partition(|(_, u)| of_plugins(u));
    let line = |((name, version), u): &(&Library, &Use)| {
        let from = if u.direct.is_empty() { String::new() } else { format!("  {}", joined(u.direct.iter().copied())) };
        format!("  {name} {version}  {}{from}", scopes(&u.scopes).join(", "))
    };
    let mut parts = Vec::new();
    let mut part = |title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            parts.push(format!("{title}\n{}", cut(&lines, asked.all)));
        }
    };
    let (direct, brought): (Vec<_>, Vec<_>) = own.iter().partition(|(_, u)| !u.direct.is_empty());
    part("named by the build:", direct.iter().map(line).collect());
    part("brought by others:", brought.iter().map(line).collect());
    let shown = |(_, u): &&(&Library, &Use)| asked.plugins || !u.direct.is_empty();
    part("plugins of the build:", plugins.iter().filter(shown).map(|((name, version), _)| format!("  {} {version}", plugin_name(name))).collect());
    let mut sum = format!("{}, {} of them named by the build", count(own.len(), "library", "libraries"), direct.len());
    let hidden = plugins.iter().filter(|p| !shown(p)).count();
    if hidden > 0 {
        sum += &format!("; plugins bring {hidden} more (--plugins)");
    }
    parts.push(sum);
    let data: Vec<Value> = own.iter().chain(plugins.iter().filter(shown)).map(|((name, version), u)| json!({"name": name, "version": version, "scopes": u.scopes, "direct": u.direct})).collect();
    json!({"ok": true, "text": parts.join("\n\n"), "data": data})
}

/// `id:id.gradle.plugin` stands for the plugin `id`.
fn plugin_name(library: &str) -> &str {
    library.split_once(':').filter(|(id, of)| of.strip_suffix(".gradle.plugin") == Some(id)).map_or(library, |(id, _)| id)
}

/// From what a build names to a library, with who has it.
type Paths<'a> = BTreeMap<Vec<&'a Need>, (BTreeSet<&'a str>, BTreeSet<&'a str>)>;

impl Eq for Need {}
impl PartialOrd for Need {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
/// The module and scope don't count: the same path in two modules is one.
impl Ord for Need {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let of = |n: &Self| (n.from.clone(), n.to.clone(), n.version.clone(), n.asked.clone());
        of(self).cmp(&of(other))
    }
}

/// The needs of each library, for one module and scope.
type Graph<'a> = HashMap<&'a str, Vec<&'a Need>>;

fn graphs(build: &Build) -> BTreeMap<(&str, &str), Graph<'_>> {
    let mut all: BTreeMap<(&str, &str), Graph> = BTreeMap::new();
    for n in &build.needs {
        all.entry((&n.module, &n.scope)).or_default().entry(&n.from).or_default().push(n);
    }
    all
}

/// Other modules are no libraries, but bring theirs.
fn module_name(n: &Need) -> Option<&str> {
    n.to.strip_prefix("project ").or_else(|| n.version.is_empty().then_some(n.to.as_str()))
}

/// The shortest way to a library from each one that the build names, without another of those on it.
fn paths<'a>(graphs: &BTreeMap<(&'a str, &'a str), Graph<'a>>, (name, version): Library) -> Paths<'a> {
    let mut found: Paths = BTreeMap::new();
    for ((module, scope), graph) in graphs {
        if !graph.values().flatten().any(|n| n.to == name && n.version == version) {
            continue;
        }
        let direct: HashSet<&str> = graph.get("").into_iter().flatten().map(|n| n.to.as_str()).collect();
        for start in graph.get("").into_iter().flatten() {
            let mut before: HashMap<&str, &Need> = HashMap::from([(start.to.as_str(), *start)]);
            let mut queue = VecDeque::from([start.to.as_str()]);
            while let Some(at) = queue.pop_front() {
                if at == name {
                    let mut path = vec![before[at]];
                    while path[0] != *start {
                        path.insert(0, before[path[0].from.as_str()]);
                    }
                    if path.last().is_some_and(|n| n.version == version) {
                        let who = found.entry(path).or_default();
                        who.0.insert(module);
                        who.1.insert(scope);
                    }
                    break;
                }
                for n in graph.get(at).into_iter().flatten() {
                    if !before.contains_key(n.to.as_str()) && !direct.contains(n.to.as_str()) {
                        before.insert(&n.to, n);
                        queue.push_back(&n.to);
                    }
                }
            }
        }
    }
    found
}

fn asks(n: &Need) -> String {
    match n.asked.as_str() {
        "" => " (asks for no version)".into(),
        a if a != n.version => format!(" (asks for {a})"),
        _ => String::new(),
    }
}

fn why(build: &Build, asked: &Asked, named: &Named) -> Result<Value> {
    let all = uses(build);
    let wanted: Vec<Library> = all.keys().copied().filter(|(name, _)| asked.wants(name)).collect();
    if wanted.is_empty() {
        if let Some((name, why)) = build.failed.iter().find(|(name, _)| asked.wants(name) || name.rsplit_once(':').is_some_and(|(n, _)| asked.wants(n))) {
            return Err(Error::not_found(format!("the build names {name}, but it was not found: {}", why.lines().next().unwrap_or(""))));
        }
        return Err(Error::not_found(format!("the build uses no library `{}`", asked.pattern.as_deref().unwrap_or(""))));
    }
    let graphs = graphs(build);
    let (mut parts, mut data) = (Vec::new(), Vec::new());
    let shown = if asked.all { wanted.len() } else { 10 };
    for library in wanted.iter().take(shown) {
        let mut lines = vec![format!("{} {}", library.0, library.1)];
        let (through, mut ways): (Vec<_>, Vec<_>) = paths(&graphs, *library).into_iter().partition(|(path, _)| path.iter().any(|n| module_name(n).is_some()));
        ways.sort_by_key(|(path, _)| path.len());
        // How it comes to the other module is told for that one.
        let mut modules: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (path, (who, _)) in &through {
            modules.entry(path.iter().rev().find_map(|n| module_name(n)).unwrap_or("")).or_default().extend(who);
        }
        let most = if asked.all { ways.len() } else { 12 };
        for (path, (modules, scopes_of)) in ways.iter().take(most) {
            let who = format!("{} ({})", joined(modules.iter().copied()), scopes(scopes_of).join(", "));
            let last = path[path.len() - 1];
            if path.len() == 1 {
                let at = named.place(&last.to).map_or(String::new(), |p| format!(", in {}", p.shown));
                lines.push(format!("  {who}: named by the build{at}{}", asks(last)));
            } else {
                let way: Vec<String> = path[..path.len() - 1].iter().map(|n| format!("{} {}", n.to, n.version)).collect();
                lines.push(format!("  {who}: {}{}", way.join(" > "), asks(last)));
            }
        }
        for (path, (modules, scopes_of)) in ways.iter().chain(&through) {
            data.push(json!({"name": library.0, "version": library.1, "modules": modules, "scopes": scopes_of, "path": path.iter().map(|n| json!({"name": n.to, "version": n.version, "asked": n.asked})).collect::<Vec<_>>()}));
        }
        if ways.len() > most {
            lines.push(format!("  … and {} more ways; --all shows them", ways.len() - most));
        }
        lines.extend(modules.iter().map(|(of, who)| format!("  {}: through the module {}", joined(who.iter().copied()), joined([*of]))));
        parts.push(lines.join("\n"));
    }
    if wanted.len() > shown {
        let more: Vec<String> = wanted[shown..].iter().take(20).map(|(n, v)| format!("{n} {v}")).collect();
        parts.push(format!("{} more fit: {}", wanted.len() - shown, more.join(", ")));
    }
    Ok(json!({"ok": true, "text": parts.join("\n"), "data": data}))
}

/// `major`, `minor` or `patch`.
fn step(old: &str, new: &str) -> &'static str {
    let numbers = |v: &str| v.split(|c: char| !c.is_ascii_digit()).map(|n| n.parse::<u64>().unwrap_or(0)).chain([0, 0]).take(2).collect::<Vec<_>>();
    let (old, new) = (numbers(old), numbers(new));
    if old[0] != new[0] {
        "major"
    } else if old[1] != new[1] {
        "minor"
    } else {
        "patch"
    }
}

fn outdated(build: &Build, asked: &Asked, named: &Named) -> Value {
    let used = uses(build);
    let mut rows: Vec<(String, String, &str, Option<Place>, bool)> = Vec::new();
    let mut looked = 0;
    for ((name, version), (newest, plugin)) in &build.newest {
        // With `--module` only what that one uses.
        if !asked.wants(name) || asked.module.is_some() && !used.contains_key(&(name.as_str(), version.as_str())) {
            continue;
        }
        looked += 1;
        if compare(newest, version).is_gt() {
            let shown = if *plugin { plugin_name(name) } else { name };
            rows.push((shown.to_owned(), format!("{version} -> {newest}"), step(version, newest), named.place(name), *plugin));
        }
    }
    let line = |(name, change, step, place, plugin): &(String, String, &str, Option<Place>, bool)| {
        let at = place.as_ref().map_or(String::new(), |p| format!("  {}", p.shown));
        format!("  {name} {change}  {step}{}{at}", if *plugin { ", plugin" } else { "" })
    };
    let (here, elsewhere): (Vec<_>, Vec<_>) = rows.iter().partition(|r| r.3.is_some());
    let mut parts = Vec::new();
    if !here.is_empty() {
        parts.push(cut(&here.iter().map(|r| line(r)).collect::<Vec<_>>(), asked.all));
    }
    if !elsewhere.is_empty() {
        parts.push(format!("in no build file by this name, so a plugin or a script adds them:\n{}", cut(&elsewhere.iter().map(|r| line(r)).collect::<Vec<_>>(), asked.all)));
    }
    parts.push(match rows.len() {
        0 => format!("nothing newer for {} that the build names", count(looked, "library or plugin", "libraries and plugins")),
        n => format!("{n} of {} that the build names have a newer version; previews don't count", count(looked, "library or plugin", "libraries and plugins")),
    });
    let data: Vec<Value> = rows.iter().map(|(name, change, step, place, plugin)| {
        let (version, newest) = change.split_once(" -> ").unwrap_or((change, ""));
        json!({"name": name, "version": version, "newest": newest, "step": step, "plugin": plugin, "file": place.as_ref().map(|p| &p.file), "line": place.as_ref().map(|p| p.line)})
    }).collect();
    json!({"ok": true, "text": parts.join("\n\n"), "data": data})
}

fn audit(build: &Build, asked: &Asked, named: &Named) -> Result<Value> {
    let all = uses(build);
    let checked: Vec<(&Library, &Use)> = all.iter().filter(|((name, _), u)| asked.wants(name) && (asked.plugins || u.scopes.iter().any(|s| *s != "plugin"))).collect();
    let Known { reports, old } = advisories::about(&checked.iter().map(|((name, _), _)| *name).collect::<HashSet<_>>())?;
    let mut found: Vec<(&Library, &Use, Vec<&Advisory>)> = Vec::new();
    for (library, u) in &checked {
        let mut of: Vec<&Advisory> = reports.get(library.0).into_iter().flatten().filter(|a| a.weight() >= asked.severity && a.of(library.1).is_some()).collect();
        if !of.is_empty() {
            of.sort_by(|a, b| b.weight().cmp(&a.weight()).then_with(|| b.name().cmp(a.name())));
            found.push((library, u, of));
        }
    }
    found.sort_by_key(|(_, _, of)| std::cmp::Reverse(of[0].weight()));
    let graphs = graphs(build);
    let (mut parts, mut data) = (Vec::new(), Vec::new());
    let shown = if asked.all { found.len() } else { 20 };
    for (n, (library, u, of)) in found.iter().enumerate() {
        let fixes: Vec<Option<&str>> = of.iter().map(|a| a.of(library.1).and_then(|r| r.fixed.as_deref())).collect();
        // Guava has two releases of each version, and a report names one of them.
        let fixed = fixes.iter().flatten().copied().max_by(|a, b| compare(a, b)).map(|f| if library.1.ends_with("-jre") { f.replace("-android", "-jre") } else { f.to_owned() });
        let open = fixes.iter().filter(|f| f.is_none()).count();
        let ways = paths(&graphs, **library);
        let shortest = ways.iter().min_by_key(|(path, _)| path.len());
        let place = named.place(library.0).filter(|_| !u.direct.is_empty());
        data.push(json!({
            "name": library.0, "version": library.1, "fixed": fixed, "scopes": u.scopes,
            "through": shortest.map(|(path, _)| path.iter().map(|n| n.to.as_str()).collect::<Vec<_>>()),
            "file": place.as_ref().map(|p| &p.file), "line": place.as_ref().map(|p| p.line),
            "vulnerabilities": of.iter().map(|a| json!({"id": a.id, "cve": a.cve, "severity": a.severity, "summary": a.summary, "fixed": a.of(library.1).and_then(|r| r.fixed.as_deref())})).collect::<Vec<_>>(),
        }));
        if n >= shown {
            continue;
        }
        let fix = match (&fixed, open) {
            (Some(f), 0) => format!("fixed in {f}"),
            (Some(f), n) => format!("fixed in {f}, but {n} of {} have no fix", of.len()),
            (None, _) => "no fix yet".into(),
        };
        let mut lines = vec![format!("{} {}: {fix}", library.0, library.1)];
        let printed = if asked.all { of.len() } else { 8 };
        for a in of.iter().take(printed) {
            lines.push(format!("  {} {}: {}", a.name(), if a.severity.is_empty() { "unrated" } else { &a.severity }, a.summary));
        }
        if of.len() > printed {
            lines.push(format!("  … and {} more; --all shows them", of.len() - printed));
        }
        if let Some((path, (modules, scopes_of))) = shortest {
            let who = format!("{} ({})", joined(modules.iter().copied()), scopes(scopes_of).join(", "));
            let how = match (&place, path.len()) {
                (Some(p), _) => format!("named in {}", p.shown),
                (None, 1) => "named by the build".into(),
                _ => format!("through {}", path[..path.len() - 1].iter().map(|n| format!("{} {}", n.to, n.version).trim_end().to_owned()).collect::<Vec<_>>().join(" > ")),
            };
            lines.push(format!("  used by {who}, {how}"));
        }
        parts.push(lines.join("\n"));
    }
    if found.len() > shown {
        parts.push(format!("… and {} more libraries; --all shows them", found.len() - shown));
    }
    let of_plugins = if asked.plugins || !all.values().any(|u| u.scopes.contains("plugin")) { "" } else { "; --plugins checks those of the build's plugins too" };
    parts.push(match found.len() {
        0 => format!("no known vulnerability in {}{of_plugins}", count(checked.len(), "library", "libraries")),
        n => format!("{n} of {} have known vulnerabilities{of_plugins}", count(checked.len(), "library", "libraries")),
    });
    parts.extend(old.map(|o| format!("note: {o}")));
    Ok(json!({"ok": found.is_empty(), "text": parts.join("\n\n"), "data": data}))
}

fn output(c: &mut Command, ws: &Workspace, asked: &Asked) -> Result<(bool, String)> {
    c.args(&asked.build).current_dir(&ws.root).stdin(Stdio::null()).env("NO_COLOR", "1").env("TERM", "dumb");
    let out = c.output().map_err(|e| Error::io(c.get_program().display(), e))?;
    Ok((out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))))
}

fn failed(output: &str) -> Error {
    let lines = output.lines().filter(|l| !l.starts_with("Picked up ") && !l.trim().is_empty() && !l.starts_with("[INFO]"));
    // What follows is advice about the build tool.
    let shown: Vec<&str> = lines.take_while(|l| !l.starts_with("* Try:") && !l.contains("[Help 1]")).take(TAIL).collect();
    Error::new(Kind::Internal, format!("the build can't tell its libraries:\n{}", shown.join("\n")))
}

fn gradle(ws: &Workspace, question: Question, asked: &Asked) -> Result<Build> {
    if !is_gradle(&ws.root) {
        return Err(Error::usage("this needs a Gradle or Maven build in the project's root"));
    }
    let scratch = Scratch::new("libraries")?;
    let (script, lines) = (scratch.0.join("libraries.gradle"), scratch.0.join("libraries.jsonl"));
    let path = lines.display().to_string().replace('\\', "/").replace('\'', "\\'");
    let text = SCRIPT.replace("@OUTPUT@", &path).replace("@OUTDATED@", if question == Question::Outdated { "true" } else { "false" });
    std::fs::write(&script, text).map_err(|e| Error::io(script.display(), e))?;
    let mut c = crate::platform::command(&affected::gradle(ws), Some(&ws.root));
    c.arg("--init-script").arg(&script).args(["--console=plain", "-q", "--continue", "--no-configuration-cache", "-Dorg.gradle.daemon.idletimeout=600000", "-Dorg.gradle.configureondemand=false", "semadexLibraries"]);
    let (ok, said) = output(&mut c, ws, asked)?;
    let text = std::fs::read_to_string(&lines).unwrap_or_default();
    // A build without any library writes nothing.
    if text.is_empty() && !ok {
        return Err(failed(&said));
    }
    Ok(of_gradle(&text))
}

fn of_gradle(text: &str) -> Build {
    let mut b = Build::default();
    for v in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
        if let Some(name) = v["newest"].as_str() {
            if let Some(found) = v["found"].as_str() {
                b.newest.insert((name.into(), s("version")), (found.into(), v["plugin"] == true));
            }
        } else if v["failed"].is_string() {
            b.failed.insert(s("to"), s("failed"));
        } else {
            b.needs.push(Need { module: s("module"), scope: s("scope"), from: s("from"), to: s("to"), version: s("version"), asked: s("asked") });
        }
    }
    b
}

fn maven(ws: &Workspace, question: Question, asked: &Asked) -> Result<Build> {
    let mut c = crate::platform::command(&affected::maven(ws), Some(&ws.root));
    let (ok, said) = output(c.args(["-B", "--fail-at-end", "dependency:tree", "-DoutputType=tgf"]), ws, asked)?;
    let mut build = of_maven(&said);
    if !ok && build.needs.is_empty() {
        return Err(failed(&said));
    }
    if question == Question::Outdated {
        let mut c = crate::platform::command(&affected::maven(ws), Some(&ws.root));
        let plugin = "org.codehaus.mojo:versions-maven-plugin";
        c.args(["-B", "--fail-at-end", &format!("{plugin}:display-dependency-updates"), &format!("{plugin}:display-plugin-updates"), &format!("-Dmaven.version.ignore={UNSTABLE}")]);
        let (ok, said) = output(&mut c, ws, asked)?;
        build.newest = updates(&said);
        if !ok && build.newest.is_empty() {
            return Err(failed(&said));
        }
        // What has no update is only counted.
        let up_to_date: Vec<_> = build.needs.iter().filter(|n| n.from.is_empty() && !n.version.is_empty()).map(|n| (n.to.clone(), n.version.clone())).collect();
        for (name, version) in up_to_date {
            build.newest.entry((name, version.clone())).or_insert((version, false));
        }
    }
    Ok(build)
}

/// The graphs that `dependency:tree` prints for the modules: nodes, `#`, and what needs what.
fn of_maven(said: &str) -> Build {
    let mut b = Build::default();
    let mut nodes: HashMap<&str, (String, String)> = HashMap::new();
    let (mut module, mut root) = (String::new(), "");
    let mut own: HashSet<String> = HashSet::new();
    for line in said.lines() {
        let line = line.strip_prefix("[INFO] ").unwrap_or(line).trim();
        if line.starts_with("--- ") {
            if let Some((_, m)) = line.trim_end_matches(" ---").rsplit_once(" @ ") {
                module = m.to_owned();
            }
            nodes.clear();
            root = "";
            continue;
        }
        let Some((id, rest)) = line.split_once(' ').filter(|(id, _)| id.bytes().all(|c| c.is_ascii_digit())) else { continue };
        if let Some((from, (to, scope))) = nodes.get(id).cloned().zip(rest.split_once(' ')).filter(|(_, (to, _))| nodes.contains_key(to)) {
            let (name, version) = nodes[to].clone();
            b.needs.push(Need { module: module.clone(), scope: scope.into(), from: if id == root { String::new() } else { from.0 }, to: name, asked: version.clone(), version });
            continue;
        }
        // group:artifact:type[:classifier]:version[:scope]
        let parts: Vec<&str> = rest.split_whitespace().next().unwrap_or("").split(':').collect();
        let is_root = nodes.is_empty();
        let version = match (is_root, parts.len()) {
            (true, 4..) => parts[parts.len() - 1],
            (false, 5..) => parts[parts.len() - 2],
            _ => continue,
        };
        let name = format!("{}:{}", parts[0], parts[1]);
        if is_root {
            root = id;
            own.insert(name.clone());
        }
        nodes.insert(id, (name, version.to_owned()));
    }
    // Another module is no library.
    for n in b.needs.iter_mut().filter(|n| own.contains(&n.to)) {
        n.version.clear();
    }
    b
}

/// `  group:artifact ..... 1.0 -> 2.0`, where a long name has the versions on the next line.
fn updates(said: &str) -> BTreeMap<(String, String), (String, bool)> {
    let mut all: BTreeMap<(String, String), (String, bool)> = BTreeMap::new();
    let (mut plugins, mut name) = (false, "");
    for line in said.lines() {
        let line = line.strip_prefix("[INFO] ").unwrap_or(line);
        if line.starts_with("--- ") {
            plugins = line.contains("display-plugin-updates");
        }
        let words: Vec<&str> = line.split_whitespace().filter(|w| !w.bytes().all(|c| c == b'.')).collect();
        let versions = match words[..] {
            [n, old, "->", new] => {
                name = n;
                Some((old, new))
            }
            [old, "->", new] if !name.is_empty() => Some((old, new)),
            [n] if line.starts_with("  ") => {
                name = n;
                None
            }
            _ => None,
        };
        if let Some((old, new)) = versions {
            let full = if name.contains(':') { name.to_owned() } else { format!("org.apache.maven.plugins:{name}") };
            let known = all.entry((full, old.into())).or_insert((new.into(), plugins));
            // For plugins each version of Maven has its own.
            if compare(new, &known.0).is_gt() {
                known.0 = new.into();
            }
        }
    }
    all
}

/// Where a build file gives a library its version.
#[derive(Debug, Clone, PartialEq)]
struct Place {
    file: String,
    line: usize,
    shown: String,
}

/// The files of the build.
struct Named(Vec<(String, String)>);

impl Named {
    fn read(root: &Path) -> Named {
        let is_build = |p: &Path| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name == "pom.xml" || name.ends_with(".gradle") || name.ends_with(".gradle.kts") || name.ends_with(".versions.toml") || name == "gradle.properties" || name.ends_with(".kt") && p.components().any(|c| c.as_os_str() == "buildSrc")
        };
        let mut files: Vec<PathBuf> = session::walk(root, is_build);
        // A catalog is what a build script refers to.
        files.sort_by_key(|p| (p.extension().is_none_or(|e| e != "toml"), p.components().count(), p.clone()));
        Named(files.into_iter().filter_map(|p| Some((p.strip_prefix(root).unwrap_or(&p).display().to_string(), session::read(&p).ok()?))).collect())
    }

    fn place(&self, library: &str) -> Option<Place> {
        let (group, artifact) = library.split_once(':')?;
        let plugin = Some(plugin_name(library)).filter(|p| *p != library);
        self.0.iter().find_map(|(file, text)| {
            let line = if file.ends_with(".toml") {
                in_catalog(text, group, artifact, plugin)
            } else if file.ends_with("pom.xml") {
                self.in_pom(text, group, artifact)
            } else {
                in_script(text, library, plugin)
            }?;
            Some(match line {
                Line::Here(line) => Place { file: file.clone(), line, shown: format!("{file}:{line}") },
                Line::Property(file, line) => Place { shown: format!("{file}:{line}"), file, line },
            })
        })
    }

    fn in_pom(&self, text: &str, group: &str, artifact: &str) -> Option<Line> {
        let tag = format!("<artifactId>{artifact}</artifactId>");
        let lines: Vec<&str> = text.lines().collect();
        let mut without_version = None;
        for (at, _) in text.match_indices(&tag) {
            // The element around it.
            let start = ["<dependency>", "<plugin>", "<path>", "<parent>", "<extension>"].iter().filter_map(|t| text[..at].rfind(t)).max().unwrap_or(0);
            let end = ["</dependency>", "</plugin>", "</path>", "</parent>", "</extension>"].iter().filter_map(|t| text[at..].find(t)).min().map_or(text.len(), |n| at + n);
            let own = &text[start..end];
            if !own.contains(&format!("<groupId>{group}</groupId>")) && !(group == "org.apache.maven.plugins" && !own.contains("<groupId>")) {
                continue;
            }
            let line_of = |offset: usize| text[..offset].matches('\n').count() + 1;
            let Some(v) = own.find("<version>") else {
                without_version = without_version.or(Some(line_of(at)));
                continue;
            };
            let version = own[v + 9..].split('<').next().unwrap_or("").trim();
            if let Some(property) = version.strip_prefix("${").and_then(|p| p.strip_suffix('}')) {
                let set = format!("<{property}>");
                let found = self.0.iter().filter(|(f, _)| f.ends_with("pom.xml")).find_map(|(f, t)| Some((f.clone(), t.lines().position(|l| l.contains(&set))? + 1)));
                if let Some((file, line)) = found {
                    return Some(Line::Property(file, line));
                }
            }
            return Some(Line::Here(line_of(start + v)));
        }
        // A parent or `dependencyManagement` may have the version.
        without_version.filter(|n| *n <= lines.len()).map(Line::Here)
    }
}

enum Line {
    Here(usize),
    /// Of another file.
    Property(String, usize),
}

fn in_script(text: &str, library: &str, plugin: Option<&str>) -> Option<Line> {
    let quoted = |l: &str, s: &str| ['"', '\''].iter().any(|q| l.contains(&format!("{q}{s}{q}")));
    let kotlin = plugin.and_then(|p| p.strip_prefix("org.jetbrains.kotlin."));
    let is_it = |l: &str| {
        let code = l.trim_start();
        !code.starts_with("//")
            && match plugin {
                Some(p) => (code.contains("id") && quoted(l, p) || kotlin.is_some_and(|k| code.contains("kotlin(") && quoted(l, k))) && l.contains("version"),
                None => l.match_indices(library).any(|(at, _)| {
                    let (before, after) = (l[..at].chars().next_back(), l[at + library.len()..].chars().next());
                    matches!(before, Some('"' | '\'')) && matches!(after, Some('"' | '\'' | ':'))
                }),
            }
    };
    text.lines().position(is_it).map(|n| Line::Here(n + 1))
}

/// The line with the version, which other entries may share.
fn in_catalog(text: &str, group: &str, artifact: &str, plugin: Option<&str>) -> Option<Line> {
    let flat = |l: &str| l.split('#').next().unwrap_or("").replace([' ', '\t'], "").replace('\'', "\"");
    let library = format!("{group}:{artifact}");
    let is_it = |l: &str| {
        let l = flat(l);
        match plugin {
            Some(p) => l.contains(&format!("id=\"{p}\"")) || l.contains(&format!("=\"{p}:")),
            None => l.contains(&format!("module=\"{library}\"")) || l.contains(&format!("=\"{library}:")) || l.contains(&format!("group=\"{group}\"")) && l.contains(&format!("name=\"{artifact}\"")),
        }
    };
    let at = text.lines().position(is_it)?;
    let line = flat(text.lines().nth(at)?);
    let named = line.split_once("version.ref=\"").or_else(|| line.split_once("version={ref=\"")).and_then(|(_, r)| r.split('"').next());
    let version = named.and_then(|name| {
        let start = text.lines().position(|l| flat(l) == "[versions]")?;
        let set = format!("{name}=");
        Some(start + text.lines().skip(start).position(|l| flat(l).starts_with(&set))?)
    });
    Some(Line::Here(version.unwrap_or(at) + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(module: &str, scope: &str, from: &str, to: &str, version: &str, asked: &str) -> Need {
        Need { module: module.into(), scope: scope.into(), from: from.into(), to: to.into(), version: version.into(), asked: asked.into() }
    }

    fn build() -> Build {
        let needs = vec![
            need(":app", "compile", "", "project :core", "", ""),
            need(":app", "compile", "project :core", "a:http", "2.0", "2.0"),
            need(":app", "compile", "a:http", "b:json", "1.5", "1.2"),
            need(":app", "runtime", "", "a:http", "2.0", "2.0"),
            need(":app", "runtime", "a:http", "b:json", "1.5", "1.2"),
            need(":core", "compile", "", "a:http", "2.0", "2.0"),
            need(":core", "compile", "a:http", "b:json", "1.5", "1.2"),
            need(":core", "test", "", "t:unit", "4", "4"),
            need(":", "plugin", "", "k.jvm:k.jvm.gradle.plugin", "2.1", "2.1"),
            need(":", "plugin", "k.jvm:k.jvm.gradle.plugin", "k:tools", "2.1", "2.1"),
        ];
        Build { needs, ..Build::default() }
    }

    fn files(all: &[(&str, &str)]) -> Named {
        Named(all.iter().map(|(f, t)| ((*f).to_owned(), (*t).to_owned())).collect())
    }

    fn text(v: &Value) -> &str {
        v["text"].as_str().unwrap()
    }

    #[test]
    fn libraries_that_were_not_found_are_in_every_answer() {
        let failed = BTreeMap::from([("a:b".to_owned(), "no such version".to_owned())]);
        let (mut list, mut one) = (json!([{"name": "c:d"}]), json!({"paths": []}));
        with_failed(&mut list, &failed);
        with_failed(&mut one, &failed);
        assert_eq!(list, json!([{"name": "c:d"}, {"name": "a:b", "not_found": "no such version"}]));
        assert_eq!(one["not_found"]["a:b"], json!("no such version"));
    }

    #[test]
    fn what_a_build_names_comes_before_what_that_brings() {
        let v = packages(&build(), &Asked::default());
        assert_eq!(text(&v), "named by the build:\n  a:http 2.0  compile  app, core\n  t:unit 4  test  core\n\nbrought by others:\n  b:json 1.5  compile\n\nplugins of the build:\n  k.jvm 2.1\n\n3 libraries, 2 of them named by the build; plugins bring 1 more (--plugins)");
    }

    #[test]
    fn each_way_to_a_library_is_told_once() {
        let named = files(&[("core/build.gradle.kts", "dependencies {\n    api(\"a:http:2.0\")\n}\n")]);
        let ask = |pattern: &str| why(&build(), &Asked { pattern: Some(pattern.into()), ..Asked::default() }, &named).map(|v| text(&v).to_owned());
        assert_eq!(ask("json").unwrap(), "b:json 1.5\n  app, core (compile): a:http 2.0 (asks for 1.2)\n  app: through the module core");
        assert!(ask("a:http").unwrap().contains("app, core (compile): named by the build, in core/build.gradle.kts:2"));
        assert_eq!(ask("gson").unwrap_err().kind, Kind::NotFound);
    }

    #[test]
    fn maven_prints_a_graph_for_each_module() {
        let said = "[INFO] --- dependency:3.7.0:tree (default-cli) @ core ---\n[INFO] 1 t:core:jar:1\n[INFO] 2 a:b:jar:2.5:compile\n[INFO] 3 a:c:jar:tests:1.0:test\n[INFO] #\n[INFO] 1 2 compile\n[INFO] 2 3 test\n[INFO] --- maven-dependency-plugin:2.8:tree (default-cli) @ app ---\n[INFO] 7 t:app:jar:1\n[INFO] 8 t:core:jar:1:compile\n[INFO] #\n[INFO] 7 8 compile\n[INFO] BUILD SUCCESS\n";
        assert_eq!(of_maven(said).needs, [need("core", "compile", "", "a:b", "2.5", "2.5"), need("core", "test", "a:b", "a:c", "1.0", "1.0"), need("app", "compile", "", "t:core", "", "1")]);
    }

    #[test]
    fn updates_of_maven_are_read_from_its_list() {
        let said = "[INFO] --- versions:2.26.0:display-dependency-updates (default-cli) @ app ---\n[INFO]   a:b ................ 1.0 -> 1.1\n[INFO]   a.long:name ....\n[INFO]                 2.0 -> 3.0\n[INFO] --- versions:2.26.0:display-plugin-updates (default-cli) @ app ---\n[INFO]   maven-jar-plugin ... 3.0 -> 3.2\n[INFO]   maven-jar-plugin ... 3.0 -> 3.4\n[INFO]   maven-jar-plugin ... 3.0 -> 2.6\n";
        let all: Vec<String> = updates(said).into_iter().map(|((n, v), (to, p))| format!("{n} {v} {to} {p}")).collect();
        assert_eq!(all, ["a.long:name 2.0 3.0 false", "a:b 1.0 1.1 false", "org.apache.maven.plugins:maven-jar-plugin 3.0 3.4 true"]);
    }

    #[test]
    fn the_line_with_the_version_is_found() {
        let catalog = "[versions]\n# HTTP\nhttp = \"2.0\"\nkotlin = \"2.1\"\n[libraries]\nhttp-client = { module = \"a:http\", version.ref = \"http\" }\njson = { group = \"b\", name = \"json\", version = \"1.2\" }\nunit = 't:unit:4'\n[plugins]\nkotlin-jvm = { id = \"k.jvm\", version.ref = \"kotlin\" }\n";
        let script = "plugins {\n    id(\"z.app\") version \"1\"\n    kotlin(\"jvm\") version \"2.1\"\n}\n// \"c:old:1\"\nimplementation 'c:old:2'\nimplementation(\"c:older:2\")\n";
        let root = "<project>\n<properties>\n<x.version>1</x.version>\n</properties>\n</project>";
        let pom = "<project>\n<dependency>\n<groupId>m</groupId>\n<artifactId>x</artifactId>\n<version>${x.version}</version>\n</dependency>\n<dependency><groupId>m</groupId>\n<artifactId>y</artifactId>\n<version>3</version></dependency>\n<plugin><artifactId>maven-jar-plugin</artifactId>\n<version>3</version></plugin>\n</project>";
        let named = files(&[("gradle/libs.versions.toml", catalog), ("build.gradle.kts", script), ("pom.xml", root), ("app/pom.xml", pom)]);
        let at = |library: &str| named.place(library).map(|p| p.shown);
        let is = |place: &str| Some(place.to_owned());
        assert_eq!([at("a:http"), at("b:json"), at("t:unit"), at("k.jvm:k.jvm.gradle.plugin")], ["gradle/libs.versions.toml:3", "gradle/libs.versions.toml:7", "gradle/libs.versions.toml:8", "gradle/libs.versions.toml:4"].map(is));
        assert_eq!([at("c:old"), at("z.app:z.app.gradle.plugin"), at("org.jetbrains.kotlin.jvm:org.jetbrains.kotlin.jvm.gradle.plugin")], ["build.gradle.kts:6", "build.gradle.kts:2", "build.gradle.kts:3"].map(is));
        assert_eq!([at("m:x"), at("m:y"), at("org.apache.maven.plugins:maven-jar-plugin")], ["pom.xml:3", "app/pom.xml:9", "app/pom.xml:11"].map(is));
        assert_eq!(at("c:unknown"), None);
    }

    #[test]
    fn only_newer_versions_are_named() {
        let mut b = build();
        b.newest = BTreeMap::from([(("a:http".into(), "2.0".into()), ("3.1".into(), false)), (("t:unit".into(), "4".into()), ("4".into(), false)), (("k.jvm:k.jvm.gradle.plugin".into(), "2.1".into()), ("2.1.10".into(), true))]);
        let named = files(&[("build.gradle", "dependencies {\n  api 'a:http:2.0'\n}\n")]);
        let v = outdated(&b, &Asked::default(), &named);
        assert_eq!(text(&v), "  a:http 2.0 -> 3.1  major  build.gradle:2\n\nin no build file by this name, so a plugin or a script adds them:\n  k.jvm 2.1 -> 2.1.10  patch, plugin\n\n2 of 3 libraries and plugins that the build names have a newer version; previews don't count");
        let of_core = outdated(&b, &Asked { pattern: Some("unit".into()), ..Asked::default() }, &named);
        assert_eq!(text(&of_core), "nothing newer for 1 library or plugin that the build names");
    }
}
