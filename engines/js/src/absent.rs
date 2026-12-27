//! Packages that a `package.json` lists but that are not installed or built. Each gives an error at
//! every import and more at all that is made with it, none of which the code is to blame for. One
//! note says it instead.

use crate::Engine;
use crate::manifests::Repository;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// Whether `prisma generate` has not been run.
    prisma: bool,
    /// Whether the config is made of one in a missing package.
    options: bool,
    /// Whether types are missing that only bring names along.
    globals: bool,
    /// Whether some are seen as their sources.
    sources: bool,
    /// A config that the one here is made of and that a tool writes, `.nuxt/tsconfig.json`.
    config: Option<String>,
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
    matches!(code, 7005 | 7006 | 7019 | 7022 | 7023 | 7024 | 7026 | 7031 | 7034 | 7053 | 2347 | 2503 | 2580..=2584 | 2591..=2593 | 2867 | 2868 | 2875)
}

/// Whether Node or a browser has a name, which the settings of a missing package may bring in.
fn is_of_a_platform(name: &str) -> bool {
    const NAMES: [&str; 79] = ["gc", "__DEV__", "chrome", "browser", "awslambda", "context", "specify", "xdescribe", "xcontext", "xit", "xtest", "fdescribe", "fit", "$state", "$derived", "$effect", "$props", "$bindable", "$inspect", "$host", "URL", "URLSearchParams", "URLPattern", "setTimeout", "clearTimeout", "setInterval", "clearInterval", "setImmediate", "clearImmediate", "queueMicrotask", "structuredClone", "fetch", "Request", "Response", "RequestInit", "ResponseInit", "Headers", "FormData", "Blob", "File", "AbortSignal", "AbortController", "performance", "crypto", "global", "window", "document", "navigator", "location", "localStorage", "sessionStorage", "define", "WebSocket", "TextEncoder", "TextDecoder", "ReadableStream", "atob", "btoa", "describe", "it", "test", "NodeModule", "onTestFinished", "console", "expect", "expectTypeOf", "assertType", "assert", "chai", "vi", "vitest", "jest", "suite", "beforeEach", "afterEach", "beforeAll", "afterAll", "before", "after"];
    NAMES.contains(&name) || crate::refactor::plain::BROUGHT.contains(&name) || crate::libraries::is_of_a_page(name) || ["HTML", "SVG", "DOM", "XML", "Event", "Node", "Document", "Element", "Mutation", "Intersection", "Resize"].iter().any(|p| name.starts_with(p)) || name.ends_with("Event") || name == "BufferEncoding"
}

