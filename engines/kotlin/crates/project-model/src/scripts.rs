//! semadex: Kotlin scripts. Each is a program of its own: what it declares
//! is seen by no other file, and a `*.main.kts` names its libraries itself
//! (`@file:DependsOn`), so each gets a source set of its own.

use std::path::{Path, PathBuf};

use crate::local_repository::{Coordinates, LocalRepository};
use crate::standard_library::{self, Places};
use crate::{
    Classpath, CompilerOptions, Library, ModelOrigin, Module, ModuleId, Platform, ProjectModel,
    RootOrigin, SourceRoot, SourceSet, SourceSetId, SourceSetKind,
};

const MAIN_SCRIPT: &str = ".main.kts";

/// The libraries that `kotlin a.main.kts` has besides the standard one.
const OF_THE_RUNNER: [&str; 2] = ["kotlin-main-kts", "kotlin-reflect"];

/// What a file is as a script.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScriptKind {
    /// `a.main.kts`: names its libraries itself.
    Main,
    /// `a.kts`: may be run with any libraries.
    Plain,
}

impl ScriptKind {
    /// `None` for another file, and for scripts of a tool (`a.gradle.kts`).
    fn of(path: &Path) -> Option<ScriptKind> {
        let name = path.file_name()?.to_str()?;
        if name.len() > MAIN_SCRIPT.len() && name.ends_with(MAIN_SCRIPT) {
            return Some(ScriptKind::Main);
        }
        let stem = name.strip_suffix(".kts")?;
        (!stem.contains('.')).then_some(ScriptKind::Plain)
    }
}

/// What a script says about itself before its code.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct Header {
    /// `@file:DependsOn`: coordinates, or jars.
    depends_on: Vec<String>,
    /// `@file:Import`: other scripts.
    imports: Vec<String>,
}

impl Header {
    pub(crate) fn of(text: &str) -> Header {
        let mut header = Header::default();
        let mut rest = text;
        if rest.starts_with("#!") {
            rest = after_line(rest);
        }
        loop {
            rest = rest.trim_start();
            if rest.starts_with("//") {
                rest = after_line(rest);
            } else if let Some(comment) = rest.strip_prefix("/*") {
                let Some(end) = comment.find("*/") else { break };
                rest = &comment[end + 2..];
            } else if let Some(annotation) = rest.strip_prefix("@file:") {
                rest = header.annotation(annotation);
            } else {
                break;
            }
        }
        header
    }

    /// Reads what follows `@file:`; returns the text after it.
    fn annotation<'text>(&mut self, text: &'text str) -> &'text str {
        let end_of_name = text
            .find(|char: char| !(char.is_alphanumeric() || char == '.' || char == '_'))
            .unwrap_or(text.len());
        let (name, rest) = text.split_at(end_of_name);
        let Some(arguments) = rest.trim_start_matches([' ', '\t']).strip_prefix('(') else {
            return rest;
        };
        let into = match name.rsplit('.').next() {
            Some("DependsOn") => Some(&mut self.depends_on),
            Some("Import") => Some(&mut self.imports),
            _ => None,
        };
        let (values, rest) = strings(arguments);
        if let Some(into) = into {
            into.extend(values);
        }
        rest
    }
}

fn after_line(text: &str) -> &str {
    text.split_once('\n').map_or("", |(_, rest)| rest)
}

/// The strings among an annotation's arguments, but for those of a named
/// one (`options = ["transitive=false"]`), and the text after its `)`.
fn strings(arguments: &str) -> (Vec<String>, &str) {
    let mut found = Vec::new();
    let mut named = false;
    let mut depth = 1;
    let mut at = 0;
    while let Some(char) = arguments[at..].chars().next() {
        at += char.len_utf8();
        match char {
            '=' => named = true,
            '(' | '[' => depth += 1,
            ')' | ']' => {
                depth -= 1;
                if depth == 0 {
                    return (found, &arguments[at..]);
                }
            }
            '"' => {
                let Some(length) = arguments[at..].find('"') else {
                    break;
                };
                if !named {
                    found.push(arguments[at..at + length].to_owned());
                }
                at += length + 1;
            }
            _ => {}
        }
    }
    (found, "")
}

