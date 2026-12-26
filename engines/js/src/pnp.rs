//! Yarn Plug'n'Play: no `node_modules`, but a map of packages in `.pnp.cjs` and an archive for
//! each. The file system here answers as if every package had a `node_modules` with what it
//! depends on, so all that looks for packages finds them. What is read is unpacked first, into the
//! user's cache, where people and other tools can open it too.

use crate::deno::{self, Deno};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::SystemTime;
use tsrs_vfs::{Entries, FS, FileInfo};

#[derive(Default)]
struct Package {
    /// Where the packages are that it depends on, by the name it has for each.
    needs: HashMap<String, String>,
    /// One of the repository's own. It may use only what it lists.
    own: bool,
}

/// An archive, and the folder that stands for it.
struct Archive {
    zip: PathBuf,
    name: String,
}

#[derive(Default)]
struct Map {
    /// By folder.
    packages: HashMap<String, Package>,
    archives: HashMap<String, Archive>,
    /// What a package gets that it uses without listing it.
    fallback: HashMap<String, String>,
    deno: Option<Deno>,
    /// The files this is from.
    sources: Vec<(PathBuf, Option<SystemTime>)>,
}

static MAP: LazyLock<RwLock<Arc<Map>>> = LazyLock::new(RwLock::default);
static UNPACKED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// Where unpacked archives go.
static CACHE: LazyLock<String> = LazyLock::new(|| format!("{}/yarn", cache_folder()));

/// Where semadex keeps what it takes from the caches of package managers.
pub fn cache_folder() -> String {
    let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|d| d.is_absolute());
    let cache = cache.or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache"))).unwrap_or_else(std::env::temp_dir);
    cache.join("semadex").to_string_lossy().into_owned()
}

fn plain(p: &Path) -> String {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => _ = out.pop(),
            c => out.push(c),
        }
    }
    out.to_string_lossy().into_owned()
}

fn modified(p: &Path) -> Option<SystemTime> {
    p.metadata().and_then(|m| m.modified()).ok()
}

/// The data in `.pnp.cjs`, or in the file beside it.
fn data(dir: &Path) -> Option<Value> {
    if let Ok(t) = std::fs::read(dir.join(".pnp.data.json")) {
        return serde_json::from_slice(&t).ok();
    }
    let text = std::fs::read_to_string(dir.join(".pnp.cjs")).ok()?;
    let start = text.find("RAW_RUNTIME_STATE")?;
    let start = start + text[start..].find('\'')? + 1;
    let (mut json, mut chars) = (String::new(), text[start..].chars());
    // A string literal of JavaScript, with its lines continued by `\`.
    while let Some(c) = chars.next() {
        match c {
            '\'' => break,
            '\\' => match chars.next()? {
                '\n' => {}
                'n' => json.push('\n'),
                c => json.push(c),
            },
            c => json.push(c),
        }
    }
    serde_json::from_str(&json).ok()
}

impl Map {
    fn is_empty(&self) -> bool {
        self.packages.is_empty() && self.deno.is_none()
    }

    /// The folder of a package, by where `.pnp.cjs` says it is.
    fn folder(&mut self, base: &Path, project: &str, location: &str) -> String {
        let mut path = plain(&base.join(location));
        // `a/__virtual__/ID/2/b` is `a/../../b`, once for each set of peer dependencies.
        let mut id = None;
        while let Some((before, rest)) = ["/__virtual__/", "/$$virtual/"].iter().find_map(|v| path.split_once(v)) {
            let mut parts = rest.splitn(3, '/');
            let (Some(name), Some(up)) = (parts.next(), parts.next().and_then(|n| n.parse::<usize>().ok())) else { break };
            let real = plain(&Path::new(before).join("../".repeat(up)).join(parts.next().unwrap_or("")));
            id = Some(name.to_owned());
            path = real;
        }
        let Some((zip, inside)) = path.split_once(".zip/") else { return path };
        let name = zip.rsplit('/').next().unwrap_or(zip).to_owned();
        // `react-dom-virtual-2f1a..` says the name again.
        let of = id.map(|i| format!("-{}", &i[i.len().saturating_sub(10)..])).unwrap_or_default();
        let folder = format!("{}/{project}/{name}{of}", *CACHE);
        let out = format!("{folder}/{inside}");
        self.archives.entry(folder).or_insert_with(|| Archive { zip: PathBuf::from(format!("{zip}.zip")), name });
        out
    }

