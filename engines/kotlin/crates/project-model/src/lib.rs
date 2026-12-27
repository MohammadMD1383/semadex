//! What a workspace consists of: Gradle or Maven modules, their source sets
//! (main, test, test fixtures — generated directories included), which
//! source sets each one sees, each one's libraries, and the JDK.
//!
//! Read from `.kotlin-analyzer/project.json`, which the Gradle init script in
//! `editors/gradle` writes; from the POMs of a Maven build; guessed from
//! directory conventions otherwise. See `docs/spec/project-model.md`.

pub mod amper;
pub mod ant;
pub mod bazel;
mod builds;
mod convention;
mod generators;
pub mod gradle;
pub mod jdk;
pub mod launcher;
mod local_repository;
pub mod maven;
mod project_json;
mod scripts;
mod standard_library;
pub mod user_directories;

use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

pub use builds::builds_in;
pub use convention::{is_excluded_directory, never_holds_sources};

/// Where the model's facts came from — how far they can be trusted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModelOrigin {
    /// Exported by the build (Gradle's init script, Maven's dependency
    /// tree): module dependencies and library versions are the build's own.
    Exported,
    /// Guessed from directory layout: every module may see every other one,
    /// and libraries are unknown.
    DirectoryConvention,
    /// Read from a Maven build's POMs: module dependencies are the build's
    /// own, libraries are unknown.
    MavenPoms,
    /// semadex: Read from Bazel's MODULE.bazel / WORKSPACE / BUILD files.
    Bazel,
    /// semadex: Read from Apache Ant's build.xml / ivy.xml files.
    Ant,
    /// semadex: Read from JetBrains Amper's project.yaml / module.yaml files.
    Amper,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct ModuleId(pub u32);

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct SourceSetId(pub u32);

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Module {
    /// The module's name in its build: a Gradle project path, `:payments:api`
    /// (`:` for the root project), or a Maven project's `artifactId`.
    pub name: String,
    pub directory: PathBuf,
    /// Where the build writes its output (`build/` unless the build moves
    /// it): a source directory under it is generated.
    pub build_directory: PathBuf,
    pub source_sets: Vec<SourceSetId>,
}

impl Module {
    /// The build directory a module in `directory` has by default.
    pub fn default_build_directory(directory: &Path) -> PathBuf {
        directory.join("build")
    }
}

/// The source root a file is under.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SourceRoot {
    pub source_set: SourceSetId,
    pub origin: RootOrigin,
}

/// Who writes a source root's files.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum RootOrigin {
    /// People: the project's own sources.
    Written,
    /// The build (OpenAPI, protobuf, KSP, kapt output under the module's
    /// build directory): nothing in it is fixed by hand.
    Generated,
    /// semadex: people, and the root is a script itself: `kotlin` runs it,
    /// with nothing in scope that isn't known.
    Script,
}

/// What a source set is for — which decides what may see it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SourceSetKind {
    Main,
    TestFixtures,
    /// `test`, `integrationTest` and any other source set built on main.
    Test,
}

impl SourceSetKind {
    /// The kind a source set's name implies. Tests are named as tests:
    /// `test…` (`testDebug`), `androidTest…`, `…Test` (`integrationTest`,
    /// Kotlin Multiplatform's `commonTest`, Android's `androidUnitTest`).
    /// Everything else builds the product: `main`, Kotlin Multiplatform's
    /// `commonMain`, `jvmMain`, `iosMain`…, Android's build types and
    /// flavours (`debug`, `demo`).
    pub fn of_name(name: &str) -> SourceSetKind {
        if name == "testFixtures" {
            return SourceSetKind::TestFixtures;
        }
        let names_tests = name.starts_with("test")
            || name.starts_with("androidTest")
            || name.ends_with("Test")
            || name.ends_with("Tests");
        if names_tests {
            SourceSetKind::Test
        } else {
            SourceSetKind::Main
        }
    }
}

/// What a source set is compiled for, as far as its classpath goes: only
/// JVM (and Android) code sees the JDK.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Platform {
    /// The JVM or Android — and, approximately, Kotlin Multiplatform's
    /// common code, which the build also compiles for them.
    Jvm,
    /// Kotlin/JS, Wasm or Native only.
    NotJvm,
}