/// Whether an error stays, whatever is missing.
fn is_sure(d: &Value) -> bool {
    if d["data"]["certain"] == true {
        return true;
    }
    match d["code"].as_i64() {
        // Decorators, `satisfies`, and what is void.
        Some(1238 | 1240 | 1241 | 1268 | 1270 | 1345 | 1361 | 1362 | 1360 | 5097) => false,
        Some(1000..2000 | 5000..6100) | None => true,
        // Types that are everywhere come from packages like `@cloudflare/workers-types`.
        Some(2304 | 2552) => crate::uncovered::is_certain(d) && !d["message"].as_str().and_then(|m| m.split('\'').nth(1)).is_some_and(|n| is_of_a_platform(n) || n.starts_with(|c: char| c.is_ascii_uppercase())),
        // `export * from` a package that is missing may have the name of these.
        Some(2305 | 2614 | 2724) => false,
        Some(2307) => crate::uncovered::is_certain(d),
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

/// Whether a package further up is the one that is wanted. A sample lists an older one.
fn fits(at: &Path, wanted: &Value) -> bool {
    let json: Value = std::fs::read(at.join("package.json")).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
    let (Some(wanted), Some(version)) = (wanted.as_str().and_then(crate::manifests::range_of), json["version"].as_str().and_then(|v| semver::Version::parse(v).ok())) else { return true };
    !version.pre.is_empty() || wanted.iter().any(|r| r.matches(&version))
}

fn look(root: &Path, dir: &Path) -> Absent {
    let mut out = Absent { dir: dir.to_owned(), ..Absent::default() };
    let json: Value = std::fs::read(dir.join("package.json")).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
    out.name = json["name"].as_str().unwrap_or("").to_owned();
    let configs = std::fs::read_to_string(dir.join("tsconfig.json")).unwrap_or_default();
    let base = configs.split('"').find(|t| t.starts_with('.') && t.ends_with(".json")).and_then(|b| std::fs::read_to_string(dir.join(b)).ok()).unwrap_or_default();
    let as_node = [&configs, &base].iter().any(|t| ["nodenext", "node16", "node18", "node20"].iter().any(|m| t.to_ascii_lowercase().contains(&format!("\"{m}\""))));
    for section in ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"] {
        for (name, wanted) in json[section].as_object().into_iter().flatten() {
            out.listed += 1;
            // Node finds it in any folder above, whether the project has one or not.
            let Some(at) = dir.ancestors().map(|d| d.join("node_modules").join(name)).find(|d| d.exists()).filter(|at| at.starts_with(dir) || fits(at, wanted)) else {
                if !out.missing.contains(name) {
                    out.missing.push(name.clone());
                }
                continue;
            };
            let Ok(real) = at.canonicalize() else { continue };
            if name == "@prisma/client" {
                let types = real.ancestors().nth(2).map(|d| d.join(".prisma/client/index.d.ts"));
                out.prisma = types.and_then(|t| std::fs::read_to_string(t).ok()).is_none_or(|t| t.contains("PrismaClient: any"));
            }
            if real.starts_with(root) && !real.components().any(|c| c.as_os_str() == "node_modules") {
                let json: Value = std::fs::read(real.join("package.json")).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
                let sources = crate::sources::readable(&real, &json);
                out.sources |= sources.is_some();
                let lost = as_node && crate::sources::need_a_bundler(&real, &json);
                let json = sources.unwrap_or(json);
                if lost || is_unbuilt(&real, &json) {
                    out.unbuilt.insert(name.clone(), real);
                }
            }
        }
    }
    let alone = |t: &str| !matches!(t, "node" | "jest" | "mocha" | "jasmine" | "bun") && !["dependencies", "devDependencies", "peerDependencies"].iter().any(|s| json[*s].get(t).is_some());
    out.globals = out.missing.iter().filter_map(|m| m.strip_prefix("@types/")).any(|t| alone(&t.replacen("__", "/", 1)));
    out.sources |= dir.starts_with(root) && crate::sources::readable(dir, &json).is_some();
    out.missing.sort();
    // One that git ignores is not lost, only not made yet.
    let extended = configs.split_once("\"extends\"").map_or("", |c| c.1.split(['}', '{']).next().unwrap_or(""));
    let extended = &extended[..extended.find(']').filter(|_| extended.trim_start_matches([':', ' ']).starts_with('[')).or(extended.find(',')).unwrap_or(extended.len())];
    out.options = extended.split('"').filter_map(package_of).any(|n| out.missing.contains(&n));
    let named = configs.split('"').filter(|t| t.starts_with("./.") && t.ends_with(".json"));
    out.config = named.map(|n| &n[2..]).find(|n| !dir.join(n).exists() && is_ignored(root, &dir.join(n))).map(str::to_owned);
    out
}

/// The command that writes what is missing, as the scripts of a package have it.
fn generator(root: &Path, dir: &Path) -> Option<&'static str> {
    const ALL: [&str; 8] = ["svelte-kit sync", "nuxt prepare", "nuxi prepare", "react-router typegen", "wrangler types", "prisma generate", "graphql-codegen", "next typegen"];
    let text = |d: &Path| std::fs::read_to_string(d.join("package.json")).ok();
    dir.ancestors().take_while(|d| d.starts_with(root)).filter_map(text).find_map(|t| ALL.into_iter().find(|c| t.contains(c)))
}

