//! Which files belong to which tsconfig.json, and which of those projects are loaded.

use crate::compat::{Configs, WithAdded};
use crate::sources::WithSources;
use crate::uncovered::{self, Added};
use crate::pnp::{self, WithPackages};
use crate::{renamed, text};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tsrs_core::arena::Region;
use tsrs_core::{CompilerOptions, P};
use tsrs_tsoptions::ParseConfigHost;
use tsrs_vfs::{FS, bundled, osvfs};

const EXTENSIONS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
const CONFIGS: [&str; 2] = ["tsconfig.json", "jsconfig.json"];

pub fn file_system() -> Arc<dyn FS> {
    Arc::new(Configs(Arc::new(crate::flow::WithFlow(Arc::new(WithSources(Arc::new(WithAdded(disk()))))))))
}

/// The disk, with TypeScript's own declarations and the packages that Yarn keeps in archives.
pub fn disk() -> Arc<dyn FS> {
    Arc::new(bundled::wrap_fs(WithPackages(Arc::new(osvfs::fs()))))
}

/// What a config says, of which much can come from the ones it extends.
#[derive(Default)]
pub struct Config {
    pub files: Vec<PathBuf>,
    pub references: Vec<PathBuf>,
    pub types: Vec<String>,
}

pub struct Host {
    pub fs: Arc<dyn FS>,
    pub dir: String,
}

impl ParseConfigHost for Host {
    fn fs(&self) -> &dyn FS {
        &*self.fs
    }

    fn get_current_directory(&self) -> &str {
        &self.dir
    }
}

#[derive(Default)]
pub struct Projects {
    /// Every source file, and the configs that include it.
    files: Option<HashMap<PathBuf, Vec<PathBuf>>>,
    loaded: HashSet<PathBuf>,
    /// There are Vue files or the like.
    components: Vec<PathBuf>,
    /// The configs that the last look at the disk gave another content.
    changed: Vec<PathBuf>,
    /// The names of the packages in the repository.
    packages: Option<Vec<String>>,
    /// Names whose projects are all loaded.
    done: HashSet<(String, bool)>,
    /// What is wrong with a config.
    problems: HashMap<PathBuf, Vec<(PathBuf, Value)>>,
}

pub fn has_config_above(file: &Path, root: &Path) -> bool {
    file.ancestors().skip(1).take_while(|d| d.starts_with(root)).any(|d| CONFIGS.iter().any(|c| d.join(c).exists()) || crate::deno::config_in(d).is_some())
}

/// Reads a config as it is on the disk.
fn read_config(config: &Path) -> Option<Config> {
    // Everything the parser allocates is freed with the region.
    let region = Region::new(64 << 10);
    let _scope = region.enter();
    let dir = crate::platform::slash(config.parent()?);
    let name = crate::platform::slash(config);
    let host = Host { fs: Arc::new(Configs(disk())), dir };
    let (parsed, _) = tsrs_tsoptions::get_parsed_command_line_of_config_file(&name, None, None, &host, None);
    let options = &parsed?.parsed_config;
    let to_path = |s: &str| {
        let p = if cfg!(windows) { PathBuf::from(s.replace('/', "\\")) } else { PathBuf::from(s) };
        crate::platform::normalize_path(p)
    };
    let files = options.file_names.iter().map(|s| to_path(s)).collect();
    let references = options.project_references.iter().map(|r| {
        let p = to_path(&r.path);
        if p.extension().is_some_and(|e| e == "json") { p } else { p.join("tsconfig.json") }
    });
    let types = options.compiler_options.as_ref().and_then(|o| o.types.clone()).unwrap_or_default();
    Some(Config { files, references: references.collect(), types })
}

/// The compiler options of a config, as tsrs uses them. They live as long as the current region.
pub fn options_of(config: &Path, fs: &Arc<dyn FS>) -> Option<P<CompilerOptions>> {
    let host = Host { fs: fs.clone(), dir: crate::platform::slash(config.parent()?) };
    let (parsed, _) = tsrs_tsoptions::get_parsed_command_line_of_config_file(&crate::platform::slash(config), None, None, &host, None);
    parsed?.parsed_config.compiler_options
}

