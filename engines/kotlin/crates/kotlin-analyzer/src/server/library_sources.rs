//! Library source entries written where an editor can open them:
//! `$XDG_CACHE_HOME/kotlin-analyzer/library-sources/<archive>/<entry>`.

use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};

use lsp_types::Uri;

use super::convert;

/// How the library source files reach the client.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LibraryDocuments {
    /// As the files themselves: `file:` URIs.
    Files,
    /// As documents of [`convert::LIBRARY_SCHEME`], whose text the client
    /// asks for (`workspace/textDocumentContent`, LSP 3.18) and shows
    /// read-only.
    Virtual,
}

impl LibraryDocuments {
    /// What the client of these raw `initialize` capabilities reads.
    pub fn of(capabilities: &serde_json::Value) -> LibraryDocuments {
        let reads_content = capabilities["workspace"]["textDocumentContent"].is_object();
        if reads_content {
            LibraryDocuments::Virtual
        } else {
            LibraryDocuments::Files
        }
    }

    /// The URI the client knows the file at `path` by.
    pub fn uri_of(self, path: &Path) -> Option<Uri> {
        let virtual_library_file = self == LibraryDocuments::Virtual && is_library_file(path);
        if virtual_library_file {
            convert::library_uri_of(path)
        } else {
            convert::uri_of(path)
        }
    }
}

/// Which entry of which of `archives` the library file at `path` holds:
/// `library-sources/<archive's directory>/<entry>` read back, so a file
/// gone from the cache can be written again. `None` for any other path.
pub fn archive_entry_of(path: &Path, archives: &[PathBuf]) -> Option<(PathBuf, String)> {
    archive_entry_under(&cache_directory()?, path, archives)
}

/// [`archive_entry_of`] with the cache directory `cache`.
fn archive_entry_under(
    cache: &Path,
    path: &Path,
    archives: &[PathBuf],
) -> Option<(PathBuf, String)> {
    if !is_under(&cache.join("library-sources"), path) {
        return None;
    }
    let archive = archives
        .iter()
        .find(|archive| path.starts_with(directory_of(cache, archive)))?;
    let inside = path.strip_prefix(directory_of(cache, archive)).ok()?;
    let parts: Vec<String> = inside
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some((archive.clone(), parts.join("/")))
}

/// Whether `path` is under the directory library files are written to,
/// with no `..` to leave it.
pub fn is_library_file(path: &Path) -> bool {
    let Some(cache) = cache_directory() else {
        return false;
    };
    is_under(&cache.join("library-sources"), path)
}

fn is_under(directory: &Path, path: &Path) -> bool {
    let leaves = path
        .components()
        .any(|component| component == Component::ParentDir);
    !leaves && path.starts_with(directory) && path != directory
}

/// The cache directory of the server.
pub fn cache_directory() -> Option<PathBuf> {
    Some(project_model::user_directories::cache()?.join("kotlin-analyzer"))
}

/// The file holding `entry` of `archive`, written once; `None` when it
/// can't be written, or `entry` would leave the archive's directory.
pub fn materialize(archive: &Path, entry: &str, text: &str) -> Option<PathBuf> {
    let path = entry_path(&directory_of(&cache_directory()?, archive), entry)?;
    let current = std::fs::read_to_string(&path).ok();
    if current.as_deref() != Some(text) {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(&path, text).ok()?;
    }
    Some(path)
}

/// Where the archive entry `entry` (`okhttp3/Request.kt`: an archive writes
/// `/` on every system) is written under `directory`, built part by part —
/// `None` for an entry that would leave it (`..`, an absolute path), which
/// an archive may name.
fn entry_path(directory: &Path, entry: &str) -> Option<PathBuf> {
    let mut path = directory.to_path_buf();
    for part in entry.split(['/', '\\']) {
        let leaves = part == ".." || part.contains(':');
        if leaves {
            return None;
        }
        if part.is_empty() || part == "." {
            continue;
        }
        path.push(part);
    }
    (path != directory).then_some(path)
}

/// Where `archive`'s entries are written under the cache directory
/// `cache`: `library-sources/<archive>-<hash>/`.
pub fn directory_of(cache: &Path, archive: &Path) -> PathBuf {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    archive.hash(&mut hasher);
    let archive_name = archive
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    cache
        .join("library-sources")
        .join(format!("{archive_name}-{:016x}", hasher.finish()))
}

/// Where rendered declarations go: `library-sources/<archive>/decompiled/…`
/// (the analysis names their entries so).
const DECOMPILED_DIRECTORY: &str = "decompiled";

