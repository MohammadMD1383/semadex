//! Maven's part of the export (`docs/spec/project-model.md`, Maven): the
//! build's Maven downloads every module's libraries and writes each one's
//! dependency tree; the model is the POMs' with those libraries.

use std::path::{Path, PathBuf};

use super::model_export::{
    BuildFingerprint, ExportFailure, ExportFailureKind, last_lines, stamp_for,
};

/// Which export a model was made by: changed when what it writes does.
const EXPORT_VERSION: &str = "maven export 1";

/// The trees and the local repository Maven writes, next to the model.
const TREES_FILE: &str = "maven-trees.json";
const REPOSITORY_FILE: &str = "maven-repository.txt";

/// What the Maven model of the build at `root` would be exported for:
/// this export and the build files.
pub(super) fn stamp(root: &Path) -> String {
    let fingerprint = BuildFingerprint::of_files(&project_model::maven::build_files(root));
    stamp_for(&recipe(), fingerprint)
}

/// The export as text: its version and Maven's arguments.
fn recipe() -> String {
    let arguments =
        project_model::maven::export_arguments(Path::new(TREES_FILE), Path::new(REPOSITORY_FILE));
    let arguments: Vec<String> = arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    format!("{EXPORT_VERSION} {}", arguments.join(" "))
}

