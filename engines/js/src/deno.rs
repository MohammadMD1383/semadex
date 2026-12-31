//! Deno's own module rules. `deno.json` has the names for modules and the options, and modules
//! come from npm, from JSR and from any address. Deno keeps all of them in one cache, under names
//! that say nothing. The file system in `pnp.rs` asks here, and so TypeScript finds each module in
//! some `node_modules`: `npm:zod@3` too is only the name of a package then.

use semver::{Version, VersionReq};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::channel;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

const CONFIGS: [&str; 2] = ["deno.json", "deno.jsonc"];
const SCHEMES: [&str; 4] = ["npm:", "jsr:", "http:", "https:"];

/// Libraries of TypeScript that Deno has with changes.
const REPLACED: [&str; 2] = ["dom", "webworker"];

/// Modules from an address, under names that say where they are from.
static STORE: LazyLock<String> = LazyLock::new(|| format!("{}/deno", crate::pnp::cache_folder()));

/// Deno's own cache.
fn cache() -> PathBuf {
    let var = |n: &str| std::env::var_os(n).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = || var("HOME").unwrap_or_else(std::env::temp_dir);
    var("DENO_DIR").unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            home().join("Library/Caches/deno")
        } else if cfg!(windows) {
            var("LOCALAPPDATA").unwrap_or_else(home).join("deno")
        } else {
            var("XDG_CACHE_HOME").unwrap_or_else(|| home().join(".cache")).join("deno")
        }
    })
}

pub fn config_in(dir: &Path) -> Option<PathBuf> {
    CONFIGS.iter().map(|c| dir.join(c)).find(|c| c.is_file())
}

/// Whether Deno runs a file. Packages for Node have a `deno.json` far above, too, to be published
/// or tried with Deno, and a tsconfig.json of their own.
pub fn runs(file: &Path) -> bool {
    file.ancestors().skip(1).find_map(|d| if d.join("tsconfig.json").is_file() && d.join("package.json").is_file() { Some(false) } else { config_in(d).map(|_| true) }).unwrap_or(false)
}

pub fn is_config(file: &Path) -> bool {
    CONFIGS.iter().any(|c| file.ends_with(c))
}

/// JSON with comments and with commas after the last element.
fn parse(text: &str) -> Option<Value> {
    let text = text.trim_start_matches('\u{feff}');
    let (mut out, mut rest) = (String::with_capacity(text.len()), text);
    while let Some(c) = rest.chars().next() {
        let mut len = c.len_utf8();
        if c == '"' {
            let mut escaped = false;
            let ends = |c| {
                let ends = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                ends
            };
            len = rest[1..].find(ends).map_or(rest.len(), |i| i + 2);
            out.push_str(&rest[..len]);
        } else if rest.starts_with("//") {
            len = rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            len = rest.find("*/").map_or(rest.len(), |i| i + 2);
        } else {
            if matches!(c, '}' | ']') && out.trim_end().ends_with(',') {
                out.truncate(out.trim_end().len() - 1);
            }
            out.push(c);
        }
        rest = &rest[len..];
    }
    serde_json::from_str(&out).ok()
}

pub fn read(file: &Path) -> Option<Value> {
    parse(&std::fs::read_to_string(file).ok()?)
}

fn satisfies(wanted: &str, version: &Version) -> bool {
    wanted.split("||").map(str::trim).any(|part| {
        if matches!(part, "" | "*" | "latest") {
            return true;
        }
        // `>= 1.2 <2` is `>=1.2, <2` here, and `1.2` is not `^1.2`.
        let mut list: Vec<String> = Vec::new();
        for word in part.split_whitespace() {
            match list.last_mut().filter(|l| l.ends_with(['<', '>', '=', '^', '~'])) {
                Some(l) => l.push_str(word),
                None if word.starts_with(|c: char| c.is_ascii_digit()) && !word.contains(['x', 'X', '*']) => list.push(format!("={word}")),
                None => list.push(word.trim_start_matches('v').to_owned()),
            }
        }
        VersionReq::parse(&list.join(", ")).is_ok_and(|r| r.matches(version))
    })
}

/// The version that `npm:a@^1` stands for, of those there are.
fn newest<'a>(wanted: &str, all: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let known = all.filter_map(|v| Some((Version::parse(v.split('_').next()?).ok()?, v)));
    known.filter(|(v, _)| wanted == v.to_string() || satisfies(wanted, v)).max_by(|a, b| a.0.cmp(&b.0)).map(|(_, v)| v)
}

/// `@a/b@1/c` as the name, the version and the rest.
fn split(spec: &str) -> Option<(&str, &str, &str)> {
    let spec = spec.trim_start_matches('/');
    let from = if spec.starts_with('@') { spec.find('/')? + 1 } else { 0 };
    let end = spec[from..].find('/').map_or(spec.len(), |i| from + i);
    let (name, version) = spec[from..end].split_once('@').map_or((&spec[..end], ""), |(n, v)| (&spec[..from + n.len()], v));
    Some((name, version, spec[end..].trim_start_matches('/')))
}

fn join(base: &str, to: &str) -> String {
    if to.contains("://") {
        return to.to_owned();
    }
    let origin = base.find("://").and_then(|i| base[i + 3..].find('/').map(|e| i + 3 + e)).unwrap_or(base.len());
    let dir = if to.starts_with('/') { "" } else { base[origin..].split('?').next().and_then(|p| p.rsplit_once('/')).map_or("", |(d, _)| d) };
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for p in to.split('/') {
        match p {
            "" | "." => {}
            ".." => _ = parts.pop(),
            p => parts.push(p),
        }
    }
    format!("{}/{}", &base[..origin], parts.join("/"))
}