impl ProjectModel {
    /// Gives each script a source set of its own, with the libraries it
    /// names, as far as they are on this machine.
    pub fn add_scripts(&mut self, folders: &[PathBuf]) {
        self.add_scripts_with(folders, &Places::of_user());
    }

    pub(crate) fn add_scripts_with(&mut self, folders: &[PathBuf], places: &Places) {
        let mut found: Vec<(PathBuf, ScriptKind)> = folders
            .iter()
            .flat_map(|folder| scripts_below(folder))
            .filter(|(path, kind)| *kind == ScriptKind::Main || self.is_among_loose_files(path))
            .collect();
        found.sort_by(|first, second| first.0.cmp(&second.0));
        found.dedup();
        if found.is_empty() {
            return;
        }
        let first = self.source_sets.len() as u32;
        let ids: Vec<(PathBuf, SourceSetId)> = found
            .iter()
            .zip(first..)
            .map(|((path, _), id)| (path.clone(), SourceSetId(id)))
            .collect();
        let runner = Runner::find(places);
        for ((path, kind), (_, id)) in found.into_iter().zip(&ids) {
            let text = std::fs::read(&path).unwrap_or_default();
            let header = Header::of(&String::from_utf8_lossy(&text));
            let directory = path.parent().unwrap_or(&self.root).to_path_buf();
            let mut libraries = runner.standard_library.clone();
            let mut unresolved = Vec::new();
            let mut classpath = Classpath::Partial;
            if kind == ScriptKind::Main {
                let own = runner.libraries_of(&header, &directory);
                libraries.extend(own.0);
                unresolved = own.1;
                if runner.is_complete && unresolved.is_empty() {
                    classpath = Classpath::Complete;
                }
            }
            let imports = header.imports.iter();
            let dependencies = imports
                .filter_map(|import| {
                    let imported = crate::gradle::lexically_normal(&directory.join(import));
                    ids.iter().find(|(path, _)| *path == imported)
                })
                .map(|(_, id)| *id)
                .collect();
            let module = ModuleId(self.modules.len() as u32);
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            self.modules.push(Module {
                name: name.into_owned(),
                build_directory: Module::default_build_directory(&directory),
                directory,
                source_sets: vec![*id],
            });
            self.source_sets.push(SourceSet {
                id: *id,
                module,
                name: "script".to_owned(),
                kind: SourceSetKind::Main,
                platform: Platform::Jvm,
                directories: vec![path.clone()],
                dependencies,
                libraries,
                classpath,
                unresolved,
                compiler: CompilerOptions::default(),
            });
            let root = SourceRoot {
                source_set: *id,
                origin: RootOrigin::Script,
            };
            self.directory_index.insert(path.clone(), root);
            self.scripts.insert(path, header);
        }
    }

    /// Whether `path` lies where no build says what it is compiled with.
    fn is_among_loose_files(&self, path: &Path) -> bool {
        self.origin == ModelOrigin::DirectoryConvention && self.source_root_of(path).is_some()
    }

    /// Whether the model says something else about the script at `path` than
    /// it does now: it is new, gone (`text` is `None`), or names other
    /// libraries.
    pub fn is_changed_script(&self, path: &Path, text: Option<&str>) -> bool {
        let known = self.scripts.get(path);
        match (ScriptKind::of(path), text) {
            (None, _) => false,
            (Some(_), None) => known.is_some(),
            (Some(ScriptKind::Main), Some(text)) => known != Some(&Header::of(text)),
            (Some(ScriptKind::Plain), Some(_)) => {
                known.is_none() && self.is_among_loose_files(path)
            }
        }
    }

