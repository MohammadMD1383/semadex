//! Maven builds, read from their POMs — Maven is never run
//! (`docs/spec/project-model.md`, "Where the model comes from").

use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use crate::gradle::lexically_normal;
use crate::{
    Classpath, CompilerOptions, ModelOrigin, Module, ModuleId, Platform, ProjectModel, SourceSet,
    SourceSetId, SourceSetKind,
};

const POM_FILE: &str = "pom.xml";

/// Parents are followed this far: a cycle of `relativePath`s ends.
const MOST_PARENTS: usize = 16;

/// A property refers to others this deep: a cycle of them ends.
pub(crate) const MOST_PROPERTY_ROUNDS: usize = 16;

/// Whether `path` is a POM: a change to one changes the model.
pub fn is_pom(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == POM_FILE)
}

/// Whether a change to `path` can change a Maven build's model: a POM,
/// or a file of `.mvn` (how Maven runs the build).
pub fn is_build_file(path: &Path) -> bool {
    let in_maven_settings = path
        .components()
        .any(|component| component.as_os_str() == ".mvn");
    is_pom(path) || in_maven_settings
}

/// Whether `directory` is the root of a Maven build: a `pom.xml`, and no
/// Gradle build there (one may keep a POM to publish).
pub fn is_build(directory: &Path) -> bool {
    directory.join(POM_FILE).is_file() && !crate::gradle::is_build(directory)
}

/// The directories of the modules of the build at `root`, its own first.
pub fn module_directories(root: &Path) -> Vec<PathBuf> {
    reactor(root).into_iter().map(|pom| pom.directory).collect()
}

/// The model of the Maven build at `root` its POMs give: libraries
/// unknown.
pub(crate) fn read(root: &Path) -> ProjectModel {
    let root = lexically_normal(root);
    model_of(root.clone(), resolved_modules(&root))
}

/// The model of the Maven build at `root` with the libraries Maven
/// resolved for it (`resolution`): what the export writes.
pub fn exported(root: &Path, resolution: &Resolution) -> ProjectModel {
    let root = lexically_normal(root);
    let mut modules = resolved_modules(&root);
    let reactor: Vec<(Option<String>, String)> = modules
        .iter()
        .map(|module| (module.group.clone(), module.artifact.clone()))
        .collect();
    for module in &mut modules {
        let Some(tree) = resolution.tree_of(module.group.as_deref(), &module.artifact) else {
            continue;
        };
        let mut found = Found::default();
        found.walk(tree, &reactor, &resolution.repository);
        module.dependencies.extend(found.dependencies);
        module.libraries = Libraries::Resolved {
            found: found.libraries,
            missing: found.missing,
        };
    }
    let mut model = model_of(root, modules);
    model.origin = ModelOrigin::Exported;
    model
}

/// The files a Maven build's model is read from: the POMs of its modules
/// and of their parents found on disk, and the build's `.mvn` settings.
pub fn build_files(root: &Path) -> Vec<PathBuf> {
    let root = lexically_normal(root);
    let reactor = reactor(&root);
    let parents = Parents::of(&reactor);
    let settings = MAVEN_SETTINGS
        .iter()
        .map(|relative| root.join(".mvn").join(relative))
        .filter(|file| file.is_file());
    let mut files: Vec<PathBuf> = parents.by_file.into_keys().chain(settings).collect();
    files.sort();
    files
}

/// The files under a build's `.mvn` that change how Maven runs it.
const MAVEN_SETTINGS: &[&str] = &[
    "maven.config",
    "jvm.config",
    "extensions.xml",
    "wrapper/maven-wrapper.properties",
];

/// The build at `root`'s Maven (its wrapper, else `mvn`), run in `root`
/// on the JDK `java` finds.
pub fn command(root: &Path, java: &crate::jdk::JavaEnvironment) -> std::process::Command {
    let mut command = launcher(root).command();
    let runtime = java.runtime();
    if let Some(java_home) = runtime
        .as_ref()
        .and_then(|runtime| runtime.java_home_to_set())
    {
        command.env("JAVA_HOME", java_home);
    }
    command.current_dir(root);
    command
}

/// What starts the build at `root`'s Maven: its wrapper, else `mvn`.
pub fn launcher(root: &Path) -> crate::launcher::Launcher {
    crate::launcher::Launcher::of(root, crate::launcher::BuildTool::Maven)
}

/// The dependency plugin the export runs, by version: a build's own may be
/// older (3.9.0 writes each module's JSON tree over the last one's).
const DEPENDENCY_PLUGIN: &str = "org.apache.maven.plugins:maven-dependency-plugin:3.11.0";
/// The help plugin the export runs, by version.
const HELP_PLUGIN: &str = "org.apache.maven.plugins:maven-help-plugin:3.5.1";

/// The arguments that export a build's dependencies: each module's tree
/// appended to `trees` as JSON, the local repository written to
/// `repository`, then every module's libraries downloaded (no module
/// built); every module tried even when one fails. The download comes last:
/// it also resolves the build's plugins, and a goal that fails skips the
/// module's goals after it. The plugins are named by version, so the
/// build's own plugin management doesn't pick them.
pub fn export_arguments(trees: &Path, repository: &Path) -> Vec<std::ffi::OsString> {
    let goals = [
        format!("{DEPENDENCY_PLUGIN}:tree"),
        format!("{HELP_PLUGIN}:evaluate"),
        format!("{DEPENDENCY_PLUGIN}:go-offline"),
    ];
    let options = [
        "-DoutputType=json",
        "-DappendOutput=true",
        "-Dexpression=settings.localRepository",
    ];
    let mut arguments: Vec<std::ffi::OsString> = ["--batch-mode", "--quiet", "--fail-never"]
        .iter()
        .map(std::ffi::OsString::from)
        .chain(goals.iter().map(std::ffi::OsString::from))
        .chain(options.iter().map(std::ffi::OsString::from))
        .collect();
    let mut output_file = std::ffi::OsString::from("-DoutputFile=");
    output_file.push(trees);
    let mut output = std::ffi::OsString::from("-Doutput=");
    output.push(repository);
    arguments.push(output_file);
    arguments.push(output);
    arguments
}