/// What `exports` of a package.json or a deno.json leads to.
fn exported(exports: &Value, inside: &str) -> Option<String> {
    fn chosen(v: &Value, star: &str) -> Option<String> {
        match v {
            Value::String(s) => Some(s.replace('*', star)),
            Value::Array(a) => a.iter().find_map(|v| chosen(v, star)),
            Value::Object(o) => {
                let fits = |k: &str| matches!(k, "types" | "deno" | "import" | "node" | "module-sync" | "default");
                o.iter().filter(|(k, _)| fits(k)).find_map(|(_, v)| chosen(v, star))
            }
            _ => None,
        }
    }
    let key = if inside.is_empty() { ".".to_owned() } else { format!("./{inside}") };
    let Some(map) = exports.as_object().filter(|o| o.keys().any(|k| k.starts_with('.'))) else {
        return if inside.is_empty() { chosen(exports, "") } else { None };
    };
    if let Some(v) = map.get(&key) {
        return chosen(v, "");
    }
    let patterns = map.iter().filter_map(|(k, v)| {
        let (before, after) = k.split_once('*')?;
        let star = key.strip_prefix(before)?.strip_suffix(after)?;
        Some((before.len(), chosen(v, star)?))
    });
    patterns.max_by_key(|(len, _)| *len).map(|(_, to)| to)
}

/// `deno.lock`: which version each name got, and what each package from npm needs.
#[derive(Default)]
struct Lock {
    specifiers: HashMap<String, String>,
    /// By `name@version`, with the peers it was put together with left out.
    needs: HashMap<String, HashMap<String, String>>,
}

impl Lock {
    fn read(file: &Path) -> Option<Lock> {
        let data = read(file)?;
        // Before version 4 all of it was in `packages`.
        let part = |k: &str| data[k].as_object().or_else(|| data["packages"][k].as_object()).into_iter().flatten();
        let mut lock = Lock::default();
        for (spec, version) in part("specifiers") {
            let version = version.as_str().unwrap_or("");
            let version = SCHEMES.iter().find_map(|s| split(version.strip_prefix(s)?)).map_or(version, |(_, v, _)| v);
            lock.specifiers.insert(spec.clone(), version.to_owned());
        }
        let mut versions: HashMap<&str, &str> = HashMap::new();
        part("npm").filter_map(|(k, _)| split(k)).for_each(|(n, v, _)| _ = versions.insert(n, v));
        for (key, package) in part("npm") {
            let Some((name, version, _)) = split(key) else { continue };
            let mut needs = HashMap::new();
            for list in ["dependencies", "optionalDependencies", "optionalPeers"] {
                for d in package[list].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    let (called, of) = d.split_once("@npm:").unwrap_or((d, d));
                    let Some((of, v, _)) = split(of) else { continue };
                    let called = if called == d { of } else { called };
                    let v = if v.is_empty() { versions.get(of).copied().unwrap_or("") } else { v };
                    needs.insert(called.to_owned(), format!("{of}@{}", plain(v)));
                }
                for (called, of) in package[list].as_object().into_iter().flatten() {
                    let Some((of, v, _)) = of.as_str().and_then(split) else { continue };
                    needs.insert(called.clone(), format!("{of}@{}", plain(v)));
                }
            }
            lock.needs.entry(format!("{name}@{}", plain(version))).or_insert(needs);
        }
        Some(lock)
    }

    fn version(&self, scheme: &str, name: &str, wanted: &str) -> Option<&str> {
        if let Some(v) = self.specifiers.get(&format!("{scheme}{name}@{wanted}")) {
            return Some(v);
        }
        // It keeps `@^1.0.0` as `@1`.
        let of = |k: &str| k.strip_prefix(scheme).and_then(split).is_some_and(|(n, ..)| n == name);
        let all: Vec<&str> = self.specifiers.iter().filter(|(k, _)| of(k)).map(|(_, v)| v.as_str()).collect();
        newest(wanted, all.iter().copied())
    }
}

fn plain(version: &str) -> &str {
    version.split('_').next().unwrap_or(version)
}

/// A package of the repository.
struct Member {
    name: String,
    dir: PathBuf,
    exports: Value,
}

struct Project {
    dir: PathBuf,
    /// The topmost folder, with the lock file and what npm packages were installed.
    top: PathBuf,
    lock: Arc<Lock>,
    members: Arc<Vec<Member>>,
}

#[derive(Default)]
pub struct Deno {
    projects: Vec<Project>,
    cache: PathBuf,
    /// What servers said about the addresses in `vendor`.
    vendor: HashMap<String, Value>,
    /// Files that are on no disk.
    pub texts: BTreeMap<String, String>,
    /// What names of packages mean in each folder.
    pub needs: HashMap<String, HashMap<String, String>>,
    /// `paths` for the folders that have a tsconfig.json of their own.
    pub paths: HashMap<PathBuf, Map<String, Value>>,
    /// The files all this is from.
    pub sources: Vec<PathBuf>,
    /// The program itself wasn't found, or doesn't answer.
    pub is_missing: bool,
    /// Where `// @ts-types` says the types of a name are: a name, or a path to a file.
    typed: HashMap<String, String>,
    found: Mutex<HashMap<String, Option<String>>>,
}

fn text(p: &Path) -> String {
    crate::platform::slash(p)
}

/// Lexically resolves `.` and `..` in a filesystem path without prepending `/` before a Windows drive letter.
fn clean(p: &Path) -> String {
    let s = text(p);
    let (prefix, rest) = if crate::platform::has_drive_prefix(&s) { (&s[..2], &s[2..]) } else { ("", s.as_str()) };
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => _ = parts.pop(),
            part => parts.push(part),
        }
    }
    format!("{prefix}/{}", parts.join("/"))
}

/// The start of a name such as `npm:a`, if it is one that only Deno has.
pub fn is_module(name: &str) -> bool {
    SCHEMES.iter().any(|s| name.starts_with(s))
}

