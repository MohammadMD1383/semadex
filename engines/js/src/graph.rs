//! Which file uses what of which other file, over all projects. Built anew for each question: that
//! takes less time than a type check, and nothing has to be kept in memory.

pub mod parse;
mod roots;
pub use roots::sources;
pub use roots::is_config;

pub use parse::{Export, TESTS, Wanted, When, is_mixed, script_ranges};
use parse::{Import, Parsed, Passed};
use crate::projects::{file_system, options_of};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tsrs_core::arena::Region;
use tsrs_core::{CompilerOptions, P, ResolutionMode, compileroptions};
use tsrs_module::{ResolutionHost, ResolverOptions, new_resolver};
use tsrs_vfs::FS;

pub struct Link {
    pub target: usize,
    pub wanted: Vec<Wanted>,
    pub line: usize,
    pub when: When,
    /// A text in the code names the file.
    text: bool,
}

/// An export that stands for one of another file. Without a name: all of them.
struct Pass {
    name: Option<String>,
    wanted: Wanted,
    target: usize,
    line: usize,
    at_load: bool,
}

pub struct File {
    pub path: PathBuf,
    pub links: Vec<Link>,
    pub exports: Vec<Export>,
    passes: Vec<Pass>,
    /// Exports by `module.exports`.
    common: bool,
    pub test: bool,
    /// Code, and not data or styles that code imports.
    pub code: bool,
    /// The first is what runs when the file is loaded.
    pub units: Vec<Unit>,
    /// The packages it imports from elsewhere, with the line, and whether only types.
    pub outside: Vec<(String, usize, bool)>,
}

pub struct Unit {
    pub name: String,
    pub exports: Vec<String>,
    pub lines: (usize, usize),
    pub hash: u64,
    pub here: Vec<(usize, bool)>,
    /// What it uses of other files, and whether only as a type.
    pub links: Vec<(usize, Wanted, bool)>,
}

pub struct Graph {
    pub files: Vec<File>,
    root: PathBuf,
    index: HashMap<PathBuf, usize>,
    /// The files that a glob can mean, in order, so that a folder is one range.
    sorted: Vec<(PathBuf, usize)>,
    packages: roots::Packages,
}

/// Where a use ends.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Found {
    pub file: usize,
    pub wanted: Wanted,
    /// The files that passed it on.
    pub through: Vec<usize>,
}

struct Host {
    fs: Arc<dyn FS>,
    dir: String,
}

impl ResolutionHost for Host {
    fn fs(&self) -> &dyn FS {
        &*self.fs
    }

    fn get_current_directory(&self) -> &str {
        &self.dir
    }
}

/// Where the declarations are that `from` leads to, for code in `dir`.
pub fn resolve(root: &Path, dir: &Path, from: &str) -> Option<PathBuf> {
    let region = Region::new(256 << 10);
    let _scope = region.enter();
    let folders = || dir.ancestors().take_while(|d| d.starts_with(root)).chain([root]);
    let host = Host { fs: file_system(), dir: dir.to_string_lossy().into_owned() };
    let config = folders().flat_map(|d| [d.join("tsconfig.json"), d.join("jsconfig.json")]).find(|c| host.fs.file_exists(&c.to_string_lossy()));
    let options = config.and_then(|c| options_of(&c, &host.fs)).unwrap_or_else(|| P::new(CompilerOptions::default()));
    let resolver = new_resolver(ResolverOptions::new(&host, options));
    let file = dir.join("semadex.ts");
    let modes = [compileroptions::RESOLUTION_MODE_ESM, compileroptions::RESOLUTION_MODE_COMMON_JS];
    let find = |from: &str| {
        modes.iter().find_map(|m| {
            let (r, _) = resolver.resolve_module_name(from, &file.to_string_lossy(), *m, None).ok()?;
            (!r.resolved_file_name.is_empty()).then(|| PathBuf::from(r.resolved_file_name))
        })
    };
    // Node's own modules are declared in one package.
    let node = || folders().map(|d| d.join(format!("node_modules/@types/node/{from}.d.ts"))).find(|f| f.is_file());
    let is_declared = |f: &Path| f.to_str().is_some_and(|f| [".d.ts", ".d.mts", ".d.cts"].iter().any(|x| f.ends_with(x)));
    match find(from) {
        // `exports` that forget the declarations hide them from newer settings, but not from people.
        Some(f) if !is_declared(&f) => {
            let types = || {
                let package = f.ancestors().find(|d| d.ends_with(Path::new("node_modules").join(from)))?;
                let json: serde_json::Value = serde_json::from_slice(&std::fs::read(package.join("package.json")).ok()?).ok()?;
                let named = package.join(json["types"].as_str().or(json["typings"].as_str())?);
                [named.clone(), named.with_extension("d.ts"), named.join("index.d.ts")].into_iter().find(|f| f.is_file())
            };
            Some(types().unwrap_or(f))
        }
        found => found.or_else(node),
    }
}