/// The modules of the build at `root`, with what their parents give them.
fn resolved_modules(root: &Path) -> Vec<ResolvedModule> {
    let reactor = reactor(root);
    let parents = Parents::of(&reactor);
    reactor
        .iter()
        .map(|pom| ResolvedModule::of(&parents.chain_of(pom)))
        .collect()
}

/// What Maven resolved for a build's modules: each one's dependency tree
/// and the local repository the files are in.
pub struct Resolution {
    trees: Vec<TreeNode>,
    repository: PathBuf,
}

impl Resolution {
    /// `trees`: the JSON trees `dependency:tree` appended one after
    /// another (as many as are whole); `repository`: the local one.
    pub fn parse(trees: &str, repository: PathBuf) -> Resolution {
        let trees = serde_json::Deserializer::from_str(trees)
            .into_iter::<TreeNode>()
            .map_while(Result::ok)
            .collect();
        Resolution { trees, repository }
    }

    fn tree_of(&self, group: Option<&str>, artifact: &str) -> Option<&TreeNode> {
        self.trees
            .iter()
            .find(|tree| Some(tree.group_id.as_str()) == group && tree.artifact_id == artifact)
    }
}

/// An artifact of `dependency:tree`'s JSON, and those it brings.
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct TreeNode {
    group_id: String,
    artifact_id: String,
    version: String,
    #[serde(rename = "type", default)]
    packaging: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    classifier: String,
    #[serde(default)]
    children: Vec<TreeNode>,
}

impl TreeNode {
    fn is_module(&self, (group, artifact): &(Option<String>, String)) -> bool {
        group.as_deref() == Some(self.group_id.as_str()) && *artifact == self.artifact_id
    }

    /// The library it is in `repository`; `None` for an artifact without
    /// a jar (a `pom`, a `war`).
    fn library(&self, repository: &Path) -> Option<crate::Library> {
        let has_jar = matches!(
            self.packaging.as_str(),
            "" | "jar" | "test-jar" | "bundle" | "maven-plugin" | "ejb"
        );
        if !has_jar {
            return None;
        }
        let directory = self
            .group_id
            .split('.')
            .fold(repository.to_path_buf(), |path, segment| path.join(segment))
            .join(&self.artifact_id)
            .join(&self.version);
        let file = |classifier: &str| {
            let suffix = if classifier.is_empty() {
                String::new()
            } else {
                format!("-{classifier}")
            };
            directory.join(format!("{}-{}{suffix}.jar", self.artifact_id, self.version))
        };
        // Only the main artifact's sources: a classified one (`tests`,
        // `jdk8`) has none of its own name.
        let is_main_artifact = self.classifier.is_empty();
        let sources_jar =
            Some(file("sources")).filter(|sources| is_main_artifact && sources.is_file());
        Some(crate::Library {
            coordinates: Some(format!(
                "{}:{}:{}",
                self.group_id, self.artifact_id, self.version
            )),
            jar: file(&self.classifier),
            sources_jar,
        })
    }
}

/// What a module's dependency tree holds: the modules of the build it
/// depends on and its libraries, each with the code whose classpath it is
/// on.
#[derive(Default)]
struct Found {
    dependencies: Vec<Dependency>,
    libraries: Vec<(Code, crate::Library)>,
    /// The code whose classpath each library whose jar isn't in the
    /// repository is on.
    missing: Vec<Code>,
}

impl Found {
    /// Everything below `node`.
    fn walk(&mut self, node: &TreeNode, reactor: &[(Option<String>, String)], repository: &Path) {
        for child in &node.children {
            let seen_by = Code::of_scope(Some(child.scope.as_str()));
            let module_of_the_build = reactor.iter().any(|module| child.is_module(module));
            if module_of_the_build {
                self.dependencies.push(Dependency {
                    group: child.group_id.clone(),
                    artifact: child.artifact_id.clone(),
                    seen_by,
                    brings: Code::of_artifact(&child.packaging, &child.classifier),
                });
            } else if let Some(library) = child.library(repository) {
                if library.jar.is_file() {
                    self.libraries.push((seen_by, library));
                } else {
                    self.missing.push(seen_by);
                }
            }
            self.walk(child, reactor, repository);
        }
    }
}

/// A POM, as far as the model goes; nothing inherited yet.
#[derive(Clone, Debug)]
struct Pom {
    directory: PathBuf,
    /// Its own `groupId`, else its `<parent>`'s.
    group: Option<String>,
    artifact: String,
    parent: Option<ParentReference>,
    /// `<modules>`, a `<profile>`'s included: directories or POM files,
    /// relative to its own.
    modules: Vec<String>,
    properties: Vec<(String, String)>,
    dependencies: Vec<Dependency>,
    /// `<build><directory>`.
    build_directory: Option<String>,
    source_directories: Vec<ConfiguredDirectory>,
}

#[derive(Clone, Debug)]
struct ParentReference {
    group: Option<String>,
    artifact: String,
    /// `<relativePath>`, `../pom.xml` when not given.
    relative_path: String,
}