/// Is this name in `file` one that `deno cache` fetches, by itself or by what deno.json makes of it?
pub fn is_fetched(file: &Path, name: &str) -> bool {
    let leads_there = |config: Value| {
        config["imports"].as_object().into_iter().flatten().any(|(k, v)| {
            v.as_str().is_some_and(is_module)
                && name.strip_prefix(k.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/') || k.ends_with('/'))
        })
    };
    is_module(name) || file.ancestors().skip(1).filter_map(config_in).filter_map(|c| read(&c)).any(leads_there)
}

pub fn is_stored(path: &str) -> bool {
    path.strip_prefix(STORE.as_str()).is_some_and(|r| r.starts_with('/'))
}

/// The address that a path in the store stands for.
fn address(path: &str) -> Option<String> {
    let (scheme, rest) = path.strip_prefix(STORE.as_str())?.strip_prefix('/')?.split_once('/')?;
    matches!(scheme, "http" | "https").then(|| format!("{scheme}://{rest}"))
}

impl Deno {
    /// Reads the configs in `dirs` and the ones above `root`.
    pub fn load(root: &Path, dirs: &[PathBuf]) -> Option<Deno> {
        let mut dirs: Vec<PathBuf> = dirs.iter().cloned().chain(root.ancestors().map(Path::to_owned)).filter(|d| config_in(d).is_some()).collect();
        dirs.sort();
        dirs.dedup();
        if dirs.is_empty() {
            return None;
        }
        let mut deno = Deno { cache: cache(), ..Deno::default() };
        let mut configs: HashMap<PathBuf, Value> = HashMap::new();
        for d in &dirs {
            let file = config_in(d).expect("just found");
            configs.insert(d.clone(), read(&file).unwrap_or_default());
            deno.sources.push(file);
        }
        let library = Self::library();
        deno.is_missing = library.is_none();
        let mut tops: HashMap<&PathBuf, (Arc<Lock>, Arc<Vec<Member>>)> = HashMap::new();
        for d in &dirs {
            // The one that has it in its `workspace`.
            let top = dirs.iter().filter(|t| *t != d && d.starts_with(t)).find(|t| members(&configs[*t]).iter().any(|m| m.compile_matcher().is_match(d.strip_prefix(t).expect("just asked")))).or_else(|| {
                // Without a lock file of its own it is run from above, such as an example.
                let above = dirs.iter().filter(|t| *t != d && d.starts_with(t)).max_by_key(|t| t.components().count());
                above.filter(|_| !d.join("deno.lock").is_file())
            }).unwrap_or(d);
            let (lock, others) = tops.entry(top).or_insert_with(|| {
                let file = match &configs[top]["lock"] {
                    Value::String(f) => top.join(f),
                    Value::Object(o) => top.join(o.get("path").and_then(Value::as_str).unwrap_or("deno.lock")),
                    _ => top.join("deno.lock"),
                };
                let lock = Lock::read(&file).unwrap_or_default();
                deno.sources.push(file);
                let vendor = read(&top.join("vendor/manifest.json")).unwrap_or_default();
                deno.vendor.extend(vendor["modules"].as_object().into_iter().flatten().map(|(url, m)| (url.clone(), m["headers"].clone())));
                let globs = members(&configs[top]);
                let own = dirs.iter().filter(|m| m.strip_prefix(top).is_ok_and(|r| m == &top || globs.iter().any(|g| g.compile_matcher().is_match(r))));
                let own = own.filter_map(|m| {
                    let c = &configs[m];
                    Some(Member { name: c["name"].as_str()?.to_owned(), dir: m.clone(), exports: c["exports"].clone() })
                });
                (Arc::new(lock), Arc::new(own.collect()))
            });
            deno.projects.push(Project { dir: d.clone(), top: top.clone(), lock: lock.clone(), members: others.clone() });
        }
        deno.read_types(root);
        for i in 0..deno.projects.len() {
            let (dir, top) = (deno.projects[i].dir.clone(), deno.projects[i].top.clone());
            let inner: Vec<&PathBuf> = dirs.iter().filter(|d| **d != dir && d.starts_with(&dir)).collect();
            deno.configure(i, &configs[&top], &configs[&dir], &inner, library.as_deref());
        }
        Some(deno)
    }

    /// Reads the `// @ts-types="./a.d.ts"` above imports.
    fn read_types(&mut self, root: &Path) {
        let walk = ignore::WalkBuilder::new(root).require_git(false).filter_entry(|e| e.file_name() != "node_modules" && e.file_name() != "vendor").build();
        for f in walk.flatten().map(ignore::DirEntry::into_path).filter(|p| p.extension().is_some_and(|x| matches!(x.to_str(), Some("ts" | "tsx" | "mts" | "js" | "jsx" | "mjs")))) {
            let (Ok(source), Some(dir)) = (std::fs::read_to_string(&f), f.parent()) else { continue };
            for (types, name) in typed_imports(&source) {
                let types = if types.starts_with('.') { clean(&dir.join(types)) } else { types.to_owned() };
                if !name.starts_with('.') {
                    self.typed.entry(name.to_owned()).or_insert(types);
                    continue;
                }
                // `a.d.ts` comes before `a.js`.
                let file = clean(&dir.join(name));
                let Some(beside) = declaration_of(&file).filter(|b| !Path::new(b).is_file() && *b != types) else { continue };
                let (from, has_default) = (json!(types), !Path::new(&types).is_absolute() || std::fs::read_to_string(&types).is_ok_and(|t| t.contains("export default") || t.contains("as default") || t.contains("export =")));
                self.texts.insert(beside, format!("export * from {from};\n{}", if has_default { format!("export {{ default }} from {from};\n") } else { String::new() }));
            }
        }
    }

    /// The folder with the declarations that Deno brings along, those for node among them.
    fn library() -> Option<PathBuf> {
        let version = crate::platform::command("deno").arg("--version").output().ok().filter(|o| o.status.success())?;
        let version = String::from_utf8_lossy(&version.stdout).split_whitespace().nth(1)?.to_owned();
        // The last number is for another way of keeping them.
        let dir = PathBuf::from(format!("{}/types/{version}-1", *STORE));
        // Written last.
        let complete = dir.join("node/package.json");
        if !complete.is_file() {
            for (name, text) in assets()? {
                // `libReplacement` finds these as packages: `@typescript/lib-dom/iterable`.
                let part = REPLACED.iter().find_map(|r| Some((r, name.strip_prefix(&format!("lib.{r}"))?.strip_suffix(".d.ts")?)));
                let name = part.map_or(name.clone(), |(r, p)| format!("{r}/{}.d.ts", if p.is_empty() { "index" } else { &p[1..] }));
                write(&dir.join(name), &text).ok()?;
            }
            for r in REPLACED {
                write(&dir.join(r).join("package.json"), &json!({"name": format!("@typescript/lib-{r}"), "types": "index.d.ts"}).to_string()).ok()?;
            }
            write(&complete, r#"{"name": "@types/node", "types": "index.d.cts"}"#).ok()?;
        }
        Some(dir)
    }

    fn configure(&mut self, i: usize, top: &Value, own: &Value, inner: &[&PathBuf], library: Option<&Path>) {
        let (dir, top_dir) = (self.projects[i].dir.clone(), self.projects[i].top.clone());
        let mut names: BTreeMap<String, (PathBuf, String)> = BTreeMap::new();
        for (config, base) in [(top, &top_dir), (own, &dir)] {
            let mut add = |imports: &Value, base: &Path| {
                for (k, v) in imports.as_object().into_iter().flatten().filter_map(|(k, v)| Some((k, v.as_str()?))) {
                    names.insert(k.clone(), (base.to_owned(), v.to_owned()));
                }
            };
            add(&config["imports"], base);
            if let Some(file) = config["importMap"].as_str().map(|f| base.join(f)) {
                add(&read(&file).unwrap_or_default()["imports"], file.parent().unwrap_or(base));
                self.sources.push(file);
            }
        }
        let mut needs = HashMap::new();
        let mut paths = Map::new();
        for m in self.projects[i].members.clone().iter() {
            needs.insert(m.name.clone(), text(&m.dir));
            let file = m.dir.join("package.json");
            if !file.is_file() {
                self.texts.insert(text(&file), package(&m.name, &m.exports));
            }
        }
        let is_name = |k: &str| !k.starts_with(['.', '/']) && !k.contains(':') && k.split('/').count() == if k.starts_with('@') { 2 } else { 1 };
        for (key, (base, to)) in names {
            let (called, folder) = (key.trim_end_matches('/'), to.ends_with('/'));
            let whole = |s: &str| if folder && key.ends_with('/') { (format!("{key}*"), json!([format!("{}/*", s.trim_end_matches('/'))])) } else { (key.clone(), json!([s])) };
            if let Some(types) = self.typed.get(&key).cloned() {
                self.typed.insert(to.clone(), types.clone());
                let at = if Path::new(&types).is_absolute() { Some(types) } else { self.found(i, &types) };
                if let Some(at) = at {
                    paths.extend([whole(&at)]);
                    continue;
                }
            }
            if to.starts_with("npm:") || to.starts_with("jsr:") {
                let Some((_, _, inside)) = split(&to[4..]) else { continue };
                // What was installed for the project can hold changes.
                let installed = dir.join("node_modules").join(called);
                if is_name(called) && inside.is_empty() {
                    if !installed.exists() && let Some(at) = self.folder(i, &to) {
                        needs.insert(called.to_owned(), at);
                    }
                } else if folder {
                    paths.extend(self.folder(i, &to).map(|at| whole(&format!("{at}/{inside}"))));
                } else {
                    paths.extend(self.found(i, &to).map(|at| whole(&at)));
                }
            } else if to.starts_with("https://") || to.starts_with("http://") {
                let at = if folder { Some(format!("{}/{}", *STORE, to.replacen("://", "/", 1))) } else { self.found(i, &to) };
                paths.extend(at.map(|at| whole(&at)));
            } else if to.starts_with(['.', '/']) {
                paths.extend([whole(&clean(&base.join(&to)))]);
            }
        }
        // Types for packages without any are found by name.
        let lock = self.projects[i].lock.clone();
        for spec in lock.specifiers.keys().filter(|k| k.starts_with("npm:@types/")) {
            let Some((name, ..)) = split(&spec[4..]) else { continue };
            if !needs.contains_key(name) && !dir.join("node_modules").join(name).exists() && let Some(at) = self.folder(i, spec) {
                needs.insert(name.to_owned(), at);
            }
        }
        // Two of them would contradict each other, and Deno's own knows what Deno has.
        if let Some(library) = library {
            needs.insert("@types/node".to_owned(), text(&library.join("node")));
            needs.extend(REPLACED.map(|r| (format!("@typescript/lib-{r}"), text(&library.join(r)))));
        }
        self.needs.insert(text(&dir), needs);
        // Of a name with a colon TypeScript doesn't look for the package.
        for s in SCHEMES {
            paths.entry(format!("{s}*")).or_insert_with(|| json!([text(&dir.join(format!("node_modules/{s}*")))]));
        }

        // One of TypeScript's own says what the project wants, for editors too.
        let config = dir.join("tsconfig.json");
        if config.is_file() || dir.join("jsconfig.json").is_file() {
            self.paths.insert(dir, paths);
            return;
        }
        let mut options = json!({
            "strict": true, "noImplicitOverride": true, "allowJs": true, "allowImportingTsExtensions": true, "noEmit": true,
            "target": "esnext", "module": "esnext", "moduleResolution": "bundler", "moduleDetection": "force", "isolatedModules": true,
            "resolveJsonModule": true, "skipLibCheck": true, "customConditions": ["deno", "node"], "jsx": "react", "rootDir": crate::platform::root_dir(&dir), "libReplacement": true,
        });
        let set = options.as_object_mut().expect("just made");
        for c in [top, own] {
            set.extend(c["compilerOptions"].as_object().into_iter().flatten().filter(|(k, _)| !k.starts_with("jsxPrecompile")).map(|(k, v)| (k.clone(), v.clone())));
        }
        if set["jsx"] == "precompile" {
            set.insert("jsx".into(), "react-jsx".into());
        }
        let mut files = Vec::new();
        let types = set.remove("types").and_then(|t| t.as_array().cloned()).unwrap_or_default();
        let (outside, types): (Vec<Value>, Vec<Value>) = types.into_iter().partition(|t| t.as_str().is_some_and(|t| t.starts_with('.') || is_module(t)));
        for t in outside.iter().filter_map(Value::as_str) {
            files.extend(if t.starts_with('.') { Some(text(&dir.join(t))) } else { self.found(i, t) });
        }
        let types: Vec<Value> = types.into_iter().chain(library.map(|_| json!("node"))).collect();
        set.insert("types".into(), types.into());
        let lib: Vec<String> = set.remove("lib").and_then(|l| serde_json::from_value(l).ok()).unwrap_or_default();
        let (mut denos, mut lib): (Vec<String>, Vec<String>) = lib.into_iter().map(|l| l.to_lowercase()).partition(|l| l.starts_with("deno."));
        if denos.is_empty() && !lib.iter().any(|l| l == "dom" || l == "webworker") {
            denos.extend(["deno.window", "deno.unstable"].map(str::to_owned));
        }
        if !lib.iter().any(|l| l.starts_with("es")) {
            lib.push("esnext".to_owned());
        }
        set.insert("lib".into(), json!(lib));
        for name in denos {
            files.extend(library.map(|l| l.join(format!("lib.{name}.d.ts"))).filter(|f| f.is_file()).map(|f| text(&f)));
        }
        if library.is_none() {
            let file = PathBuf::from(format!("{}/types/none/deno.d.ts", *STORE));
            let _ = write(&file, "declare var Deno: any;\ndeclare var process: any;\ndeclare var Buffer: any;\ndeclare module \"node:*\";\n");
            files.push(text(&file));
            set["lib"] = json!(["esnext", "dom", "dom.iterable", "dom.asynciterable"]);
        }
        set.insert("paths".into(), paths.into());
        let mut exclude: Vec<String> = ["node_modules", "vendor"].iter().map(|n| text(&dir.join(n))).chain(inner.iter().map(|d| text(d))).collect();
        for (c, base) in [(top, &top_dir), (own, &dir)] {
            let listed = c["exclude"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|e| !e.starts_with('!'));
            exclude.extend(listed.map(|e| text(&base.join(e.trim_start_matches("./").trim_end_matches('/')))));
        }
        let all = json!({"compilerOptions": options, "files": files, "include": [text(&dir.join("**/*"))], "exclude": exclude});
        self.texts.insert(text(&config), all.to_string());
    }

    /// The project that a file belongs to. What is in a cache can be of any.
    fn project(&self, path: &str) -> usize {
        let near = self.projects.iter().enumerate().filter(|(_, p)| Path::new(path).starts_with(&p.dir));
        near.max_by_key(|(_, p)| p.dir.components().count()).map_or(0, |(i, _)| i)
    }

    /// Where the package is that `npm:a@1/b` or `jsr:@a/b@1/c` is in.
    fn folder(&self, i: usize, spec: &str) -> Option<String> {
        let (scheme, rest) = spec.split_at(4);
        let (name, wanted, _) = split(rest)?;
        let p = &self.projects[i];
        if scheme == "npm:" {
            let locked = p.lock.version(scheme, name, wanted).map(str::to_owned);
            return self.package(i, name, locked.as_deref().unwrap_or(wanted));
        }
        if let Some(m) = p.members.iter().find(|m| m.name == name) {
            return Some(text(&m.dir));
        }
        let locked = p.lock.version(scheme, name, wanted).map(str::to_owned);
        let version = locked.or_else(|| {
            let (body, _) = self.cached(&format!("https://jsr.io/{name}/meta.json"))?;
            let meta: Value = serde_json::from_str(&body).ok()?;
            let all = meta["versions"].as_object()?;
            // Of the newer ones only the list is there.
            let there = all.keys().map(String::as_str).filter(|v| self.cached(&format!("https://jsr.io/{name}/{v}_meta.json")).is_some());
            newest(wanted, there).map(str::to_owned)
        })?;
        Some(format!("{}/https/jsr.io/{name}/{version}", *STORE))
    }

    /// Where a package from npm is, of the version or range `wanted`.
    fn package(&self, i: usize, name: &str, wanted: &str) -> Option<String> {
        let (wanted, top) = (plain(wanted), &self.projects[i].top);
        for registry in std::fs::read_dir(self.cache.join("npm")).into_iter().flatten().flatten() {
            let all = registry.path().join(name);
            if !wanted.is_empty() && all.join(wanted).is_dir() {
                return Some(text(&all.join(wanted)));
            }
            let there: Vec<String> = std::fs::read_dir(&all).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
            if let Some(v) = newest(wanted, there.iter().map(String::as_str)) {
                return Some(text(&all.join(v)));
            }
        }
        let start = format!("{}@", name.replace('/', "+"));
        let installed: Vec<String> = std::fs::read_dir(top.join("node_modules/.deno")).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok()).filter_map(|n| Some(n.strip_prefix(&start)?.to_owned())).collect();
        if let Some(v) = newest(wanted, installed.iter().map(String::as_str)) {
            return Some(text(&top.join(format!("node_modules/.deno/{start}{v}/node_modules/{name}"))));
        }
        let direct = top.join("node_modules").join(name);
        direct.is_dir().then(|| text(&direct))
    }

    /// Where a package in Deno's cache has another one that it needs.
    pub fn dependency(&self, folder: &str, name: &str) -> Option<String> {
        let inside = Path::new(folder).strip_prefix(self.cache.join("npm")).ok()?;
        let (_, own) = inside.to_str()?.split_once('/')?;
        let (own, version) = own.rsplit_once('/')?;
        if own.contains('/') != own.starts_with('@') {
            return None;
        }
        for (i, p) in self.projects.iter().enumerate() {
            if let Some(needs) = p.lock.needs.get(&format!("{own}@{version}")) {
                let (n, v, _) = split(needs.get(name)?)?;
                return self.package(i, n, v);
            }
        }
        let manifest = read(&Path::new(folder).join("package.json"))?;
        let wanted = ["dependencies", "peerDependencies", "optionalDependencies"].iter().find_map(|k| manifest[k][name].as_str())?;
        let (name, wanted) = wanted.strip_prefix("npm:").and_then(split).map_or((name, wanted), |(n, v, _)| (n, v));
        self.package(0, name, wanted)
    }

    pub fn is_package(&self, folder: &str) -> bool {
        folder == STORE.as_str() || Path::new(folder).strip_prefix(self.cache.join("npm")).is_ok_and(|r| matches!(r.components().count(), 3 | 4) && Path::new(folder).join("package.json").is_file())
    }

    /// The file that a name such as `jsr:@std/path@1/join` leads to, for a file in `from`.
    pub fn resolve(&self, from: &str, spec: &str) -> Option<String> {
        // The slashes of `https://` are one in a path.
        let spec = match spec.split_once(":/") {
            Some((s @ ("http" | "https"), rest)) => format!("{s}://{}", rest.trim_start_matches('/')),
            _ => spec.to_owned(),
        };
        self.found(self.project(from), &spec)
    }

    fn found(&self, i: usize, spec: &str) -> Option<String> {
        let key = format!("{i} {spec}");
        if let Some(known) = self.found.lock().unwrap().get(&key) {
            return known.clone();
        }
        let found = self.find(i, spec);
        self.found.lock().unwrap().insert(key, found.clone());
        found
    }

    /// Whether Deno fetched something that was missing.
    pub fn has_more(&self) -> bool {
        let missing: Vec<String> = self.found.lock().unwrap().iter().filter(|(_, f)| f.is_none()).map(|(k, _)| k.clone()).collect();
        missing.iter().filter_map(|k| k.split_once(' ')).any(|(i, spec)| i.parse().is_ok_and(|i| self.find(i, spec).is_some()))
    }

    fn find(&self, i: usize, spec: &str) -> Option<String> {
        if let Some(types) = self.typed.get(spec).filter(|t| *t != spec) {
            return if Path::new(types).is_absolute() { Some(types.clone()) } else { self.found(i, types) };
        }
        if spec.starts_with("http:") || spec.starts_with("https:") {
            return self.remote(spec, 0);
        }
        let folder = self.folder(i, spec)?;
        let (name, _, inside) = split(&spec[4..])?;
        if spec.starts_with("jsr:") {
            let member = self.projects[i].members.iter().find(|m| m.name == name).map(|m| m.exports.clone());
            let own = member.or_else(|| self.exports(&folder))?;
            let to = exported(&own, inside)?;
            return match address(&folder) {
                Some(url) => self.remote(&join(&format!("{url}/"), &to), 0),
                None => Some(text(&Path::new(&folder).join(to.trim_start_matches("./")))),
            };
        }
        let manifest = read(&Path::new(&folder).join("package.json"))?;
        let to = if manifest["exports"].is_null() && inside.is_empty() {
            ["types", "typings", "main"].iter().find_map(|k| manifest[k].as_str()).unwrap_or("index.js").to_owned()
        } else if manifest["exports"].is_null() {
            inside.to_owned()
        } else {
            exported(&manifest["exports"], inside)?
        };
        let file = format!("{folder}/{}", to.trim_start_matches("./"));
        if declaration_of(&file).is_none() {
            return Some(file);
        }
        if let Some(beside) = declaration_of(&file).filter(|b| Path::new(b).is_file()) {
            return Some(beside);
        }
        // The types can be in a package of their own.
        let types = format!("npm:@types/{}{}{inside}", name.trim_start_matches('@').replace('/', "__"), if inside.is_empty() { "" } else { "/" });
        if !name.starts_with("@types/") && let Some(found) = self.found(i, &types) {
            return Some(found);
        }
        // Deno knows nothing of it then, where TypeScript would guess from the code. Not from code
        // in `node_modules`: all of it is `any`.
        let file = PathBuf::from(format!("{}/node_modules/untyped/index.js", *STORE));
        write(&file, "").ok()?;
        Some(text(&file))
    }

    /// The `exports` of a package from JSR.
    fn exports(&self, folder: &str) -> Option<Value> {
        let (meta, _) = self.cached(&format!("{}_meta.json", address(folder)?))?;
        Some(serde_json::from_str::<Value>(&meta).ok()?["exports"].take())
    }

    /// What Deno has in its cache for an address, and what the server said about it.
    fn cached(&self, url: &str) -> Option<(String, Value)> {
        let (scheme, rest) = url.split_once("://")?;
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let name = format!("{:x}", Sha256::digest(format!("/{}", path.split('#').next()?)));
        let file = self.cache.join("remote").join(scheme).join(host.replace(':', "_PORT")).join(name);
        if let Ok(t) = std::fs::read_to_string(file) {
            let (body, meta) = t.rsplit_once("\n// denoCacheMetadata=").unwrap_or((&t, "{}"));
            return Some((body.to_owned(), serde_json::from_str::<Value>(meta).ok()?["headers"].take()));
        }
        // `"vendor": true`
        let vendored = self.projects.iter().filter_map(|p| {
            let start = p.top.join("vendor").join(host);
            path.split('/').try_fold(start, |dir, part| vendored(&dir, part))
        });
        let headers = self.vendor.get(url).cloned().unwrap_or_default();
        let body = vendored.filter(|f| f.is_file()).find_map(|f| std::fs::read_to_string(f).ok());
        body.or_else(|| headers["location"].is_string().then(String::new)).map(|b| (b, headers))
    }

    /// Puts what an address leads to into the store.
    fn remote(&self, url: &str, depth: usize) -> Option<String> {
        let (body, headers) = self.cached(url).filter(|_| depth < 10)?;
        if let Some(to) = headers["location"].as_str() {
            return self.remote(&join(url, to), depth + 1);
        }
        let path = url.split_once("://")?.1.split(['?', '#']).next()?;
        let kind = headers["content-type"].as_str().unwrap_or("");
        let known = [".d.ts", ".d.mts", ".ts", ".tsx", ".mts", ".js", ".jsx", ".mjs", ".json"].into_iter().find(|e| path.ends_with(e));
        let ending = known.unwrap_or(match kind {
            k if k.contains("typescript") => ".ts",
            k if k.contains("tsx") => ".tsx",
            k if k.contains("jsx") => ".jsx",
            k if k.contains("json") => ".json",
            _ => ".js",
        });
        if ending.starts_with(".js") && ending != ".json" || ending == ".mjs" {
            // JavaScript can say where its types are.
            let comment = || {
                let line = body.lines().take(20).find(|l| l.starts_with("///") && l.contains("types=") || l.starts_with("// @ts-self-types=") || l.starts_with("// @deno-types="))?;
                line.split_once("types=").map(|(_, v)| v)?.split(['"', '\'']).nth(1)
            };
            let types = headers["x-typescript-types"].as_str().or_else(comment);
            if let Some(found) = types.and_then(|t| self.remote(&join(url, t), depth + 1)) {
                return Some(found);
            }
        }
        // As a file name: `:`, `?`, `#`, and an ending that says what it is.
        let mut name = url.replacen("://", "/", 1).replace(':', "_PORT").replace(['?', '#'], "%3F");
        if known.is_none() || url.contains('?') {
            name += ending;
        }
        let file = PathBuf::from(format!("{}/{name}", *STORE));
        if std::fs::read_to_string(&file).ok().as_deref() != Some(&body) {
            write(&file, &body).ok()?;
        }
        Some(text(&file))
    }

    /// A file that is not on the disk, or not yet.
    pub fn read(&self, path: &str) -> Option<String> {
        if let Some(t) = self.texts.get(path) {
            return Some(t.clone());
        }
        let url = address(path)?;
        let Some(of) = url.strip_suffix("/package.json") else {
            let _ = self.found(0, &url);
            return None;
        };
        if let Some(exports) = self.exports(path.strip_suffix("/package.json")?) {
            let name = of.strip_prefix("https://jsr.io/")?.rsplit_once('/')?.0;
            return Some(package(name, &exports));
        }
        // An address without an ending, or one that leads to another.
        self.found(0, of).map(|f| leading_to(&f))
    }
}

/// Every declaration file inside of Deno. `deno types` prints only some, and its language server
/// gives each by its name.
fn assets() -> Option<HashMap<String, String>> {
    let mut server = crate::platform::command("deno").args(["lsp", "-q"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let (mut to, from) = (server.stdin.take()?, server.stdout.take()?);
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut from = BufReader::new(from);
        while let Some(m) = crate::read(&mut from) {
            if tx.send(m).is_err() {
                break;
            }
        }
    });
    let mut all = HashMap::new();
    let mut talk = || -> Option<()> {
        let mut ask = |id: usize, method: &str, params: Value| -> Option<Value> {
            if id == 1 {
                crate::write(&mut to, &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}})).ok()?;
            }
            crate::write(&mut to, &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).ok()?;
            loop {
                let mut m = rx.recv_timeout(Duration::from_secs(10)).ok()?;
                if m.get("method").is_some() {
                    if !m["id"].is_null() {
                        crate::write(&mut to, &json!({"jsonrpc": "2.0", "id": m["id"], "result": null})).ok()?;
                    }
                } else if m["id"] == id {
                    return Some(m["result"].take());
                }
            }
        };
        ask(0, "initialize", json!({"processId": null, "rootUri": null, "capabilities": {}}))?;
        let mut open: Vec<String> = ["deno.window", "deno.worker", "deno.unstable", "node", "dom", "dom.iterable", "dom.asynciterable", "webworker"].iter().map(|n| format!("lib.{n}.d.ts")).collect();
        while let Some(name) = open.pop() {
            if all.contains_key(&name) {
                continue;
            }
            let asset = ask(all.len() + 1, "deno/virtualTextDocument", json!({"textDocument": {"uri": format!("deno:/asset/{name}")}}))?;
            let mut text = asset.as_str().unwrap_or("").to_owned();
            if name.starts_with("node/") {
                let words = text.split(['"', '\'']).filter(|w| w.len() < 80 && w.ends_with(".d.ts") && (w.starts_with("./") || w.starts_with("../")));
                open.extend(words.map(|w| join(&format!("x://x/{name}"), w)["x://x/".len()..].to_owned()));
            }
            for line in asset.as_str().unwrap_or("").lines().filter(|l| l.starts_with("/// <reference ")) {
                let Some(of) = line.split('"').nth(1) else { continue };
                if line.contains("lib=") && (of.starts_with("deno.") || of == "node") {
                    // TypeScript has none of that name.
                    text = text.replace(line, &format!("/// <reference path=\"./lib.{of}.d.ts\" />"));
                    open.push(format!("lib.{of}.d.ts"));
                } else if line.contains("path=") {
                    open.push(join(&format!("x://x/{name}"), of)["x://x/".len()..].to_owned());
                }
            }
            all.insert(name, text);
        }
        Some(())
    };
    let done = talk();
    let _ = server.kill();
    let _ = server.wait();
    done.map(|()| all)
}