pub const SOURCES: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

/// Without `.` and `..`, as the disk would find it if nothing is a link.
pub fn plain(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => _ = out.pop(),
            c => out.push(c),
        }
    }
    out
}

/// `a/b.d.ts`, `a/b.js` and `a/b.ts` are all `a/b`.
fn stem(p: &Path) -> Option<PathBuf> {
    let s = p.to_str()?;
    let s = [".d.ts", ".d.mts", ".d.cts"].iter().find_map(|x| s.strip_suffix(x)).or_else(|| {
        let x = p.extension()?.to_str().filter(|x| SOURCES.contains(x))?;
        s.strip_suffix(x)?.strip_suffix('.')
    })?;
    Some(PathBuf::from(s))
}

/// The source file that a path without a known ending means.
fn probe(index: &HashMap<PathBuf, usize>, p: &Path) -> Option<usize> {
    let p = plain(p);
    if let Some(&i) = index.get(&p) {
        return Some(i);
    }
    let with = |p: &Path| {
        let base = p.to_str()?;
        SOURCES.iter().find_map(|x| index.get(Path::new(&format!("{base}.{x}"))).copied())
    };
    with(&p).or_else(|| with(&stem(&p)?)).or_else(|| with(&p.join("index")))
}

/// Reads all files with as many threads as there are cores.
fn read_all(files: &[PathBuf]) -> Vec<Parsed> {
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let work = || {
        let mut out = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(f) = files.get(i) else { return out };
            let text = std::fs::read_to_string(f).unwrap_or_default();
            out.push((i, parse::parse(f, &text)));
        }
    };
    let mut all: Vec<(usize, Parsed)> = std::thread::scope(|s| {
        // Deeply nested code needs more stack than a thread has by default.
        let start = |_| std::thread::Builder::new().stack_size(crate::STACK).spawn_scoped(s, work).expect("a thread can start");
        let running: Vec<_> = (0..threads).map(start).collect();
        running.into_iter().flat_map(|t| t.join().expect("a file was read")).collect()
    });
    all.sort_by_key(|(i, _)| *i);
    all.into_iter().map(|(_, p)| p).collect()
}

pub fn is_test_name(p: &Path) -> bool {
    let name = stem(p).unwrap_or_default();
    name.to_str().is_some_and(|n| [".test", ".spec", "-test", "_test", "-spec"].iter().any(|t| n.ends_with(t)))
}

/// `@a/b` of `@a/b/c`, or `node:fs`.
fn package_named(from: &str) -> Option<String> {
    let parts = if from.starts_with('@') { 2 } else { 1 };
    let name: Vec<&str> = from.split('/').take(parts).collect();
    let fine = |c: char| c.is_ascii_alphanumeric() || "-_.:~@".contains(c);
    (!from.starts_with(['.', '/', '#']) && name.len() == parts && name.iter().all(|n| !n.is_empty() && *n != "@" && n.chars().all(fine))).then(|| name.join("/"))
}

impl Unit {
    fn of(u: parse::Unit, links: Vec<(usize, Wanted, bool)>) -> Unit {
        Unit { name: u.name, exports: u.exports, lines: u.lines, hash: u.hash, here: u.here, links }
    }
}

