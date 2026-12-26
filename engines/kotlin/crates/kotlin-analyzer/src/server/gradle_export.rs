//! Gradle's part of the export (`docs/spec/project-model.md`): the bundled
//! init script, run by the build's wrapper or `gradle`, writes the model.

use std::path::{Path, PathBuf};

use super::model_export::{
    BuildFingerprint, ExportFailure, ExportFailureKind, last_lines, stamp_for,
};

/// The init script (`editors/gradle/kotlin-analyzer.init.gradle`).
const INIT_SCRIPT: &str = include_str!("../../../../editors/gradle/kotlin-analyzer.init.gradle");

/// Files whose change can change the model, by name: properties Gradle
/// reads (the wrapper's Gradle version, Android's SDK).
const BUILD_FILE_NAMES: &[&str] = &[
    "gradle.properties",
    "gradle-wrapper.properties",
    "local.properties",
];

/// …and by the end of their name: build and settings scripts, the scripts
/// they apply and precompiled script plugins (`*.gradle(.kts)`), version
/// catalogs.
const BUILD_FILE_SUFFIXES: &[&str] = &[".gradle", ".gradle.kts", ".versions.toml"];

/// Whether a change to `path` can change the model: a build file, or any
/// file of `buildSrc` (the build's own plugins).
pub(super) fn is_build_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let named = BUILD_FILE_NAMES.contains(&name);
    let suffixed = BUILD_FILE_SUFFIXES
        .iter()
        .any(|suffix| name.ends_with(suffix));
    let in_build_src = path
        .components()
        .any(|component| component.as_os_str() == "buildSrc");
    named || suffixed || in_build_src
}

/// Glob patterns of the build files, for a file watcher.
pub(super) fn build_file_globs() -> impl Iterator<Item = String> {
    let named = BUILD_FILE_NAMES.iter().map(|name| format!("**/{name}"));
    let suffixed = BUILD_FILE_SUFFIXES
        .iter()
        .map(|suffix| format!("**/*{suffix}"));
    named
        .chain(suffixed)
        .chain(std::iter::once("**/buildSrc/**".to_owned()))
}

/// What the Gradle model of the build at `root` would be exported for:
/// this init script and the build files.
pub(super) fn stamp(root: &Path) -> String {
    stamp_for(INIT_SCRIPT, fingerprint(root))
}

/// The build files of a build — its own and its included builds', not
/// another build's below it — by path and content.
fn fingerprint(root: &Path) -> BuildFingerprint {
    let included = project_model::gradle::included_builds(root)
        .into_iter()
        .map(|build| build.directory);
    let mut files: Vec<PathBuf> = std::iter::once(root.to_path_buf())
        .chain(included)
        .flat_map(|build| project_model::gradle::own_entries(&build))
        .filter(|entry| entry.file_type().is_file() && is_build_file(entry.path()))
        .map(walkdir::DirEntry::into_path)
        .collect();
    files.sort();
    files.dedup();
    BuildFingerprint::of_files(&files)
}

/// The export's tasks read projects while they run, which the
/// configuration cache and isolated projects forbid — builds that turn
/// them on in `gradle.properties` get them turned off for the export.
const EXPORT_ARGUMENTS: &[&str] = &[
    "--quiet",
    "--no-configuration-cache",
    "-Dorg.gradle.isolated-projects=false",
    "-Dorg.gradle.unsafe.isolated-projects=false",
    // semadex: a daemon this starts would stay for three hours, with a
    // gigabyte of memory, for nothing. One that already runs is used as it is.
    "-Dorg.gradle.daemon.idletimeout=20000",
];