/// Gives each new import of a project's own file its ending, which Deno wants and TypeScript often
/// leaves out. `asked` can have files that are not there yet.
pub fn name_endings(asked: &Value, edits: &mut Value) {
    fn uris(v: &Value, out: &mut Vec<PathBuf>) {
        match v {
            Value::Object(o) => o.iter().for_each(|(k, v)| match v.as_str() {
                Some(uri) if matches!(k.as_str(), "uri" | "newUri") => out.extend(crate::text::path_of(uri)),
                _ => uris(v, out),
            }),
            Value::Array(a) => a.iter().for_each(|v| uris(v, out)),
            _ => {}
        }
    }
    let mut new = Vec::new();
    uris(asked, &mut new);
    uris(edits, &mut new);
    fn walk(v: &mut Value, new: &[PathBuf]) {
        let file = v["textDocument"]["uri"].as_str().and_then(crate::text::path_of);
        let moved = |f: PathBuf| new.iter().find(|n| **n == f).cloned().unwrap_or(f);
        if let (Some(dir), Some(edits)) = (file.map(moved).filter(|f| f.ancestors().any(|d| config_in(d).is_some())).and_then(|f| f.parent().map(Path::to_owned)), v.get_mut("edits").and_then(Value::as_array_mut)) {
            for e in edits {
                if let Some(to) = e["newText"].as_str().and_then(|t| with_endings(t, &dir, new)) {
                    e["newText"] = to.into();
                }
            }
            return;
        }
        match v {
            Value::Object(o) => o.values_mut().for_each(|v| walk(v, new)),
            Value::Array(a) => a.iter_mut().for_each(|v| walk(v, new)),
            _ => {}
        }
    }
    walk(edits, &new);
}

