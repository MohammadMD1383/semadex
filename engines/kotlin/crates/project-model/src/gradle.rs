//! Running a build's Gradle (`docs/spec/jdk.md`): its wrapper or `gradle`,
//! on a JDK that Gradle version runs on.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::jdk::{JavaEnvironment, Releases};
use crate::launcher::{BuildTool, Launcher};

/// The Gradle wrapper script's file name in a build's root: on Windows the
/// batch file next to the shell script.
pub const WRAPPER: &str = if cfg!(windows) {
    "gradlew.bat"
} else {
    "gradlew"
};

/// What starts the build at `root`'s Gradle: its wrapper, else `gradle`.
pub fn launcher(root: &Path) -> Launcher {
    Launcher::of(root, BuildTool::Gradle)
}

/// The build at `root`'s Gradle, run in `root`: `JAVA_HOME` is set when
/// `java`'s usual JDK isn't one the wrapper's Gradle version runs on and
/// an installed one is, or when the JDK is a downloaded one.
pub fn command(root: &Path, java: &JavaEnvironment) -> Command {
    let mut command = launcher(root).command();
    let runtime = match wrapper_version(root) {
        Some(version) => java.runtime_within(version.java_releases()),
        None => java.runtime(),
    };
    if let Some(java_home) = runtime
        .as_ref()
        .and_then(|runtime| runtime.java_home_to_set())
    {
        command.env("JAVA_HOME", java_home);
    }
    command.current_dir(root);
    command
}

/// A build the build at a root includes (`includeBuild("../shared")`, also
/// in `pluginManagement`), directly or through another included build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncludedBuild {
    /// Its name in the build tree: its directory's (`:shared:lib` is its
    /// `:lib`).
    pub name: String,
    pub directory: PathBuf,
}

impl IncludedBuild {
    /// The build-tree path of its project at `module_directory`:
    /// `:shared`, `:shared:lib`.
    pub fn module_path(&self, module_directory: &Path) -> String {
        let relative = module_directory
            .strip_prefix(&self.directory)
            .unwrap_or(module_directory);
        std::iter::once(self.name.clone())
            .chain(
                relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().into_owned()),
            )
            .fold(String::new(), |path, segment| path + ":" + &segment)
    }
}

const SETTINGS_FILES: [&str; 2] = ["settings.gradle.kts", "settings.gradle"];

/// Whether `directory` holds a settings file: the root of a build of its own.
pub fn has_settings(directory: &Path) -> bool {
    SETTINGS_FILES
        .iter()
        .any(|name| directory.join(name).is_file())
}

/// Whether `directory` is a Gradle build's root: a settings file, or a
/// build file alone.
pub fn is_build(directory: &Path) -> bool {
    has_settings(directory)
        || ["build.gradle.kts", "build.gradle"]
            .iter()
            .any(|name| directory.join(name).is_file())
}

/// The entries below the build at `build` that are its own: never inside
/// another build (a directory with its own settings file — an included
/// build is walked on its own) nor an excluded directory (`build`,
/// `.gradle`, …).
pub fn own_entries(build: &Path) -> impl Iterator<Item = walkdir::DirEntry> + use<> {
    walkdir::WalkDir::new(build)
        .into_iter()
        .filter_entry(|entry| {
            let is_build_root = entry.depth() == 0;
            let is_directory = entry.file_type().is_dir();
            let excluded = is_directory
                && crate::convention::is_excluded_directory(&entry.file_name().to_string_lossy());
            let another_build = is_directory && has_settings(entry.path());
            is_build_root || !(excluded || another_build)
        })
        .filter_map(Result::ok)
}

/// The builds the build at `root` includes, transitively, each once, read
/// from the settings files' `includeBuild("…")` / `includeBuild '…'`
/// string literals (a path computed in code isn't seen); never `root`.
pub fn included_builds(root: &Path) -> Vec<IncludedBuild> {
    let root = lexically_normal(root);
    let mut found: Vec<IncludedBuild> = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(build) = pending.pop() {
        for directory in included_by(&build) {
            let seen = directory == root || found.iter().any(|known| known.directory == directory);
            if seen || !directory.is_dir() {
                continue;
            }
            let Some(name) = directory.file_name() else {
                continue;
            };
            found.push(IncludedBuild {
                name: name.to_string_lossy().into_owned(),
                directory: directory.clone(),
            });
            pending.push(directory);
        }
    }
    found
}

/// The directories the settings file of the build at `build` includes.
fn included_by(build: &Path) -> Vec<PathBuf> {
    let Some(text) = SETTINGS_FILES
        .iter()
        .find_map(|name| std::fs::read_to_string(build.join(name)).ok())
    else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(|line| {
            line.match_indices("includeBuild")
                .map(move |(at, _)| &line[at..])
        })
        .filter_map(|call| {
            let arguments = call["includeBuild".len()..].trim_start();
            let arguments = arguments
                .strip_prefix('(')
                .unwrap_or(arguments)
                .trim_start();
            let quote = arguments
                .chars()
                .next()
                .filter(|char| *char == '"' || *char == '\'')?;
            let literal = &arguments[1..];
            let end = literal.find(quote)?;
            Some(lexically_normal(&build.join(&literal[..end])))
        })
        .collect()
}