/// Folders of packages, and those where tools keep what they make. Others with a dot, such as
/// `.vitepress`, hold code.
fn is_no_source(p: &Path) -> bool {
    const MADE: [&str; 34] = [
        ".git", ".hg", ".svn", ".jj", ".yarn", ".pnpm-store", ".npm", ".next", ".nuxt", ".output", ".svelte-kit", ".astro", ".vercel", ".netlify", ".wrangler",
        ".turbo", ".nx", ".cache", ".parcel-cache", ".rollup.cache", ".docusaurus", ".angular", ".expo", ".tanstack", ".vinxi", ".react-router", ".vite", ".swc",
        ".temp", ".tmp", ".idea", ".history", ".obsidian", ".venv",
    ];
    let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
    let n = name(p);
    let built = matches!(n.as_str(), "cache" | "dist" | "temp") && p.parent().is_some_and(|d| matches!(name(d).as_str(), ".vitepress" | ".vuepress"));
    n == "node_modules" || MADE.contains(&n.as_str()) || n.starts_with(".pnp.") || built
}

/// The configs of a file in the folder that is closest to it.
fn nearest<'a>(f: &'a Path, owners: &'a [PathBuf]) -> impl Iterator<Item = &'a PathBuf> {
    let depth = move |o: &PathBuf| o.parent().filter(|d| f.starts_with(d)).map_or(0, |d| d.components().count());
    let most = owners.iter().map(depth).max().unwrap_or(0);
    owners.iter().filter(move |o| depth(o) == most)
}

fn read_source(file: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(crate::flow::ts_to_orig_path(file))
}

fn scan(root: &Path) -> (HashMap<PathBuf, Vec<PathBuf>>, Added, Vec<PathBuf>, Vec<String>) {
    let root = crate::platform::normalize_path(root.to_path_buf());
    let root = root.as_path();
    let (mut files, mut configs, mut components) = (HashMap::new(), Vec::new(), Vec::new());
    let (mut packages, mut denos, mut flows) = (Vec::new(), Vec::new(), Vec::new());
    let walk = ignore::WalkBuilder::new(root).hidden(false).require_git(false).filter_entry(|e| e.depth() == 0 || !is_no_source(e.path())).build();
    for e in walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_file())) {
        let p = crate::platform::normalize_path(e.into_path());
        if CONFIGS.iter().any(|c| p.ends_with(c)) {
            configs.push(p);
        } else if p.ends_with(".flowconfig") {
            flows.extend(p.parent().map(Path::to_owned));
        } else if p.extension().and_then(|x| x.to_str()).is_some_and(|x| EXTENSIONS.contains(&x)) {
            files.insert(p, Vec::new());
        } else if crate::flow::is_flow_decl_path(&p) {
            files.insert(crate::flow::orig_to_ts_path(&p), Vec::new());
        } else if crate::graph::is_mixed(&p) {
            components.push(p);
        } else if crate::deno::is_config(&p) {
            denos.extend(p.parent().map(Path::to_owned));
        } else if p.ends_with("package.json") {
            packages.extend(p.parent().map(Path::to_owned));
        }
    }
    pnp::load(root, &packages, &denos);
    let made = pnp::deno_configs();
    configs.extend(made.iter().map(|(p, _)| crate::platform::normalize_path(p.clone())));
    let mut read: HashMap<PathBuf, Config> = HashMap::new();
    while let Some(c) = configs.pop() {
        if read.contains_key(&c) {
            continue;
        }
        let Some(config) = read_config(&c) else { continue };
        for f in &config.files {
            if let Some(owners) = files.get_mut(f) {
                owners.push(c.clone());
            }
        }
        configs.extend(config.references.iter().cloned());
        read.insert(c, config);
    }
    let mut added = uncovered::add(root, &mut files, &read, &flows, read_config);
    added.texts.extend(made.into_iter().map(|(p, t)| (crate::platform::slash(&p), t)));
    let name = |d: &PathBuf| serde_json::from_str::<Value>(&std::fs::read_to_string(d.join("package.json")).ok()?).ok()?["name"].as_str().map(str::to_owned);
    let names = packages.iter().filter_map(name).filter(|n| !n.is_empty()).collect();
    (files, added, components, names)
}

fn mentions(text: &str, word: &str, whole: bool) -> bool {
    if !whole {
        // `workspace/symbol` ignores case.
        return text.to_lowercase().contains(&word.to_lowercase());
    }
    text::mentions(text, word).next().is_some()
}

/// The modules that a text imports, or may import.
fn imported(text: &str) -> impl Iterator<Item = &str> {
    let after = ["from", "import", "require"].into_iter().flat_map(move |w| text.match_indices(w).map(move |(i, _)| &text[i + w.len()..]));
    after.filter_map(|rest| {
        let rest = rest.trim_start().trim_start_matches('(').trim_start();
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
        rest[1..].split(quote).next().filter(|m| !m.contains('\n'))
    })
}