fn with_endings(text: &str, dir: &Path, new: &[PathBuf]) -> Option<String> {
    let full = |spec: &str| {
        let cleaned = clean(&dir.join(spec));
        let at = if cfg!(windows) { PathBuf::from(cleaned.replace('/', "\\")) } else { PathBuf::from(cleaned) };
        let is_there = |f: &PathBuf| f.is_file() || new.contains(f);
        if !spec.starts_with("./") && !spec.starts_with("../") || is_there(&at) {
            return None;
        }
        let ends = crate::graph::SOURCES.iter().flat_map(|x| [format!(".{x}"), format!("/index.{x}")]);
        ends.into_iter().find(|e| is_there(&PathBuf::from(format!("{}{e}", at.display())))).map(|e| format!("{}{e}", spec.trim_end_matches('/')))
    };
    // The edit can be only what is between the quotes.
    if !text.contains(['"', '\'', '\n']) {
        return full(text);
    }
    let (mut out, mut rest, mut changed) = (String::new(), text, false);
    while let Some(i) = rest.find(['"', '\'']) {
        let quote = &rest[i..=i];
        let Some(end) = rest[i + 1..].find([quote.chars().next()?, '\n']) else { break };
        let (before, spec) = (rest[..i].trim_end(), &rest[i + 1..i + 1 + end]);
        out.push_str(&rest[..=i]);
        let to = full(spec).filter(|_| ["from", "import", "import("].iter().any(|w| before.ends_with(w)));
        changed |= to.is_some();
        out.push_str(to.as_deref().unwrap_or(spec));
        out.push_str(&rest[i + 1 + end..i + 2 + end]);
        rest = &rest[i + 2 + end..];
    }
    changed.then(|| out + rest)
}