    /// Whether `source_set` is a script's own.
    pub fn is_script(&self, source_set: &SourceSet) -> bool {
        matches!(&source_set.directories[..], [path] if self.scripts.contains_key(path))
    }
}

fn scripts_below(folder: &Path) -> Vec<(PathBuf, ScriptKind)> {
    walkdir::WalkDir::new(folder)
        .into_iter()
        .filter_entry(|entry| {
            let nested_directory = entry.depth() > 0 && entry.file_type().is_dir();
            !(nested_directory
                && crate::is_excluded_directory(&entry.file_name().to_string_lossy()))
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            let kind = ScriptKind::of(entry.path())?;
            Some((entry.into_path(), kind))
        })
        .collect()
}

/// What runs scripts: the installed compiler, or what a build downloaded.
struct Runner {
    standard_library: Vec<Library>,
    /// Its own, for a `*.main.kts`.
    own: Vec<Library>,
    /// Whether all of the above was found.
    is_complete: bool,
    repository: LocalRepository,
}

impl Runner {
    fn find(places: &Places) -> Runner {
        let standard_library = standard_library::find(places);
        let own: Vec<Library> = OF_THE_RUNNER
            .iter()
            .filter_map(|name| standard_library::find_named(places, name))
            .collect();
        Runner {
            is_complete: standard_library.is_some() && own.len() == OF_THE_RUNNER.len(),
            standard_library: standard_library.into_iter().collect(),
            own,
            repository: LocalRepository {
                maven: places.maven_repository.clone(),
                gradle_home: places.gradle_home.clone(),
                ..LocalRepository::default()
            },
        }
    }

