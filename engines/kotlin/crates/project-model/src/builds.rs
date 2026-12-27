//! The builds a workspace folder holds (`docs/spec/project-model.md`,
//! "Several builds under one folder"): Gradle builds, then Maven builds.

use std::path::{Path, PathBuf};

use crate::gradle::{has_settings, included_builds, is_build, lexically_normal};

/// The builds a workspace folder holds, the folder first when it is a
/// Gradle build: every directory below it with a settings file that no
/// build before it includes, then every one with a build file alone that is
/// in none of those (Gradle 8 runs it as a build of its own), then every
/// Maven build in none of those and no module of a Maven build before it —
/// never under a `src` directory (a test's fixture builds), `buildSrc` or
/// an excluded directory. A folder holding none is itself (its directories
/// read by convention).
pub fn builds_in(folder: &Path) -> Vec<PathBuf> {
    let folder = lexically_normal(folder);
    let directories = directories_below(&folder);
    let mut gradle = GradleBuilds::default();
    gradle.add_settings_builds(&folder, &directories);
    gradle.add_build_files_alone(&directories);
    let mut builds = gradle.builds;
    let mut owned = gradle.owned;
    let maven_builds = maven_builds(&folder, &directories, &owned);
    for m in &maven_builds {
        owned.extend(crate::maven::module_directories(m));
    }
    builds.extend(maven_builds);
    let bazel_builds = bazel_builds(&folder, &directories, &owned);
    owned.extend(bazel_builds.iter().cloned());
    builds.extend(bazel_builds);
    let amper_builds = amper_builds(&folder, &directories, &owned);
    for a in &amper_builds {
        owned.extend(crate::amper::module_directories(a));
    }
    builds.extend(amper_builds);
    let ant_builds = ant_builds(&folder, &directories, &owned);
    builds.extend(ant_builds);
    if builds.is_empty() {
        builds.push(folder);
    }
    builds
}

/// Every directory below `folder` a build may be in, by path.
fn directories_below(folder: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(folder)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            let skipped = entry.file_type().is_dir()
                && (crate::convention::is_excluded_directory(&name)
                    || name == "src"
                    || name == "buildSrc");
            entry.depth() == 0 || !skipped
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.depth() > 0 && entry.file_type().is_dir())
        .map(walkdir::DirEntry::into_path)
        .collect()
}

/// The Gradle builds found so far, and the directories they own: their
/// own and their included builds', each with everything below it.
#[derive(Default)]
struct GradleBuilds {
    builds: Vec<PathBuf>,
    owned: Vec<PathBuf>,
}

impl GradleBuilds {
    /// The folder, when it is a build, and every directory with a settings
    /// file that no build before it includes.
    fn add_settings_builds(&mut self, folder: &Path, directories: &[PathBuf]) {
        let folder = folder.to_path_buf();
        let with_settings = directories
            .iter()
            .filter(|directory| has_settings(directory));
        let candidates = std::iter::once(&folder)
            .filter(|folder| is_build(folder))
            .chain(with_settings);
        for candidate in candidates {
            if self.owned.contains(candidate) {
                continue;
            }
            self.owned.push(candidate.clone());
            self.owned.extend(
                included_builds(candidate)
                    .into_iter()
                    .map(|build| build.directory),
            );
            self.builds.push(candidate.clone());
        }
    }

    /// Every directory with a build file alone in none of the builds.
    fn add_build_files_alone(&mut self, directories: &[PathBuf]) {
        for directory in directories {
            let build_file_alone = is_build(directory) && !has_settings(directory);
            if build_file_alone && !self.owns(directory) {
                self.owned.push(directory.clone());
                self.builds.push(directory.clone());
            }
        }
    }

    fn owns(&self, directory: &Path) -> bool {
        self.owned.iter().any(|owner| directory.starts_with(owner))
    }
}

