//! The builds the workspace folders hold, and where each one's model comes
//! from (`docs/spec/project-model.md`): a folder may be one build, hold
//! several side by side, or be both.

use std::path::{Path, PathBuf};

use project_model::launcher::BuildTool;

use super::model_export;

/// Which build tools the server may run to export a model
/// (`initializationOptions.gradleExport`, `mavenExport`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Exports {
    pub(super) gradle: bool,
    pub(super) maven: bool,
}

impl Default for Exports {
    fn default() -> Exports {
        Exports {
            gradle: true,
            maven: true,
        }
    }
}

impl Exports {
    /// The tool that may export the build at `build`: none for a directory
    /// that is no build, or whose tool the settings keep from running.
    fn tool_of(self, build: &Path) -> Option<BuildTool> {
        if project_model::gradle::is_build(build) {
            return self.gradle.then_some(BuildTool::Gradle);
        }
        if project_model::maven::is_build(build) {
            return self.maven.then_some(BuildTool::Maven);
        }
        None
    }
}

/// A build the server exports itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BuildToExport {
    pub(super) tool: BuildTool,
    pub(super) root: PathBuf,
    /// The cache file its model goes to.
    pub(super) cached: PathBuf,
}

/// What decides each build's model, copied into the threads that walk the
/// folders (finding builds reads the disk: never on the main thread).
#[derive(Clone, Debug)]
pub(super) struct ModelFiles {
    /// The primary folder, which `project_json` is given for.
    pub(super) root: PathBuf,
    /// `initializationOptions.projectJson`.
    pub(super) project_json: Option<PathBuf>,
    pub(super) exports: Exports,
}

impl ModelFiles {
    /// Whether `folder`'s model is the user's — `projectJson` for the
    /// primary folder, or its own `.kotlin-analyzer/project.json` — and so
    /// stands for all of it.
    pub(super) fn is_given(&self, folder: &Path) -> bool {
        let primary_given = folder == self.root && self.project_json.is_some();
        primary_given || project_model::project_json_in(folder).is_file()
    }

    /// The builds `folders` hold, each once, the folders' order kept: a
    /// folder with a given model is one; another is its builds
    /// ([`project_model::builds_in`]).
    pub(super) fn builds(&self, folders: &[PathBuf]) -> Vec<PathBuf> {
        let mut builds: Vec<PathBuf> = Vec::new();
        for folder in folders {
            let held = if self.is_given(folder) {
                vec![folder.clone()]
            } else {
                project_model::builds_in(folder)
            };
            for build in held {
                if !builds.contains(&build) {
                    builds.push(build);
                }
            }
        }
        builds
    }

    /// `build`'s model file: the one given (for the primary folder), the
    /// one exported to the cache (when there is one); `None` for a build
    /// with its own `.kotlin-analyzer/project.json` (read from where it
    /// is) or none (its directories read by convention).
    pub(super) fn model_file_of(&self, build: &Path) -> Option<PathBuf> {
        let primary = build == self.root;
        if primary && self.project_json.is_some() {
            return self.project_json.clone();
        }
        if project_model::project_json_in(build).is_file() {
            return None;
        }
        model_export::cached_model(build).filter(|cached| cached.is_file())
    }

    /// The builds of `folders` the server exports itself: those whose
    /// model isn't given, by a tool it may run.
    pub(super) fn builds_to_export(&self, folders: &[PathBuf]) -> Vec<BuildToExport> {
        self.builds(folders)
            .into_iter()
            .filter(|build| !self.is_given(build))
            .filter_map(|root| {
                let tool = self.exports.tool_of(&root)?;
                let cached = model_export::cached_model(&root)?;
                Some(BuildToExport { tool, root, cached })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    #[test]
    fn a_folder_of_separate_builds_is_exported_build_by_build_unless_its_model_is_given() {
        let folder = std::env::temp_dir().join(format!(
            "kotlin-analyzer-workspace-builds-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&folder);
        write(&folder.join("payments/settings.gradle.kts"), "");
        write(&folder.join("ledger/settings.gradle.kts"), "");
        write(&folder.join("notes/README.md"), "");
        let files = ModelFiles {
            root: folder.clone(),
            project_json: None,
            exports: Exports::default(),
        };
        let builds = files.builds(std::slice::from_ref(&folder));
        assert_eq!(
            builds,
            [folder.join("ledger"), folder.join("payments")],
            "the folder isn't a build: its builds stand for it"
        );
        let exported: Vec<PathBuf> = files
            .builds_to_export(std::slice::from_ref(&folder))
            .into_iter()
            .map(|build| build.root)
            .collect();
        assert_eq!(exported, builds);

        let given = ModelFiles {
            root: folder.clone(),
            project_json: Some(folder.join("model.json")),
            exports: Exports::default(),
        };
        assert_eq!(
            given.builds(std::slice::from_ref(&folder)),
            std::slice::from_ref(&folder)
        );
        assert!(
            given
                .builds_to_export(std::slice::from_ref(&folder))
                .is_empty()
        );
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_maven_build_is_exported_by_maven_and_each_tool_only_when_the_settings_let_it() {
        let folder = std::env::temp_dir().join(format!(
            "kotlin-analyzer-workspace-tools-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&folder);
        write(&folder.join("ledger/settings.gradle.kts"), "");
        write(
            &folder.join("shop/pom.xml"),
            "<project><groupId>org.example</groupId><artifactId>shop</artifactId></project>",
        );
        let exported = |exports: Exports| -> Vec<(BuildTool, PathBuf)> {
            let files = ModelFiles {
                root: folder.clone(),
                project_json: None,
                exports,
            };
            files
                .builds_to_export(std::slice::from_ref(&folder))
                .into_iter()
                .map(|build| (build.tool, build.root))
                .collect()
        };
        assert_eq!(
            exported(Exports::default()),
            [
                (BuildTool::Gradle, folder.join("ledger")),
                (BuildTool::Maven, folder.join("shop"))
            ]
        );
        assert_eq!(
            exported(Exports {
                gradle: true,
                maven: false
            }),
            [(BuildTool::Gradle, folder.join("ledger"))]
        );
        assert_eq!(
            exported(Exports {
                gradle: false,
                maven: true
            }),
            [(BuildTool::Maven, folder.join("shop"))]
        );
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
