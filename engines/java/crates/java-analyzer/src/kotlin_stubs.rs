//! semadex: the project's Kotlin classes, as the Kotlin engine writes them down in Java.
//!
//! The stubs of `/work/app/src/main/kotlin` are in `<stubs>/work/app/src/main`. That folder is one
//! more source root of the module at `/work/app`, so its Java code finds the Kotlin classes where
//! `javac` finds them compiled. The folders are made here, empty, when the project is imported: the
//! stubs arrive later, as changed files.

use std::path::{Path, PathBuf};

use base_db::{ModuleData, ProjectGraph, SourceRoot, SourceRootKind};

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
    // One that stands for all modules of a build that couldn't be imported has all their classes.
    if let [all] = &mut graph.modules[..] {
        for folder in project_model::module_folders(&all.root) {
            let sets = source_sets(&folder);
            add(all, stubs, &folder, sets);
        }
    }
    for module in &mut graph.modules {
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
        let folder = module.root.clone();
        add(module, stubs, &folder, sets);
    }
}

/// Makes the stubs of the source sets in `folder` a part of `module`.
fn add(module: &mut ModuleData, stubs: &Path, folder: &Path, sets: Vec<String>) {
    let Some(root) = stub_rel_path(folder) else {
        return;
    };
    for set in sets {
        let path = stubs.join(&root).join("src").join(&set);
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

/// Maps an absolute path to a relative path under the stubs directory, preserving Windows drive
/// letters and UNC shares while keeping Unix `/work/app` as `work/app`.
fn stub_rel_path(path: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};

    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    out.push((drive as char).to_ascii_lowercase().to_string());
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    out.push("unc");
                    out.push(server);
                    out.push(share);
                }
                _ => {}
            },
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::CurDir | Component::ParentDir => {}
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_that_is_not_imported_has_the_stubs_of_all_its_modules() {
        let root = std::env::temp_dir().join(format!("semadex-modules-{}", std::process::id()));
        let stubs = root.join("stubs");
        for folder in [
            "app/src/main/java",
            "libs/core/src/main/kotlin",
            "app/build/src/x/java",
        ] {
            std::fs::create_dir_all(root.join("work").join(folder)).unwrap();
        }
        let mut graph = ProjectGraph::default();
        graph.modules.push(ModuleData {
            name: "work".to_owned(),
            root: root.join("work"),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            transitive_dependencies: false,
        });
        add_source_roots(&mut graph, &stubs);
        let below = stubs.join(stub_rel_path(&root).unwrap()).join("work");
        let mut found: Vec<&Path> = graph.modules[0]
            .source_roots
            .iter()
            .filter(|root| root.kind != SourceRootKind::Test)
            .map(|found| found.path.strip_prefix(&below).unwrap())
            .collect();
        found.sort();
        std::fs::remove_dir_all(&root).unwrap();
        let expected = ["app/src/main", "libs/core/src/main", "src/main"];
        assert_eq!(found, expected.map(Path::new));
    }
}