/// The Maven builds of `folder` (itself first) in none of the Gradle
/// builds `gradle_owned` and no module of a Maven build before them.
fn maven_builds(folder: &Path, directories: &[PathBuf], gradle_owned: &[PathBuf]) -> Vec<PathBuf> {
    let mut builds = Vec::new();
    let mut modules: Vec<PathBuf> = Vec::new();
    for directory in std::iter::once(folder).chain(directories.iter().map(PathBuf::as_path)) {
        let in_gradle_build = gradle_owned
            .iter()
            .any(|owner| directory.starts_with(owner));
        let is_maven_build = crate::maven::is_build(directory);
        let a_module_already = modules.iter().any(|module| module == directory);
        if !is_maven_build || in_gradle_build || a_module_already {
            continue;
        }
        modules.extend(crate::maven::module_directories(directory));
        builds.push(directory.to_path_buf());
    }
    builds
}

fn bazel_builds(folder: &Path, directories: &[PathBuf], owned: &[PathBuf]) -> Vec<PathBuf> {
    let mut builds: Vec<PathBuf> = Vec::new();
    for directory in std::iter::once(folder).chain(directories.iter().map(PathBuf::as_path)) {
        let already_owned = owned.iter().any(|owner| directory.starts_with(owner))
            || builds.iter().any(|owner| directory.starts_with(owner));
        if !already_owned && crate::bazel::is_build(directory) {
            builds.push(directory.to_path_buf());
        }
    }
    builds
}

fn amper_builds(folder: &Path, directories: &[PathBuf], owned: &[PathBuf]) -> Vec<PathBuf> {
    let mut builds: Vec<PathBuf> = Vec::new();
    let mut modules: Vec<PathBuf> = Vec::new();
    for directory in std::iter::once(folder).chain(directories.iter().map(PathBuf::as_path)) {
        let already_owned = owned.iter().any(|owner| directory.starts_with(owner))
            || modules.iter().any(|m| m == directory);
        if !already_owned && crate::amper::is_build(directory) {
            modules.extend(crate::amper::module_directories(directory));
            builds.push(directory.to_path_buf());
        }
    }
    builds
}