/// The source set name prefixes Kotlin Multiplatform uses for targets that
/// aren't the JVM (`jsMain`, `iosArm64Test`, `nativeMain`, `webMain`).
const NOT_JVM_PREFIXES: &[&str] = &[
    "js",
    "wasm",
    "web",
    "native",
    "apple",
    "ios",
    "macos",
    "tvos",
    "watchos",
    "linux",
    "mingw",
    "androidNative",
    "posix",
    "nix",
    "darwin",
    "windows",
];

impl Platform {
    /// The platform a source set's name implies, for a model without one.
    pub fn of_name(name: &str) -> Platform {
        let not_jvm = NOT_JVM_PREFIXES.iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with(|char: char| char.is_ascii_uppercase())
            })
        });
        if not_jvm {
            Platform::NotJvm
        } else {
            Platform::Jvm
        }
    }
}

/// Whether the build resolved a source set's whole classpath. A partial one
/// (a library that couldn't be fetched, a toolchain that isn't installed)
/// leaves names that come from it unknown, so nothing may be called missing.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Classpath {
    Complete,
    Partial,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SourceSet {
    pub id: SourceSetId,
    pub module: ModuleId,
    pub name: String,
    pub kind: SourceSetKind,
    pub platform: Platform,
    /// Absolute source directories, generated ones included.
    pub directories: Vec<PathBuf>,
    /// The source sets this one sees, besides itself (transitively closed
    /// when exported by Gradle).
    pub dependencies: Vec<SourceSetId>,
    pub libraries: Vec<Library>,
    pub classpath: Classpath,
    /// semadex: `group:artifact` of the libraries the build couldn't find,
    /// when it names them.
    pub unresolved: Vec<String>,
    /// What its Kotlin compilation tells the compiler; the defaults when
    /// the build didn't say.
    pub compiler: CompilerOptions,
}

/// What the Kotlin compiler is told that changes what it reports.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct CompilerOptions {
    /// Whether the build said what they are (a model exported with them);
    /// otherwise they're the defaults, and what they'd accept — an opt-in
    /// — isn't known.
    pub declared: bool,
    /// `allWarningsAsErrors`, `-Werror`: a warning fails the build.
    pub warnings_as_errors: bool,
    /// `suppressWarnings`, `-nowarn`: no warning is reported.
    pub suppress_warnings: bool,
    /// Warnings by the compiler's name: `-Xsuppress-warning=NAME`,
    /// `-Xwarning-level=NAME:error`.
    pub warning_levels: Vec<(String, WarningLevel)>,
    /// `optIn`, `-opt-in=…`: the requirement markers opted into.
    pub opt_in: Vec<String>,
    /// The Kotlin API version (`2.2`) the code compiles against.
    pub api_version: Option<String>,
    /// The Kotlin language version (`2.3`): which compiler rules apply.
    pub language_version: Option<String>,
    /// The JDK release the code compiles against: the toolchain's or
    /// `-Xjdk-release`'s.
    pub jdk_release: Option<u32>,
    /// semadex: `explicitApi()`: what is public without saying so is an error or a warning.
    pub explicit_api: WarningLevel,
}

impl CompilerOptions {
    pub fn api_version(&self) -> Option<KotlinVersion> {
        KotlinVersion::parse(self.api_version.as_deref()?)
    }

    pub fn language_version(&self) -> Option<KotlinVersion> {
        KotlinVersion::parse(self.language_version.as_deref()?)
    }

    /// What the options make the compiler warning `name`: kept as a
    /// warning, an error, or not reported.
    pub fn warning_level(&self, name: &str) -> WarningLevel {
        let own = self
            .warning_levels
            .iter()
            .find(|(named, _)| named == name)
            .map(|(_, level)| *level);
        match own {
            Some(level) => level,
            None if self.suppress_warnings => WarningLevel::Disabled,
            None if self.warnings_as_errors => WarningLevel::Error,
            None => WarningLevel::Warning,
        }
    }
}

/// A Kotlin API or language version: `2.1`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct KotlinVersion {
    pub major: u32,
    pub minor: u32,
}

impl KotlinVersion {
    pub const fn new(major: u32, minor: u32) -> KotlinVersion {
        KotlinVersion { major, minor }
    }

