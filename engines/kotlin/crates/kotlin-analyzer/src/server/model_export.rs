//! A build's model exported by the server itself
//! (`docs/spec/project-model.md`): when no `project.json` is given, the
//! build's own tool runs in the background — Gradle with the bundled init
//! script, Maven with the dependency plugin — and the model goes to the
//! cache; nothing is written to the project. The export is redone when the
//! build files changed since it was made: one added, removed or written
//! differently.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use project_model::launcher::BuildTool;

use super::library_sources::cache_directory;
use super::{gradle_export, maven_export};

/// Where the model of the build at `root` is cached.
pub(super) fn cached_model(root: &Path) -> Option<PathBuf> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut hasher);
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    Some(
        cache_directory()?
            .join("projects")
            .join(format!("{name}-{:016x}", hasher.finish()))
            .join("project.json"),
    )
}

/// What the exports of several builds did, as one word: the worst of
/// them.
pub(super) fn outcome_of(exports: &[Export]) -> &'static str {
    let failed = exports
        .iter()
        .any(|export| matches!(export, Export::Failed(_)));
    let exported = exports
        .iter()
        .any(|export| matches!(export, Export::Exported));
    if failed {
        "failed"
    } else if exported {
        "exported"
    } else {
        "up to date"
    }
}

/// What a background export did.
pub(super) enum Export {
    /// The cached model was exported after the build files' last change.
    UpToDate,
    Exported,
    Failed(ExportFailure),
}

impl Export {
    /// What it did, as the status bar and the log say it.
    pub(super) fn outcome(&self) -> &'static str {
        match self {
            Export::UpToDate => "up to date",
            Export::Exported => "exported",
            Export::Failed(_) => "failed",
        }
    }
}

/// Why an export failed: for the log, its kind (and the tool's exit
/// code); for the user, what the tool said.
#[derive(Debug)]
pub(super) struct ExportFailure {
    pub(super) kind: ExportFailureKind,
    pub(super) exit_code: Option<i32>,
    /// Shown to the user, never logged: it may name their paths and code.
    pub(super) detail: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ExportFailureKind {
    /// The cache directory couldn't be written.
    Cache,
    /// Neither the wrapper nor the build tool could be started.
    CannotRun,
    /// The build tool ran and failed.
    BuildFailed,
    /// The build tool succeeded without writing what the model needs.
    NoModel,
    /// The export panicked (the log has where).
    Panicked,
}

impl ExportFailureKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            ExportFailureKind::Cache => "cache-unwritable",
            ExportFailureKind::CannotRun => "cannot-run-build-tool",
            ExportFailureKind::BuildFailed => "build-failed",
            ExportFailureKind::NoModel => "no-model-written",
            ExportFailureKind::Panicked => "panicked",
        }
    }
}

impl ExportFailure {
    pub(super) fn new(
        kind: ExportFailureKind,
        exit_code: Option<i32>,
        detail: String,
    ) -> ExportFailure {
        ExportFailure {
            kind,
            exit_code,
            detail,
        }
    }

    pub(super) fn panicked() -> ExportFailure {
        ExportFailure {
            kind: ExportFailureKind::Panicked,
            exit_code: None,
            detail: "kotlin-analyzer failed while exporting; its log says where".to_owned(),
        }
    }
}

/// Exports the model of the build at `root`, built by `tool`, to `output`
/// unless the cached one is current: exported, by this export, from build
/// files with the paths and contents they have now (recorded next to the
/// model). Contents, not modification times: a module removed or a file
/// copied with its old time changes the model, a `git checkout` there and
/// back doesn't.
pub(super) fn export_if_stale(tool: BuildTool, root: &Path, output: &Path) -> Export {
    let stamp = match tool {
        BuildTool::Gradle => gradle_export::stamp(root),
        BuildTool::Maven => maven_export::stamp(root),
    };
    if !is_stale(output, &stamp) {
        return Export::UpToDate;
    }
    let exported = match tool {
        BuildTool::Gradle => gradle_export::export(root, output),
        BuildTool::Maven => maven_export::export(root, output),
    };
    match exported {
        Ok(()) => {
            // Without the stamp the next check exports again: harmless.
            let _ = std::fs::write(stamp_path(output), stamp);
            Export::Exported
        }
        Err(error) => Export::Failed(error),
    }
}

/// A build's files by path and content, as one number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BuildFingerprint(u64);

impl BuildFingerprint {
    pub(super) fn of_files(files: &[PathBuf]) -> BuildFingerprint {
        let mut hasher = rustc_hash::FxHasher::default();
        for file in files {
            file.hash(&mut hasher);
            // An unreadable file counts as one without content.
            std::fs::read(file).unwrap_or_default().hash(&mut hasher);
        }
        BuildFingerprint(hasher.finish())
    }
}

/// Whether the model at `model` is missing, or was exported for another
/// stamp: other build files, or another export (an older init script
/// exports less).
pub(super) fn is_stale(model: &Path, stamp: &str) -> bool {
    if !model.is_file() {
        return true;
    }
    let recorded = std::fs::read_to_string(stamp_path(model)).ok();
    recorded.as_deref() != Some(stamp)
}

pub(super) fn stamp_path(model: &Path) -> PathBuf {
    model.with_extension("stamp")
}

/// What a model was exported for, as text: the export (`recipe`: Gradle's
/// init script, Maven's arguments) and the build files.
pub(super) fn stamp_for(recipe: &str, fingerprint: BuildFingerprint) -> String {
    let mut hasher = rustc_hash::FxHasher::default();
    recipe.hash(&mut hasher);
    let recipe_hash = hasher.finish();
    format!("script {recipe_hash:016x} build {:016x}", fingerprint.0)
}

/// The end of what a build tool wrote to its standard error: what the
/// user is shown of a failed export.
pub(super) fn last_lines(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let last_lines: Vec<&str> = stderr.lines().rev().take(12).collect();
    last_lines.into_iter().rev().collect::<Vec<_>>().join("\n")
}
