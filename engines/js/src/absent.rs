//! Packages that a `package.json` lists but that are not installed or built. Each gives an error at
//! every import and more at all that is made with it, none of which the code is to blame for. One
//! note says it instead.

use crate::Engine;
use crate::manifests::Repository;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How long an answer about a folder holds. A check asks for thousands of files.
const FRESH: Duration = Duration::from_secs(3);

/// What a `package.json` lists and nobody finds.
#[derive(Default)]
pub struct Absent {
    dir: PathBuf,
    name: String,
    missing: Vec<String>,
    /// How many packages it lists.
    listed: usize,
    /// Packages of this repository, with their folders.
    unbuilt: BTreeMap<String, PathBuf>,
}

type Kept = HashMap<PathBuf, (Instant, Option<Arc<Absent>>)>;
static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Mutex::default);

/// The name of the package in `@scope/name/file`, unless it is a path or an alias.
fn package_of(module: &str) -> Option<String> {
    let mut parts = module.split('/');
    let first = parts.next().filter(|f| !f.is_empty() && !f.starts_with(['.', '#', '~']) && !f.contains(':'))?;
    if first == "@" { None } else if first.starts_with('@') { Some(format!("{first}/{}", parts.next()?)) } else { Some(first.to_owned()) }
}

/// Follows code that has no types: missing globals, and values that come from what is missing.
fn follows(code: i64) -> bool {
    matches!(code, 7005 | 7006 | 7019 | 7022 | 7023 | 7024 | 7026 | 7031 | 7034 | 7053 | 2503 | 2580..=2584 | 2591..=2593 | 2875)
}

/// Whether Node or a browser has a name, which the settings of a missing package may bring in.
fn is_of_a_platform(name: &str) -> bool {
    const NAMES: [&str; 44] = ["URL", "URLSearchParams", "URLPattern", "setTimeout", "clearTimeout", "setInterval", "clearInterval", "setImmediate", "clearImmediate", "queueMicrotask", "structuredClone", "fetch", "Request", "Response", "RequestInit", "ResponseInit", "Headers", "FormData", "Blob", "File", "AbortSignal", "AbortController", "performance", "crypto", "global", "window", "document", "navigator", "location", "localStorage", "sessionStorage", "define", "WebSocket", "TextEncoder", "TextDecoder", "ReadableStream", "atob", "btoa", "describe", "it", "test", "NodeModule", "onTestFinished", "console"];
    NAMES.contains(&name) || ["HTML", "SVG", "DOM", "XML", "Event", "Node", "Document", "Element", "Mutation", "Intersection", "Resize"].iter().any(|p| name.starts_with(p)) || name.ends_with("Event")
}

/// Whether an error stays, whatever is missing.
fn is_sure(d: &Value) -> bool {
    match d["code"].as_i64() {
        // `satisfies`, and what is void.
        Some(1345 | 1360 | 5097) => false,
        Some(1000..2000 | 5000..6100) | None => true,
        Some(2304 | 2552) => crate::uncovered::is_certain(d) && !d["message"].as_str().and_then(|m| m.split('\'').nth(1)).is_some_and(is_of_a_platform),
        // `export * from` a package that is missing may have the name of a 2305.
        Some(2307 | 2614 | 2724) => crate::uncovered::is_certain(d),
        _ => d["severity"] != 1,
    }
}

fn texts<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter().for_each(|v| texts(v, out)),
        Value::Object(o) => o.values().for_each(|v| texts(v, out)),
        _ => {}
    }
}

/// Whether nothing that a package offers is there.
fn is_unbuilt(dir: &Path, json: &Value) -> bool {
    let mut named = Vec::new();
    ["main", "module", "types", "typings", "exports"].iter().for_each(|k| texts(&json[*k], &mut named));
    named.retain(|n| !n.ends_with("package.json") && !n.ends_with(".css"));
    let there = |n: &str| dir.join(n.split('*').next().unwrap_or("")).exists();
    !named.is_empty() && !named.iter().any(|n| there(n))
}

fn look(root: &Path, dir: &Path) -> Absent {
    let mut out = Absent { dir: dir.to_owned(), ..Absent::default() };
    let json: Value = std::fs::read(dir.join("package.json")).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
    out.name = json["name"].as_str().unwrap_or("").to_owned();
    for section in ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"] {
        for name in json[section].as_object().into_iter().flat_map(|o| o.keys()) {
            out.listed += 1;
            // Node finds it in any folder above, whether the project has one or not.
            let Some(at) = dir.ancestors().map(|d| d.join("node_modules").join(name)).find(|d| d.exists()) else {
                if !out.missing.contains(name) {
                    out.missing.push(name.clone());
                }
                continue;
            };
            let Ok(real) = at.canonicalize() else { continue };
            if real.starts_with(root) && !real.components().any(|c| c.as_os_str() == "node_modules") {
                let json: Value = std::fs::read(real.join("package.json")).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
                if is_unbuilt(&real, &json) {
                    out.unbuilt.insert(name.clone(), real);
                }
            }
        }
    }
    out.missing.sort();
    out
}