/// `path` with its `.` and `..` resolved by name, without the disk.
pub(crate) fn lexically_normal(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}

/// A Gradle version's feature release: `8.10.2` is 8.10.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GradleVersion {
    pub major: u32,
    pub minor: u32,
}

/// The first Gradle version that runs on each Java feature release
/// (Gradle's compatibility matrix), oldest first.
const FIRST_GRADLE_RUNNING_ON: [(u32, GradleVersion); 18] = [
    (8, GradleVersion::new(0, 0)),
    (9, GradleVersion::new(4, 3)),
    (10, GradleVersion::new(4, 7)),
    (11, GradleVersion::new(5, 0)),
    (12, GradleVersion::new(5, 4)),
    (13, GradleVersion::new(6, 0)),
    (14, GradleVersion::new(6, 3)),
    (15, GradleVersion::new(6, 7)),
    (16, GradleVersion::new(7, 0)),
    (17, GradleVersion::new(7, 3)),
    (18, GradleVersion::new(7, 5)),
    (19, GradleVersion::new(7, 6)),
    (20, GradleVersion::new(8, 3)),
    (21, GradleVersion::new(8, 5)),
    (22, GradleVersion::new(8, 8)),
    (23, GradleVersion::new(8, 10)),
    (24, GradleVersion::new(8, 14)),
    (25, GradleVersion::new(9, 1)),
];

impl GradleVersion {
    pub const fn new(major: u32, minor: u32) -> GradleVersion {
        GradleVersion { major, minor }
    }

    /// `8.10.2`, `9.0-rc-1`, `7.6`.
    pub fn parse(text: &str) -> Option<GradleVersion> {
        let mut parts = text.split(['.', '-']);
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        Some(GradleVersion { major, minor })
    }

    /// The Java releases this Gradle runs on: from 17 for Gradle 9, else 8,
    /// up to the newest it's known to.
    pub fn java_releases(self) -> Releases {
        let oldest = if self.major >= 9 { 17 } else { 8 };
        let newest = FIRST_GRADLE_RUNNING_ON
            .iter()
            .filter(|(_, first)| *first <= self)
            .map(|(release, _)| *release)
            .max()
            .unwrap_or(oldest);
        Releases { oldest, newest }
    }
}

