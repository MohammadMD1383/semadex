//! semadex: Kotlin's standard library on this machine, for files that no
//! build says anything about.

use std::path::{Path, PathBuf};

use crate::Library;

const GROUP: &str = "org.jetbrains.kotlin";

/// Where tools keep the standard library.
#[derive(Default)]
pub(crate) struct Places {
    /// `kotlinc`: its directory with `lib/kotlin-stdlib.jar`.
    pub(crate) compilers: Vec<PathBuf>,
    /// `~/.gradle`.
    pub(crate) gradle_home: Option<PathBuf>,
    /// `~/.m2/repository`.
    pub(crate) maven_repository: Option<PathBuf>,
}

impl Places {
    /// This user's.
    pub(crate) fn of_user() -> Places {
        let variable = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let home = crate::user_directories::home();
        let on_path = variable("PATH").and_then(|path| {
            let program = if cfg!(windows) {
                "kotlinc.bat"
            } else {
                "kotlinc"
            };
            std::env::split_paths(&path)
                .map(|directory| directory.join(program))
                .find_map(|program| program.canonicalize().ok())
                .and_then(|program| Some(program.parent()?.parent()?.to_path_buf()))
        });
        Places {
            compilers: variable("KOTLIN_HOME")
                .map(PathBuf::from)
                .into_iter()
                .chain(on_path)
                .collect(),
            gradle_home: variable("GRADLE_USER_HOME")
                .map(PathBuf::from)
                .or_else(|| Some(home.as_ref()?.join(".gradle"))),
            maven_repository: home.map(|home| home.join(".m2").join("repository")),
        }
    }
}

/// The standard library: the one of an installed compiler, which is what
/// would compile the files, else the newest one that Gradle or Maven
/// downloaded.
pub(crate) fn find(places: &Places) -> Option<Library> {
    find_named(places, "kotlin-stdlib")
}

/// Another library that comes with the compiler, found the same way.
pub(crate) fn find_named(places: &Places, name: &str) -> Option<Library> {
    let of_compiler = places.compilers.iter().find_map(|home| {
        let library = home.join("lib");
        let jar = library.join(format!("{name}.jar"));
        let sources = library.join(format!("{name}-sources.jar"));
        jar.is_file().then(|| Library {
            coordinates: None,
            jar,
            sources_jar: sources.is_file().then_some(sources),
        })
    });
    of_compiler.or_else(|| {
        downloaded(places, name)
            .into_iter()
            .max_by_key(|(version, _)| order(version))
            .map(|(_, library)| library)
    })
}

fn downloaded(places: &Places, name: &str) -> Vec<(String, Library)> {
    let mut found = Vec::new();
    if let Some(gradle) = &places.gradle_home {
        let cache = gradle
            .join("caches/modules-2/files-2.1")
            .join(GROUP)
            .join(name);
        for version in entries(&cache) {
            // Each file is in a directory named by its hash.
            let files = entries(&version)
                .into_iter()
                .flat_map(|hash| entries(&hash));
            found.extend(library_among(name, &version, files.collect()));
        }
        // What Gradle itself runs with.
        let distributions = gradle.join("wrapper/dists");
        for library in entries(&distributions)
            .iter()
            .flat_map(|distribution| entries(distribution))
            .flat_map(|hash| entries(&hash))
            .flat_map(|home| entries(&home.join("lib")))
        {
            let version = library
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|file| {
                    let version = file.strip_prefix(name)?.strip_prefix('-')?;
                    version.strip_suffix(".jar")
                })
                .filter(|version| version.starts_with(|first: char| first.is_ascii_digit()));
            if let Some(version) = version {
                found.push((
                    version.to_owned(),
                    of_version(name, version, library.clone(), None),
                ));
            }
        }
    }
    if let Some(repository) = &places.maven_repository {
        for version in entries(&repository.join("org/jetbrains/kotlin").join(name)) {
            let files = entries(&version);
            found.extend(library_among(name, &version, files));
        }
    }
    found
}

/// The library of `version`, a directory named so, among its `files`.
fn library_among(name: &str, version: &Path, files: Vec<PathBuf>) -> Option<(String, Library)> {
    let version = version.file_name()?.to_str()?;
    let named = |name: String| {
        files
            .iter()
            .find(|file| file.file_name().is_some_and(|own| *own == *name))
            .cloned()
    };
    let jar = named(format!("{name}-{version}.jar"))?;
    let sources = named(format!("{name}-{version}-sources.jar"));
    Some((version.to_owned(), of_version(name, version, jar, sources)))
}

fn of_version(name: &str, version: &str, jar: PathBuf, sources_jar: Option<PathBuf>) -> Library {
    Library {
        coordinates: Some(format!("{GROUP}:{name}:{version}")),
        jar,
        sources_jar,
    }
}

/// Releases by number, after every preview (`2.5.0-Beta1`).
fn order(version: &str) -> (bool, Vec<u32>) {
    let (numbers, preview) = match version.split_once('-') {
        Some((numbers, _)) => (numbers, true),
        None => (version, false),
    };
    let numbers = numbers
        .split('.')
        .map(|number| number.parse().unwrap_or(0))
        .collect();
    (!preview, numbers)
}

fn entries(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    #[test]
    fn the_newest_release_is_taken_unless_a_compiler_is_installed() {
        let root = std::env::temp_dir().join(format!("ka-stdlib-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache =
            root.join("gradle/caches/modules-2/files-2.1/org.jetbrains.kotlin/kotlin-stdlib");
        touch(&cache.join("2.9.0/aa/kotlin-stdlib-2.9.0.jar"));
        touch(&cache.join("2.10.0/aa/kotlin-stdlib-2.10.0.jar"));
        touch(&cache.join("2.10.0/bb/kotlin-stdlib-2.10.0-sources.jar"));
        touch(&cache.join("2.11.0-RC/aa/kotlin-stdlib-2.11.0-RC.jar"));
        touch(&cache.join("2.12.0/aa/kotlin-stdlib-2.12.0.pom"));
        touch(
            &root.join("gradle/wrapper/dists/gradle-9-bin/aa/gradle-9/lib/kotlin-stdlib-2.1.0.jar"),
        );
        let maven = root.join("repository");
        touch(&maven.join("org/jetbrains/kotlin/kotlin-stdlib/1.9.0/kotlin-stdlib-1.9.0.jar"));

        let mut places = Places {
            compilers: Vec::new(),
            gradle_home: Some(root.join("gradle")),
            maven_repository: Some(maven),
        };
        let found = find(&places).unwrap();
        assert_eq!(
            found.coordinates.as_deref(),
            Some("org.jetbrains.kotlin:kotlin-stdlib:2.10.0")
        );
        assert!(found.sources_jar.is_some());

        let compiler = root.join("kotlinc");
        touch(&compiler.join("lib/kotlin-stdlib.jar"));
        places.compilers.push(compiler.clone());
        assert_eq!(
            find(&places).unwrap().jar,
            compiler.join("lib/kotlin-stdlib.jar")
        );
        assert_eq!(find(&Places::default()), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