/// The nearest `package.json` above a file that lacks something.
fn around(root: &Path, file: &Path) -> Vec<Arc<Absent>> {
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let dirs = file.ancestors().skip(1).take_while(|d| d.starts_with(root));
    let all = dirs.filter_map(|d| {
        if let Some((at, a)) = kept.get(d) && at.elapsed() < FRESH {
            return a.clone();
        }
        let found = d.join("package.json").is_file().then(|| Arc::new(look(root, d)));
        kept.insert(d.to_owned(), (Instant::now(), found.clone()));
        found
    });
    all.collect()
}

fn names(all: &[&str]) -> String {
    let shown: Vec<String> = all.iter().take(3).map(|n| format!("`{n}`")).collect();
    if all.len() > 3 { format!("{} and {} more", shown.join(", "), all.len() - 3) } else { shown.join(", ") }
}

/// Leaves out the errors that packages which aren't there cause.
pub fn forgive(e: &Engine, file: &Path, problems: &mut Vec<Value>) {
    let code = |d: &Value| d["code"].as_i64().unwrap_or(0);
    let of_module = |c: i64| matches!(c, 2307 | 2882 | 7016 | 2792 | 6053 | 2688);
    if !problems.iter().any(|d| d["severity"] == 1) || crate::pnp::is_used() || file.ancestors().any(|d| crate::deno::config_in(d).is_some()) {
        return;
    }
    let all = around(e.root(), file);
    // Samples import the package they belong to, which is linked for whoever runs them.
    let is_own = |name: &str| all.iter().any(|a| a.name == name);
    let mut told: Vec<&Arc<Absent>> = Vec::new();
    problems.retain(|d| {
        let c = code(d);
        let message = d["message"].as_str().unwrap_or("");
        let named = || message.split('\'').nth(1).filter(|_| of_module(c)).and_then(package_of).and_then(|name| {
            let types = format!("@types/{}", name.trim_start_matches('@').replace('/', "__"));
            all.iter().find(|a| a.unbuilt.contains_key(&name) || a.missing.contains(&name) || a.missing.contains(&types))
        });
        // Without most of what it stands on nothing about types is known.
        let most = || all.iter().find(|a| a.missing.len() > 2 && a.missing.len() * 2 > a.listed).filter(|_| !is_sure(d));
        let some = || all.iter().find(|a| !a.missing.is_empty() || !a.unbuilt.is_empty()).filter(|_| follows(c));
        let cause = named().or_else(most).or_else(some);
        if let Some(a) = cause && !told.iter().any(|t| t.dir == a.dir) {
            told.push(a);
        }
        cause.is_none() && !(c == 2307 && message.split('\'').nth(1).and_then(package_of).is_some_and(|n| is_own(&n)))
    });
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).extend(told.into_iter().cloned());
}

static PENDING: Mutex<Vec<Arc<Absent>>> = Mutex::new(Vec::new());

/// Tells what was left out since the last time, with one note for all that one command installs.
pub fn tell(e: &Engine) {
    let mut all = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|e| e.into_inner()));
    all.sort_by(|a, b| a.dir.cmp(&b.dir));
    all.dedup_by(|a, b| a.dir == b.dir);
    if all.is_empty() {
        return;
    }
    let root = e.root();
    let r = Repository::new(root);
    let shown = |d: &Path| d.join("package.json").strip_prefix(root).unwrap_or(d).display().to_string();
    let mut by: BTreeMap<String, Vec<&Absent>> = BTreeMap::new();
    for a in all.iter().filter(|a| !a.missing.is_empty()) {
        // A member of a workspace is installed with all others.
        let own = a.dir.strip_prefix(root).ok().filter(|d| !d.as_os_str().is_empty() && !r.is_member(&a.dir));
        by.entry(own.map(|d| format!("{}:", d.display())).unwrap_or_default()).or_default().push(a);
    }
    let mut said = Vec::new();
    for (at, of) in by {
        let missing: BTreeSet<&str> = of.iter().flat_map(|a| a.missing.iter().map(String::as_str)).collect();
        let missing: Vec<&str> = missing.into_iter().collect();
        let place = if of.len() == 1 { shown(&of[0].dir) } else { format!("{} package.json files", of.len()) };
        let (n, are) = if missing.len() == 1 { ("1 package".to_owned(), "is") } else { (format!("{} packages", missing.len()), "are") };
        said.push(format!("{n} of {place} {are} not installed ({}); `semadex run {at}install` does it", names(&missing)));
    }
    let unbuilt: BTreeSet<&str> = all.iter().flat_map(|a| a.unbuilt.keys().map(String::as_str)).collect();
    let unbuilt: Vec<&str> = unbuilt.into_iter().collect();
    if !unbuilt.is_empty() {
        said.push(format!("{} of this repository {} not built, which others import", names(&unbuilt), if unbuilt.len() == 1 { "is" } else { "are" }));
    }
    // The first ones, where every sample has its own.
    let more = said.len().saturating_sub(5);
    for s in said.into_iter().take(5) {
        e.note(&format!("{s}. Errors that follow from it are left out"));
    }
    if more > 0 {
        e.note(&format!("{more} more folders lack packages in the same way"));
    }
}