    /// `2.1`, `2.1.20`, `2`.
    pub fn parse(text: &str) -> Option<KotlinVersion> {
        let mut numbers = text.split('.');
        let major = numbers.next()?.trim().parse().ok()?;
        let minor = numbers.next().unwrap_or("0").trim().parse().ok()?;
        Some(KotlinVersion { major, minor })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum WarningLevel {
    Warning,
    Error,
    #[default]
    Disabled,
}

/// A classpath entry of a source set.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Library {
    /// `group:artifact:version`, when the build knows it.
    pub coordinates: Option<String>,
    pub jar: PathBuf,
    pub sources_jar: Option<PathBuf>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Jdk {
    pub home: PathBuf,
    pub release: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ProjectModel {
    pub root: PathBuf,
    pub origin: ModelOrigin,
    pub modules: Vec<Module>,
    pub source_sets: Vec<SourceSet>,
    pub jdk: Option<Jdk>,
    /// Source directory → its root, for finding a file's source set by
    /// walking up its ancestors.
    directory_index: FxHashMap<PathBuf, SourceRoot>,
    /// semadex: the scripts with a source set of their own.
    scripts: FxHashMap<PathBuf, scripts::Header>,
}

/// Why `project.json` couldn't be used.
#[derive(Debug)]
pub enum LoadError {
    Unreadable(std::io::Error),
    Malformed(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Unreadable(error) => write!(formatter, "cannot read project.json: {error}"),
            LoadError::Malformed(error) => write!(formatter, "malformed project.json: {error}"),
        }
    }
}

/// The exported model's location under the workspace root `root`:
/// `.kotlin-analyzer/project.json`.
pub fn project_json_in(root: &Path) -> PathBuf {
    root.join(".kotlin-analyzer").join("project.json")
}

impl ProjectModel {
    /// semadex: whether a directory of `source_set` in the build's output isn't
    /// there. What was compiled had all it needs: then nothing is written there.
    pub fn lacks_generated_sources(&self, source_set: &SourceSet) -> bool {
        let output = &self.module(source_set.module).build_directory;
        let is_missing = |directory: &PathBuf| directory.starts_with(output) && !directory.is_dir();
        source_set.directories.iter().any(is_missing)
            && source_set
                .directories
                .iter()
                .any(|directory| directory.is_dir())
            && !is_compiled(output, &source_set.name)
    }

    /// semadex: what isn't checked because the build hasn't generated it.
    pub fn missing_sources_note(&self) -> Option<String> {
        const NAMED: usize = 5;
        let lacking = self
            .source_sets
            .iter()
            .filter(|source_set| self.lacks_generated_sources(source_set));
        let mut modules: Vec<&str> = lacking
            .map(|source_set| self.module(source_set.module))
            .map(|module| match module.name.trim_start_matches(':') {
                "" => module
                    .directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(":"),
                name => name,
            })
            .collect();
        modules.sort_unstable();
        modules.dedup();
        let named = modules[..modules.len().min(NAMED)].join(", ");
        let more = match modules.len().saturating_sub(NAMED) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        (!modules.is_empty()).then(|| {
            format!(
                "the build generates sources that aren't there yet, so names that may come from them are not checked; `semadex run generate` writes them: {named}{more}"
            )
        })
    }

    /// semadex: what isn't checked because libraries are missing, for the
    /// reader of what is. A script's libraries only matter to who `asked`
    /// about it.
    pub fn missing_libraries_note(&self, asked: Option<&Path>) -> Option<String> {
        const NAMED: usize = 5;
        const UNCHECKED: &str = "so names that may come from them are not checked";
        // What isn't for the JVM has no jars to look for.
        let asked = asked.and_then(|path| self.source_set_of(path));
        let mut lacking = self
            .source_sets
            .iter()
            .filter(|set| match asked {
                Some(asked) if self.is_script(self.source_set(asked)) => set.id == asked,
                _ => !self.is_script(set),
            })
            .filter(|set| set.classpath == Classpath::Partial && set.platform == Platform::Jvm)
            .peekable();
        lacking.peek()?;
        let mut missing: Vec<&str> = lacking
            .flat_map(|set| set.unresolved.iter().map(String::as_str))
            .collect();
        missing.sort_unstable();
        missing.dedup();
        if missing.is_empty() {
            return Some(format!("not all libraries are known, {UNCHECKED}"));
        }
        let named = missing[..missing.len().min(NAMED)].join(", ");
        let more = match missing.len().saturating_sub(NAMED) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        Some(format!(
            "these dependencies could not be found, {UNCHECKED}: {named}{more}"
        ))
    }

    /// semadex: gives files that no build says anything about, or whose Gradle
    /// build can't be exported, the standard library this user has, or has [`ProjectModel::missing_libraries_note`]
    /// say that there is none.
    pub fn find_standard_library(&mut self) {
        self.set_standard_library(|| standard_library::find(&standard_library::Places::of_user()));
    }

    /// semadex: gives a module of Java alone the standard library its Kotlin
    /// neighbours have. Without one its `Object` isn't their `Any`, and its
    /// `int` is nothing.
    /// Where a build names none for Kotlin, the one `on_this_machine` is used.
    pub fn lend_standard_library(&mut self, on_this_machine: bool) {
        self.lend_standard_library_or(|| {
            standard_library::find(&standard_library::Places::of_user()).filter(|_| on_this_machine)
        });
    }

    fn lend_standard_library_or(&mut self, find: impl FnOnce() -> Option<Library>) {
        let is_standard = |library: &Library| {
            library
                .jar
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.strip_prefix("kotlin-stdlib-")
                        .is_some_and(|rest| rest.starts_with(|char: char| char.is_ascii_digit()))
                })
        };
        let known = self
            .source_sets
            .iter()
            .flat_map(|source_set| &source_set.libraries)
            .find(|library| is_standard(library))
            .cloned();
        let Some(found) = known.or_else(|| self.missing_standard_library(find)) else {
            return;
        };
        for source_set in &mut self.source_sets {
            if source_set.platform == Platform::Jvm && !source_set.libraries.iter().any(is_standard)
            {
                source_set.libraries.push(found.clone());
            }
        }
    }

