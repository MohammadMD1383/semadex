//! semadex: where a class may well exist although it isn't found.
//!
//! A false error is worse than a missing one, and "not found" is only an error where everything
//! there is to find is known. It isn't for a module with a dependency nobody could download or
//! sources not generated yet, for a project whose build couldn't be read, and for a file no
//! source set of the build has.

use std::path::Path;

use base_db::{DependencyTarget, ModuleId, ProjectGraph};
use project_model::{LoadedProject, ProjectKind};
use rustc_hash::FxHashSet;

#[derive(Default)]
pub struct Gaps {
    graph: ProjectGraph,
    /// The build couldn't be read.
    guessed: bool,
    /// The build says which files are compiled.
    has_build: bool,
    modules: FxHashSet<ModuleId>,
    /// `group:artifact` of the dependencies that were not found anywhere.
    missing: Vec<String>,
}

impl Gaps {
    pub fn of(project: &LoadedProject) -> Gaps {
        Gaps {
            graph: project.graph.clone(),
            guessed: project.guessed,
            has_build: project.kind != ProjectKind::Plain,
            modules: project.incomplete_modules(),
            missing: project.missing_dependencies(),
        }
    }

    /// What the reader of a file's or the project's problems has to know: what wasn't checked.
    /// The Kotlin engine says it in the same words, so a project with both is told once.
    pub fn note(&self) -> Option<String> {
        const NAMED: usize = 5;
        if self.missing.is_empty() {
            return None;
        }
        let named = self.missing[..self.missing.len().min(NAMED)].join(", ");
        let more = match self.missing.len().saturating_sub(NAMED) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        Some(format!(
            "these dependencies could not be found, so names that may come from them are not checked: {named}{more}"
        ))
    }

    /// Takes out of a file's diagnostics what isn't certain.
    pub fn leave_out(&self, path: &Path, diagnostics: &mut Vec<ide::Diagnostic>) {
        let module = self.graph.source_root_of(path).map(|(module, _)| module);
        let is_open = self.guessed
            || match module {
                Some(module) => self.modules.contains(&module),
                None => self.has_build,
            };
        // Only a jar knows the name of the module it is, and that of a project that isn't built
        // is unknown unless it has a `module-info.java`.
        let has_projects = module.is_some_and(|module| {
            let dependencies = &self.graph.module(module).dependencies;
            dependencies
                .iter()
                .any(|dep| !matches!(dep.target, DependencyTarget::Library(_)))
        });
        diagnostics.retain(|diagnostic| {
            let is_missing_class = match diagnostic.code.as_str() {
                "unresolved-module" => return !is_open && !has_projects,
                "unresolved-import" | "unresolved-type" => true,
                // A variable is in the file, a class needn't be.
                "unresolved-name" => std::fs::read_to_string(path).is_ok_and(|text| {
                    let start = usize::from(diagnostic.range.start());
                    let mut name = text.get(start..).unwrap_or("").chars();
                    name.next().is_some_and(char::is_uppercase)
                }),
                _ => false,
            };
            !(is_open && is_missing_class)
        });
    }
}
