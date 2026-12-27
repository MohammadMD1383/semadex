//! The model guessed from directory layout, when Gradle hasn't exported one:
//! a module per `build.gradle(.kts)` of the build at the root and of the
//! builds it includes (not of another build below it), a source set per
//! `src/<name>/kotlin` or `src/<name>/java`.

use std::path::{Path, PathBuf};

use crate::{
    Classpath, CompilerOptions, ModelOrigin, Module, ModuleId, Platform, ProjectModel, SourceSet,
    SourceSetId, SourceSetKind,
};

/// Directories outside source directories that hold no workspace sources:
/// build output by its usual names, and those that never hold sources
/// (unless a model lists one explicitly, as Gradle does for generated code
/// under `build/`).
pub fn is_excluded_directory(name: &str) -> bool {
    let build_output = matches!(
        name,
        "build" | "out" | "target" | "bazel-bin" | "bazel-out" | "bazel-testlogs"
    );
    build_output || never_holds_sources(name)
}

/// Directories that hold no sources even inside a source directory, where
/// any other name may be a package (`build`, `target`): tools' own
/// (`.git`, `.gradle`, `.idea`, `.kotlin`, `.kotlin-analyzer`) and
/// `node_modules`.
pub fn never_holds_sources(name: &str) -> bool {
    matches!(
        name,
        ".gradle" | ".git" | ".idea" | "node_modules" | ".kotlin"
    ) || name.starts_with(".kotlin-analyzer")
}

pub(crate) fn discover(root: &Path) -> ProjectModel {
    let mut module_directories: Vec<(PathBuf, String)> = module_directories_under(root)
        .into_iter()
        .map(|directory| {
            let path = gradle_path(root, &directory);
            (directory, path)
        })
        .collect();
    let without_build = module_directories.is_empty();
    if without_build {
        module_directories.push((root.to_path_buf(), ":".to_owned()));
    }
    for build in crate::gradle::included_builds(root) {
        for directory in module_directories_under(&build.directory) {
            let path = build.module_path(&directory);
            module_directories.push((directory, path));
        }
    }
    module_directories.sort();
    module_directories.dedup_by(|first, second| first.0 == second.0);

    let generating = crate::generators::modules_with_generators(root, &module_directories);
    let mut modules = Vec::new();
    let mut source_sets: Vec<SourceSet> = Vec::new();
    for (directory, name) in module_directories {
        let module_id = ModuleId(modules.len() as u32);
        let mut ids = Vec::new();
        let mut by_convention = source_sets_by_convention(&directory);
        // semadex: files that lie anywhere.
        if by_convention.is_empty() && without_build {
            by_convention.push(("main".to_owned(), vec![directory.clone()]));
        }
        // semadex: what the build writes, or would when it ran.
        if generating.contains(&directory)
            && let Some((_, directories)) = by_convention
                .iter_mut()
                .find(|(name, _)| matches!(name.as_str(), "main" | "commonMain"))
        {
            directories.push(Module::default_build_directory(&directory).join("generated"));
        }
        for (name, directories) in by_convention {
            let id = SourceSetId(source_sets.len() as u32);
            ids.push(id);
            source_sets.push(SourceSet {
                id,
                module: module_id,
                kind: SourceSetKind::of_name(&name),
                platform: Platform::of_name(&name),
                name,
                directories,
                dependencies: Vec::new(),
                libraries: Vec::new(),
                // Libraries are unknown: names from them can't be judged.
                classpath: Classpath::Partial,
                unresolved: Vec::new(),
                compiler: CompilerOptions::default(),
            });
        }
        modules.push(Module {
            name,
            build_directory: Module::default_build_directory(&directory),
            directory,
            source_sets: ids,
        });
    }
    // Without the build's dependency graph, every source set sees every
    // main source set, and tests also see every test-fixtures one — except
    // that Kotlin Multiplatform's common code sees only common code, not
    // the platform source sets (`jvmMain`, `iosMain`) built on it.
    let kinds: Vec<(SourceSetId, SourceSetKind, bool)> = source_sets
        .iter()
        .map(|source_set| (source_set.id, source_set.kind, is_common(&source_set.name)))
        .collect();
    // semadex: a platform's tests are built on the common tests of their module.
    let common_tests = |id: SourceSetId| -> Vec<SourceSetId> {
        let of_module = modules
            .iter()
            .find(|module| module.source_sets.contains(&id));
        kinds
            .iter()
            .filter(|(_, kind, common)| *common && *kind == SourceSetKind::Test)
            .map(|(id, _, _)| *id)
            .filter(|id| of_module.is_some_and(|module| module.source_sets.contains(id)))
            .collect()
    };
    for source_set in &mut source_sets {
        let sees_fixtures = source_set.kind == SourceSetKind::Test;
        let sees_only_common = is_common(&source_set.name);
        source_set.dependencies = kinds
            .iter()
            .filter(|(id, _, _)| *id != source_set.id)
            .filter(|(_, _, common)| *common || !sees_only_common)
            .filter(|(_, kind, _)| {
                *kind == SourceSetKind::Main
                    || (sees_fixtures && *kind == SourceSetKind::TestFixtures)
            })
            .map(|(id, _, _)| *id)
            .collect();
        if sees_fixtures && !sees_only_common {
            let seen = common_tests(source_set.id);
            source_set.dependencies.extend(seen);
        }
    }
    ProjectModel::new(
        root.to_path_buf(),
        ModelOrigin::DirectoryConvention,
        modules,
        source_sets,
        None,
    )
}