    fn add(&mut self, base: &Path) {
        for f in [".pnp.cjs", ".pnp.data.json"] {
            self.sources.push((base.join(f), modified(&base.join(f))));
        }
        let Some(data) = data(base) else { return };
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        base.to_string_lossy().bytes().for_each(|b| hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
        let project = format!("{:08x}", hash >> 32);
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let mut places: HashMap<(String, String), String> = HashMap::new();
        let mut all = Vec::new();
        for named in list(&data["packageRegistryData"]) {
            for version in list(&named[1]) {
                let Some(location) = version[1]["packageLocation"].as_str() else { continue };
                let folder = self.folder(base, &project, location).trim_end_matches('/').to_owned();
                let key = |v: &Value| v.as_str().unwrap_or("").to_owned();
                places.insert((key(&named[0]), key(&version[0])), folder.clone());
                all.push((named[0].is_null(), key(&version[0]), folder, version[1]["packageDependencies"].clone()));
            }
        }
        let needs = |list: &Value| {
            let mut out = HashMap::new();
            for d in list.as_array().into_iter().flatten() {
                let Some(name) = d[0].as_str() else { continue };
                // Another name for a package: `["react", ["preact", "npm:10"]]`
                let of = match &d[1] {
                    Value::String(r) => places.get(&(name.to_owned(), r.clone())),
                    Value::Array(a) if a.len() == 2 => places.get(&(a[0].as_str().unwrap_or("").to_owned(), a[1].as_str().unwrap_or("").to_owned())),
                    _ => None,
                };
                out.extend(of.map(|f| (name.to_owned(), f.clone())));
            }
            out
        };
        self.fallback.extend(needs(&data["fallbackPool"]));
        for (top, reference, folder, list) in all {
            let found = needs(&list);
            if top && data["enableTopLevelFallback"] == true {
                for (name, at) in &found {
                    self.fallback.entry(name.clone()).or_insert_with(|| at.clone());
                }
            }
            let own = top || reference.starts_with("workspace:") || reference.contains("#workspace:");
            let package = self.packages.entry(folder).or_default();
            package.own |= own;
            for (name, at) in found {
                package.needs.entry(name).or_insert(at);
            }
        }
    }

    /// Whether a package of the repository above this one has what this one does not list.
    fn is_above(&self, folder: &str, name: &str) -> bool {
        Path::new(folder).ancestors().skip(1).any(|a| a.to_str().and_then(|a| self.packages.get(a)).is_some_and(|p| p.needs.contains_key(name)))
    }

    fn at<'a>(&self, path: &'a str) -> At<'a> {
        let mut path = Cow::Borrowed(path);
        let mut from = 0;
        while let Some(i) = path[from..].find("/node_modules").map(|i| from + i) {
            let rest = &path[i + 13..];
            from = i + 13;
            if !rest.is_empty() && !rest.starts_with('/') {
                continue;
            }
            let rest = rest.trim_matches('/');
            if self.deno.is_some() && deno::is_module(rest) {
                return At::Module(path[..i].to_owned(), rest.to_owned());
            }
            let Some(package) = self.packages.get(&path[..i]) else {
                let Some(deno) = &self.deno else { continue };
                let name = crate::refactor::package(rest).unwrap_or(rest);
                if !rest.is_empty() && let Some(to) = deno.dependency(&path[..i], name) {
                    from = to.len();
                    path = Cow::Owned(format!("{to}{}", &rest[name.len()..]));
                } else if (rest.is_empty() || rest.starts_with('@') && !rest.contains('/')) && deno.is_package(&path[..i]) {
                    return At::Folder(path[..i].to_owned(), rest.to_owned());
                }
                continue;
            };
            let mut parts = rest.splitn(3, '/');
            let first = parts.next().unwrap_or("");
            if rest.is_empty() || (first.starts_with('@') && rest == first) {
                return At::Folder(path[..i].to_owned(), first.to_owned());
            }
            let name = if first.starts_with('@') { format!("{first}/{}", parts.next().unwrap_or("")) } else { first.to_owned() };
            let inside = &rest[name.len()..];
            let to = package.needs.get(&name).or_else(|| self.fallback.get(&name).filter(|_| !package.own));
            let Some(to) = to else {
                if package.own && !name.starts_with("@types/") && self.is_above(&path[..i], &name) {
                    return At::Forbidden(inside.trim_matches('/').to_owned());
                }
                continue;
            };
            from = to.len();
            path = Cow::Owned(format!("{to}{inside}"));
        }
        At::Path(path)
    }

    /// Makes sure that what is in the cache is there.
    fn unpack(&self, path: &str) {
        let Some(rest) = path.strip_prefix(CACHE.as_str()).and_then(|r| r.strip_prefix('/')) else { return };
        let Some(end) = rest.match_indices('/').nth(1).map(|(i, _)| i) else { return };
        let folder = &path[..CACHE.len() + 1 + end];
        let Some(archive) = self.archives.get(folder) else { return };
        // One at a time: several threads ask for the same package at once.
        let mut done = UNPACKED.lock().unwrap();
        if !done.insert(folder.to_owned()) {
            return;
        }
        let store = Path::new(CACHE.as_str()).join("archives").join(&archive.name);
        if !store.is_dir() && extract(&archive.zip, &store).is_err() {
            done.remove(folder);
            return;
        }
        let folder = Path::new(folder);
        if folder.read_link().is_ok_and(|l| l == store) {
            return;
        }
        let _ = std::fs::remove_file(folder);
        let _ = folder.parent().map(std::fs::create_dir_all);
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(&store, folder);
        #[cfg(windows)]
        let _ = std::os::windows::fs::symlink_dir(&store, folder);
    }
}