/// What `deno check` says about the project in `dir`, one line for each problem.
pub fn verify(dir: &Path) -> crate::Answer {
    let out = crate::platform::command("deno").args(["check", "--quiet", "."]).env("NO_COLOR", "1").current_dir(dir).stdin(Stdio::null()).output();
    let out = out.map_err(|e| crate::failure(format!("deno: {e}")))?;
    let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let (mut found, mut message): (Vec<Value>, Vec<&str>) = Default::default();
    for line in said.lines() {
        let place = line.trim_start().strip_prefix("at ").filter(|p| p.starts_with("file://")).and_then(|p| {
            let mut parts = p.rsplitn(3, ':');
            let (col, line) = (parts.next()?.parse::<usize>().ok()?, parts.next()?.parse::<usize>().ok()?);
            let file = crate::text::path_of(parts.next()?)?;
            Some((file, line, col))
        });
        if line.starts_with("TS") && line.contains("[ERROR]: ") {
            message = vec![line];
        } else if let Some((file, row, col)) = place.filter(|_| !message.is_empty()) {
            // After the message comes the code, and a mark below it.
            let marked = message.last().is_some_and(|l| l.contains(['~', '^']) && l.trim_matches([' ', '~', '^']).is_empty());
            message.truncate(message.len() - if marked { 2 } else { 0 });
            let (code, first) = message[0].split_once(" [ERROR]: ").unwrap_or(("", message[0]));
            let text = [&[first], &message[1..]].concat().join("\n").trim_end().to_owned();
            let file = crate::platform::slash(file.strip_prefix(dir).unwrap_or(&file));
            found.push(json!({"file": file, "line": row, "col": col, "severity": "error", "code": code, "message": text}));
            message.clear();
        } else if !message.is_empty() {
            message.push(line);
        }
    }
    let ok = out.status.success();
    let text = match &found[..] {
        [] if ok => "No problems.".to_owned(),
        [] => said.trim().to_owned(),
        all => {
            let line = |p: &Value| format!("{}:{}:{}: error: {} [{}]", p["file"].as_str().unwrap_or(""), p["line"], p["col"], p["message"].as_str().unwrap_or(""), p["code"].as_str().unwrap_or(""));
            format!("{}\n{}", all.iter().map(line).collect::<Vec<_>>().join("\n"), crate::tasks::count(all.len(), "error"))
        }
    };
    Ok(json!({"ok": ok, "text": text, "data": {"problems": found}}))
}