#[derive(Clone, Debug)]
struct Dependency {
    group: String,
    artifact: String,
    /// The code of the depending module whose classpath it is on.
    seen_by: Code,
    /// The code of the module depended on it brings: its main code, or its
    /// test code (a `test-jar`).
    brings: Code,
}

/// A Maven module's code: a module has main and test code, nothing else.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Code {
    Main,
    Test,
}

impl Code {
    fn kind(self) -> SourceSetKind {
        match self {
            Code::Main => SourceSetKind::Main,
            Code::Test => SourceSetKind::Test,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Code::Main => "main",
            Code::Test => "test",
        }
    }

    /// Whether its classpath holds what `seen_by`'s does: test's holds
    /// main's.
    fn sees(self, seen_by: Code) -> bool {
        seen_by == Code::Main || self == Code::Test
    }

    /// The code whose classpath a dependency of scope `scope` is on: test
    /// and runtime ones only tests'.
    fn of_scope(scope: Option<&str>) -> Code {
        match scope {
            Some("test" | "runtime") => Code::Test,
            _ => Code::Main,
        }
    }

    /// The code of a module an artifact of it brings: a test jar its
    /// tests.
    fn of_artifact(packaging: &str, classifier: &str) -> Code {
        let is_test_jar = packaging == "test-jar" || classifier == "tests";
        if is_test_jar { Code::Test } else { Code::Main }
    }
}

/// A source directory the POM configures, as written: placeholders kept.
#[derive(Clone, Debug)]
struct ConfiguredDirectory {
    code: Code,
    path: String,
}

impl Pom {
    fn read(file: &Path) -> Option<Pom> {
        let contents = std::fs::read_to_string(file).ok()?;
        let document = roxmltree::Document::parse(&contents).ok()?;
        let project = document.root_element();
        let parent = child(project, "parent").and_then(|parent| {
            Some(ParentReference {
                group: text_of(parent, "groupId"),
                artifact: text_of(parent, "artifactId")?,
                relative_path: text_of(parent, "relativePath")
                    .unwrap_or_else(|| "../pom.xml".to_owned()),
            })
        });
        let group = text_of(project, "groupId")
            .or_else(|| parent.as_ref().and_then(|parent| parent.group.clone()));
        let profiles: Vec<roxmltree::Node> = child(project, "profiles")
            .into_iter()
            .flat_map(|profiles| children(profiles, "profile"))
            .collect();
        let sections = std::iter::once(project).chain(profiles.iter().copied());
        let modules = sections
            .clone()
            .filter_map(|section| child(section, "modules"))
            .flat_map(|modules| children(modules, "module"))
            .filter_map(|module| text(module))
            .collect();
        let dependencies = sections
            .filter_map(|section| child(section, "dependencies"))
            .flat_map(|dependencies| children(dependencies, "dependency"))
            .filter_map(Dependency::of)
            .collect();
        let properties = child(project, "properties")
            .into_iter()
            .flat_map(|properties| properties.children().filter(roxmltree::Node::is_element))
            .map(|property| {
                let name = property.tag_name().name().to_owned();
                (name, text(property).unwrap_or_default())
            })
            .collect();
        let build = child(project, "build");
        Some(Pom {
            directory: file.parent()?.to_path_buf(),
            group,
            artifact: text_of(project, "artifactId")?,
            parent,
            modules,
            properties,
            dependencies,
            build_directory: build.and_then(|build| text_of(build, "directory")),
            source_directories: build.map(configured_directories).unwrap_or_default(),
        })
    }

    /// The POM file of its module `module`.
    fn module_file(&self, module: &str) -> PathBuf {
        let path = lexically_normal(&self.directory.join(module));
        let names_a_file = path.extension().is_some_and(|extension| extension == "xml");
        if names_a_file {
            path
        } else {
            path.join(POM_FILE)
        }
    }

    fn parent_file(&self) -> Option<PathBuf> {
        let reference = self.parent.as_ref()?;
        Some(self.module_file(&reference.relative_path))
    }

    /// Whether it is the POM `reference` names.
    fn is(&self, reference: &ParentReference) -> bool {
        let same_group = reference.group.is_none() || reference.group == self.group;
        same_group && reference.artifact == self.artifact
    }
}

impl Dependency {
    fn of(dependency: roxmltree::Node) -> Option<Dependency> {
        let scope = text_of(dependency, "scope");
        let packaging = text_of(dependency, "type").unwrap_or_default();
        let classifier = text_of(dependency, "classifier").unwrap_or_default();
        Some(Dependency {
            group: text_of(dependency, "groupId")?,
            artifact: text_of(dependency, "artifactId")?,
            seen_by: Code::of_scope(scope.as_deref()),
            brings: Code::of_artifact(&packaging, &classifier),
        })
    }
}

/// The source directories `<build>` configures: its own, the
/// kotlin-maven-plugin's and build-helper's, plugin management's included.
fn configured_directories(build: roxmltree::Node) -> Vec<ConfiguredDirectory> {
    let mut directories = Vec::new();
    let own = [
        ("sourceDirectory", Code::Main),
        ("testSourceDirectory", Code::Test),
    ];
    for (name, code) in own {
        if let Some(path) = text_of(build, name) {
            directories.push(ConfiguredDirectory { code, path });
        }
    }
    let managed = child(build, "pluginManagement")
        .and_then(|management| child(management, "plugins"))
        .into_iter()
        .flat_map(|plugins| children(plugins, "plugin"));
    let plugins = child(build, "plugins")
        .into_iter()
        .flat_map(|plugins| children(plugins, "plugin"))
        .chain(managed);
    for plugin in plugins {
        directories.extend(plugin_directories(plugin));
    }
    directories
}