/// The Gradle version the build at `root`'s wrapper downloads: its
/// `distributionUrl`'s `gradle-<version>-bin.zip`.
pub fn wrapper_version(root: &Path) -> Option<GradleVersion> {
    let properties = root
        .join("gradle")
        .join("wrapper")
        .join("gradle-wrapper.properties");
    let text = std::fs::read_to_string(properties).ok()?;
    let url = text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "distributionUrl").then(|| value.trim().to_owned())
    })?;
    let file_name = url.rsplit('/').next()?;
    let version = file_name
        .strip_prefix("gradle-")?
        .strip_suffix(".zip")?
        .rsplit_once('-')?
        .0;
    GradleVersion::parse(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jdk::test_jdks::{fake_jdk, scratch};

    #[test]
    fn a_build_runs_its_own_wrapper_else_gradle_on_the_path() {
        let root = scratch("wrapper");
        assert_eq!(launcher(&root), Launcher::OnPath(BuildTool::Gradle.program()));
        assert_eq!(
            command(&root, &JavaEnvironment::default()).get_program(),
            BuildTool::Gradle.program()
        );
        std::fs::write(root.join(WRAPPER), "").unwrap();
        make_executable(&root.join(WRAPPER));
        assert_eq!(launcher(&root), Launcher::Wrapper(root.join(WRAPPER)));
        let wrapper = command(&root, &JavaEnvironment::default());
        assert_eq!(wrapper.get_program(), root.join(WRAPPER).as_os_str());
        assert_eq!(wrapper.get_current_dir(), Some(root.as_path()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn make_executable(file: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(not(unix))]
    fn make_executable(_file: &Path) {}

    #[cfg(unix)]
    #[test]
    fn a_wrapper_without_its_executable_bit_runs_through_sh() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("wrapper-mode");
        let wrapper = root.join(WRAPPER);
        std::fs::write(&wrapper, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            launcher(&root),
            Launcher::WrapperThroughShell(wrapper.clone())
        );
        let through_shell = command(&root, &JavaEnvironment::default());
        assert_eq!(through_shell.get_program(), "sh");
        let arguments: Vec<&std::ffi::OsStr> = through_shell.get_args().collect();
        assert_eq!(arguments, [wrapper.as_os_str()]);
        assert_eq!(launcher(&root).program(), wrapper);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_wrapper_properties(root: &Path, distribution_url: &str) {
        let directory = root.join("gradle").join("wrapper");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("gradle-wrapper.properties"),
            format!(
                "distributionBase=GRADLE_USER_HOME\ndistributionUrl={distribution_url}\nzipStoreBase=GRADLE_USER_HOME\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn the_wrappers_gradle_version_is_its_distributions() {
        let root = scratch("wrapper-version");
        assert_eq!(wrapper_version(&root), None);
        let cases = [
            (
                "https\\://services.gradle.org/distributions/gradle-8.10.2-bin.zip",
                Some(GradleVersion::new(8, 10)),
            ),
            (
                "https\\://nexus.example/gradle/gradle-7.6-all.zip",
                Some(GradleVersion::new(7, 6)),
            ),
            (
                "https\\://services.gradle.org/distributions/gradle-9.0-rc-1-bin.zip",
                Some(GradleVersion::new(9, 0)),
            ),
            ("https\\://example/custom-distribution.zip", None),
        ];
        for (url, expected) in cases {
            write_wrapper_properties(&root, url);
            assert_eq!(wrapper_version(&root), expected, "{url}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn included_builds_are_read_from_the_settings_transitively() {
        let workspace = scratch("included-builds");
        let root = workspace.join("main");
        std::fs::create_dir_all(root.join("build-logic")).unwrap();
        std::fs::create_dir_all(workspace.join("shared")).unwrap();
        std::fs::create_dir_all(workspace.join("third")).unwrap();
        std::fs::write(
            root.join("settings.gradle.kts"),
            "pluginManagement {\n    includeBuild(\"build-logic\")\n}\n\
             // includeBuild(\"../commented-out\")\n\
             includeBuild( \"../shared\" ) { name = \"shared\" }\n\
             includeBuild(\"../missing\")\n",
        )
        .unwrap();
        std::fs::write(
            workspace.join("shared/settings.gradle"),
            "includeBuild '../third'\nincludeBuild '../main'\n",
        )
        .unwrap();
        std::fs::write(
            workspace.join("third/settings.gradle.kts"),
            "includeBuild(\"../shared\")\n",
        )
        .unwrap();
        let builds = included_builds(&root);
        let names: Vec<&str> = builds.iter().map(|build| build.name.as_str()).collect();
        assert_eq!(names, ["build-logic", "shared", "third"]);
        assert_eq!(builds[1].directory, workspace.join("shared"));
        assert_eq!(builds[1].module_path(&workspace.join("shared")), ":shared");
        assert_eq!(
            builds[1].module_path(&workspace.join("shared/libs/core")),
            ":shared:libs:core"
        );
        let from_third: Vec<String> = included_builds(&workspace.join("third"))
            .into_iter()
            .map(|build| build.name)
            .collect();
        assert_eq!(from_third, ["shared", "main", "build-logic"]);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn a_builds_own_entries_stop_at_other_builds() {
        let root = scratch("own-entries");
        for file in [
            "build.gradle.kts",
            "app/build.gradle.kts",
            "build-logic/settings.gradle.kts",
            "build-logic/build.gradle.kts",
            "app/build/generated/build.gradle.kts",
        ] {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        let mut build_files: Vec<PathBuf> = own_entries(&root)
            .filter(|entry| entry.file_name() == "build.gradle.kts")
            .map(|entry| entry.into_path())
            .collect();
        build_files.sort();
        assert_eq!(
            build_files,
            [
                root.join("app/build.gradle.kts"),
                root.join("build.gradle.kts")
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_gradle_version_runs_on_the_java_releases_its_matrix_says() {
        let releases = |major, minor| GradleVersion::new(major, minor).java_releases();
        assert_eq!(
            releases(7, 6),
            Releases {
                oldest: 8,
                newest: 19
            }
        );
        assert_eq!(releases(8, 10).newest, 23);
        assert_eq!(releases(8, 9).newest, 22);
        assert_eq!(
            releases(9, 4),
            Releases {
                oldest: 17,
                newest: 25
            }
        );
        assert_eq!(releases(4, 2).newest, 8);
    }

    #[test]
    fn gradle_runs_on_a_jdk_its_version_supports() {
        let root = scratch("gradle-jdk");
        let home = root.join("user");
        fake_jdk(&root.join("java-home"), "25.0.1");
        fake_jdk(&home.join(".jdks/temurin-17.0.9"), "17.0.9");
        let environment = JavaEnvironment {
            java_home: Some(root.join("java-home")),
            path: Vec::new(),
            home: Some(home.clone()),
            macos_stub: None,
        };
        let java_home_of = |command: &Command| {
            command
                .get_envs()
                .find(|(name, _)| *name == "JAVA_HOME")
                .and_then(|(_, value)| value.map(PathBuf::from))
        };
        assert_eq!(
            java_home_of(&command(&root, &environment)),
            None,
            "no wrapper version: JAVA_HOME's JDK"
        );
        write_wrapper_properties(
            &root,
            "https\\://services.gradle.org/distributions/gradle-7.6.4-bin.zip",
        );
        assert_eq!(
            java_home_of(&command(&root, &environment)),
            Some(home.join(".jdks/temurin-17.0.9")),
            "Gradle 7.6 doesn't run on 25"
        );
        write_wrapper_properties(
            &root,
            "https\\://services.gradle.org/distributions/gradle-9.1.0-bin.zip",
        );
        assert_eq!(java_home_of(&command(&root, &environment)), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
