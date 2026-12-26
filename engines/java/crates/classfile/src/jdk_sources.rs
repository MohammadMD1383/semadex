//! semadex: sources of a JDK that comes without `src.zip`, as those of most distributions and
//! containers do. One file at a time, from the tag of the version in OpenJDK's repositories.

use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
};

use rustc_hash::FxHashMap;

use crate::{jimage::JImage, reader::parse_module_info};

const HOST: &str = "https://raw.githubusercontent.com/openjdk";

thread_local! {
    /// Whether what isn't there yet may be downloaded now, and why that failed.
    static FETCHING: RefCell<Option<Option<String>>> = const { RefCell::new(None) };
}

/// Runs something that may download the sources it reads. Also the reason if one couldn't be.
pub fn fetching<T>(run: impl FnOnce() -> T) -> (T, Option<String>) {
    FETCHING.with(|f| f.replace(Some(None)));
    let result = run();
    (result, FETCHING.with(|f| f.take()).flatten())
}

/// The source of a class (`java/util/Map`) of the JDK in `home`: one downloaded before, or now
/// if that is allowed.
pub fn jdk_source(home: &Path, class: &str) -> Option<String> {
    let version = version_of(home)?;
    // It becomes part of a path and of a URL.
    let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '+' | '-');
    if class.contains("..") || !class.chars().chain(version.chars()).all(is_plain) {
        return None;
    }
    let folder = dirs::cache_dir()?
        .join("semadex")
        .join("jdk-sources")
        .join(&version);
    let file = folder.join(format!("{class}.java"));
    if let Ok(text) = std::fs::read_to_string(&file) {
        return Some(text);
    }
    if FETCHING.with(|f| f.borrow().is_none()) {
        return None;
    }
    match fetch(home, &version, class) {
        Ok(text) => {
            let written = file.parent().map(std::fs::create_dir_all);
            let partial = file.with_extension(format!("{}.part", std::process::id()));
            if matches!(written, Some(Ok(()))) && std::fs::write(&partial, &text).is_ok() {
                let _ = std::fs::rename(&partial, &file);
            }
            Some(text)
        }
        Err(reason) => {
            FETCHING.with(|f| f.replace(Some(Some(reason))));
            None
        }
    }
}

/// `21.0.13+2` of `JAVA_RUNTIME_VERSION`, or `1.8.0_432`.
fn version_of(home: &Path) -> Option<String> {
    let release = std::fs::read_to_string(home.join("release")).ok()?;
    let value = |key: &str| {
        let line = release.lines().find_map(|l| l.strip_prefix(key))?;
        Some(line.strip_prefix('=')?.trim_matches('"').to_owned())
    };
    let version = value("JAVA_VERSION")?;
    let build = value("JAVA_RUNTIME_VERSION")
        .and_then(|full| Some(full.strip_prefix(&version)?.strip_prefix('+')?.to_owned()))
        .map(|rest| rest.chars().take_while(char::is_ascii_digit).collect())
        .filter(|build: &String| !build.is_empty());
    Some(match build {
        Some(build) => format!("{version}+{build}"),
        None => version,
    })
}

/// Where the sources of the version may be, the exact ones first: (repository and tag, whether
/// it has the folders of Java 8).
fn places(version: &str) -> Vec<(String, bool)> {
    let (number, build) = version
        .split_once('+')
        .map_or((version, None), |(n, b)| (n, Some(b)));
    if let Some(rest) = number.strip_prefix("1.8.0") {
        let update = rest.trim_start_matches('_');
        return ["-ga", "-b01"]
            .iter()
            .map(|end| (format!("jdk8u/jdk8u{update}{end}"), true))
            .collect();
    }
    let feature = number.split(['.', '-']).next().unwrap_or(number);
    let repositories = [format!("jdk{feature}u"), "jdk".to_owned()];
    let mut tags = vec![format!("jdk-{number}-ga")];
    tags.extend(build.map(|build| format!("jdk-{number}+{build}")));
    // A distribution's own patch release, and otherwise the first one: the text hardly changes.
    let mut shorter = number;
    while let Some((start, _)) = shorter.rsplit_once('.') {
        shorter = start;
        tags.push(format!("jdk-{shorter}-ga"));
    }
    tags.iter()
        .flat_map(|tag| {
            repositories
                .iter()
                .map(move |r| (format!("{r}/{tag}"), false))
        })
        .collect()
}