/// Unpacks beside the place first, so that nobody sees half of it.
fn extract(zip: &Path, to: &Path) -> Result<(), String> {
    let text = |e: &dyn std::fmt::Display| format!("{}: {e}", zip.display());
    let file = std::fs::File::open(zip).map_err(|e| text(&e))?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| text(&e))?;
    let half = to.with_file_name(format!("{}.{}", to.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    let _ = std::fs::remove_dir_all(&half);
    for i in 0..archive.len() {
        let mut f = archive.by_index(i).map_err(|e| text(&e))?;
        // Names that lead out of the folder are left out.
        let Some(name) = f.enclosed_name().filter(|_| !f.is_dir() && !f.is_symlink()) else { continue };
        let at = half.join(name);
        at.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| text(&e))?;
        let mut out = std::fs::File::create(&at).map_err(|e| text(&e))?;
        std::io::copy(&mut f, &mut out).map_err(|e| text(&e))?;
    }
    std::fs::rename(&half, to).or_else(|e| if to.is_dir() { std::fs::remove_dir_all(&half) } else { Err(e) }).map_err(|e| text(&e))
}

enum At<'a> {
    Path(Cow<'a, str>),
    /// `node_modules` of a package, or a scope in it.
    Folder(String, String),
    /// Something in a package that the one who asks does not list. Yarn refuses it.
    Forbidden(String),
    /// A module by a name that only Deno has, in `node_modules` of this folder.
    Module(String, String),
}

/// Reads the maps at and above `root`, and those of `dirs` below it. In `denos` are configs of Deno.
pub fn load(root: &Path, dirs: &[PathBuf], denos: &[PathBuf]) {
    let mut map = Map::default();
    let mut bases: Vec<&Path> = root.ancestors().chain(dirs.iter().map(PathBuf::as_path)).filter(|d| d.join(".pnp.cjs").is_file()).collect();
    bases.sort();
    bases.dedup();
    bases.into_iter().for_each(|b| map.add(b));
    map.deno = Deno::load(root, denos);
    if let Some(deno) = &mut map.deno {
        map.sources.extend(deno.sources.iter().map(|p| (p.clone(), modified(p))));
        for (dir, needs) in std::mem::take(&mut deno.needs) {
            map.packages.entry(dir).or_default().needs.extend(needs);
        }
    }
    *MAP.write().unwrap() = Arc::new(map);
    UNPACKED.lock().unwrap().clear();
}

pub fn is_used() -> bool {
    MAP.read().unwrap().packages.values().any(|p| p.own)
}

pub fn has_deno() -> bool {
    MAP.read().unwrap().deno.is_some()
}

pub fn lacks_deno() -> bool {
    MAP.read().unwrap().deno.as_ref().is_some_and(|d| d.is_missing)
}

/// `paths` that a tsconfig.json in `dir` has to have for the names that deno.json gives.
pub fn deno_paths(dir: &Path) -> Option<serde_json::Map<String, Value>> {
    let map = MAP.read().unwrap();
    let paths = &map.deno.as_ref()?.paths;
    dir.ancestors().find_map(|d| paths.get(d)).cloned()
}

/// The configs that stand for each deno.json.
pub fn deno_configs() -> Vec<(PathBuf, String)> {
    let map = MAP.read().unwrap();
    let texts = map.deno.iter().flat_map(|d| &d.texts).map(|(p, t)| (PathBuf::from(p), t.clone()));
    texts.filter(|(p, _)| p.ends_with("tsconfig.json")).collect()
}