/// The source directories a plugin adds: the kotlin-maven-plugin's
/// `<sourceDirs>`, the build-helper-maven-plugin's `<sources>`.
fn plugin_directories(plugin: roxmltree::Node) -> Vec<ConfiguredDirectory> {
    let artifact = text_of(plugin, "artifactId").unwrap_or_default();
    let (list, item, plugin_wide): (&str, &str, Option<Code>) = match artifact.as_str() {
        "kotlin-maven-plugin" => ("sourceDirs", "sourceDir", Some(Code::Main)),
        "build-helper-maven-plugin" => ("sources", "source", None),
        _ => return Vec::new(),
    };
    let listed = |configuration: Option<roxmltree::Node>| -> Vec<String> {
        configuration
            .and_then(|configuration| child(configuration, list))
            .into_iter()
            .flat_map(|list| children(list, item))
            .filter_map(text)
            .collect()
    };
    let mut directories = Vec::new();
    if let Some(code) = plugin_wide {
        for path in listed(child(plugin, "configuration")) {
            directories.push(ConfiguredDirectory { code, path });
        }
    }
    let executions = child(plugin, "executions")
        .into_iter()
        .flat_map(|executions| children(executions, "execution"));
    for execution in executions {
        let paths = listed(child(execution, "configuration"));
        let goals = child(execution, "goals")
            .into_iter()
            .flat_map(|goals| children(goals, "goal"))
            .filter_map(text);
        for code in goals.filter_map(|goal| code_of_goal(&goal)) {
            for path in &paths {
                directories.push(ConfiguredDirectory {
                    code,
                    path: path.clone(),
                });
            }
        }
    }
    directories
}

/// The code a plugin goal compiles or adds sources to.
fn code_of_goal(goal: &str) -> Option<Code> {
    match goal {
        "compile" | "kapt" | "add-source" => Some(Code::Main),
        "test-compile" | "test-kapt" | "add-test-source" => Some(Code::Test),
        _ => None,
    }
}

/// The POMs of the build at `root`: its own, then the modules it lists,
/// theirs after them; each once.
fn reactor(root: &Path) -> Vec<Pom> {
    let mut files = vec![lexically_normal(root).join(POM_FILE)];
    let mut poms: Vec<Pom> = Vec::new();
    let mut next = 0;
    while next < files.len() {
        let file = files[next].clone();
        next += 1;
        let Some(pom) = Pom::read(&file) else {
            continue;
        };
        for module in &pom.modules {
            let module_file = pom.module_file(module);
            if !files.contains(&module_file) {
                files.push(module_file);
            }
        }
        poms.push(pom);
    }
    poms
}

/// Every POM the build's modules inherit from, by file: the build's own
/// and those found on disk beyond it.
struct Parents {
    by_file: FxHashMap<PathBuf, Pom>,
}

impl Parents {
    fn of(reactor: &[Pom]) -> Parents {
        let mut by_file: FxHashMap<PathBuf, Pom> = reactor
            .iter()
            .map(|pom| (pom.directory.join(POM_FILE), pom.clone()))
            .collect();
        for pom in reactor {
            let mut file = pom.parent_file();
            for _ in 0..MOST_PARENTS {
                let Some(parent_file) = file else { break };
                if !by_file.contains_key(&parent_file) {
                    let Some(parent) = Pom::read(&parent_file) else {
                        break;
                    };
                    by_file.insert(parent_file.clone(), parent);
                }
                file = by_file[&parent_file].parent_file();
            }
        }
        Parents { by_file }
    }

    /// `pom` and the parents it inherits from, nearest first.
    fn chain_of<'parents>(&'parents self, pom: &'parents Pom) -> Vec<&'parents Pom> {
        let mut chain = vec![pom];
        while chain.len() <= MOST_PARENTS {
            let child = chain[chain.len() - 1];
            let parent = child.parent.as_ref().and_then(|reference| {
                let parent = self.by_file.get(&child.parent_file()?)?;
                parent.is(reference).then_some(parent)
            });
            match parent {
                Some(parent) => chain.push(parent),
                None => break,
            }
        }
        chain
    }
}

/// A module with what it inherits applied and its paths resolved.
struct ResolvedModule {
    group: Option<String>,
    artifact: String,
    directory: PathBuf,
    build_directory: PathBuf,
    main: Vec<PathBuf>,
    test: Vec<PathBuf>,
    dependencies: Vec<Dependency>,
    libraries: Libraries,
}

/// What Maven said of a module's libraries.
enum Libraries {
    /// Nothing: Maven wasn't run, or wrote no tree for the module.
    Unknown,
    Resolved {
        /// Each with the code whose classpath it is on.
        found: Vec<(Code, crate::Library)>,
        /// The code whose classpath each library whose jar isn't there is
        /// on.
        missing: Vec<Code>,
    },
}

impl Libraries {
    /// The libraries on `code`'s classpath: main's are on test's too.
    fn of(&self, code: Code) -> Vec<crate::Library> {
        let Libraries::Resolved { found, .. } = self else {
            return Vec::new();
        };
        found
            .iter()
            .filter(|(seen_by, _)| code.sees(*seen_by))
            .map(|(_, library)| library.clone())
            .collect()
    }

    /// Whether `code`'s classpath is whole: known, none of its jars
    /// missing.
    fn classpath_of(&self, code: Code) -> Classpath {
        let Libraries::Resolved { missing, .. } = self else {
            // Names from unknown libraries can't be judged.
            return Classpath::Partial;
        };
        let lacks_one = missing.iter().any(|seen_by| code.sees(*seen_by));
        if lacks_one {
            Classpath::Partial
        } else {
            Classpath::Complete
        }
    }
}

