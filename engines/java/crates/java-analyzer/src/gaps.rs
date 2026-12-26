//! semadex: where a class may well exist although it isn't found.
//!
//! A false error is worse than a missing one, and "not found" is only an error where everything
//! there is to find is known. It isn't for a module with a dependency nobody could download or
//! sources not generated yet, for a project whose build couldn't be read, and for a file no
//! source set of the build has.

use std::path::{Path, PathBuf};

use base_db::{DependencyTarget, ModuleId, ProjectGraph};
use project_model::{LoadedProject, ProjectKind};
use rustc_hash::FxHashSet;

/// Methods newer than Java 17 that are used where a build asks for a JDK that isn't here, and the
/// version that brought them.
const NEW_METHODS: &[(&str, u32)] = &[
    ("addFirst", 21),
    ("addLast", 21),
    ("clamp", 21),
    ("firstEntry", 21),
    ("gather", 24),
    ("getFirst", 21),
    ("getLast", 21),
    ("indexOf", 21),
    ("isEmoji", 21),
    ("isVirtual", 21),
    ("lastEntry", 21),
    ("newVirtualThreadPerTaskExecutor", 21),
    ("ofPlatform", 21),
    ("ofVirtual", 21),
    ("putFirst", 21),
    ("putLast", 21),
    ("readAllAsString", 25),
    ("readAllLines", 25),
    ("removeFirst", 21),
    ("removeLast", 21),
    ("repeat", 21),
    ("reversed", 21),
    ("splitWithDelimiters", 21),
    ("startVirtualThread", 21),
];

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
    /// Modules whose generated sources aren't there yet.
    ungenerated: Vec<String>,
    /// Files that the build excludes.
    left_out: Vec<String>,
}

impl Gaps {
    pub fn of(project: &LoadedProject) -> Gaps {
        Gaps {
            left_out: left_out(&project.graph),
            graph: project.graph.clone(),
            guessed: project.guessed,
            has_build: project.kind != ProjectKind::Plain,
            modules: project.incomplete_modules(),
            missing: project
                .missing_dependencies()
                .into_iter()
                .map(|dependency| match dependency.as_str() {
                    // As the Kotlin engine names it.
                    "android:sdk" => "the Android SDK".to_owned(),
                    _ => dependency,
                })
                .collect(),
            ungenerated: {
                let modules = project.ungenerated.iter();
                let mut names: Vec<String> = modules
                    .map(|module| project.graph.module(*module).name.clone())
                    .collect();
                names.sort();
                names.dedup();
                names
            },
        }
    }

    /// What the reader of a file's or the project's problems has to know: what wasn't checked.
    /// The Kotlin engine says it in the same words, so a project with both is told once.
    pub fn notes(&self) -> Vec<String> {
        const NAMED: usize = 5;
        let some = |names: &[String]| {
            let named = names[..names.len().min(NAMED)].join(", ");
            match names.len().saturating_sub(NAMED) {
                0 => named,
                more => format!("{named} and {more} more"),
            }
        };
        let mut notes = Vec::new();
        if !self.missing.is_empty() {
            notes.push(format!(
                "these dependencies could not be found, so names that may come from them are not checked: {}",
                some(&self.missing)
            ));
        }
        if !self.ungenerated.is_empty() {
            notes.push(format!(
                "the build generates sources that aren't there yet, so names that may come from them are not checked; `semadex run generate` writes them: {}",
                some(&self.ungenerated)
            ));
        }
        if !self.left_out.is_empty() {
            notes.push(format!(
                "the build leaves these files out, so they are not checked for errors: {}",
                some(&self.left_out)
            ));
        }
        notes
    }