/// Whether git leaves a file out, which says that a tool makes it.
pub fn is_ignored(root: &Path, file: &Path) -> bool {
    file.ancestors().skip(1).take_while(|d| d.starts_with(root)).map(|d| d.join(".gitignore")).any(|f| f.is_file() && ignore::gitignore::Gitignore::new(f).0.matched_path_or_any_parents(file, false).is_ignore())
}

/// Whether git leaves out this very file, and not all of its kind, as `*.d.ts` beside sources.
fn is_ignored_by_name(root: &Path, file: &Path) -> bool {
    let dirs = file.ancestors().skip(1).take_while(|d| d.starts_with(root)).map(|d| d.join(".gitignore")).filter(|f| f.is_file());
    dirs.into_iter().any(|f| match ignore::gitignore::Gitignore::new(f).0.matched_path_or_any_parents(file, false) {
        ignore::Match::Ignore(g) => !g.original().rsplit('/').next().unwrap_or("").starts_with('*'),
        _ => false,
    })
}

/// What a tool writes for each file or folder: `./$types` and `./+types/root`, or a file that git ignores.
fn is_generated(root: &Path, file: &Path, module: &str) -> bool {
    if !module.starts_with('.') {
        return false;
    }
    let at = file.parent().unwrap_or(file).join(module);
    module.contains("/+types/") || module.ends_with("/$types") || {
        let at = crate::debug::source_map::normal(&at);
        let bare = at.with_extension("");
        let named = |base: &Path| [".ts", ".tsx", ".d.ts"].iter().any(|e| is_ignored_by_name(root, &PathBuf::from(format!("{}{e}", base.display()))));
        is_ignored(root, &at) || named(&at) || at.extension().is_some_and(|e| matches!(e.to_str(), Some("js" | "mjs" | "jsx"))) && named(&bare)
    }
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
    if !problems.iter().any(|d| d["severity"] == 1) || crate::pnp::is_used() || crate::deno::runs(file) {
        return;
    }
    let all = around(e.root(), file);
    // Samples import the package they belong to, which is linked for whoever runs them.
    let is_own = |name: &str| all.iter().any(|a| a.name == name);
    let mut told: Vec<&Arc<Absent>> = Vec::new();
    let mut generated: BTreeSet<String> = BTreeSet::new();
    // What a package builds has names for more than its sources give away.
    let unnamed = |c: i64| matches!(c, 2742 | 2883 | 4000..4130);
    // `import "zx/globals"` brings names along, and so do types that belong to no package, `@types/chrome`.
    let missing = |m: &str| package_of(m).is_some_and(|n| all.iter().any(|a| a.missing.contains(&n)));
    let text = if problems.iter().any(|d| matches!(code(d), 2304 | 2552)) { e.text(&crate::text::uri(file)).unwrap_or_default() } else { String::new() };
    let mut plain = text.lines().filter_map(|l| l.strip_prefix("import ")?.trim().trim_end_matches(';').strip_prefix(['"', '\''])?.strip_suffix(['"', '\'']));
    let imported = plain.any(missing) || all.iter().any(|a| a.globals)
        || problems.iter().any(|d| code(d) == 6053 && d["message"].as_str().and_then(|m| m.split('\'').nth(1)).is_some_and(|m| is_generated(e.root(), file, m)));
    let sources = all.iter().any(|a| a.sources);
    problems.retain(|d| {
        let c = code(d);
        if sources && (unnamed(c) || matches!(c, 1479 | 6059)) || imported && matches!(c, 2304 | 2552) {
            return false;
        }
        let message = d["message"].as_str().unwrap_or("");
        let module = || message.split('\'').nth(1).filter(|_| matches!(c, 2307 | 2882 | 6053));
        let made = || module().filter(|m| is_generated(e.root(), file, m)).and_then(|m| {
            generated.insert(m.to_owned());
            all.first()
        });
        // The options, the names of all files and where `$lib` leads are in it.
        let options = || all.iter().find(|a| a.config.is_some() || a.options).filter(|_| !is_sure(d) || matches!(c, 1259 | 1323 | 1343 | 1378 | 2304 | 2552 | 2307 | 2882 | 5083 | 6053) && !module().is_some_and(|m| m.starts_with('.')));
        let named = || message.split('\'').nth(1).filter(|_| of_module(c) || matches!(c, 2305 | 2614 | 2724)).and_then(|m| package_of(m.trim_matches('"'))).and_then(|name| {
            let types = format!("@types/{}", name.trim_start_matches('@').replace('/', "__"));
            all.iter().find(|a| a.unbuilt.contains_key(&name) || a.missing.contains(&name) || a.missing.contains(&types) || a.prisma && name == "@prisma/client")
        });
        // Without most of what it stands on nothing about types is known.
        let most = || all.iter().find(|a| a.missing.len() > 2 && a.missing.len() * 2 > a.listed || a.missing.len() == a.listed && a.missing.iter().any(|m| m != "typescript")).filter(|_| !is_sure(d));
        let platform = || matches!(c, 2304 | 2552) && message.split('\'').nth(1).is_some_and(is_of_a_platform);
        // `vite/client` and the like say what an import of these is.
        let asset = || module().is_some_and(|m| m.contains('?') || [".css", ".scss", ".sass", ".less", ".svg", ".png", ".jpg", ".webp"].iter().any(|e| m.ends_with(e)));
        let some = || all.iter().find(|a| !a.missing.is_empty() || !a.unbuilt.is_empty() || a.prisma).filter(|_| follows(c) || platform() || asset());
        let cause = options().or_else(made).or_else(named).or_else(most).or_else(some);
        if let Some(a) = cause && !told.iter().any(|t| t.dir == a.dir) {
            told.push(a);
        }
        cause.is_none() && !(c == 2307 && message.split('\'').nth(1).and_then(package_of).is_some_and(|n| is_own(&n)))
    });
    if !generated.is_empty() {
        // What was made with them is unknown, too.
        problems.retain(|d| !follows(code(d)));
        GENERATED.lock().unwrap_or_else(|e| e.into_inner()).extend(generated);
    }
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).extend(told.into_iter().cloned());
}