    /// The library that Kotlin code of a build needs and the build doesn't have, which is told of.
    fn missing_standard_library(
        &mut self,
        find: impl FnOnce() -> Option<Library>,
    ) -> Option<Library> {
        let mut is_needed = false;
        for source_set in &mut self.source_sets {
            let is_jvm = source_set.platform == Platform::Jvm;
            if is_jvm && source_set.directories.iter().any(|it| has_kotlin(it)) {
                is_needed = true;
                source_set.classpath = Classpath::Partial;
                let name = "org.jetbrains.kotlin:kotlin-stdlib".to_owned();
                if !source_set.unresolved.contains(&name) {
                    source_set.unresolved.push(name);
                }
            }
        }
        if is_needed { find() } else { None }
    }

    fn set_standard_library(&mut self, find: impl FnOnce() -> Option<Library>) {
        let has_build = maven::is_build(&self.root);
        let is_known = self
            .source_sets
            .iter()
            .any(|source_set| !source_set.libraries.is_empty());
        if self.origin != ModelOrigin::DirectoryConvention || has_build || is_known {
            return;
        }
        let found = find();
        for source_set in &mut self.source_sets {
            match &found {
                Some(library) => source_set.libraries.push(library.clone()),
                None => source_set
                    .unresolved
                    .push("Kotlin's standard library".to_owned()),
            }
        }
    }

    /// The Gradle export when there is one (or `project_json` overrides
    /// where it is read from), else the POMs of a Maven build, else a
    /// Bazel, Amper, or Ant build, else directory conventions.
    pub fn load(root: &Path, project_json: Option<&Path>) -> Result<ProjectModel, LoadError> {
        let exported = project_json
            .map(Path::to_path_buf)
            .unwrap_or_else(|| project_json_in(root));
        if exported.is_file() {
            let text = std::fs::read_to_string(&exported).map_err(LoadError::Unreadable)?;
            return project_json::parse(root, &text);
        }
        if maven::is_build(root) {
            return Ok(maven::read(root));
        }
        if bazel::is_build(root) {
            return Ok(bazel::read(root));
        }
        if amper::is_build(root) {
            return Ok(amper::read(root));
        }
        if ant::is_build(root) {
            return Ok(ant::read(root));
        }
        Ok(convention::discover(root))
    }