    /// Takes out of a file's diagnostics what isn't certain.
    pub fn leave_out(&self, path: &Path, diagnostics: &mut Vec<ide::Diagnostic>) {
        let module = self.graph.source_root_of(path).map(|(module, _)| module);
        // What Java a file is written in, when its build says.
        let level = module.filter(|_| !self.guessed).map(|module| {
            let module = self.graph.module(module);
            module.language_level.max(module.test_language_level)
        });
        let level_known = level.is_some() || !(self.guessed || self.has_build);
        let jdk = self.graph.jdk.as_ref().map(|jdk| jdk.version);
        let is_jdk_too_old = !level_known
            || level
                .flatten()
                .zip(jdk)
                .is_some_and(|(level, jdk)| level > jdk);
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
        let text = std::cell::OnceCell::new();
        let text = || text.get_or_init(|| std::fs::read_to_string(path).unwrap_or_default());
        let named = |diagnostic: &ide::Diagnostic| {
            text()
                .get(diagnostic.range.start().into()..diagnostic.range.end().into())
                .unwrap_or("")
                .to_owned()
        };
        // A file the build doesn't compile may stand for one of the same name in it (GWT's
        // `super` sources), so nothing it refers to is known to be what it means.
        let is_excluded = is_left_out(&self.graph, path);
        let is_compiled = !is_excluded && (module.is_some() || !self.has_build || self.guessed);
        // One that is no Java from its first character on is a template.
        let is_java = is_compiled
            || !diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code.as_str() == "syntax-error")
            || !(text().trim_start().starts_with(['#', '$', '<', '{', '%'])
                || diagnostics.iter().any(|diagnostic| {
                    diagnostic.code.as_str() == "syntax-error"
                        && u32::from(diagnostic.range.start()) == 0
                }));
        diagnostics.retain(|diagnostic| {
            if is_excluded || !is_compiled && diagnostic.severity == ide::Severity::Error {
                return is_java && diagnostic.code.as_str() == "syntax-error";
            }
            let is_missing_class = match diagnostic.code.as_str() {
                "unresolved-module" => return !is_open && !has_projects,
                "unresolved-import" | "unresolved-type" => true,
                // A variable is in the file, a class needn't be.
                // `com.acme.Missing`, too.
                "unresolved-name" => {
                    let name = named(diagnostic);
                    let is_qualified = diagnostic
                        .message
                        .split('`')
                        .nth(1)
                        .is_some_and(|name| name.contains('.'));
                    is_qualified || name.starts_with(char::is_uppercase)
                }
                "feature-not-available" => return level_known,
                // Two modules may each have one.
                "duplicate-class" => return level_known,
                "unresolved-method" if is_jdk_too_old => {
                    let name = named(diagnostic);
                    return !NEW_METHODS
                        .iter()
                        .any(|(new, since)| *new == name && jdk.is_none_or(|jdk| jdk < *since));
                }
                _ => false,
            };
            !(is_open && is_missing_class)
        });
    }
}

/// Whether every compilation that has the folder of the file excludes the file itself.
fn is_left_out(graph: &ProjectGraph, path: &Path) -> bool {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let folder_name = folder.to_string_lossy().replace('\\', "/");
    let name = name.to_string_lossy();
    let compilations = graph.modules.iter().flat_map(|m| &m.compilations);
    let mut folders = compilations
        .flat_map(|compilation| &compilation.sources)
        .filter(|source| folder.starts_with(&source.path))
        .peekable();
    folders.peek().is_some() && !folders.any(|source| source.compiles(&folder_name, &name))
}

/// The names of the Java files that the build leaves out with a pattern.
fn left_out(graph: &ProjectGraph) -> Vec<String> {
    let compilations = graph.modules.iter().flat_map(|m| &m.compilations);
    let mut folders: Vec<PathBuf> = compilations
        .flat_map(|compilation| &compilation.sources)
        .filter(|source| !source.filters.is_empty())
        .map(|source| source.path.clone())
        .collect();
    let mut names = Vec::new();
    let mut seen = FxHashSet::default();
    while let Some(folder) = folders.pop() {
        if !seen.insert(folder.clone()) {
            continue;
        }
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "java") && is_left_out(graph, &path) {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    names
}