/// Runs the build's Maven (its wrapper, else `mvn` on the PATH) and writes
/// the model to `output`.
pub(super) fn export(root: &Path, output: &Path) -> Result<(), ExportFailure> {
    let directory = output.parent().ok_or_else(|| {
        ExportFailure::new(
            ExportFailureKind::Cache,
            None,
            "no cache directory".to_owned(),
        )
    })?;
    let cache_failure = |error: std::io::Error| {
        ExportFailure::new(ExportFailureKind::Cache, None, error.to_string())
    };
    std::fs::create_dir_all(directory).map_err(cache_failure)?;
    let trees = directory.join(TREES_FILE);
    let repository = directory.join(REPOSITORY_FILE);
    // Maven appends each module's tree: the last export's must go first.
    for stale in [&trees, &repository] {
        match std::fs::remove_file(stale) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(cache_failure(error)),
        }
    }
    let program = project_model::maven::launcher(root).program();
    let result =
        project_model::maven::command(root, &project_model::jdk::JavaEnvironment::current())
            .args(project_model::maven::export_arguments(&trees, &repository))
            .output()
            .map_err(|error| {
                ExportFailure::new(
                    ExportFailureKind::CannotRun,
                    None,
                    format!("cannot run {}: {error}", program.display()),
                )
            })?;
    let written = std::fs::read_to_string(&trees)
        .ok()
        .zip(std::fs::read_to_string(&repository).ok());
    let Some((trees_text, repository_text)) = written else {
        let kind = if result.status.success() {
            ExportFailureKind::NoModel
        } else {
            ExportFailureKind::BuildFailed
        };
        return Err(ExportFailure::new(
            kind,
            result.status.code(),
            last_lines(&result.stderr),
        ));
    };
    let resolution =
        project_model::maven::Resolution::parse(&trees_text, PathBuf::from(repository_text.trim()));
    let model = project_model::maven::exported(root, &resolution);
    std::fs::write(output, model.to_project_json()).map_err(cache_failure)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build of `app` depending on `core` (and its test jar), with a
    /// local repository holding some of their libraries.
    fn build(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "kotlin-analyzer-maven-export-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let write = |relative: &str, text: &str| {
            let file = root.join(relative);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        write(
            "pom.xml",
            "<project><groupId>org.example</groupId><artifactId>shop</artifactId><packaging>pom</packaging>\
             <modules><module>core</module><module>app</module></modules></project>",
        );
        let module = |artifact: &str| {
            format!(
                "<project><parent><groupId>org.example</groupId><artifactId>shop</artifactId></parent>\
                 <artifactId>{artifact}</artifactId></project>"
            )
        };
        write("core/pom.xml", &module("core"));
        write("app/pom.xml", &module("app"));
        for directory in [
            "core/src/main/kotlin",
            "core/src/test/kotlin",
            "app/src/main/kotlin",
            "app/src/test/kotlin",
        ] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        root
    }

    #[cfg(unix)]
    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    const TREES: &str = r#"{"groupId":"org.example","artifactId":"shop","version":"1","type":"pom","scope":"","classifier":"","optional":"false","children":[]}
{"groupId":"org.example","artifactId":"core","version":"1","type":"jar","scope":"","classifier":"","optional":"false","children":[
  {"groupId":"org.jetbrains.kotlin","artifactId":"kotlin-stdlib","version":"2.2.20","type":"jar","scope":"compile","classifier":"","optional":"false"},
  {"groupId":"junit","artifactId":"junit","version":"4.13.2","type":"jar","scope":"test","classifier":"","optional":"false"}]}
{"groupId":"org.example","artifactId":"app","version":"1","type":"jar","scope":"","classifier":"","optional":"false","children":[
  {"groupId":"org.example","artifactId":"core","version":"1","type":"jar","scope":"compile","classifier":"","optional":"false","children":[
    {"groupId":"org.jetbrains.kotlin","artifactId":"kotlin-stdlib","version":"2.2.20","type":"jar","scope":"compile","classifier":"","optional":"false"}]},
  {"groupId":"org.example","artifactId":"core","version":"1","type":"test-jar","scope":"test","classifier":"tests","optional":"false"},
  {"groupId":"org.springframework","artifactId":"spring-bom","version":"6.2.1","type":"pom","scope":"import","classifier":"","optional":"false"},
  {"groupId":"com.google.guava","artifactId":"guava","version":"33.0.0-jre","type":"jar","scope":"provided","classifier":"","optional":"false"},
  {"groupId":"org.postgresql","artifactId":"postgresql","version":"42.7.4","type":"jar","scope":"runtime","classifier":"","optional":"false"}]}"#;

    /// A Maven that writes `TREES` and `repository` where it's told to,
    /// recording its arguments, as `mvnw`.
    #[cfg(unix)]
    fn fake_maven(root: &Path, repository: &Path) {
        std::fs::write(root.join("trees.json"), TREES).unwrap();
        script(
            &root.join("mvnw"),
            &format!(
                "printf '%s\\n' \"$@\" > arguments\n\
                 for argument in \"$@\"; do case \"$argument\" in\n\
                 -DoutputFile=*) cat trees.json >> \"${{argument#-DoutputFile=}}\";;\n\
                 -Doutput=*) printf '%s\\n' '{}' > \"${{argument#-Doutput=}}\";;\n\
                 esac; done",
                repository.display()
            ),
        );
    }

    #[cfg(unix)]
    fn jar(repository: &Path, group: &str, artifact: &str, version: &str, suffix: &str) -> PathBuf {
        let file = group
            .split('.')
            .fold(repository.to_path_buf(), |path, segment| path.join(segment))
            .join(artifact)
            .join(version)
            .join(format!("{artifact}-{version}{suffix}.jar"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        file
    }

    #[cfg(unix)]
    #[test]
    fn each_source_set_gets_the_libraries_its_scopes_put_on_its_classpath() {
        let root = build("libraries");
        let repository = root.join("repository");
        let stdlib = jar(
            &repository,
            "org.jetbrains.kotlin",
            "kotlin-stdlib",
            "2.2.20",
            "",
        );
        let stdlib_sources = jar(
            &repository,
            "org.jetbrains.kotlin",
            "kotlin-stdlib",
            "2.2.20",
            "-sources",
        );
        // junit's sources never came.
        let junit = jar(&repository, "junit", "junit", "4.13.2", "");
        let guava = jar(&repository, "com.google.guava", "guava", "33.0.0-jre", "");
        // postgresql's jar never came: app's test classpath is partial.
        fake_maven(&root, &repository);
        let output = root.join("cache/project.json");

        export(&root, &output).unwrap();

        let arguments = std::fs::read_to_string(root.join("arguments")).unwrap();
        // The build's own dependency plugin may be one that overwrites the
        // trees; the export names its own by version.
        // A goal that fails skips the module's goals after it, and the
        // download also resolves plugins, which may fail: it comes last.
        let goals: Vec<&str> = arguments
            .lines()
            .filter(|line| line.starts_with("org.apache.maven.plugins:"))
            .collect();
        assert_eq!(
            goals,
            [
                "org.apache.maven.plugins:maven-dependency-plugin:3.11.0:tree",
                "org.apache.maven.plugins:maven-help-plugin:3.5.1:evaluate",
                "org.apache.maven.plugins:maven-dependency-plugin:3.11.0:go-offline",
            ]
        );
        assert!(arguments.lines().any(|line| line == "--fail-never"));
        let model = project_model::ProjectModel::load(&root, Some(&output)).unwrap();
        let source_set =
            |file: &str| model.source_set(model.source_set_of(&root.join(file)).unwrap());
        let jars = |file: &str| -> Vec<PathBuf> {
            source_set(file)
                .libraries
                .iter()
                .map(|library| library.jar.clone())
                .collect()
        };
        assert_eq!(
            jars("core/src/main/kotlin/C.kt"),
            std::slice::from_ref(&stdlib)
        );
        assert_eq!(jars("core/src/test/kotlin/C.kt"), [stdlib.clone(), junit]);
        assert_eq!(
            jars("app/src/main/kotlin/A.kt"),
            [stdlib.clone(), guava.clone()],
            "core's libraries are app's; a provided one is compiled against, a runtime one isn't"
        );
        assert_eq!(jars("app/src/test/kotlin/A.kt"), [stdlib.clone(), guava]);
        let junit_entry = &source_set("core/src/test/kotlin/C.kt").libraries[1];
        assert_eq!(junit_entry.sources_jar, None);
        let stdlib_entry = &source_set("core/src/main/kotlin/C.kt").libraries[0];
        assert_eq!(
            stdlib_entry.sources_jar.as_deref(),
            Some(stdlib_sources.as_path())
        );
        assert_eq!(
            stdlib_entry.coordinates.as_deref(),
            Some("org.jetbrains.kotlin:kotlin-stdlib:2.2.20")
        );
        assert_eq!(
            source_set("core/src/main/kotlin/C.kt").classpath,
            project_model::Classpath::Complete
        );
        assert_eq!(
            source_set("app/src/test/kotlin/A.kt").classpath,
            project_model::Classpath::Partial,
            "a library whose jar isn't there"
        );
        assert_eq!(
            source_set("app/src/main/kotlin/A.kt").classpath,
            project_model::Classpath::Complete,
            "the missing jar is only on the test classpath"
        );

        let app_test = model
            .source_set_of(&root.join("app/src/test/kotlin/A.kt"))
            .unwrap();
        let core_test = model
            .source_set_of(&root.join("core/src/test/kotlin/C.kt"))
            .unwrap();
        let core_main = model
            .source_set_of(&root.join("core/src/main/kotlin/C.kt"))
            .unwrap();
        let app_main = model
            .source_set_of(&root.join("app/src/main/kotlin/A.kt"))
            .unwrap();
        assert!(model.visible_source_sets(app_main).contains(&core_main));
        assert!(!model.visible_source_sets(app_main).contains(&core_test));
        assert!(
            model.visible_source_sets(app_test).contains(&core_test),
            "the test jar"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_module_maven_wrote_no_tree_for_has_a_partial_classpath_and_the_last_trees_are_gone() {
        let root = build("no-tree");
        let repository = root.join("repository");
        fake_maven(&root, &repository);
        // Only the root's and core's trees this time.
        let core_only: String = TREES.lines().take(4).collect::<Vec<_>>().join("\n");
        std::fs::write(root.join("trees.json"), core_only).unwrap();
        let output = root.join("cache/project.json");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        // A tree left by an export before: not read again.
        std::fs::write(root.join("cache").join(TREES_FILE), TREES).unwrap();

        export(&root, &output).unwrap();

        let model = project_model::ProjectModel::load(&root, Some(&output)).unwrap();
        let classpath = |file: &str| {
            model
                .source_set(model.source_set_of(&root.join(file)).unwrap())
                .classpath
        };
        assert_eq!(
            classpath("app/src/main/kotlin/A.kt"),
            project_model::Classpath::Partial
        );
        let set = |file: &str| model.source_set_of(&root.join(file)).unwrap();
        assert!(
            !model
                .visible_source_sets(set("app/src/main/kotlin/A.kt"))
                .contains(&set("core/src/main/kotlin/C.kt")),
            "only the last export's tree says app depends on core"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_maven_build_is_exported_again_only_when_a_pom_changed() {
        use super::super::model_export::{Export, export_if_stale};
        use project_model::launcher::BuildTool;
        let root = build("again");
        fake_maven(&root, &root.join("repository"));
        let output = root.join("cache/project.json");
        let outcome = || export_if_stale(BuildTool::Maven, &root, &output).outcome();
        assert_eq!(outcome(), Export::Exported.outcome());
        assert_eq!(outcome(), Export::UpToDate.outcome());
        std::fs::write(
            root.join("core/pom.xml"),
            "<project><parent><groupId>org.example</groupId><artifactId>shop</artifactId></parent>\
             <artifactId>core</artifactId><dependencies/></project>",
        )
        .unwrap();
        assert_eq!(outcome(), Export::Exported.outcome());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_pom_or_maven_setting_changed_makes_the_model_stale() {
        let root = build("stale");
        let before = stamp(&root);
        assert_eq!(stamp(&root), before);
        std::fs::write(
            root.join("app/pom.xml"),
            "<project><parent><groupId>org.example</groupId><artifactId>shop</artifactId></parent>\
             <artifactId>app</artifactId><dependencies/></project>",
        )
        .unwrap();
        let after_pom = stamp(&root);
        assert_ne!(after_pom, before, "a module's POM");
        std::fs::create_dir_all(root.join(".mvn")).unwrap();
        std::fs::write(root.join(".mvn/maven.config"), "-Pextra\n").unwrap();
        assert_ne!(stamp(&root), after_pom, "Maven's settings");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
