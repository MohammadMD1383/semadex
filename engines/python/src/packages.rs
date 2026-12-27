//! The projects of a repository that has several, such as `libs/core` and `libs/openai`.

use crate::env;
use ruff_db::files::File;
use ruff_db::system::{OsSystem, SystemPath, SystemPathBuf};
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use ty_module_resolver::{PackageSettings, package_around, set_packages};
use ty_project::{Db as _, ProjectDatabase};

/// Finds them, and tells the module resolver.
pub fn find(root: &Path) {
    let Some(system_root) = SystemPathBuf::from_path_buf(root.to_path_buf()).ok() else { return };
    let mut all: Vec<PackageSettings> = folders(root).iter().filter_map(|folder| settings(root, folder)).collect();
    if all.iter().all(|p| p.folder == system_root) {
        return;
    }
    if !all.iter().any(|p| p.folder == system_root) {
        all.extend(settings(root, root));
    }
    all.sort_by(|a, b| a.folder.cmp(&b.folder));
    // One without an environment of its own shares those of the others, before what the system has.
    if env::chosen(root).is_none() {
        let mut shared: Vec<SystemPathBuf> = Vec::new();
        for path in all.iter().flat_map(|p| &p.installed) {
            if !shared.contains(path) {
                shared.push(path.clone());
            }
        }
        all.iter_mut().filter(|p| p.installed.is_empty()).for_each(|p| p.installed.clone_from(&shared));
    }
    set_packages(&OsSystem::new(&system_root), all);
}

/// Folders with a file that describes a project.
fn folders(root: &Path) -> Vec<PathBuf> {
    let walk = ignore::WalkBuilder::new(root).require_git(false).filter_entry(|e| {
        let is_folder = e.file_type().is_some_and(|t| t.is_dir());
        !is_folder || e.depth() == 0 || e.file_name() != "node_modules" && !e.path().join("pyvenv.cfg").exists()
    }).build();
    let mut all: Vec<PathBuf> = walk.flatten().filter(|e| is_description(e.path())).filter_map(|e| Some(e.path().parent()?.to_path_buf())).collect();
    all.sort();
    all.dedup();
    all
}

fn is_description(file: &Path) -> bool {
    match file.file_name().and_then(|n| n.to_str()) {
        // Others have it for the settings of a tool.
        Some("pyproject.toml") => std::fs::read_to_string(file).is_ok_and(|t| ["[project]", "[tool.poetry]", "[build-system]"].iter().any(|s| t.contains(s))),
        // Not a module of a package that is called so.
        Some("setup.py") => {
            let is_in_package = file.with_file_name("__init__.py").exists();
            !is_in_package && std::fs::read_to_string(file).is_ok_and(|t| t.contains("setup(") && ["setuptools", "distutils", "skbuild"].iter().any(|s| t.contains(s)))
        }
        Some("setup.cfg") => std::fs::read_to_string(file).is_ok_and(|t| t.contains("[metadata]")),
        _ => false,
    }
}

fn settings(root: &Path, folder: &Path) -> Option<PackageSettings> {
    let below: Vec<&str> = folder.strip_prefix(root).ok()?.iter().filter_map(|p| p.to_str()).collect();
    let is_below = |names: &[&str]| below.iter().any(|p| names.contains(p));
    // What tests build and install, which is made to clash.
    if is_below(&["tests", "test", "testdata", "test_data", "fixtures", "testing", "templates", "template"]) {
        return None;
    }
    let is_package = |p: &Path| p.join("__init__.py").is_file() || p.join("__init__.pyi").is_file();
    let mut roots = env::source_roots(folder);
    let name = std::fs::read_to_string(folder.join("pyproject.toml")).ok().and_then(|t| t.parse::<toml::Table>().ok());
    let name = name.and_then(|t| Some(t.get("project")?.get("name")?.as_str()?.to_string()));
    let name = name.or_else(|| Some(folder.file_name()?.to_str()?.to_string())).unwrap_or_default();
    // As ty does for one project.
    for inner in ["src", &name, "python"] {
        let path = folder.join(inner);
        if path.is_dir() && !is_package(&path) && !roots.contains(&path) && (inner != name || path.join(&name).is_dir()) {
            roots.push(path);
        }
    }
    roots.push(folder.to_path_buf());
    let installed = env::own(folder).map(|e| installed(&e)).unwrap_or_default();
    let paths = |all: Vec<PathBuf>| all.into_iter().filter_map(|p| SystemPathBuf::from_path_buf(p).ok()).collect();
    Some(PackageSettings {
        folder: SystemPathBuf::from_path_buf(folder.to_path_buf()).ok()?,
        roots: paths(roots),
        installed: paths(installed),
        is_shared: folder == root || !is_below(&["examples", "example", "docs", "doc", "samples", "demo", "demos", "benchmarks", "templates", "cookbook", "cookbooks"]),
    })
}

/// Where an environment keeps its packages.
fn installed(environment: &Path) -> Vec<PathBuf> {
    let mut all = vec![environment.join("Lib/site-packages")];
    for lib in ["lib", "lib64"] {
        let versions = std::fs::read_dir(environment.join(lib)).into_iter().flatten().flatten().map(|e| e.path());
        all.extend(versions.filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("python"))).map(|p| p.join("site-packages")));
    }
    let mut seen = Vec::new();
    all.retain(|p| p.canonicalize().is_ok_and(|real| p.is_dir() && !seen.contains(&real) && { seen.push(real); true }));
    all
}

/// The folder of the project that a file belongs to.
pub fn home(db: &ProjectDatabase, file: File) -> &SystemPath {
    let path = crate::text::disk_path(db, file);
    path.and_then(package_around).map_or_else(|| db.project().root(db), |p| &p.folder)
}

/// Modules by name. Each project of a repository may have a `tests.helper`, and means its own by it.
#[derive(Default)]
pub struct Modules {
    by_name: FxHashMap<String, Vec<usize>>,
    homes: Vec<Option<&'static SystemPath>>,
}

impl Modules {
    /// The name of each module and its file, in the order of their numbers.
    pub fn new<'a>(all: impl Iterator<Item = (Option<&'a str>, &'a SystemPath)>) -> Self {
        let mut m = Self::default();
        for (i, (name, path)) in all.enumerate() {
            m.homes.push(package_around(path).map(|p| p.folder.as_path()));
            if let Some(name) = name {
                m.by_name.entry(name.to_string()).or_default().push(i);
            }
        }
        m
    }

    /// What the module with the number `from` gets by this name.
    pub fn get(&self, from: usize, name: &str) -> Option<usize> {
        let all = self.by_name.get(name)?;
        all.iter().find(|m| self.homes[**m] == self.homes[from]).or(all.first()).copied()
    }

    pub fn has(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }
}