/// The units of a file as it was, with what each exports and a hash of its code.
pub fn units_of(path: &Path, text: &str) -> Vec<parse::Unit> {
    parse::parse(path, text).units
}

/// Whether a file on disk exports what is declared at a line of it.
pub fn exports(path: &Path, line: usize, name: &str) -> bool {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    parse::parse(path, &text).exports.iter().any(|x| x.is_at(line, name))
}

impl Graph {
    /// `projects` has the source files by the config that each belongs to.
    pub fn new(root: &Path, projects: &BTreeMap<PathBuf, Vec<PathBuf>>) -> Graph {
        let mut groups: Vec<(&PathBuf, Vec<PathBuf>)> = projects.iter().map(|(c, f)| (c, f.clone())).collect();
        let mut packages = roots::Packages::find(root);
        packages.projects = groups.iter().filter_map(|(c, _)| Some(c.parent()?.to_owned())).collect();
        for f in &packages.mixed {
            let near = |(c, _): &(usize, &(&PathBuf, Vec<PathBuf>))| *c;
            let owner = groups.iter().enumerate().filter(|(_, (c, _))| c.parent().is_some_and(|d| f.starts_with(d)));
            let owner = owner.max_by_key(|(_, (c, _))| c.components().count()).as_ref().map(near);
            if let Some(i) = owner.or(if groups.is_empty() { None } else { Some(0) }) {
                groups[i].1.push(f.clone());
            }
        }
        let paths: Vec<PathBuf> = groups.iter().flat_map(|(_, f)| f.iter().cloned()).collect();
        let index: HashMap<PathBuf, usize> = paths.iter().cloned().enumerate().map(|(i, p)| (p, i)).collect();
        let parsed = read_all(&paths);
        let file = |path: &PathBuf, p: &Parsed| File {
            path: path.clone(),
            links: Vec::new(),
            exports: Vec::new(),
            passes: Vec::new(),
            common: false,
            test: p.tests || is_test_name(path),
            code: true,
            units: Vec::new(),
            outside: Vec::new(),
        };
        let files = paths.iter().zip(&parsed).map(|(f, p)| file(f, p)).collect();
        let mut sorted: Vec<(PathBuf, usize)> = paths.iter().cloned().enumerate().map(|(i, p)| (p, i)).collect();
        sorted.sort();
        let mut g = Graph { files, root: root.to_owned(), index, sorted, packages };
        let mut parsed = parsed.into_iter().enumerate();
        for (config, files) in &groups {
            g.link(config, parsed.by_ref().take(files.len()));
        }
        g
    }