/// Whether there were files with Flow types since the last time.
static FLOW: AtomicBool = AtomicBool::new(false);

pub fn leave_out_flow() {
    FLOW.store(true, Ordering::Relaxed);
}

static GENERATED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static PENDING: Mutex<Vec<Arc<Absent>>> = Mutex::new(Vec::new());

/// Tells what was left out since the last time, with one note for all that one command installs.
pub fn tell(e: &Engine) {
    if FLOW.swap(false, Ordering::Relaxed) {
        e.note("files with Flow types were not checked: that is another language, with its own `flow check`");
    }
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
    let configs: BTreeSet<String> = all.iter().filter_map(|a| Some(a.dir.join(a.config.as_ref()?).strip_prefix(root).ok()?.display().to_string())).collect();
    let prisma = all.iter().any(|a| a.prisma).then(|| "@prisma/client".to_owned());
    let made: Vec<String> = configs.into_iter().chain(prisma).chain(std::mem::take(&mut *GENERATED.lock().unwrap_or_else(|e| e.into_inner()))).collect();
    if !made.is_empty() {
        let by = all.iter().find_map(|a| generator(root, &a.dir)).map(|c| format!("; `{c}` writes such files")).unwrap_or_default();
        said.push(format!("{} {} written by a tool and not there yet{by}", names(&made.iter().map(String::as_str).collect::<Vec<_>>()), if made.len() == 1 { "is" } else { "are" }));
    }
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