    /// The model as a `project.json` ([`ProjectModel::load`] reads it
    /// back): what an export writes to the cache.
    pub fn to_project_json(&self) -> String {
        project_json::write(self)
    }

    pub fn source_set(&self, id: SourceSetId) -> &SourceSet {
        &self.source_sets[id.0 as usize]
    }

    pub fn module(&self, id: ModuleId) -> &Module {
        &self.modules[id.0 as usize]
    }

    pub fn new(
        root: PathBuf,
        origin: ModelOrigin,
        modules: Vec<Module>,
        source_sets: Vec<SourceSet>,
        jdk: Option<Jdk>,
    ) -> ProjectModel {
        let mut directory_index = FxHashMap::default();
        for source_set in &source_sets {
            let build_directory = modules
                .get(source_set.module.0 as usize)
                .map(|module| module.build_directory.as_path());
            for directory in &source_set.directories {
                let generated = build_directory
                    .is_some_and(|build_directory| directory.starts_with(build_directory));
                let origin = if generated {
                    RootOrigin::Generated
                } else {
                    RootOrigin::Written
                };
                // The first source set to list a directory keeps it.
                directory_index
                    .entry(directory.clone())
                    .or_insert(SourceRoot {
                        source_set: source_set.id,
                        origin,
                    });
            }
        }
        ProjectModel {
            root,
            origin,
            modules,
            source_sets,
            jdk,
            directory_index,
            scripts: FxHashMap::default(),
        }
    }

    /// The models of several workspace folders as one: each one's modules
    /// and source sets renumbered after the ones before. The first's root,
    /// origin and JDK (else the first JDK given) are the whole's.
    pub fn combined(models: Vec<ProjectModel>) -> ProjectModel {
        let mut models = models.into_iter();
        let Some(first) = models.next() else {
            return ProjectModel::empty(PathBuf::new());
        };
        let root = first.root.clone();
        let origin = first.origin;
        let mut jdk = first.jdk.clone();
        let mut modules = Vec::new();
        let mut source_sets = Vec::new();
        for model in std::iter::once(first).chain(models) {
            let module_offset = modules.len() as u32;
            let source_set_offset = source_sets.len() as u32;
            let source_set_id = |id: SourceSetId| SourceSetId(id.0 + source_set_offset);
            for module in model.modules {
                modules.push(Module {
                    source_sets: module.source_sets.into_iter().map(source_set_id).collect(),
                    ..module
                });
            }
            for source_set in model.source_sets {
                source_sets.push(SourceSet {
                    id: source_set_id(source_set.id),
                    module: ModuleId(source_set.module.0 + module_offset),
                    dependencies: source_set
                        .dependencies
                        .into_iter()
                        .map(source_set_id)
                        .collect(),
                    ..source_set
                });
            }
            if jdk.is_none() {
                jdk = model.jdk;
            }
        }
        ProjectModel::new(root, origin, modules, source_sets, jdk)
    }

    /// A model of no modules: a workspace not loaded yet.
    pub fn empty(root: PathBuf) -> ProjectModel {
        ProjectModel::new(
            root,
            ModelOrigin::DirectoryConvention,
            Vec::new(),
            Vec::new(),
            None,
        )
    }

    /// The source set whose directory contains `path` most closely.
    pub fn source_set_of(&self, path: &Path) -> Option<SourceSetId> {
        self.source_root_of(path).map(|root| root.source_set)
    }

    /// The source root `path` is under, and who writes it.
    pub fn source_root_of(&self, path: &Path) -> Option<SourceRoot> {
        // semadex: a script is its own root.
        path.ancestors()
            .find_map(|ancestor| self.directory_index.get(ancestor).copied())
    }

    /// The package a file's directory implies: its directory relative to
    /// the source root it's under (`src/main/kotlin/a/b/X.kt` → `a.b`);
    /// `None` outside every source root.
    pub fn directory_package(&self, path: &Path) -> Option<intern::Path> {
        if self.scripts.contains_key(path) {
            return None;
        }
        let root = path
            .ancestors()
            .skip(1)
            .find(|ancestor| self.directory_index.contains_key(*ancestor))?;
        // semadex: files that lie anywhere in a folder without a build keep
        // to no layout.
        if self.origin == ModelOrigin::DirectoryConvention && root == self.root {
            return None;
        }
        let directory = path.parent()?.strip_prefix(root).ok()?;
        let segments: Option<Vec<intern::Name>> = directory
            .components()
            .map(|component| component.as_os_str().to_str().map(intern::Name::new))
            .collect();
        Some(intern::Path::new(segments?))
    }

