//! `semadex.toml` in the root of a project: which problems `check` tells, the same for every language.

use crate::error::{Error, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

pub const FILE: &str = "semadex.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    Off,
    Hint,
    Info,
    Warning,
    Error,
}

impl Level {
    /// As `check` names it; nothing for a problem that is not told.
    pub fn name(self) -> Option<&'static str> {
        match self {
            Level::Off => None,
            Level::Hint => Some("hint"),
            Level::Info => Some("info"),
            Level::Warning => Some("warning"),
            Level::Error => Some("error"),
        }
    }
}

/// `unused-import`, `java:unused-import`, `TS6*` or `*`.
type Checks = BTreeMap<String, Level>;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    checks: Checks,
    #[serde(default)]
    folder: Vec<Folder>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Folder {
    paths: Vec<String>,
    checks: Checks,
}

#[derive(Debug, Default)]
pub struct Settings {
    checks: Checks,
    folders: Vec<(Gitignore, Checks)>,
}

impl Settings {
    /// Those of a project; without the file, nothing changes.
    pub fn of(root: &Path) -> Result<Settings> {
        let path = root.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Settings::default()),
            Err(e) => return Err(Error::io(path.display(), e)),
        };
        let wrong = |e: &dyn std::fmt::Display| Error::usage(format!("{FILE}: {}", e.to_string().trim_end()));
        let file: File = toml::from_str(&text).map_err(|e| wrong(&e))?;
        let mut folders = Vec::new();
        for f in file.folder {
            let mut b = GitignoreBuilder::new(root);
            for p in &f.paths {
                b.add_line(None, p).map_err(|e| wrong(&e))?;
            }
            folders.push((b.build().map_err(|e| wrong(&e))?, f.checks));
        }
        Ok(Settings { checks: file.checks, folders })
    }

    /// What the project says of a problem. The last folder that has the file and names the check
    /// counts, then what holds everywhere.
    pub fn level(&self, file: &Path, engine: &str, code: &str) -> Option<Level> {
        let inside = |g: &Gitignore| file.starts_with(g.path()) && g.matched_path_or_any_parents(file, false).is_ignore();
        let of_folder = self.folders.iter().rev().filter(|(g, _)| inside(g)).find_map(|(_, c)| named(c, engine, code));
        of_folder.or_else(|| named(&self.checks, engine, code))
    }
}

/// The entry that names the check most closely.
fn named(checks: &Checks, engine: &str, code: &str) -> Option<Level> {
    let fits = |key: &str| {
        let own = key.strip_prefix(engine).and_then(|k| k.strip_prefix(':'));
        let (of_engine, key) = (own.is_some(), own.unwrap_or(key));
        let fits = match key.strip_suffix('*') {
            Some(start) => code.starts_with(start),
            None => code == key,
        };
        fits.then_some((!key.ends_with('*'), key.len(), of_engine))
    };
    checks.iter().filter_map(|(k, l)| Some((fits(k)?, *l))).max_by_key(|(f, _)| *f).map(|(_, l)| l)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(text: &str, file: &str, code: &str) -> Option<Level> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), text).unwrap();
        Settings::of(dir.path()).unwrap().level(&dir.path().join(file), "java", code)
    }

    #[test]
    fn the_closest_name_and_the_last_folder_count() {
        let text = "[checks]\nunused = \"off\"\n\"TS6*\" = \"hint\"\nTS6133 = \"error\"\n\"java:raw\" = \"info\"\n\"php:raw\" = \"off\"\n\
            [[folder]]\npaths = [\"src/test\", \"*.gen.ts\"]\nchecks = { \"*\" = \"off\", unused = \"warning\" }\n\
            [[folder]]\npaths = [\"src/test/keep\"]\nchecks = { raw = \"error\" }\n";
        assert_eq!(level(text, "src/A.java", "unused"), Some(Level::Off));
        assert_eq!(level(text, "src/A.java", "TS6200"), Some(Level::Hint));
        assert_eq!(level(text, "src/A.java", "TS6133"), Some(Level::Error));
        assert_eq!(level(text, "src/A.java", "raw"), Some(Level::Info));
        assert_eq!(level(text, "src/A.java", "other"), None);
        assert_eq!(level(text, "src/test/x/A.java", "unused"), Some(Level::Warning));
        assert_eq!(level(text, "web/a.gen.ts", ""), Some(Level::Off));
        assert_eq!(level(text, "src/test/keep/A.java", "raw"), Some(Level::Error));
        assert_eq!(level(text, "src/test/keep/A.java", "other"), Some(Level::Off));
    }

    #[test]
    fn a_mistake_in_the_file_is_told() {
        let dir = tempfile::tempdir().unwrap();
        for text in ["[checks]\nunused = \"of\"\n", "[check]\nunused = \"off\"\n"] {
            std::fs::write(dir.path().join(FILE), text).unwrap();
            assert!(Settings::of(dir.path()).unwrap_err().message.starts_with("semadex.toml: "));
        }
    }
}