impl ResolvedModule {
    /// The module of `chain`'s first POM, the rest its parents.
    fn of(chain: &[&Pom]) -> ResolvedModule {
        let pom = chain[0];
        let directory = pom.directory.clone();
        let mut properties = Properties::of(chain);
        let build_directory = chain
            .iter()
            .find_map(|pom| pom.build_directory.as_deref())
            .and_then(|path| properties.path(path, &directory))
            .unwrap_or_else(|| directory.join("target"));
        properties.set(
            "project.build.directory",
            build_directory.to_string_lossy().into_owned(),
        );
        let configured: Vec<&ConfiguredDirectory> = chain
            .iter()
            .flat_map(|pom| &pom.source_directories)
            .collect();
        let has_code = directory.join("src").is_dir();
        let directories_of = |code: Code| -> Vec<PathBuf> {
            let configured = configured
                .iter()
                .filter(|configured| configured.code == code)
                .filter_map(|configured| properties.path(&configured.path, &directory));
            let mut directories: Vec<PathBuf> = ["kotlin", "java"]
                .iter()
                .map(|language| directory.join("src").join(code.name()).join(language))
                .chain(configured)
                // semadex: one that the build has yet to write is told of.
                .filter(|path| path.is_dir() || has_code && path.starts_with(&build_directory))
                .chain(generated_directories(&build_directory, code))
                .collect();
            dedup_keeping_order(&mut directories);
            directories
        };
        let main = directories_of(Code::Main);
        let test = directories_of(Code::Test);
        let dependencies = chain
            .iter()
            .flat_map(|pom| &pom.dependencies)
            .filter_map(|dependency| {
                Some(Dependency {
                    group: properties.interpolate(&dependency.group)?,
                    ..dependency.clone()
                })
            })
            .collect();
        ResolvedModule {
            group: pom.group.clone(),
            artifact: pom.artifact.clone(),
            directory,
            build_directory,
            main,
            test,
            dependencies,
            libraries: Libraries::Unknown,
        }
    }
}

/// semadex: what the plugins of a build have written, each in a folder of its
/// own.
fn generated_directories(build_directory: &Path, code: Code) -> Vec<PathBuf> {
    let parent = build_directory.join(match code {
        Code::Main => "generated-sources",
        Code::Test => "generated-test-sources",
    });
    let entries = std::fs::read_dir(parent).into_iter().flatten().flatten();
    let mut directories: Vec<PathBuf> = entries
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    directories.sort();
    directories
}

fn dedup_keeping_order(paths: &mut Vec<PathBuf>) {
    let mut seen: Vec<PathBuf> = Vec::new();
    paths.retain(|path| {
        let first = !seen.contains(path);
        if first {
            seen.push(path.clone());
        }
        first
    });
}

/// The properties a module's POM may use: its parents' `<properties>`,
/// its own over them, and Maven's own for the module.
struct Properties {
    values: FxHashMap<String, String>,
}

impl Properties {
    fn of(chain: &[&Pom]) -> Properties {
        let pom = chain[0];
        let mut values = FxHashMap::default();
        for inherited in chain.iter().rev() {
            for (name, value) in &inherited.properties {
                values.insert(name.clone(), value.clone());
            }
        }
        let directory = pom.directory.to_string_lossy().into_owned();
        values.insert("project.basedir".to_owned(), directory.clone());
        values.insert("basedir".to_owned(), directory);
        values.insert("project.artifactId".to_owned(), pom.artifact.clone());
        if let Some(group) = &pom.group {
            values.insert("project.groupId".to_owned(), group.clone());
            values.insert("groupId".to_owned(), group.clone());
        }
        let parent_group = pom.parent.as_ref().and_then(|parent| parent.group.clone());
        if let Some(group) = parent_group {
            values.insert("project.parent.groupId".to_owned(), group);
        }
        Properties { values }
    }

    fn set(&mut self, name: &str, value: String) {
        self.values.insert(name.to_owned(), value);
    }

    /// `text` with every `${name}` replaced by its value; `None` when one
    /// has none.
    fn interpolate(&self, text: &str) -> Option<String> {
        let mut text = text.to_owned();
        for _ in 0..MOST_PROPERTY_ROUNDS {
            let Some(start) = text.find("${") else {
                return Some(text);
            };
            let length = text[start..].find('}')?;
            let name = &text[start + 2..start + length];
            let value = self.values.get(name)?;
            text.replace_range(start..=start + length, value);
        }
        None
    }

    /// The directory `path` names, relative ones under `directory`.
    fn path(&self, path: &str, directory: &Path) -> Option<PathBuf> {
        let interpolated = PathBuf::from(self.interpolate(path)?);
        Some(lexically_normal(&directory.join(interpolated)))
    }
}