    /// `id` and every source set it sees.
    pub fn visible_source_sets(&self, id: SourceSetId) -> Vec<SourceSetId> {
        let mut visible = vec![id];
        let mut index = 0;
        while index < visible.len() {
            for dependency in &self.source_set(visible[index]).dependencies {
                if !visible.contains(dependency) {
                    visible.push(*dependency);
                }
            }
            index += 1;
        }
        visible
    }

    /// Every source directory of every source set.
    pub fn all_source_directories(&self) -> impl Iterator<Item = (SourceSetId, &Path)> {
        self.source_sets.iter().flat_map(|source_set| {
            source_set
                .directories
                .iter()
                .map(move |directory| (source_set.id, directory.as_path()))
        })
    }
}

/// Whether there is a Kotlin file somewhere below `directory`.
fn has_kotlin(directory: &Path) -> bool {
    let mut directories = vec![directory.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => directories.push(path),
                Ok(_) if path.extension().is_some_and(|it| it == "kt") => return true,
                _ => {}
            }
        }
    }
    false
}

#[cfg(test)]
mod platform_tests {
    use super::Platform;

    #[test]
    fn a_source_set_name_tells_jvm_code_from_js_wasm_and_native_code() {
        for jvm in [
            "main",
            "test",
            "commonMain",
            "jvmMain",
            "jvmAndPosixMain",
            "androidMain",
            "debug",
            "jsonMain",
        ] {
            assert_eq!(Platform::of_name(jvm), Platform::Jvm, "{jvm}");
        }
        for other in [
            "jsMain",
            "wasmJsTest",
            "iosArm64Main",
            "nativeMain",
            "webMain",
            "posixMain",
            "linuxX64Test",
        ] {
            assert_eq!(Platform::of_name(other), Platform::NotJvm, "{other}");
        }
    }
}

/// semadex: whether Gradle or Maven has put classes of a source set into the
/// `output` of its module.
fn is_compiled(output: &Path, source_set: &str) -> bool {
    let maven = match source_set {
        "main" => "classes",
        "test" => "test-classes",
        _ => "",
    };
    // `jvmMain` is `classes/kotlin/jvm/main`.
    let compilation = match SourceSetKind::of_name(source_set) {
        SourceSetKind::Test => "test",
        _ => "main",
    };
    let has = |directory: PathBuf| directory.is_dir();
    if output.file_name().is_some_and(|name| name == "target") {
        return !maven.is_empty() && has(output.join(maven));
    }
    let kotlin = output.join("classes/kotlin");
    has(output.join("classes/java").join(source_set))
        || has(kotlin.join(source_set))
        || std::fs::read_dir(&kotlin).is_ok_and(|targets| {
            targets
                .flatten()
                .any(|target| has(target.path().join(compilation)))
        })
}

#[cfg(test)]
mod combine_tests {
    use std::path::PathBuf;

    use super::*;

    /// A model of one module (`:name`) under `root`, with `main` and a
    /// `test` that depends on it.
    fn model(root: &str, name: &str) -> ProjectModel {
        let source_set = |id: u32, set: &str, dependencies: Vec<SourceSetId>| SourceSet {
            id: SourceSetId(id),
            module: ModuleId(0),
            name: set.to_owned(),
            kind: SourceSetKind::of_name(set),
            platform: Platform::Jvm,
            directories: vec![PathBuf::from(format!("{root}/src/{set}/kotlin"))],
            dependencies,
            libraries: Vec::new(),
            classpath: Classpath::Complete,
            unresolved: Vec::new(),
            compiler: CompilerOptions::default(),
        };
        ProjectModel::new(
            PathBuf::from(root),
            ModelOrigin::DirectoryConvention,
            vec![Module {
                name: format!(":{name}"),
                directory: PathBuf::from(root),
                build_directory: Module::default_build_directory(Path::new(root)),
                source_sets: vec![SourceSetId(0), SourceSetId(1)],
            }],
            vec![
                source_set(0, "main", Vec::new()),
                source_set(1, "test", vec![SourceSetId(0)]),
            ],
            None,
        )
    }