/// `a.d.ts` for `a.js`.
fn declaration_of(file: &str) -> Option<String> {
    let (base, ending) = file.rsplit_once('.').filter(|(_, x)| matches!(*x, "js" | "mjs" | "cjs" | "jsx"))?;
    Some(format!("{base}.d.{}", ending.replace("jsx", "js").replace("js", "ts")))
}

/// What each `// @ts-types="types"` says, with the name in the import below it.
fn typed_imports(source: &str) -> Vec<(&str, &str)> {
    let quoted = |s: &'_ str| -> Option<(usize, usize)> {
        let start = s.find(['"', '\''])?;
        let end = s[start + 1..].find(&s[start..start + 1])? + start + 1;
        Some((start + 1, end))
    };
    let mut out = Vec::new();
    for mark in ["// @ts-types=", "// @deno-types="] {
        for (i, _) in source.match_indices(mark) {
            let rest = &source[i + mark.len()..];
            let (line, below) = rest.split_once('\n').unwrap_or((rest, ""));
            let Some((a, b)) = quoted(line) else { continue };
            // `import a, { type b } from "./c.js"`, `export * from`, `import("./c.js")`
            if let Some((c, d)) = quoted(below).filter(|(c, _)| !below[..*c].contains(';')) {
                out.push((&line[a..b], &below[c..d]));
            }
        }
    }
    out
}