fn fetch(home: &Path, version: &str, class: &str) -> Result<String, String> {
    static FOUND: OnceLock<Mutex<HashMap<PathBuf, (String, bool)>>> = OnceLock::new();
    let known = FOUND.get_or_init(Default::default);
    let place = known.lock().ok().and_then(|k| k.get(home).cloned());
    let place = match place {
        Some(place) => place,
        None => {
            let mut found = None;
            for (place, is_old) in places(version) {
                let object = path_in(&place, is_old, "java.base", "share", "java/lang/Object");
                if download(&object)?.is_some() {
                    found = Some((place, is_old));
                    break;
                }
            }
            let found = found
                .ok_or_else(|| format!("github.com/openjdk has no sources of version {version}"))?;
            if let Ok(mut known) = known.lock() {
                known.insert(home.to_owned(), found.clone());
            }
            found
        }
    };
    let (place, is_old) = place;
    let module = module_of(home, class);
    let systems = if is_old {
        ["share", "solaris", "macosx", "windows"]
    } else {
        ["share", "unix", "linux", "macosx"]
    };
    for system in systems {
        if let Some(text) = download(&path_in(&place, is_old, &module, system, class))? {
            return Ok(text);
        }
    }
    Err(format!(
        "github.com/openjdk has no source of {}: the JDK's build may generate it",
        class.replace('/', ".")
    ))
}

fn path_in(place: &str, is_old: bool, module: &str, system: &str, class: &str) -> String {
    if is_old {
        format!("{HOST}/{place}/jdk/src/{system}/classes/{class}.java")
    } else {
        format!("{HOST}/{place}/src/{module}/{system}/classes/{class}.java")
    }
}

/// The module that exports the package of the class.
fn module_of(home: &Path, class: &str) -> String {
    type Packages = FxHashMap<String, String>;
    static MODULES: OnceLock<Mutex<HashMap<PathBuf, Packages>>> = OnceLock::new();
    let read = || -> Packages {
        let image = JImage::open(&home.join("lib/modules")).ok();
        let infos = image.map(|image| image.module_infos()).unwrap_or_default();
        let modules = infos
            .iter()
            .filter_map(|bytes| parse_module_info(bytes).ok());
        modules
            .flat_map(|module| {
                let name = module.name;
                let exports = module.exports.into_iter();
                exports.map(move |(package, _)| (package.replace('.', "/"), name.clone()))
            })
            .collect()
    };
    let package = class.rsplit_once('/').map_or("", |(package, _)| package);
    let base = || "java.base".to_owned();
    let Ok(mut modules) = MODULES.get_or_init(Default::default).lock() else {
        return base();
    };
    let packages = modules.entry(home.to_owned()).or_insert_with(read);
    packages.get(package).cloned().unwrap_or_else(base)
}

/// The text at the address, `None` if there is nothing. The error says why it can't be reached.
fn download(url: &str) -> Result<Option<String>, String> {
    let output = Command::new("curl")
        .args(["-sSL", "--connect-timeout", "5", "--max-time", "15"])
        .args(["-w", "\n%{http_code}", "--"])
        .arg(url)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("curl could not be started: {e}"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "raw.githubusercontent.com could not be reached: {}",
            error.trim().trim_start_matches("curl: ")
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    match text.rsplit_once('\n') {
        Some((text, "200")) => Ok(Some(text.to_owned())),
        Some((_, "404")) => Ok(None),
        Some((_, code)) => Err(format!("raw.githubusercontent.com answered with {code}")),
        None => Err("raw.githubusercontent.com gave no answer".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exact_version_comes_first() {
        let names = |version: &str| -> Vec<String> {
            places(version)
                .into_iter()
                .map(|(place, _)| place)
                .collect()
        };
        assert_eq!(
            names("21.0.13.1+2")[..5],
            [
                "jdk21u/jdk-21.0.13.1-ga",
                "jdk/jdk-21.0.13.1-ga",
                "jdk21u/jdk-21.0.13.1+2",
                "jdk/jdk-21.0.13.1+2",
                "jdk21u/jdk-21.0.13-ga"
            ]
        );
        assert_eq!(names("27+35").last().unwrap(), "jdk/jdk-27+35");
        assert_eq!(names("1.8.0_432")[0], "jdk8u/jdk8u432-ga");
    }

    #[test]
    fn nothing_is_downloaded_without_being_asked_for() {
        let home = std::env::temp_dir().join(format!("ja-jdk-sources-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let release = "JAVA_VERSION=\"21.0.999\"\nJAVA_RUNTIME_VERSION=\"21.0.999+7-Debian\"\n";
        std::fs::write(home.join("release"), release).unwrap();
        assert_eq!(version_of(&home).unwrap(), "21.0.999+7");
        assert_eq!(jdk_source(&home, "java/lang/Object"), None);
        let _ = std::fs::remove_dir_all(&home);
    }
}