/// The project model of the modules of a build at `root`.
fn model_of(root: PathBuf, modules: Vec<ResolvedModule>) -> ProjectModel {
    let mut source_sets: Vec<SourceSet> = Vec::new();
    let mut model_modules: Vec<Module> = Vec::new();
    let mut ids: Vec<ModuleSourceSets> = Vec::new();
    for (index, module) in modules.iter().enumerate() {
        let module_id = ModuleId(index as u32);
        let mut own = ModuleSourceSets::default();
        let mut add = |code: Code, directories: &[PathBuf]| {
            if directories.is_empty() {
                return None;
            }
            let id = SourceSetId(source_sets.len() as u32);
            source_sets.push(SourceSet {
                id,
                module: module_id,
                name: code.name().to_owned(),
                kind: code.kind(),
                platform: Platform::Jvm,
                directories: directories.to_vec(),
                dependencies: Vec::new(),
                libraries: module.libraries.of(code),
                classpath: module.libraries.classpath_of(code),
                unresolved: Vec::new(),
                compiler: CompilerOptions::default(),
            });
            Some(id)
        };
        own.main = add(Code::Main, &module.main);
        own.test = add(Code::Test, &module.test);
        model_modules.push(Module {
            name: module.artifact.clone(),
            directory: module.directory.clone(),
            build_directory: module.build_directory.clone(),
            source_sets: own.main.into_iter().chain(own.test).collect(),
        });
        ids.push(own);
    }
    let by_coordinates: FxHashMap<(Option<&str>, &str), usize> = modules
        .iter()
        .enumerate()
        .map(|(index, module)| ((module.group.as_deref(), module.artifact.as_str()), index))
        .collect();
    for (module, own) in modules.iter().zip(&ids) {
        if let (Some(test), Some(main)) = (own.test, own.main) {
            source_sets[test.0 as usize].dependencies.push(main);
        }
        for dependency in &module.dependencies {
            let key = (
                Some(dependency.group.as_str()),
                dependency.artifact.as_str(),
            );
            let Some(&depended_on) = by_coordinates.get(&key) else {
                continue;
            };
            let Some(seen) = ids[depended_on].of(dependency.brings) else {
                continue;
            };
            let Some(seeing) = own.of(dependency.seen_by) else {
                continue;
            };
            let dependencies = &mut source_sets[seeing.0 as usize].dependencies;
            if seen != seeing && !dependencies.contains(&seen) {
                dependencies.push(seen);
            }
        }
    }
    ProjectModel::new(
        root,
        ModelOrigin::MavenPoms,
        model_modules,
        source_sets,
        None,
    )
}

/// A module's source sets, by kind; one without directories is none.
#[derive(Default, Clone, Copy)]
struct ModuleSourceSets {
    main: Option<SourceSetId>,
    test: Option<SourceSetId>,
}

impl ModuleSourceSets {
    fn of(&self, code: Code) -> Option<SourceSetId> {
        match code {
            Code::Main => self.main,
            Code::Test => self.test,
        }
    }
}

pub(crate) fn child<'document, 'input>(
    node: roxmltree::Node<'document, 'input>,
    name: &str,
) -> Option<roxmltree::Node<'document, 'input>> {
    children(node, name).next()
}

pub(crate) fn children<'document, 'input, 'name>(
    node: roxmltree::Node<'document, 'input>,
    name: &'name str,
) -> impl Iterator<Item = roxmltree::Node<'document, 'input>> + use<'document, 'input, 'name> {
    node.children()
        .filter(move |child| child.is_element() && child.tag_name().name() == name)
}