    /// Finds the files that the ones of a project name.
    fn link(&mut self, config: &Path, files: impl Iterator<Item = (usize, Parsed)>) {
        let region = Region::new(256 << 10);
        let _scope = region.enter();
        let host = Host { fs: file_system(), dir: config.parent().unwrap_or(&self.root).to_string_lossy().into_owned() };
        let options = options_of(config, &host.fs).unwrap_or_else(|| P::new(CompilerOptions::default()));
        let resolver = new_resolver(ResolverOptions::new(&host, options));
        let mut known: HashMap<(PathBuf, String, bool), Option<usize>> = HashMap::new();
        let own_jsx = options.jsx_import_source.clone();
        for (i, mut parsed) in files {
            // Compiled JSX calls functions of a package, which may be this one.
            if let Some(from) = parsed.jsx.take().map(|j| if j.is_empty() { own_jsx.clone() } else { j }).filter(|j| !j.is_empty()) {
                for m in ["jsx-runtime", "jsx-dev-runtime"] {
                    let from = format!("{from}/{m}");
                    if let Some(u) = parsed.units.first_mut() {
                        u.needs.push(parse::Need { from: from.clone(), wanted: Wanted::All, require: false, types: false });
                    }
                    parsed.imports.push(Import { from, wanted: vec![Wanted::All], line: 1, when: When::First, require: false, local: None });
                }
            }
            let path = self.files[i].path.clone();
            let dir = path.parent().unwrap_or(&self.root).to_owned();
            let mut target = |g: &mut Graph, from: &str, require: bool| {
                *known.entry((dir.clone(), from.to_owned(), require)).or_insert_with(|| {
                    let find = |mode: ResolutionMode| {
                        let (r, _) = resolver.resolve_module_name(from, &path.to_string_lossy(), mode, None).ok()?;
                        (!r.resolved_file_name.is_empty()).then(|| PathBuf::from(r.resolved_file_name))
                    };
                    let (esm, cjs) = (compileroptions::RESOLUTION_MODE_ESM, compileroptions::RESOLUTION_MODE_COMMON_JS);
                    let found = if require { find(cjs).or_else(|| find(esm)) } else { find(esm).or_else(|| find(cjs)) };
                    g.target(&dir, from, found)
                })
            };
            let (mut links, mut passes, mut outside) = (Vec::new(), Vec::new(), Vec::new());
            for Import { from, wanted, line, when, require, .. } in parsed.imports {
                if let Some(target) = target(self, &from, require) {
                    links.push(Link { target, wanted, line, when, text: false });
                } else {
                    outside.extend(package_named(&from).map(|p| (p, line, when == When::Never)));
                }
            }
            for Passed { name, wanted, from, line, at_load } in parsed.passed {
                if let Some(target) = target(self, &from, false) {
                    passes.push(Pass { name, wanted, target, line, at_load });
                } else {
                    outside.extend(package_named(&from).map(|p| (p, line, !at_load)));
                }
            }
            let config = roots::is_config(&path);
            for (s, mocked) in parsed.strings {
                let wanted = vec![if mocked { Wanted::Nothing } else { Wanted::All }];
                let files = self.named(&dir, &s, config);
                links.extend(files.into_iter().filter(|t| *t != i).map(|target| Link { target, wanted: wanted.clone(), line: 1, when: When::Later, text: true }));
            }
            let mut units = Vec::new();
            for mut u in parsed.units {
                let mut links = Vec::new();
                for n in std::mem::take(&mut u.needs) {
                    links.extend(target(self, &n.from, n.require).map(|t| (t, n.wanted, n.types)));
                }
                for (s, mocked) in std::mem::take(&mut u.strings) {
                    let wanted = if mocked { Wanted::Nothing } else { Wanted::All };
                    links.extend(self.named(&dir, &s, config).into_iter().filter(|t| *t != i).map(|t| (t, wanted.clone(), false)));
                }
                units.push(Unit::of(u, links));
            }
            let f = &mut self.files[i];
            (f.links, f.passes, f.exports, f.common, f.units, f.outside) = (links, passes, parsed.exports, parsed.common, units, outside);
        }
    }

    /// The file that a module name leads to, unless it is none of the project's own.
    fn target(&mut self, dir: &Path, from: &str, found: Option<PathBuf>) -> Option<usize> {
        let relative = from.starts_with('.');
        // Styles, pictures and the like, also with a query of the bundler behind.
        let plain_name = from.split('?').next().unwrap_or(from);
        let found = found.or_else(|| Some(plain(&dir.join(plain_name))).filter(|p| relative && p.is_file()));
        let Some(p) = found else {
            if relative {
                return probe(&self.index, &dir.join(plain_name));
            }
            return self.packages.source(&self.index, dir, from);
        };
        if let Some(&i) = self.index.get(&p) {
            return Some(i);
        }
        if !p.starts_with(&self.root) || p.components().any(|c| c.as_os_str() == "node_modules") {
            return None;
        }
        // What a package of the repository was built to.
        if stem(&p).is_some() && let Some(i) = self.packages.source_of_built(&self.index, &p) {
            return Some(i);
        }
        let i = self.files.len();
        self.files.push(File { path: p.clone(), links: Vec::new(), exports: Vec::new(), passes: Vec::new(), common: false, test: false, code: false, units: vec![Unit::of(parse::Unit::default(), Vec::new())], outside: Vec::new() });
        self.index.insert(p, i);
        Some(i)
    }