fn is_there(at: &Path) -> bool {
    let known = |e: &&str| EXTENSIONS.contains(e) || matches!(*e, "vue" | "svelte" | "astro" | "json");
    let name = at.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let bare = name.rsplit_once('.').filter(|(_, e)| known(e)).map(|(n, _)| at.with_file_name(n));
    let with = |p: &Path| EXTENSIONS.iter().any(|e| p.with_file_name(format!("{}.{e}", p.file_name().and_then(|n| n.to_str()).unwrap_or(""))).exists());
    at.exists() || with(at) || bare.is_some_and(|b| with(&b))
}

impl Projects {
    /// Whether a file has nothing to do with the rest of the repository: it is in no project and
    /// imports nothing from here. The test data of formatters and compilers has thousands of these.
    fn is_alone(&self, root: &Path, file: &Path, text: &str) -> bool {
        if self.files.as_ref().and_then(|f| f.get(file)).is_none_or(|owners| !owners.is_empty()) || text.contains("<reference") {
            return false;
        }
        let dir = file.parent().unwrap_or(root);
        let ours = |m: &str| self.packages.iter().flatten().any(|p| m.strip_prefix(p.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')));
        !imported(text).any(|m| if m.starts_with('.') { is_there(&dir.join(m)) } else { m.starts_with(['#', '/', '$']) || m.contains("${") || ours(m) })
    }

    fn known(&mut self, root: &Path) -> &HashMap<PathBuf, Vec<PathBuf>> {
        self.files.get_or_insert_with(|| {
            let (files, added, components, packages) = scan(root);
            self.components = components;
            self.packages = Some(packages);
            let before = crate::compat::replace(added.clone());
            self.changed.extend(before.changes(&added).into_iter().map(PathBuf::from));
            files
        })
    }

    pub fn has_components(&mut self, root: &Path) -> bool {
        self.known(root);
        !self.components.is_empty()
    }

    pub fn all_files(&mut self, root: &Path) -> Vec<PathBuf> {
        self.known(root);
        let files = self.files.iter().flat_map(HashMap::keys);
        let mut out: Vec<PathBuf> = files.chain(&self.components).cloned().collect();
        out.sort();
        out
    }

    /// One file below a folder for every set of projects that share files there.
    pub fn one_of_each(&mut self, root: &Path, dir: &Path) -> Vec<PathBuf> {
        self.known(root);
        let mut out: HashMap<&Vec<PathBuf>, &PathBuf> = HashMap::new();
        for (f, owners) in self.files.iter().flatten().filter(|(f, _)| f.starts_with(dir)) {
            let one = out.entry(owners).or_insert(f);
            *one = f.min(one);
        }
        out.into_values().cloned().collect()
    }

    /// Finds out about all projects, unless that is known. Gives the configs that tsrs has to read
    /// again, once.
    pub fn look(&mut self, root: &Path) -> Vec<PathBuf> {
        self.known(root);
        std::mem::take(&mut self.changed)
    }

    /// Files that contain `word` and whose project is not loaded yet, in a stable order. Those
    /// that nothing connects to other files count only if `alone`.
    pub fn mentioning(&mut self, root: &Path, word: &str, whole: bool, alone: bool) -> Vec<PathBuf> {
        // The second is a key that no name can have.
        if self.done.contains(&(format!("alone {word}"), whole)) || !self.done.insert((if alone { format!("alone {word}") } else { word.to_owned() }, whole)) {
            return Vec::new();
        }
        self.known(root);
        let files = self.files.as_ref().expect("just looked");
        // A config further up may have the file as well, but not know what its imports mean.
        let open = files.iter().filter(|(f, owners)| !nearest(f, owners).any(|o| self.loaded.contains(o)));
        let mut out: Vec<PathBuf> = open
            .filter(|(f, _)| read_source(f).is_ok_and(|t| mentions(&t, word, whole) && (alone || !self.is_alone(root, f, &t))))
            .map(|(f, _)| f.clone())
            .collect();
        out.sort();
        out
    }

    /// A file of the largest project, if none is loaded. It knows the libraries.
    pub fn largest(&mut self, root: &Path) -> Option<PathBuf> {
        self.known(root);
        if !self.loaded.is_empty() {
            return None;
        }
        let mut sizes: HashMap<&PathBuf, (usize, &PathBuf)> = HashMap::new();
        for (f, owners) in self.files.iter().flatten() {
            for o in owners {
                let (n, first) = sizes.entry(o).or_insert((0, f));
                *n += 1;
                *first = f.min(first);
            }
        }
        sizes.into_iter().max_by_key(|(o, (n, _))| (*n, std::cmp::Reverse(*o))).map(|(_, (_, f))| f.clone())
    }

    /// Names in the source files that have these words in this order.
    pub fn names_like(&mut self, root: &Path, words: &[String]) -> Vec<String> {
        self.known(root);
        let mut out = std::collections::BTreeSet::new();
        for text in self.files.iter().flat_map(HashMap::keys).filter_map(|f| read_source(f).ok()) {
            let names = text.split(|c: char| !text::is_name_char(c)).filter(|n| !n.is_empty() && n.len() < 100);
            out.extend(names.filter(|n| !out.contains(*n) && crate::search::has_words(n, words)).map(str::to_owned).collect::<Vec<_>>());
        }
        out.into_iter().take(50).collect()
    }

    /// Files of projects that are not loaded yet and that know the export `word` by another name.
    pub fn by_other_names(&mut self, root: &Path, word: &str) -> Vec<PathBuf> {
        // A key that no name can have.
        if word.is_empty() || !self.done.insert((format!("as {word}"), true)) {
            return Vec::new();
        }
        self.known(root);
        let files = self.files.as_ref().expect("just looked");
        let open: Vec<&PathBuf> = files.iter().filter(|(f, owners)| !nearest(f, owners).any(|o| self.loaded.contains(o))).map(|(f, _)| f).collect();
        if open.is_empty() {
            return Vec::new();
        }
        let texts = |want: &dyn Fn(&str) -> bool| {
            let read = |f: &PathBuf| read_source(f).ok().filter(|t| want(t)).map(|t| (f.clone(), t));
            files.keys().filter_map(read).collect::<Vec<_>>()
        };
        let others = renamed::others(root, word, &texts);
        if others == renamed::Others::default() {
            return Vec::new();
        }
        let known = |t: &str| others.names.iter().any(|n| mentions(t, n, true)) || renamed::imports(t, &others.modules);
        let mut out: Vec<PathBuf> = open.into_iter().filter(|f| read_source(f).is_ok_and(|t| known(&t) && !self.is_alone(root, f, &t))).cloned().collect();
        out.sort();
        out
    }

    /// Every source file that contains the name `word` and can have it from another file.
    pub fn connected(&mut self, root: &Path, word: &str) -> Vec<PathBuf> {
        let mut out = self.all_mentioning(root, word);
        out.retain(|f| !read_source(f).is_ok_and(|t| self.is_alone(root, f, &t)));
        out
    }

    /// Every source file that contains the name `word`.
    pub fn all_mentioning(&mut self, root: &Path, word: &str) -> Vec<PathBuf> {
        let files = self.known(root);
        let mut out: Vec<PathBuf> =
            files.keys().filter(|f| read_source(f).is_ok_and(|t| mentions(&t, word, true))).cloned().collect();
        out.sort();
        out
    }

    /// The source files that configs include, by the one that each belongs to.
    pub fn covered(&mut self, root: &Path) -> BTreeMap<PathBuf, Vec<PathBuf>> {
        let mut out: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        for (f, owners) in self.known(root) {
            // Several can include it, and tsrs takes the nearest.
            let near = |o: &&PathBuf| o.parent().filter(|d| f.starts_with(d)).map_or(0, |d| d.components().count());
            if let Some(o) = owners.iter().rev().max_by_key(near) {
                out.entry(o.clone()).or_default().push(f.clone());
            }
        }
        out.values_mut().for_each(|files| files.sort());
        out
    }

    /// Every source file. The ones that no config includes are under the root.
    pub fn everything(&mut self, root: &Path) -> BTreeMap<PathBuf, Vec<PathBuf>> {
        let mut out = self.covered(root);
        let mut rest: Vec<PathBuf> = self.known(root).iter().filter(|(_, o)| o.is_empty()).map(|(f, _)| f.clone()).collect();
        rest.sort();
        if !rest.is_empty() {
            out.insert(root.to_owned(), rest);
        }
        out
    }

    fn owners(&self, file: &Path) -> &[PathBuf] {
        let key = crate::platform::normalize_path(file.to_path_buf());
        self.files.as_ref().and_then(|f| f.get(&key)).map_or(&[], Vec::as_slice)
    }

    pub fn is_covered(&self, file: &Path) -> bool {
        !self.owners(file).is_empty()
    }

    pub fn is_loaded(&self, file: &Path) -> bool {
        let key = crate::platform::normalize_path(file.to_path_buf());
        nearest(&key, self.owners(&key)).any(|o| self.loaded.contains(o))
    }

    /// After a file was opened: tsrs has the projects of its own configs now, or will not take them.
    pub fn opened(&mut self, file: &Path) {
        let key = crate::platform::normalize_path(file.to_path_buf());
        let own: Vec<PathBuf> = nearest(&key, self.owners(&key)).cloned().collect();
        self.loaded.extend(own);
    }

    pub fn loaded(&mut self, config: &Path) {
        self.loaded.insert(crate::platform::normalize_path(config.to_path_buf()));
    }

    /// After packages came or went. Gives the package.json files.
    pub fn forget(&mut self) -> Vec<PathBuf> {
        self.files = None;
        self.loaded.clear();
        self.problems.clear();
        self.done.clear();
        pnp::manifests().into_iter().chain(pnp::deno_configs().into_iter().map(|(p, _)| p)).collect()
    }

    /// What is wrong with a config, until something in the project changes.
    pub fn problems_of(&mut self, config: &Path, find: impl FnOnce() -> Vec<(PathBuf, Value)>) -> Vec<(PathBuf, Value)> {
        self.problems.entry(config.to_owned()).or_insert_with(find).clone()
    }

    /// Forgets what `didChangeWatchedFiles` may have made untrue.
    pub fn changed(&mut self, changes: &[Value]) -> bool {
        self.done.clear();
        let config = |c: &Value| c["uri"].as_str().is_some_and(|u| u.ends_with(".json") || u.ends_with(".flowconfig"));
        if changes.iter().any(|c| c["type"] != 2 || config(c)) {
            self.files = None;
            self.loaded.clear();
            self.problems.clear();
        }
        self.files.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_names_are_not_found_inside_others() {
        assert!(mentions("a.foo()", "foo", true));
        assert!(!mentions("food $foo foo2", "foo", true));
        assert!(mentions("class FooBar", "foob", false));
    }

    #[test]
    fn test_data_is_not_connected() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        let write = |p: &str, t: &str| {
            let p = root.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, t).unwrap();
            p
        };
        write("package.json", r#"{"name": "own"}"#);
        write("a.js", "exports.name = 1");
        write("tsconfig.json", r#"{"compilerOptions": {"allowJs": true}, "include": ["a.js"], "exclude": ["b", "c", "t"]}"#);
        let near = write("b/near.js", "import { name } from '../a'");
        let named = write("c/named.js", "const { name } = require( `own/a` )");
        write("t/alone.js", "export const name = 1");
        write("t/gone.js", "import { name } from './gone/away'; import name from \"react\"");
        let mut p = Projects::default();
        assert_eq!(p.connected(&root, "name"), [root.join("a.js"), near.clone(), named.clone()]);
        assert_eq!(p.mentioning(&root, "name", true, false), [root.join("a.js"), near, named]);
        assert_eq!(p.mentioning(&root, "name", true, true).len(), 5);
    }

    #[test]
    fn files_know_their_configs_and_references_are_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        let write = |n: &str, t: &str| {
            let p = root.join(n);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, t).unwrap();
            p
        };
        let config = write("tsconfig.json", r#"{"files": [], "references": [{"path": "./tsconfig.app.json"}]}"#);
        let app = write("tsconfig.app.json", r#"{"include": ["src"], /* comments are fine */ }"#);
        let inside = write("src/a.ts", "export const name = 1");
        let outside = write("test/a.ts", "name");
        let mut p = Projects::default();
        assert_eq!(p.mentioning(&root, "name", true, true), [inside.clone(), outside.clone()]);
        assert_eq!(p.owners(&inside), std::slice::from_ref(&app));
        assert_eq!(p.owners(&outside), [root.join("tsconfig.semadex.json")]);
        assert!(p.covered(&root)[&root.join("tsconfig.semadex.json")].contains(&outside) && has_config_above(&outside, &root) && config.exists());
        assert!(p.mentioning(&root, "name", true, true).is_empty(), "asked before");
        p.loaded(&app);
        assert!(p.is_loaded(&inside) && !p.is_loaded(&outside));
    }
}