fn ant_builds(folder: &Path, directories: &[PathBuf], owned: &[PathBuf]) -> Vec<PathBuf> {
    let mut builds: Vec<PathBuf> = Vec::new();
    for directory in std::iter::once(folder).chain(directories.iter().map(PathBuf::as_path)) {
        let already_owned = owned.iter().any(|owner| directory.starts_with(owner))
            || builds.iter().any(|owner| directory.starts_with(owner));
        if !already_owned && crate::ant::is_build(directory) {
            builds.push(directory.to_path_buf());
        }
    }
    builds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jdk::test_jdks::scratch;

    fn write_in(folder: &Path, relative: &str, text: &str) {
        let file = folder.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    #[test]
    fn a_folder_holds_its_own_build_and_the_separate_ones_below_it() {
        let folder = scratch("separate-builds");
        let write = |relative: &str, text: &str| write_in(&folder, relative, text);
        write(
            "settings.gradle.kts",
            "includeBuild(\"tools/build-logic\")\n",
        );
        write("tools/build-logic/settings.gradle.kts", "");
        write(
            "samples/demo/settings.gradle",
            "includeBuild '../../services/b'\n",
        );
        write("services/a/settings.gradle.kts", "");
        write("services/b/settings.gradle.kts", "");
        // A test's fixture build, generated output, buildSrc: not builds.
        write("app/src/test/resources/fixture/settings.gradle.kts", "");
        write("app/build/tmp/settings.gradle.kts", "");
        write("buildSrc/settings.gradle.kts", "");
        // Modules of builds found: not builds of their own.
        write("app/build.gradle.kts", "");
        write("services/a/core/build.gradle.kts", "");
        write("tools/build-logic/convention/build.gradle.kts", "");
        let builds = builds_in(&folder);
        assert_eq!(
            builds,
            [
                folder.clone(),
                folder.join("samples/demo"),
                folder.join("services/a"),
            ],
            "the root's included build-logic and demo's included b aren't separate"
        );

        std::fs::remove_file(folder.join("settings.gradle.kts")).unwrap();
        let without_root_build = builds_in(&folder);
        assert_eq!(
            without_root_build,
            [
                folder.join("samples/demo"),
                folder.join("services/a"),
                folder.join("tools/build-logic"),
                folder.join("app"),
            ],
            "a build file alone outside every build is a build of its own"
        );

        let empty = scratch("no-builds");
        assert_eq!(builds_in(&empty), std::slice::from_ref(&empty));
        let _ = std::fs::remove_dir_all(&folder);
        let _ = std::fs::remove_dir_all(&empty);
    }

    const AGGREGATOR: &str = r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <groupId>org.example</groupId><artifactId>shop</artifactId><packaging>pom</packaging>
  <modules><module>api</module><module>core</module></modules>
  <profiles><profile><id>extra</id><modules><module>tools/cli</module></modules></profile></profiles>
</project>"#;

    #[test]
    fn a_maven_build_is_its_root_and_the_modules_it_lists_and_another_pom_is_a_build_of_its_own() {
        let folder = scratch("maven-builds");
        let write = |relative: &str, text: &str| write_in(&folder, relative, text);
        let module = |artifact: &str| {
            format!(
                "<project><parent><groupId>org.example</groupId><artifactId>shop</artifactId></parent><artifactId>{artifact}</artifactId></project>"
            )
        };
        write("shop/pom.xml", AGGREGATOR);
        write("shop/api/pom.xml", &module("api"));
        write("shop/core/pom.xml", &module("core"));
        write("shop/tools/cli/pom.xml", &module("cli"));
        // Under the build, listed by no module: Maven builds it on its own.
        write("shop/samples/demo/pom.xml", &module("demo"));
        // Beside it: its own build.
        write("billing/pom.xml", &module("billing"));
        // A Gradle build's directory isn't a Maven build, nor in one.
        write("gradle-app/settings.gradle.kts", "");
        write("gradle-app/pom.xml", &module("published"));
        write("gradle-app/legacy/pom.xml", &module("legacy"));
        // Maven's output and test fixtures aren't builds.
        write("shop/api/target/classes/pom.xml", &module("copied"));
        write(
            "shop/api/src/test/resources/project/pom.xml",
            &module("fixture"),
        );

        assert_eq!(
            builds_in(&folder),
            [
                folder.join("gradle-app"),
                folder.join("billing"),
                folder.join("shop"),
                folder.join("shop/samples/demo"),
            ]
        );
        assert_eq!(
            builds_in(&folder.join("shop")),
            [folder.join("shop"), folder.join("shop/samples/demo")],
            "a folder that is a Maven build comes first, its modules in it"
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn bazel_amper_and_ant_builds_are_discovered_and_loaded() {
        let folder = scratch("bazel-amper-ant");
        let write = |relative: &str, text: &str| write_in(&folder, relative, text);
        // Bazel workspace (with nested BUILD that must not be reported separately)
        write("bazel-app/MODULE.bazel", "");
        write("bazel-app/core/BUILD.bazel", "kt_jvm_library(name = 'core', srcs = ['Core.kt'])\n");
        write("bazel-app/core/Core.kt", "package core\nclass Core\n");
        // Amper workspace (modules listed in project.yaml must not be reported separately)
        write("amper-app/project.yaml", "modules:\n  - core\n  - app\n");
        write("amper-app/core/module.yaml", "product: jvm/lib\n");
        write("amper-app/core/src/Core.kt", "package core\nclass Core\n");
        write("amper-app/app/module.yaml", "product: jvm/app\ndependencies:\n  - ../core\n");
        write("amper-app/app/src/App.kt", "package app\nfun main() {}\n");
        // Ant project
        write(
            "ant-app/build.xml",
            "<project name=\"ant\"><target name=\"compile\"><kotlinc src=\"src\"/></target></project>",
        );
        write("ant-app/src/Main.kt", "fun main() {}\n");
        // Bazel output directory must be excluded
        write("bazel-app/bazel-bin/build.xml", "<project/>");

        assert_eq!(
            builds_in(&folder),
            [
                folder.join("bazel-app"),
                folder.join("amper-app"),
                folder.join("ant-app"),
            ]
        );
        assert_eq!(
            crate::ProjectModel::load(&folder.join("bazel-app"), None)
                .unwrap()
                .origin,
            crate::ModelOrigin::Bazel
        );
        assert_eq!(
            crate::ProjectModel::load(&folder.join("amper-app"), None)
                .unwrap()
                .origin,
            crate::ModelOrigin::Amper
        );
        assert_eq!(
            crate::ProjectModel::load(&folder.join("ant-app"), None)
                .unwrap()
                .origin,
            crate::ModelOrigin::Ant
        );
        let _ = std::fs::remove_dir_all(&folder);
    }
}