    /// The libraries of a script in `directory`, and those it names that
    /// aren't here.
    fn libraries_of(&self, header: &Header, directory: &Path) -> (Vec<Library>, Vec<String>) {
        let mut libraries = self.own.clone();
        let mut wanted = Vec::new();
        let mut missing = Vec::new();
        for named in &header.depends_on {
            let jar = directory.join(named);
            if jar.is_file() {
                libraries.push(Library {
                    coordinates: None,
                    jar,
                    sources_jar: None,
                });
            } else {
                match Coordinates::parse(named) {
                    Some(coordinates) => wanted.push(coordinates),
                    None => missing.push(named.clone()),
                }
            }
        }
        let resolved = self.repository.resolve(wanted);
        // The runner has its own, of its own version.
        let is_own = |coordinates: &str| {
            coordinates.starts_with("org.jetbrains.kotlin:kotlin-stdlib")
                && !self.standard_library.is_empty()
        };
        let others = resolved
            .libraries
            .into_iter()
            .filter(|library| !library.coordinates.as_deref().is_some_and(is_own));
        libraries.extend(others);
        missing.extend(resolved.missing.into_iter().filter(|name| !is_own(name)));
        (libraries, missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_names_libraries_and_scripts() {
        let header = Header::of(
            r#"#!/usr/bin/env kotlin
// @file:DependsOn("in:a:1")
/* @file:DependsOn("a:comment:1") */
@file:Repository("https://repo.example.com")
@file:DependsOn("com.google.code.gson:gson:2.10.1")
@file:DependsOn(
    "a:b:1", // two at once
    "libs/own.jar",
    options = ["transitive=false"],
)
@file:kotlin.script.experimental.dependencies.DependsOn("a:c:1")
@file:Suppress("unused")
@file:Import("common.main.kts")

import com.google.gson.Gson
@file:DependsOn("too:late:1")
"#,
        );
        assert_eq!(
            header.depends_on,
            [
                "com.google.code.gson:gson:2.10.1",
                "a:b:1",
                "libs/own.jar",
                "a:c:1"
            ]
        );
        assert_eq!(header.imports, ["common.main.kts"]);
        assert_eq!(Header::of("@file:DependsOn(\"open"), Header::default());
        assert_eq!(Header::of("@file:DependsOn"), Header::default());
    }

    /// A project with `files`, read without a build, and what is installed.
    fn project(name: &str, files: &[(&str, &str)]) -> (PathBuf, Places) {
        let root = std::env::temp_dir().join(format!("ka-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let places = Places {
            compilers: vec![root.join("kotlinc")],
            gradle_home: None,
            maven_repository: Some(root.join("m2")),
        };
        (root, places)
    }

    fn script<'model>(model: &'model ProjectModel, path: &Path) -> &'model SourceSet {
        let source_set = model.source_set(model.source_set_of(path).unwrap());
        assert!(model.is_script(source_set), "{path:?}");
        source_set
    }

    fn jars(source_set: &SourceSet) -> Vec<String> {
        let libraries = source_set.libraries.iter();
        libraries
            .map(|library| {
                library
                    .jar
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn each_script_has_a_source_set_of_its_own() {
        let (root, places) = project(
            "scripts",
            &[
                (
                    "tools/a.main.kts",
                    "@file:DependsOn(\"g:lib:1\", \"own.jar\")\n@file:Import(\"../b.main.kts\")\nprintln()\n",
                ),
                ("tools/own.jar", ""),
                ("b.main.kts", "@file:DependsOn(\"g:gone:1\")\nfun b() = 1\n"),
                ("c.kts", "println()\n"),
                ("build/d.main.kts", "println()\n"),
                ("e.gradle.kts", "println()\n"),
                ("F.kt", "fun f() = 1\n"),
                ("m2/g/lib/1/lib-1.pom", "<project></project>"),
                ("m2/g/lib/1/lib-1.jar", ""),
                ("kotlinc/lib/kotlin-stdlib.jar", ""),
                ("kotlinc/lib/kotlin-reflect.jar", ""),
                ("kotlinc/lib/kotlin-main-kts.jar", ""),
            ],
        );
        let mut model = crate::convention::discover(&root);
        let before = model.source_sets.len();
        model.add_scripts_with(std::slice::from_ref(&root), &places);
        assert_eq!(model.source_sets.len(), before + 3);

        let first = script(&model, &root.join("tools/a.main.kts"));
        assert_eq!(
            jars(first),
            [
                "kotlin-stdlib.jar",
                "kotlin-main-kts.jar",
                "kotlin-reflect.jar",
                "own.jar",
                "lib-1.jar"
            ]
        );
        assert_eq!(first.classpath, Classpath::Complete);
        let second = script(&model, &root.join("b.main.kts"));
        assert_eq!(first.dependencies, [second.id]);
        assert_eq!(second.classpath, Classpath::Partial);
        assert_eq!(second.unresolved, ["g:gone:1"]);
        let plain = script(&model, &root.join("c.kts"));
        assert_eq!(plain.classpath, Classpath::Partial);
        for other in ["e.gradle.kts", "F.kt"] {
            let source_set = model.source_set_of(&root.join(other)).unwrap();
            assert!(!model.is_script(model.source_set(source_set)), "{other}");
        }
        assert_eq!(
            model.directory_package(&root.join("tools/a.main.kts")),
            None
        );

        // Only who asks about a script hears what it lacks.
        let note = |path: &str| model.missing_libraries_note(Some(&root.join(path)));
        assert!(note("b.main.kts").unwrap().ends_with(": g:gone:1"));
        assert_eq!(note("tools/a.main.kts"), None);
        assert!(!note("F.kt").unwrap_or_default().contains("g:gone"));

        // What makes the model be read again.
        let changed = |path: &str, text| model.is_changed_script(&root.join(path), text);
        assert!(!changed(
            "b.main.kts",
            Some("@file:DependsOn(\"g:gone:1\")\nfun c() = 1\n")
        ));
        assert!(changed("b.main.kts", Some("fun b() = 1\n")));
        assert!(changed("b.main.kts", None));
        assert!(changed("new.main.kts", Some("")));
        assert!(changed("new.kts", Some("")));
        assert!(!changed("c.kts", Some("println(1)\n")));
        assert!(!changed("e.gradle.kts", None));
        assert!(!changed("F.kt", Some("")));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