/// The directories of the build at `build` holding a `build.gradle(.kts)`.
fn module_directories_under(build: &Path) -> Vec<PathBuf> {
    crate::gradle::own_entries(build)
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy();
            entry.file_type().is_file() && (name == "build.gradle" || name == "build.gradle.kts")
        })
        .filter_map(|entry| entry.path().parent().map(Path::to_path_buf))
        .collect()
}

/// Kotlin Multiplatform's common source sets: `commonMain`, `commonTest`.
fn is_common(name: &str) -> bool {
    name.starts_with("common")
}

/// `src/<name>/{kotlin,java}` directories of a module, by source set name.
fn source_sets_by_convention(module_directory: &Path) -> Vec<(String, Vec<PathBuf>)> {
    let Ok(entries) = std::fs::read_dir(module_directory.join("src")) else {
        return Vec::new();
    };
    let mut found: Vec<(String, Vec<PathBuf>)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let directories: Vec<PathBuf> = ["kotlin", "java"]
                .iter()
                .map(|language| entry.path().join(language))
                .filter(|directory| directory.is_dir())
                .collect();
            (!directories.is_empty()).then_some((name, directories))
        })
        .collect();
    // `main` first, so it gets the lowest id of its module.
    found.sort_by_key(|(name, _)| (name != "main", name.clone()));
    found
}