/// The trimmed text of `node`; `None` when there's none.
pub(crate) fn text(node: roxmltree::Node) -> Option<String> {
    let text = node.text()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

pub(crate) fn text_of(node: roxmltree::Node, name: &str) -> Option<String> {
    text(child(node, name)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RootOrigin;
    use crate::jdk::test_jdks::scratch;

    fn write(file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn directory(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
    }

    const PARENT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.example.shop</groupId>
  <artifactId>shop-parent</artifactId>
  <packaging>pom</packaging>
  <properties>
    <generated.directory>${project.build.directory}/generated-sources/openapi</generated.directory>
  </properties>
  <modules>
    <module>api</module>
    <module>core</module>
    <!-- <module>retired</module> -->
  </modules>
  <profiles>
    <profile><id>tools</id><modules><module>tools/cli</module></modules></profile>
  </profiles>
  <dependencies>
    <dependency><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-stdlib</artifactId></dependency>
  </dependencies>
  <build>
    <pluginManagement><plugins><plugin>
      <groupId>org.jetbrains.kotlin</groupId>
      <artifactId>kotlin-maven-plugin</artifactId>
      <executions>
        <execution><id>compile</id><goals><goal>compile</goal></goals>
          <configuration><sourceDirs>
            <sourceDir>${project.basedir}/src/main/kotlin</sourceDir>
            <sourceDir>${generated.directory}</sourceDir>
            <sourceDir>${undefined.property}/src</sourceDir>
          </sourceDirs></configuration>
        </execution>
        <execution><id>test-compile</id><goals><goal>test-compile</goal></goals>
          <configuration><sourceDirs><sourceDir>src/it/kotlin</sourceDir></sourceDirs></configuration>
        </execution>
      </executions>
    </plugin></plugins></pluginManagement>
  </build>
</project>"#;

    fn module_pom(artifact: &str, body: &str) -> String {
        format!(
            r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <parent><groupId>org.example.shop</groupId><artifactId>shop-parent</artifactId><version>1</version><relativePath>{relative}</relativePath></parent>
  <artifactId>{artifact}</artifactId>
  {body}
</project>"#,
            relative = if artifact == "cli" {
                "../../pom.xml"
            } else {
                "../pom.xml"
            },
        )
    }

    /// A build of `api` (main, test, generated code), `core` (depending
    /// on `api` several ways) and `cli` (in a profile, its own build
    /// directory, depending on `core`'s tests).
    fn shop(name: &str) -> PathBuf {
        let root = scratch(name);
        write(&root.join("pom.xml"), PARENT);
        write(&root.join("api/pom.xml"), &module_pom("api", ""));
        directory(&root.join("api/src/main/kotlin"));
        directory(&root.join("api/src/test/kotlin"));
        directory(&root.join("api/target/generated-sources/openapi"));
        // No POM says where a plugin of its own writes.
        directory(&root.join("api/target/generated-sources/annotations"));
        write(
            &root.join("core/pom.xml"),
            &module_pom(
                "core",
                r#"<dependencies>
    <dependency><groupId>${project.groupId}</groupId><artifactId>api</artifactId></dependency>
    <dependency><groupId>org.example.shop</groupId><artifactId>api</artifactId><type>test-jar</type><scope>test</scope></dependency>
    <dependency><groupId>com.elsewhere</groupId><artifactId>cli</artifactId></dependency>
  </dependencies>"#,
            ),
        );
        directory(&root.join("core/src/main/java"));
        directory(&root.join("core/src/test/kotlin"));
        directory(&root.join("core/src/it/kotlin"));
        write(
            &root.join("tools/cli/pom.xml"),
            &module_pom(
                "cli",
                r#"<dependencies>
    <dependency><groupId>org.example.shop</groupId><artifactId>core</artifactId><classifier>tests</classifier><scope>runtime</scope></dependency>
  </dependencies>
  <build><directory>out</directory><sourceDirectory>source</sourceDirectory>
    <plugins>
      <plugin><artifactId>kotlin-maven-plugin</artifactId>
        <configuration><sourceDirs><sourceDir>shared</sourceDir></sourceDirs></configuration>
      </plugin>
      <plugin><artifactId>build-helper-maven-plugin</artifactId>
        <executions><execution><goals><goal>add-test-source</goal></goals>
          <configuration><sources><source>src/fixtures/kotlin</source></sources></configuration>
        </execution></executions>
      </plugin>
    </plugins>
  </build>"#,
            ),
        );
        directory(&root.join("tools/cli/source"));
        directory(&root.join("tools/cli/shared"));
        directory(&root.join("tools/cli/src/fixtures/kotlin"));
        directory(&root.join("tools/cli/src/test/kotlin"));
        directory(&root.join("tools/cli/out/generated-sources/openapi"));
        // Listed only in a comment.
        write(&root.join("retired/pom.xml"), &module_pom("retired", ""));
        directory(&root.join("retired/src/main/kotlin"));
        root
    }

    #[test]
    fn a_maven_build_is_its_root_project_and_the_modules_it_lists_in_any_profile() {
        let root = shop("maven-shop-modules");
        let model = read(&root);
        assert_eq!(model.origin, ModelOrigin::MavenPoms);
        let names: Vec<&str> = model
            .modules
            .iter()
            .map(|module| module.name.as_str())
            .collect();
        assert_eq!(names, ["shop-parent", "api", "core", "cli"]);
        assert_eq!(
            module_directories(&root),
            [
                root.clone(),
                root.join("api"),
                root.join("core"),
                root.join("tools/cli")
            ]
        );
        assert_eq!(
            model.source_set_of(&root.join("retired/src/main/kotlin/R.kt")),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_modules_source_directories_are_maven_conventions_and_those_its_poms_configure() {
        let root = shop("maven-shop-directories");
        let model = read(&root);
        let directories_of = |name: &str| -> Vec<(String, Vec<PathBuf>)> {
            let module = model
                .modules
                .iter()
                .find(|module| module.name == name)
                .unwrap();
            module
                .source_sets
                .iter()
                .map(|id| {
                    let source_set = model.source_set(*id);
                    (source_set.name.clone(), source_set.directories.clone())
                })
                .collect()
        };
        assert_eq!(
            directories_of("api"),
            [
                (
                    "main".to_owned(),
                    vec![
                        root.join("api/src/main/kotlin"),
                        root.join("api/target/generated-sources/openapi"),
                        root.join("api/target/generated-sources/annotations"),
                    ]
                ),
                ("test".to_owned(), vec![root.join("api/src/test/kotlin")]),
            ],
            "the parent's plugin configuration is the module's, its properties resolved there"
        );
        assert_eq!(
            directories_of("core"),
            [
                (
                    "main".to_owned(),
                    vec![
                        root.join("core/src/main/java"),
                        root.join("core/target/generated-sources/openapi"),
                    ]
                ),
                (
                    "test".to_owned(),
                    vec![
                        root.join("core/src/test/kotlin"),
                        root.join("core/src/it/kotlin")
                    ]
                ),
            ]
        );
        assert_eq!(
            directories_of("cli"),
            [
                (
                    "main".to_owned(),
                    vec![
                        root.join("tools/cli/source"),
                        root.join("tools/cli/shared"),
                        root.join("tools/cli/out/generated-sources/openapi")
                    ]
                ),
                (
                    "test".to_owned(),
                    vec![
                        root.join("tools/cli/src/test/kotlin"),
                        root.join("tools/cli/src/fixtures/kotlin")
                    ]
                ),
            ],
            "its own build directory, source directory and plugins' directories"
        );
        assert!(directories_of("shop-parent").is_empty());
        let generated = model
            .source_root_of(&root.join("api/target/generated-sources/openapi/Api.kt"))
            .unwrap();
        assert_eq!(generated.origin, RootOrigin::Generated);
        let written = model
            .source_root_of(&root.join("tools/cli/source/Cli.kt"))
            .unwrap();
        assert_eq!(written.origin, RootOrigin::Written);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_module_sees_the_modules_it_depends_on_as_their_scope_and_type_say() {
        let root = shop("maven-shop-dependencies");
        let model = read(&root);
        let set = |file: &str| model.source_set_of(&root.join(file)).unwrap();
        let api_main = set("api/src/main/kotlin/A.kt");
        let api_test = set("api/src/test/kotlin/ATest.kt");
        let core_main = set("core/src/main/java/C.java");
        let core_test = set("core/src/test/kotlin/CTest.kt");
        let cli_main = set("tools/cli/source/Cli.kt");
        let cli_test = set("tools/cli/src/test/kotlin/CliTest.kt");

        let core_main_sees = model.visible_source_sets(core_main);
        assert!(
            core_main_sees.contains(&api_main),
            "`${{project.groupId}}` is its own"
        );
        assert!(
            !core_main_sees.contains(&api_test),
            "a test-scoped test jar"
        );
        let core_test_sees = model.visible_source_sets(core_test);
        assert!(core_test_sees.contains(&core_main));
        assert!(
            core_test_sees.contains(&api_test),
            "the test jar brings api's tests"
        );
        assert!(
            !core_main_sees.contains(&cli_main),
            "another group's `cli` is a library, not the module"
        );
        let cli_main_sees = model.visible_source_sets(cli_main);
        assert!(
            !cli_main_sees.contains(&core_main),
            "a runtime dependency isn't compiled against"
        );
        assert!(!cli_main_sees.contains(&core_test));
        let cli_test_sees = model.visible_source_sets(cli_test);
        assert!(
            cli_test_sees.contains(&core_test),
            "tests run on the runtime classpath"
        );
        assert!(cli_test_sees.contains(&cli_main));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_gradle_build_keeping_a_pom_to_publish_is_read_as_gradle() {
        let root = scratch("maven-gradle-pom");
        write(&root.join("settings.gradle.kts"), "");
        write(
            &root.join("pom.xml"),
            "<project><groupId>org.example</groupId><artifactId>published</artifactId></project>",
        );
        assert!(!is_build(&root));
        let model = ProjectModel::load(&root, None).unwrap();
        assert_eq!(model.origin, ModelOrigin::DirectoryConvention);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_parent_is_inherited_from_only_when_it_is_the_pom_the_module_names() {
        let root = scratch("maven-unrelated-parent");
        write(
            &root.join("pom.xml"),
            r#"<project><groupId>org.other</groupId><artifactId>unrelated</artifactId>
  <modules><module>app</module></modules>
  <build><sourceDirectory>generated</sourceDirectory></build>
  <dependencies><dependency><groupId>org.other</groupId><artifactId>lib</artifactId></dependency></dependencies>
</project>"#,
        );
        write(
            &root.join("app/pom.xml"),
            r#"<project><parent><groupId>org.spring</groupId><artifactId>starter-parent</artifactId></parent>
  <groupId>org.other</groupId><artifactId>app</artifactId></project>"#,
        );
        directory(&root.join("app/generated"));
        directory(&root.join("app/src/main/kotlin"));
        write(
            &root.join("lib/pom.xml"),
            r#"<project><groupId>org.other</groupId><artifactId>lib</artifactId></project>"#,
        );
        let model = read(&root);
        let app = model
            .modules
            .iter()
            .find(|module| module.name == "app")
            .unwrap();
        let app_main = model.source_set(app.source_sets[0]);
        assert_eq!(app_main.directories, [root.join("app/src/main/kotlin")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pom_and_mavens_own_settings_are_build_files_but_sources_arent() {
        for build_file in [
            "pom.xml",
            "api/pom.xml",
            ".mvn/maven.config",
            ".mvn/wrapper/maven-wrapper.properties",
        ] {
            assert!(is_build_file(Path::new(build_file)), "{build_file}");
        }
        for other in ["api/src/main/kotlin/Pom.kt", "api/pom.xml.orig", "mvnw"] {
            assert!(!is_build_file(Path::new(other)), "{other}");
        }
        assert!(!is_pom(Path::new(".mvn/maven.config")));
    }

    #[test]
    fn an_exported_model_has_the_libraries_mavens_tree_gives_and_the_modules_it_names() {
        let root = shop("maven-shop-exported");
        let repository = root.join("repository");
        let stdlib =
            repository.join("org/jetbrains/kotlin/kotlin-stdlib/2.2.20/kotlin-stdlib-2.2.20.jar");
        write(&stdlib, "");
        // cli's tree names core's main code (its POM only core's tests);
        // api has no tree.
        let trees = r#"{"groupId":"org.example.shop","artifactId":"cli","version":"1","type":"jar","children":[
            {"groupId":"org.example.shop","artifactId":"core","version":"1","type":"jar","scope":"compile","children":[
              {"groupId":"org.jetbrains.kotlin","artifactId":"kotlin-stdlib","version":"2.2.20","type":"jar","scope":"compile"}]}]}"#;
        let model = exported(&root, &Resolution::parse(trees, repository));
        assert_eq!(model.origin, ModelOrigin::Exported);
        let set = |file: &str| model.source_set_of(&root.join(file)).unwrap();
        let cli_main = model.source_set(set("tools/cli/source/Cli.kt"));
        let jars: Vec<&Path> = cli_main
            .libraries
            .iter()
            .map(|library| library.jar.as_path())
            .collect();
        assert_eq!(jars, [stdlib.as_path()]);
        assert_eq!(cli_main.classpath, Classpath::Complete);
        assert!(
            model
                .visible_source_sets(cli_main.id)
                .contains(&set("core/src/main/java/C.java"))
        );
        let api_main = model.source_set(set("api/src/main/kotlin/A.kt"));
        assert_eq!(api_main.classpath, Classpath::Partial, "no tree: unknown");
        assert_eq!(read(&root).origin, ModelOrigin::MavenPoms);
        let _ = std::fs::remove_dir_all(&root);
    }
}