/// Whether packages were added or removed since.
pub fn is_outdated() -> bool {
    let map = MAP.read().unwrap().clone();
    map.sources.iter().any(|(p, t)| modified(p) != *t) || map.deno.as_ref().is_some_and(Deno::has_more)
}

/// The package.json files of the repository.
pub fn manifests() -> Vec<PathBuf> {
    let map = MAP.read().unwrap();
    map.packages.iter().filter(|(_, p)| p.own).map(|(d, _)| Path::new(d).join("package.json")).collect()
}

/// What node needs in NODE_OPTIONS to find packages in `dir`.
pub fn node_options(dir: &Path) -> Option<String> {
    let map = dir.ancestors().map(|d| d.join(".pnp.cjs")).find(|p| p.is_file())?;
    let loader = map.with_file_name(".pnp.loader.mjs");
    let loader = if loader.is_file() { format!(" --experimental-loader \"file://{}\"", loader.display()) } else { String::new() };
    Some(format!("--require \"{}\"{loader}", map.display()))
}

/// How to run a program that a package brings, in `dir`.
pub fn program(root: &Path, dir: &Path, name: &str) -> Option<Command> {
    let own = dir.ancestors().take_while(|d| d.starts_with(root)).map(|d| d.join("node_modules/.bin").join(name)).find(|p| p.exists());
    if let Some(p) = own {
        return Some(Command::new(p));
    }
    let base = dir.ancestors().find(|d| d.join(".pnp.cjs").is_file())?;
    let lists = |d: &Path| {
        let package: Option<Value> = std::fs::read(d.join("package.json")).ok().and_then(|t| serde_json::from_slice(&t).ok());
        package.is_some_and(|p| ["dependencies", "devDependencies"].iter().any(|k| p[k].as_object().is_some_and(|o| o.keys().any(|n| n == name || n.ends_with(&format!("/{name}"))))))
    };
    // Yarn looks in the nearest package only, or in the topmost one.
    let nearest = dir.ancestors().find(|d| d.join("package.json").is_file())?;
    let top = match (lists(nearest), lists(base)) {
        (true, _) => false,
        (_, true) => true,
        _ => return None,
    };
    let mut c = Command::new("yarn");
    c.arg("run").args(top.then_some("-T")).arg(name);
    Some(c)
}

/// Where a path in some `node_modules` is on the disk.
pub fn real(path: &Path) -> PathBuf {
    let map = MAP.read().unwrap().clone();
    let Some(p) = path.to_str().filter(|_| !map.is_empty()) else { return path.to_owned() };
    match map.at(p) {
        At::Path(p) => {
            map.unpack(&p);
            PathBuf::from(&*p)
        }
        _ => path.to_owned(),
    }
}

/// A file of a package, without unpacking it.
pub fn read(path: &Path) -> Option<String> {
    let map = MAP.read().unwrap().clone();
    let At::Path(p) = map.at(path.to_str()?) else { return None };
    if let Ok(t) = std::fs::read_to_string(&*p) {
        return Some(t);
    }
    let (folder, archive) = map.archives.iter().find(|(f, _)| p.strip_prefix(f.as_str()).is_some_and(|r| r.starts_with('/')))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(&archive.zip).ok()?)).ok()?;
    let mut out = String::new();
    zip.by_name(&p[folder.len() + 1..]).ok()?.read_to_string(&mut out).ok()?;
    Some(out)
}

/// What Deno's rules put in a place where the disk has nothing.
fn made(path: &str) -> Option<String> {
    let map = MAP.read().unwrap().clone();
    map.deno.as_ref()?.read(path)
}

pub struct WithPackages(pub Arc<dyn FS>);

impl WithPackages {
    fn with<T>(&self, path: &str, inside: impl FnOnce(&str) -> T, other: impl FnOnce(&Map, At) -> T) -> T {
        let map = MAP.read().unwrap().clone();
        if map.is_empty() {
            return inside(path);
        }
        match map.at(path) {
            At::Path(p) => {
                map.unpack(&p);
                inside(&p)
            }
            at => other(&map, at),
        }
    }
}

/// Leads every import to an empty file. An error about that file can be told from others, and the
/// search does not go on to the packages of the folders above.
const CLOSED: &str = r#"{"types": "./index.d.ts", "exports": {".": "./index.d.ts", "./*": "./index.d.ts"}}"#;