/// Runs the export (the build's wrapper, else `gradle` on the PATH) and
/// writes the model to `output`.
pub(super) fn export(root: &Path, output: &Path) -> Result<(), ExportFailure> {
    let failure = |kind, exit_code, detail: String| ExportFailure {
        kind,
        exit_code,
        detail,
    };
    let cache_failure =
        |error: std::io::Error| failure(ExportFailureKind::Cache, None, error.to_string());
    let directory = output.parent().ok_or_else(|| {
        failure(
            ExportFailureKind::Cache,
            None,
            "no cache directory".to_owned(),
        )
    })?;
    std::fs::create_dir_all(directory).map_err(cache_failure)?;
    let script = directory.join("kotlin-analyzer.init.gradle");
    std::fs::write(&script, INIT_SCRIPT).map_err(cache_failure)?;
    let program = project_model::gradle::launcher(root).program();
    let mut command =
        project_model::gradle::command(root, &project_model::jdk::JavaEnvironment::current());
    let result = command
        .args(EXPORT_ARGUMENTS)
        .arg("--init-script")
        .arg(&script)
        .arg("kotlinAnalyzerModel")
        .arg(format!("-PkotlinAnalyzerOutput={}", output.display()))
        .output()
        .map_err(|error| {
            failure(
                ExportFailureKind::CannotRun,
                None,
                format!("cannot run {}: {error}", program.display()),
            )
        })?;
    if result.status.success() && output.is_file() {
        return Ok(());
    }
    let detail = last_lines(&result.stderr);
    let kind = if result.status.success() {
        ExportFailureKind::NoModel
    } else {
        ExportFailureKind::BuildFailed
    };
    Err(failure(kind, result.status.code(), detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::model_export::{is_stale, stamp_path};

    /// A scratch build: `files` written under a fresh directory.
    fn build_with(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "kotlin-analyzer-export-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for (relative, text) in files {
            let file = root.join(relative);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        root
    }

    /// Records `model` as exported for the build at `root` as it is now.
    fn mark_exported(root: &Path, model: &Path) {
        std::fs::write(model, "{}").unwrap();
        std::fs::write(stamp_path(model), stamp(root)).unwrap();
    }

    fn is_stale_for(root: &Path, model: &Path) -> bool {
        is_stale(model, &stamp(root))
    }

    #[test]
    fn a_model_is_stale_until_exported_for_the_build_files_as_they_are() {
        let root = build_with(
            "stale",
            &[
                ("settings.gradle.kts", "include(\":app\")\n"),
                ("app/build.gradle.kts", "plugins { java }\n"),
            ],
        );
        let model = root.join("cache/project.json");
        std::fs::create_dir_all(model.parent().unwrap()).unwrap();
        assert!(is_stale_for(&root, &model), "a missing model");
        std::fs::write(&model, "{}").unwrap();
        assert!(is_stale_for(&root, &model), "no stamp yet");
        mark_exported(&root, &model);
        assert!(!is_stale_for(&root, &model));

        std::fs::write(
            root.join("app/build.gradle.kts"),
            "plugins { `java-library` }\n",
        )
        .unwrap();
        assert!(
            is_stale_for(&root, &model),
            "a build file written differently"
        );
        mark_exported(&root, &model);

        // Exported by another init script: stale, whatever the build files.
        let older_script = stamp_for("// an older init script", fingerprint(&root));
        std::fs::write(stamp_path(&model), older_script).unwrap();
        assert!(is_stale_for(&root, &model), "another init script");
        assert!(!project_model::gradle::is_build(&root.join("cache")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_build_file_removed_or_copied_with_its_old_time_makes_the_model_stale() {
        let root = build_with(
            "removed",
            &[
                ("settings.gradle.kts", ""),
                ("app/build.gradle.kts", "plugins { java }\n"),
                ("legacy/build.gradle.kts", "plugins { java }\n"),
            ],
        );
        let model = root.join("cache/project.json");
        std::fs::create_dir_all(model.parent().unwrap()).unwrap();
        mark_exported(&root, &model);
        // The removed one wasn't the newest: no modification time says so.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(root.join("legacy/build.gradle.kts"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        mark_exported(&root, &model);
        std::fs::remove_dir_all(root.join("legacy")).unwrap();
        assert!(is_stale_for(&root, &model), "a module removed");
        mark_exported(&root, &model);

        std::fs::create_dir_all(root.join("copied")).unwrap();
        let copied = root.join("copied/build.gradle.kts");
        std::fs::write(&copied, "plugins { java }\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&copied)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(
            is_stale_for(&root, &model),
            "a module copied with its old time"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_build_file_touched_but_unchanged_keeps_the_model_current() {
        let root = build_with(
            "touched",
            &[
                ("settings.gradle.kts", ""),
                ("build.gradle.kts", "plugins { java }\n"),
            ],
        );
        let model = root.join("cache/project.json");
        std::fs::create_dir_all(model.parent().unwrap()).unwrap();
        mark_exported(&root, &model);
        // A `git checkout` there and back: written again, the same text.
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::write(root.join("build.gradle.kts"), "plugins { java }\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(root.join("build.gradle.kts"))
            .unwrap()
            .set_modified(future)
            .unwrap();
        assert!(!is_stale_for(&root, &model));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn plugins_scripts_catalogs_and_build_src_are_build_files_but_sources_arent() {
        let root = build_with(
            "kinds",
            &[
                ("settings.gradle.kts", ""),
                (
                    "gradle/wrapper/gradle-wrapper.properties",
                    "distributionUrl=gradle-8.5-bin.zip\n",
                ),
                ("gradle/deps.versions.toml", "[versions]\n"),
                ("gradle/publishing.gradle", "// applied\n"),
                (
                    "buildSrc/src/main/kotlin/Conventions.kt",
                    "object Conventions\n",
                ),
                (
                    "buildSrc/src/main/kotlin/kotlin-conventions.gradle.kts",
                    "\n",
                ),
                ("app/src/main/kotlin/App.kt", "class App\n"),
            ],
        );
        let model = root.join("cache/project.json");
        std::fs::create_dir_all(model.parent().unwrap()).unwrap();
        mark_exported(&root, &model);
        for changed in [
            "gradle/wrapper/gradle-wrapper.properties",
            "gradle/deps.versions.toml",
            "gradle/publishing.gradle",
            "buildSrc/src/main/kotlin/Conventions.kt",
            "buildSrc/src/main/kotlin/kotlin-conventions.gradle.kts",
        ] {
            std::fs::write(root.join(changed), "// changed\n").unwrap();
            assert!(is_stale_for(&root, &model), "{changed}");
            assert!(is_build_file(&root.join(changed)), "{changed}");
            mark_exported(&root, &model);
        }
        std::fs::write(root.join("app/src/main/kotlin/App.kt"), "class Changed\n").unwrap();
        assert!(
            !is_stale_for(&root, &model),
            "a source file isn't a build file"
        );
        assert!(!is_build_file(&root.join("app/src/main/kotlin/App.kt")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_build_file_of_an_included_build_outside_the_root_makes_the_model_stale() {
        let workspace = std::env::temp_dir().join(format!(
            "kotlin-analyzer-export-included-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&workspace);
        let root = workspace.join("main");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(workspace.join("shared/lib")).unwrap();
        std::fs::write(
            root.join("settings.gradle.kts"),
            "includeBuild(\"../shared\")\n",
        )
        .unwrap();
        let included_build_file = workspace.join("shared/lib/build.gradle.kts");
        std::fs::write(&included_build_file, "").unwrap();
        let model = root.join("project.json");
        mark_exported(&root, &model);
        assert!(!is_stale_for(&root, &model));
        std::fs::write(&included_build_file, "plugins { java }\n").unwrap();
        assert!(is_stale_for(&root, &model));
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_export_runs_without_the_configuration_cache_and_isolated_projects() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "kotlin-analyzer-export-arguments-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // A wrapper that records its arguments and writes the model where
        // it's told to.
        let wrapper = root.join("gradlew");
        std::fs::write(
            &wrapper,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > arguments\nfor argument in \"$@\"; do case \"$argument\" in -PkotlinAnalyzerOutput=*) echo '{}' > \"${argument#-PkotlinAnalyzerOutput=}\";; esac; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = root.join("cache/project.json");

        export(&root, &output).unwrap();

        let arguments = std::fs::read_to_string(root.join("arguments")).unwrap();
        let arguments: Vec<&str> = arguments.lines().collect();
        for expected in [
            "--no-configuration-cache",
            "-Dorg.gradle.isolated-projects=false",
            "kotlinAnalyzerModel",
        ] {
            assert!(arguments.contains(&expected), "{expected} in {arguments:?}");
        }
        assert!(output.is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
