//! Which files belong to which tsconfig.json, and which of those projects are loaded.

use crate::text;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tsrs_core::arena::Region;
use tsrs_tsoptions::ParseConfigHost;
use tsrs_vfs::{FS, bundled, osvfs};

const EXTENSIONS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
const CONFIGS: [&str; 2] = ["tsconfig.json", "jsconfig.json"];

pub fn file_system() -> Arc<dyn FS> {
    Arc::new(bundled::wrap_fs(osvfs::fs()))
}

struct Host {
    fs: Arc<dyn FS>,
    dir: String,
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
    /// Names whose projects are all loaded.
    done: HashSet<(String, bool)>,
}

pub fn has_config_above(file: &Path, root: &Path) -> bool {
    file.ancestors().skip(1).take_while(|d| d.starts_with(root)).any(|d| CONFIGS.iter().any(|c| d.join(c).exists()))
}

/// The files a config includes, and the configs it references.
fn read_config(config: &Path) -> Option<(Vec<PathBuf>, Vec<PathBuf>)> {
    // Everything the parser allocates is freed with the region.
    let region = Region::new(64 << 10);
    let _scope = region.enter();
    let host = Host { fs: file_system(), dir: config.parent()?.to_string_lossy().into_owned() };
    let name = config.to_string_lossy();
    let (parsed, _) = tsrs_tsoptions::get_parsed_command_line_of_config_file(&name, None, None, &host, None);
    let options = &parsed?.parsed_config;
    let files = options.file_names.iter().map(PathBuf::from).collect();
    let references = options.project_references.iter().map(|r| {
        let p = PathBuf::from(&r.path);
        if p.extension().is_some_and(|e| e == "json") { p } else { p.join("tsconfig.json") }
    });
    Some((files, references.collect()))
}

fn scan(root: &Path) -> HashMap<PathBuf, Vec<PathBuf>> {
    let (mut files, mut configs) = (HashMap::new(), Vec::new());
    let walk = ignore::WalkBuilder::new(root).require_git(false).filter_entry(|e| e.file_name() != "node_modules").build();
    for e in walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_file())) {
        let p = e.into_path();
        if CONFIGS.iter().any(|c| p.ends_with(c)) {
            configs.push(p);
        } else if p.extension().and_then(|x| x.to_str()).is_some_and(|x| EXTENSIONS.contains(&x)) {
            files.insert(p, Vec::new());
        }
    }
    let mut seen: HashSet<PathBuf> = configs.iter().cloned().collect();
    while let Some(c) = configs.pop() {
        let Some((included, references)) = read_config(&c) else { continue };
        for f in included {
            if let Some(owners) = files.get_mut(&f) {
                owners.push(c.clone());
            }
        }
        configs.extend(references.into_iter().filter(|r| seen.insert(r.clone())));
    }
    files
}

fn mentions(text: &str, word: &str, whole: bool) -> bool {
    if !whole {
        // `workspace/symbol` ignores case.
        return text.to_lowercase().contains(&word.to_lowercase());
    }
    text::mentions(text, word).next().is_some()
}

impl Projects {
    /// Files that contain `word` and whose project is not loaded yet, in a stable order.
    pub fn mentioning(&mut self, root: &Path, word: &str, whole: bool) -> Vec<PathBuf> {
        if !self.done.insert((word.to_owned(), whole)) {
            return Vec::new();
        }
        let files = self.files.get_or_insert_with(|| scan(root));
        let open = files.iter().filter(|(_, owners)| !owners.iter().any(|o| self.loaded.contains(o)));
        let mut out: Vec<PathBuf> = open
            .filter(|(f, _)| std::fs::read_to_string(f).is_ok_and(|t| mentions(&t, word, whole)))
            .map(|(f, _)| f.clone())
            .collect();
        out.sort();
        out
    }

    /// Every source file that contains the name `word`.
    pub fn all_mentioning(&mut self, root: &Path, word: &str) -> Vec<PathBuf> {
        let files = self.files.get_or_insert_with(|| scan(root));
        let mut out: Vec<PathBuf> =
            files.keys().filter(|f| std::fs::read_to_string(f).is_ok_and(|t| mentions(&t, word, true))).cloned().collect();
        out.sort();
        out
    }

    /// Every source file that a config includes.
    pub fn covered(&mut self, root: &Path) -> Vec<PathBuf> {
        let files = self.files.get_or_insert_with(|| scan(root));
        let mut out: Vec<PathBuf> = files.iter().filter(|(_, owners)| !owners.is_empty()).map(|(f, _)| f.clone()).collect();
        out.sort();
        out
    }

    fn owners(&self, file: &Path) -> &[PathBuf] {
        self.files.as_ref().and_then(|f| f.get(file)).map_or(&[], Vec::as_slice)
    }

    pub fn is_covered(&self, file: &Path) -> bool {
        !self.owners(file).is_empty()
    }

    pub fn is_loaded(&self, file: &Path) -> bool {
        self.owners(file).iter().any(|o| self.loaded.contains(o))
    }

    pub fn loaded(&mut self, config: &Path) {
        self.loaded.insert(config.to_owned());
    }

    /// Forgets what `didChangeWatchedFiles` may have made untrue.
    pub fn changed(&mut self, changes: &[Value]) {
        self.done.clear();
        let json = |c: &Value| c["uri"].as_str().is_some_and(|u| u.ends_with(".json"));
        if changes.iter().any(|c| c["type"] != 2 || json(c)) {
            self.files = None;
            self.loaded.clear();
        }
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
    fn files_know_their_configs_and_references_are_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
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
        assert_eq!(p.mentioning(&root, "name", true), [inside.clone(), outside.clone()]);
        assert_eq!(p.owners(&inside), std::slice::from_ref(&app));
        assert!(!p.is_covered(&outside) && has_config_above(&outside, &root) && config.exists());
        assert!(p.mentioning(&root, "name", true).is_empty(), "asked before");
        p.loaded(&app);
        assert!(p.is_loaded(&inside) && !p.is_loaded(&outside));
    }
}