    #[test]
    fn kotlin_without_a_standard_library_gets_the_one_of_this_machine() {
        let root = std::env::temp_dir().join(format!("ka-no-stdlib-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let library = Library {
            coordinates: None,
            jar: PathBuf::from("/lib/kotlin-stdlib-2.4.20.jar"),
            sources_jar: None,
        };
        let found = || Some(library.clone());
        let mut model = model(root.to_str().unwrap(), "app");
        model.lend_standard_library_or(found);
        assert!(
            model.source_sets[0].libraries.is_empty(),
            "there is no Kotlin"
        );
        std::fs::create_dir_all(root.join("src/main/kotlin/a")).unwrap();
        std::fs::write(root.join("src/main/kotlin/a/A.kt"), "class A").unwrap();
        model.lend_standard_library_or(found);
        assert_eq!(model.source_sets[0].libraries.len(), 1);
        assert_eq!(model.source_sets[0].classpath, Classpath::Partial);
        assert_eq!(model.source_sets[1].classpath, Classpath::Complete);
        assert!(
            model
                .missing_libraries_note(None)
                .unwrap()
                .contains("kotlin-stdlib")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_libraries_are_named_once() {
        let mut model = model("/first", "a");
        assert_eq!(model.missing_libraries_note(None), None);
        for set in &mut model.source_sets {
            set.classpath = Classpath::Partial;
        }
        assert_eq!(
            model.missing_libraries_note(None).unwrap(),
            "not all libraries are known, so names that may come from them are not checked"
        );
        for set in &mut model.source_sets {
            set.unresolved = vec!["b:two".to_owned(), "a:one".to_owned()];
        }
        assert_eq!(
            model.missing_libraries_note(None).unwrap(),
            "these dependencies could not be found, so names that may come from them are not checked: a:one, b:two"
        );
    }

    #[test]
    fn sources_that_a_build_still_has_to_write_are_told_of() {
        let root = std::env::temp_dir().join(format!("ka-generated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut model = model(root.to_str().unwrap(), "app");
        let generated = root.join("build/generated/ksp/main/kotlin");
        model.source_sets[0].directories.push(generated.clone());
        assert_eq!(model.missing_sources_note(), None, "without any sources");
        std::fs::create_dir_all(root.join("src/main/kotlin")).unwrap();
        let note = model.missing_sources_note().unwrap();
        assert!(note.ends_with("`semadex run generate` writes them: app"));
        std::fs::create_dir_all(root.join("build/classes/kotlin/main")).unwrap();
        assert_eq!(model.missing_sources_note(), None, "it was compiled");
        std::fs::remove_dir_all(root.join("build")).unwrap();
        assert!(model.missing_sources_note().is_some());
        std::fs::create_dir_all(&generated).unwrap();
        assert_eq!(model.missing_sources_note(), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn combined_models_renumber_the_later_ones_modules_and_source_sets() {
        let combined = ProjectModel::combined(vec![model("/first", "a"), model("/second", "b")]);
        assert_eq!(combined.root, PathBuf::from("/first"));
        assert_eq!(combined.modules.len(), 2);
        assert_eq!(
            combined.modules[1].source_sets,
            [SourceSetId(2), SourceSetId(3)]
        );
        let second_test = combined.source_set(SourceSetId(3));
        assert_eq!(second_test.module, ModuleId(1));
        assert_eq!(second_test.dependencies, [SourceSetId(2)]);
        // A file of the second folder is in its source set, its package
        // from its directory there.
        let file = Path::new("/second/src/main/kotlin/b/B.kt");
        assert_eq!(combined.source_set_of(file), Some(SourceSetId(2)));
        assert_eq!(
            combined
                .directory_package(file)
                .map(|package| package.to_string()),
            Some("b".to_owned())
        );
    }
}

#[cfg(test)]
mod project_json_tests {
    #[test]
    fn the_exported_model_is_under_the_roots_own_directory() {
        let root = std::path::Path::new("work");
        assert_eq!(
            super::project_json_in(root),
            root.join(".kotlin-analyzer").join("project.json")
        );
        assert!(super::project_json_in(root).ends_with(".kotlin-analyzer/project.json"));
    }
}