fn closed(map: &Map, at: &At) -> Option<String> {
    match at {
        At::Forbidden(f) if f == "package.json" => Some(CLOSED.to_owned()),
        At::Forbidden(f) if f.ends_with(".d.ts") => Some(String::new()),
        At::Module(dir, name) => map.deno.as_ref()?.resolve(dir, name.strip_suffix("/package.json")?).map(|f| deno::leading_to(&f)),
        _ => None,
    }
}

/// Whether the package that `file` belongs to may import `module`. Without Yarn's map, all may.
pub fn may_import(file: &Path, module: &str) -> bool {
    let map = MAP.read().unwrap().clone();
    let own = file.ancestors().skip(1).find_map(|d| map.packages.get(d.to_str()?));
    let Some(name) = crate::refactor::package(module) else { return true };
    own.is_none_or(|p| p.needs.contains_key(name) || !map.packages.values().any(|p| p.needs.contains_key(name)))
}

/// The package.json that does not list a package, by the error about the empty file.
pub fn refused(message: &str) -> Option<PathBuf> {
    let path = message.split('\'').nth(1)?;
    let map = MAP.read().unwrap().clone();
    let is_closed = matches!(map.at(path), At::Forbidden(_));
    path.split("/node_modules/").next().filter(|_| is_closed).map(|d| Path::new(d).join("package.json"))
}

impl FS for WithPackages {
    fn use_case_sensitive_file_names(&self) -> bool {
        self.0.use_case_sensitive_file_names()
    }
    fn write_file(&self, path: &str, data: &str) -> Result<(), String> {
        self.0.write_file(path, data)
    }
    fn append_file(&self, path: &str, data: &str) -> Result<(), String> {
        self.0.append_file(path, data)
    }
    fn remove(&self, path: &str) -> Result<(), String> {
        self.0.remove(path)
    }
    fn chtimes(&self, path: &str, accessed: SystemTime, modified: SystemTime) -> Result<(), String> {
        self.0.chtimes(path, accessed, modified)
    }

    fn file_exists(&self, path: &str) -> bool {
        self.with(path, |p| made(p).is_some() || self.0.file_exists(p), |map, at| closed(map, &at).is_some())
    }

    fn read_file(&self, path: &str) -> Option<String> {
        self.with(path, |p| made(p).or_else(|| self.0.read_file(p)), |map, at| closed(map, &at))
    }

    fn directory_exists(&self, path: &str) -> bool {
        let map = MAP.read().unwrap().clone();
        if map.is_empty() {
            return self.0.directory_exists(path);
        }
        match map.at(path) {
            // Most packages are only looked for, and need no unpacking for that.
            At::Path(p) if map.packages.contains_key(p.trim_end_matches('/')) => true,
            At::Path(p) => {
                map.unpack(&p);
                // What Deno has under an address is only known by the whole address.
                deno::is_stored(&p) || self.0.directory_exists(&p)
            }
            // It can also be the start of a longer name.
            At::Module(..) => true,
            At::Folder(package, scope) => scope.is_empty() || map.packages.get(&package).is_none_or(|p| p.needs.keys().any(|n| n.starts_with(&format!("{scope}/")))),
            At::Forbidden(inside) => inside.is_empty(),
        }
    }

    fn get_accessible_entries(&self, path: &str) -> Entries {
        self.with(path, |p| self.0.get_accessible_entries(p), |map, at| {
            let At::Folder(package, scope) = at else { return Entries::default() };
            let Some(package) = map.packages.get(&package) else { return Entries::default() };
            let names = package.needs.keys();
            let mut directories: Vec<String> = names.filter_map(|n| if scope.is_empty() { n.split('/').next() } else { n.strip_prefix(&scope)?.strip_prefix('/') }).map(str::to_owned).collect();
            directories.sort();
            directories.dedup();
            let symlinks = Some(directories.iter().filter(|d| !d.starts_with('@')).cloned().collect());
            Entries { files: Vec::new(), directories, symlinks }
        })
    }

    fn stat(&self, path: &str) -> Option<FileInfo> {
        self.with(path, |p| self.0.stat(p), |_, _| None)
    }

    fn realpath(&self, path: &str) -> String {
        // A folder of the cache is a package with its own dependencies, although it shares its
        // files with others.
        self.with(path, |p| if p.starts_with(CACHE.as_str()) || deno::is_stored(p) { p.to_owned() } else { self.0.realpath(p) }, |_, _| path.to_owned())
    }
}