fn gradle_path(root: &Path, module_directory: &Path) -> String {
    let relative = module_directory
        .strip_prefix(root)
        .unwrap_or(module_directory);
    let segments: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    format!(":{}", segments.join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    #[test]
    fn modules_and_source_sets_follow_directory_conventions() {
        let root = std::env::temp_dir().join(format!("ka-convention-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        touch(&root.join("settings.gradle.kts"));
        touch(&root.join("api/build.gradle.kts"));
        touch(&root.join("api/src/main/kotlin/A.kt"));
        touch(&root.join("api/src/test/kotlin/ATest.kt"));
        touch(&root.join("api/build/generated/B.kt"));
        touch(&root.join("core/build.gradle"));
        touch(&root.join("core/src/main/java/C.java"));

        let model = discover(&root);
        let paths: Vec<&str> = model.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(paths, vec![":api", ":core"]);
        let api_test = model
            .source_set_of(&root.join("api/src/test/kotlin/ATest.kt"))
            .unwrap();
        let core_main = model
            .source_set_of(&root.join("core/src/main/java/C.java"))
            .unwrap();
        let api_main = model
            .source_set_of(&root.join("api/src/main/kotlin/A.kt"))
            .unwrap();
        assert_eq!(model.source_set(api_test).kind, SourceSetKind::Test);
        // Without the build, libraries are unknown.
        assert_eq!(model.source_set(api_main).classpath, Classpath::Partial);
        assert!(model.visible_source_sets(api_main).contains(&core_main));
        assert!(!model.visible_source_sets(api_main).contains(&api_test));
        assert_eq!(
            model.source_set_of(&root.join("api/build/generated/B.kt")),
            None
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn modules_with_generators_say_where_their_build_writes() {
        let root = std::env::temp_dir().join(format!("ka-generators-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        touch(&root.join("settings.gradle.kts"));
        for (module, text) in [
            ("client", "plugins { id(\"org.example.client\") }"),
            ("own", "plugins { id(\"com.google.devtools.ksp\") }"),
            ("plain", "// kspoon"),
        ] {
            touch(&root.join(format!("{module}/src/main/kotlin/A.kt")));
            std::fs::write(root.join(module).join("build.gradle.kts"), text).unwrap();
        }
        let plugins = root.join("buildSrc/src/main/kotlin/org/example");
        touch(&plugins.join("client.gradle.kts"));
        std::fs::write(
            plugins.join("client.gradle.kts"),
            "plugins { id(\"org.example.base\") }",
        )
        .unwrap();
        std::fs::write(
            plugins.join("base.gradle.kts"),
            "apply(plugin = \"kotlin-kapt\")",
        )
        .unwrap();

        let model = discover(&root);
        let generated: Vec<PathBuf> = model
            .source_sets
            .iter()
            .flat_map(|source_set| source_set.directories.iter())
            .filter(|directory| directory.ends_with("build/generated"))
            .cloned()
            .collect();
        assert_eq!(
            generated,
            [
                root.join("client/build/generated"),
                root.join("own/build/generated")
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn files_without_a_build_get_a_standard_library_or_a_note() {
        let root = std::env::temp_dir().join(format!("ka-convention-loose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        touch(&root.join("scratch/A.kt"));
        let library = crate::Library {
            coordinates: None,
            jar: PathBuf::from("/lib/kotlin-stdlib.jar"),
            sources_jar: None,
        };

        let mut model = discover(&root);
        let own = model.source_set_of(&root.join("scratch/A.kt")).unwrap();
        model.set_standard_library(|| Some(library.clone()));
        assert_eq!(
            model.source_set(own).libraries,
            std::slice::from_ref(&library)
        );

        let mut model = discover(&root);
        model.set_standard_library(|| None);
        let note = model.missing_libraries_note(None).unwrap();
        assert!(note.contains("Kotlin's standard library"), "{note}");

        // A build says itself which one, but only once it is exported.
        touch(&root.join("build.gradle.kts"));
        touch(&root.join("src/main/kotlin/B.kt"));
        let mut model = discover(&root);
        model.set_standard_library(|| Some(library.clone()));
        assert_eq!(model.source_sets[0].libraries, [library]);
        assert_eq!(model.source_sets[0].classpath, Classpath::Partial);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn included_builds_outside_the_root_are_modules_too() {
        let workspace =
            std::env::temp_dir().join(format!("ka-convention-included-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        let root = workspace.join("main");
        touch(&root.join("app/build.gradle.kts"));
        std::fs::write(
            root.join("settings.gradle.kts"),
            "include(\":app\")\nincludeBuild(\"../shared\")\n",
        )
        .unwrap();
        touch(&root.join("app/src/main/kotlin/App.kt"));
        touch(&workspace.join("shared/settings.gradle.kts"));
        touch(&workspace.join("shared/lib/build.gradle.kts"));
        touch(&workspace.join("shared/lib/src/main/kotlin/Lib.kt"));
        // Not included: not a module.
        touch(&workspace.join("other/build.gradle.kts"));
        touch(&workspace.join("other/src/main/kotlin/Other.kt"));

        let model = discover(&root);
        let paths: Vec<&str> = model
            .modules
            .iter()
            .map(|module| module.name.as_str())
            .collect();
        assert_eq!(paths, [":app", ":shared:lib"]);
        let app = model
            .source_set_of(&root.join("app/src/main/kotlin/App.kt"))
            .unwrap();
        let lib = model
            .source_set_of(&workspace.join("shared/lib/src/main/kotlin/Lib.kt"))
            .unwrap();
        assert!(model.visible_source_sets(app).contains(&lib));
        assert_eq!(
            model.source_set_of(&workspace.join("other/src/main/kotlin/Other.kt")),
            None
        );
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn multiplatform_and_android_source_sets_are_main_or_test_by_name() {
        let root = std::env::temp_dir().join(format!("ka-convention-kmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        touch(&root.join("settings.gradle.kts"));
        touch(&root.join("shared/build.gradle.kts"));
        let sets = [
            ("commonMain", SourceSetKind::Main),
            ("iosMain", SourceSetKind::Main),
            ("commonTest", SourceSetKind::Test),
            ("androidUnitTest", SourceSetKind::Test),
            ("demo", SourceSetKind::Main),
            ("testDemo", SourceSetKind::Test),
            ("androidTest", SourceSetKind::Test),
            ("testFixtures", SourceSetKind::TestFixtures),
        ];
        for (name, _) in sets {
            touch(&root.join(format!("shared/src/{name}/kotlin/F.kt")));
        }

        let model = discover(&root);
        let set_of = |name: &str| {
            model
                .source_set_of(&root.join(format!("shared/src/{name}/kotlin/F.kt")))
                .unwrap()
        };
        for (name, kind) in sets {
            assert_eq!(model.source_set(set_of(name)).kind, kind, "{name}");
        }
        let ios_sees = model.visible_source_sets(set_of("iosMain"));
        assert!(ios_sees.contains(&set_of("commonMain")));
        assert!(!ios_sees.contains(&set_of("commonTest")));
        let common_test_sees = model.visible_source_sets(set_of("commonTest"));
        assert!(common_test_sees.contains(&set_of("commonMain")));
        let unit_test_sees = model.visible_source_sets(set_of("androidUnitTest"));
        assert!(unit_test_sees.contains(&set_of("commonTest")));
        // Common code doesn't see the platforms built on it.
        let common_sees = model.visible_source_sets(set_of("commonMain"));
        assert!(!common_sees.contains(&set_of("iosMain")));
        assert!(!common_test_sees.contains(&set_of("demo")));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