    /// The files that a string in the code may mean: a path or a glob.
    fn named(&self, dir: &Path, s: &str, config: bool) -> Vec<usize> {
        let relative = s.strip_prefix('/').unwrap_or(s);
        if !s.contains(['*', '{']) {
            if !(s.starts_with("./") || s.starts_with("../") || stem(Path::new(s)).is_some()) {
                return Vec::new();
            }
            let bases = [Some(dir), self.packages.dir_of(dir), Some(self.root.as_path())];
            let mut all = bases.into_iter().flatten().filter_map(|b| probe(&self.index, &b.join(relative)));
            return all.next().filter(|i| self.files[*i].code).into_iter().collect();
        }
        // Tools name whole folders for many reasons. Code does it to load them.
        let (fixed, _) = relative.split_at(relative.find(['*', '{', '[']).unwrap_or(0));
        let Some((folder, _)) = fixed.rsplit_once('/').filter(|_| !config) else { return Vec::new() };
        let folder = plain(&dir.join(folder));
        let Some(glob) = relative.strip_prefix(&fixed[..fixed.rfind('/').map_or(0, |i| i + 1)]) else { return Vec::new() };
        let Ok(glob) = globset::GlobBuilder::new(glob).literal_separator(true).build() else { return Vec::new() };
        let glob = glob.compile_matcher();
        let matches = |p: &Path| {
            let Ok(p) = p.strip_prefix(&folder) else { return false };
            glob.is_match(p) || stem(p).is_some_and(|s| glob.is_match(format!("{}.js", s.display())))
        };
        let first = self.sorted.partition_point(|(p, _)| *p < folder);
        self.sorted[first..].iter().take_while(|(p, _)| p.starts_with(&folder)).filter(|(p, _)| matches(p)).map(|(_, i)| *i).collect()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether a folder, named from the root, has a package.json.
    pub fn is_package(&self, folder: &str) -> bool {
        self.packages.dir_of(&self.root.join(folder)).is_some_and(|d| d == self.root.join(folder))
    }

    pub fn at(&self, path: &Path) -> Option<usize> {
        self.index.get(path).copied()
    }

    pub fn name(&self, i: usize) -> String {
        let p = &self.files[i].path;
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().into_owned()
    }

    /// The files that others start, or that a tool or a user of the package reads.
    pub fn roots(&self) -> BTreeSet<usize> {
        self.packages.roots(&self.root, &self.index, &self.files.iter().map(|f| f.path.as_path()).collect::<Vec<_>>())
    }

    /// Follows names through the files that only pass them on.
    pub fn find(&self, file: usize, wanted: &Wanted) -> Vec<Found> {
        let mut out = Vec::new();
        self.follow(file, wanted, &mut Vec::new(), &mut HashSet::new(), &mut out);
        if out.is_empty() {
            out.push(Found { file, wanted: wanted.clone(), through: Vec::new() });
        }
        out
    }

    fn follow(&self, file: usize, wanted: &Wanted, through: &mut Vec<usize>, seen: &mut HashSet<(usize, Wanted)>, out: &mut Vec<Found>) {
        if !seen.insert((file, wanted.clone())) {
            return;
        }
        let f = &self.files[file];
        let here = Found { file, wanted: wanted.clone(), through: through.clone() };
        let next: Vec<(usize, &Wanted)> = match wanted {
            Wanted::Nothing => return out.push(here),
            // `import a from "./common.js"` gives all that it exports.
            Wanted::Name(n) if f.common && n == "default" => return out.push(Found { wanted: Wanted::All, ..here }),
            Wanted::All => {
                out.push(here);
                f.passes.iter().map(|p| (p.target, &p.wanted)).collect()
            }
            Wanted::Name(n) => {
                if f.exports.iter().any(|e| e.name == *n || e.name == "export =") {
                    return out.push(here);
                }
                match f.passes.iter().find(|p| p.name.as_ref() == Some(n)) {
                    Some(p) => vec![(p.target, &p.wanted)],
                    // `export *` leaves the default out.
                    None if n == "default" => Vec::new(),
                    None => f.passes.iter().filter(|p| p.name.is_none()).map(|p| (p.target, wanted)).collect(),
                }
            }
        };
        through.push(file);
        for (target, wanted) in next {
            self.follow(target, wanted, through, seen, out);
        }
        through.pop();
    }

    /// The file whose exports together are the export `name`: `export * as name from "./file"`.
    pub fn namespace(&self, file: usize, name: &str) -> Option<usize> {
        self.namespace_of(file, name, &mut HashSet::new())
    }

    fn namespace_of(&self, file: usize, name: &str, seen: &mut HashSet<(usize, String)>) -> Option<usize> {
        if !seen.insert((file, name.to_owned())) {
            return None;
        }
        let f = &self.files[file];
        match f.passes.iter().find(|p| p.name.as_deref() == Some(name)) {
            Some(Pass { wanted: Wanted::All, target, .. }) => Some(*target),
            Some(Pass { wanted: Wanted::Name(n), target, .. }) => self.namespace_of(*target, n, seen),
            Some(_) => None,
            None => f.passes.iter().filter(|p| p.name.is_none()).find_map(|p| self.namespace_of(p.target, name, seen)),
        }
    }

    /// The names by which a file exports something of another file, or its own.
    pub fn names_for(&self, file: usize, what: &(usize, Wanted)) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        self.collect_names(file, what, &mut HashSet::new(), &mut out);
        out
    }

