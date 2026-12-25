//! semadex: the project's Kotlin classes, as the Kotlin engine writes them down in Java.
//!
//! The stubs of `/work/app/src/main/kotlin` are in `<stubs>/work/app/src/main`. That folder is one
//! more source root of the module at `/work/app`, so its Java code finds the Kotlin classes where
//! `javac` finds them compiled. The folders are made here, empty, when the project is imported: the
//! stubs arrive later, as changed files.

use std::path::{Path, PathBuf};

use base_db::{ProjectGraph, SourceRoot, SourceRootKind};

pub fn add_source_roots(graph: &mut ProjectGraph, stubs: &Path) {
    // Source sets that are modules of their own, named `project/set`.
    let separate: Vec<(PathBuf, String)> = graph
        .modules
        .iter()
        .filter_map(|module| {
            let (_, set) = module.name.split_once('/')?;
            Some((module.root.clone(), set.to_owned()))
        })
        .collect();
    for module in &mut graph.modules {
        let Ok(root) = module.root.strip_prefix("/") else {
            continue;
        };
        let sets = match module.name.split_once('/') {
            Some((_, set)) => vec![set.to_owned()],
            None => source_sets(&module.root)
                .into_iter()
                .filter(|set| {
                    let is_separate =
                        |(root, name): &(PathBuf, String)| *root == module.root && name == set;
                    !separate.iter().any(is_separate)
                })
                .collect(),
        };
        for set in sets {
            let path = stubs.join(root).join("src").join(&set);
            if std::fs::create_dir_all(&path).is_err() {
                continue;
            }
            let kind = match set.to_ascii_lowercase().contains("test") {
                true => SourceRootKind::Test,
                false => SourceRootKind::Generated,
            };
            module.source_roots.push(SourceRoot { path, kind });
        }
    }
}

/// The folders in `src`, and `main` and `test` whether they are there or not.
fn source_sets(module: &Path) -> Vec<String> {
    let mut sets = vec!["main".to_owned(), "test".to_owned()];
    let folders: Vec<PathBuf> = std::fs::read_dir(module.join("src"))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.is_dir())
        .collect();
    for folder in folders {
        if let Some(name) = folder.file_name().and_then(|name| name.to_str()) {
            if !sets.iter().any(|set| set == name) {
                sets.push(name.to_owned());
            }
        }
    }
    sets
}