/// For a file of library declarations rendered from class files (one
/// [`materialize`] wrote), its header's first line: where it comes from
/// and why there are no sources. `None` for any other file.
pub fn decompiled_notice(path: &Path) -> Option<String> {
    notice_under(&cache_directory()?.join("library-sources"), path)
}

/// [`decompiled_notice`] of a file under `library_sources`.
fn notice_under(library_sources: &Path, path: &Path) -> Option<String> {
    let inside = path.strip_prefix(library_sources).ok()?;
    let is_decompiled = inside
        .components()
        .nth(1)
        .is_some_and(|component| component.as_os_str() == DECOMPILED_DIRECTORY);
    if !is_decompiled {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let first = text.lines().next()?.strip_prefix("// ")?;
    Some(first.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_is_written_inside_its_archives_directory_or_not_at_all() {
        let directory = std::env::temp_dir()
            .join("library-sources")
            .join("okhttp-0123");
        assert_eq!(
            entry_path(&directory, "okhttp3/internal/Request.kt"),
            Some(
                directory
                    .join("okhttp3")
                    .join("internal")
                    .join("Request.kt")
            )
        );
        assert_eq!(
            entry_path(&directory, "./okhttp3//Request.kt"),
            Some(directory.join("okhttp3").join("Request.kt"))
        );
        for leaving in [
            "../elsewhere/Request.kt",
            "okhttp3/../../Request.kt",
            r"okhttp3\..\..\Request.kt",
            "C:/Windows/Request.kt",
            "",
        ] {
            assert_eq!(entry_path(&directory, leaving), None, "{leaving:?}");
        }
        // An absolute entry stays inside: its leading `/` is no root here.
        assert_eq!(
            entry_path(&directory, "/okhttp3/Request.kt"),
            Some(directory.join("okhttp3").join("Request.kt"))
        );
    }

    #[test]
    fn a_library_file_is_one_under_its_directory_however_it_is_spelled() {
        let directory = std::env::temp_dir().join("library-sources");
        let inside = directory.join("okhttp-0123").join("Request.kt");
        assert!(is_under(&directory, &inside));
        assert!(!is_under(&directory, &directory));
        assert!(!is_under(
            &directory,
            &directory.join("..").join("elsewhere").join("A.kt")
        ));
        assert!(!is_under(&directory, &std::env::temp_dir().join("A.kt")));
    }

    #[test]
    fn a_library_file_names_its_archive_and_entry_again() {
        let cache = std::env::temp_dir().join("kotlin-analyzer-entries");
        let sources = PathBuf::from("/libraries/okhttp-4.12-sources.jar");
        let compiled = PathBuf::from("/libraries/okhttp-4.12.jar");
        let archives = [compiled.clone(), sources.clone()];
        let written = directory_of(&cache, &sources)
            .join("okhttp3")
            .join("Request.kt");
        assert_eq!(
            archive_entry_under(&cache, &written, &archives),
            Some((sources, "okhttp3/Request.kt".to_owned()))
        );
        let rendered = directory_of(&cache, &compiled)
            .join("decompiled")
            .join("okhttp3")
            .join("Call.kt");
        assert_eq!(
            archive_entry_under(&cache, &rendered, &archives),
            Some((compiled, "decompiled/okhttp3/Call.kt".to_owned()))
        );
        let unknown = cache.join("library-sources").join("gone-0123").join("A.kt");
        assert_eq!(archive_entry_under(&cache, &unknown, &archives), None);
    }

    #[test]
    fn a_client_reading_document_content_gets_library_documents_others_files() {
        let reading = serde_json::json!({ "workspace": { "textDocumentContent": {} } });
        let not_reading = serde_json::json!({ "workspace": {} });
        assert_eq!(LibraryDocuments::of(&reading), LibraryDocuments::Virtual);
        assert_eq!(LibraryDocuments::of(&not_reading), LibraryDocuments::Files);
    }

    #[test]
    fn a_rendered_files_notice_is_its_first_line_and_other_files_have_none() {
        let root =
            std::env::temp_dir().join(format!("kotlin-analyzer-notice-{}", std::process::id()));
        let rendered = root.join("okhttp-0123/decompiled/okhttp3/Request.kt");
        let source = root.join("okhttp-sources-0123/okhttp3/Request.kt");
        for (path, text) in [
            (
                &rendered,
                "// Decompiled by kotlin-analyzer from okhttp.jar: no sources.\n// more\n",
            ),
            (&source, "// Decompiled, says a comment\npackage okhttp3\n"),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        assert_eq!(
            notice_under(&root, &rendered).as_deref(),
            Some("Decompiled by kotlin-analyzer from okhttp.jar: no sources.")
        );
        assert_eq!(notice_under(&root, &source), None, "sources, not rendered");
        assert_eq!(notice_under(&root.join("elsewhere"), &rendered), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