    fn collect_names(&self, file: usize, what: &(usize, Wanted), seen: &mut HashSet<usize>, out: &mut BTreeSet<String>) {
        if !seen.insert(file) {
            return;
        }
        if let (true, Wanted::Name(n)) = (file == what.0, &what.1) {
            out.insert(n.clone());
        }
        for p in &self.files[file].passes {
            match &p.name {
                Some(n) if p.wanted != Wanted::All => {
                    if self.find(p.target, &p.wanted).iter().any(|f| f.file == what.0 && f.wanted == what.1) {
                        out.insert(n.clone());
                    }
                }
                Some(_) => {}
                None => self.collect_names(p.target, what, seen, out),
            }
        }
    }

    /// The files that must be there when a file is loaded, with the line that names each.
    pub fn loads(&self, i: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        let f = &self.files[i];
        let links = f.links.iter().filter(|l| l.when == When::First).map(|l| (l.target, l.line));
        links.chain(f.passes.iter().filter(|p| p.at_load).map(|p| (p.target, p.line)))
    }

    /// Every import of another file of the project, with its line.
    pub fn uses(&self, i: usize) -> impl Iterator<Item = (usize, usize, When)> + '_ {
        let f = &self.files[i];
        let links = f.links.iter().filter(|l| !l.text).map(|l| (l.target, l.line, l.when));
        links.chain(f.passes.iter().map(|p| (p.target, p.line, if p.at_load { When::First } else { When::Never })))
    }

    /// The files that pass an export on by its name, by where it is.
    pub fn passers(&self) -> HashMap<(usize, Wanted), Vec<usize>> {
        let mut out: HashMap<_, Vec<usize>> = HashMap::new();
        for (i, f) in self.files.iter().enumerate() {
            for p in f.passes.iter().filter(|p| p.name.is_some() && p.wanted != Wanted::All) {
                self.find(p.target, &p.wanted).into_iter().for_each(|f| out.entry((f.file, f.wanted)).or_default().push(i));
            }
        }
        out
    }

    /// What loading a file loads besides, and whether that is gone at run time. Without what it
    /// only passes on: a change there rarely matters to those who take something else.
    pub fn needed(&self, i: usize) -> impl Iterator<Item = (usize, bool)> + '_ {
        self.files[i].links.iter().filter(|l| l.when != When::Later).map(|l| (l.target, l.when == When::Never))
    }

    /// The files that a file names to pass on what they export.
    pub fn passed(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        self.files[i].passes.iter().map(|p| p.target)
    }
}