/// The package.json of a module that is a single file.
pub fn leading_to(file: &str) -> String {
    let key = if file.ends_with(".js") { "main" } else { "types" };
    json!({key: file}).to_string()
}

fn package(name: &str, exports: &Value) -> String {
    json!({"name": name, "type": "module", "exports": exports}).to_string()
}

/// A long name, or one with capital letters, is `#start_of_it_HASH.ts` in `vendor`.
fn vendored(dir: &Path, part: &str) -> Option<PathBuf> {
    let plain = dir.join(part);
    if plain.exists() {
        return Some(plain);
    }
    let hash = format!("_{:.5}", format!("{:x}", Sha256::digest(part)));
    let entries = std::fs::read_dir(dir).ok()?.flatten();
    entries.map(|e| e.path()).find(|p| p.file_stem().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('#') && n.ends_with(&hash)))
}

/// The folders that a config has in its `workspace`.
fn members(config: &Value) -> Vec<globset::Glob> {
    let list = config["workspace"].as_array().or_else(|| config["workspace"]["members"].as_array());
    let globs = list.into_iter().flatten().filter_map(Value::as_str).map(|m| m.trim_start_matches("./").trim_end_matches('/'));
    globs.filter_map(|m| globset::GlobBuilder::new(m).literal_separator(true).build().ok()).collect()
}

/// Whole or not at all: another process can read it at any time.
fn write(file: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new("/")))?;
    let half = PathBuf::from(format!("{}.{}-{:?}", file.display(), std::process::id(), std::thread::current().id()));
    std::fs::write(&half, text)?;
    if let Err(e) = std::fs::rename(&half, file) {
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(file);
            if std::fs::rename(&half, file).is_ok() {
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(&half);
        return Err(e);
    }
    Ok(())
}
