//! semadex: `semadex/javaStubs`, the workspace's Kotlin files written to a
//! folder as Java source, for the Java engine to read (see
//! `ide::JavaStub`).
//!
//! A stub is written under the source set its Kotlin file is in:
//! `<dir>/home/me/app/src/main/com/example/Name.java` for
//! `/home/me/app/src/main/kotlin/com/example/Name.kt`. Its first lines say
//! which file it stands for, and each declaration's line where its name is
//! there:
//!
//! ```java
//! //@ file:///home/me/app/src/main/kotlin/com/example/Name.kt
//! public class Name { //@ 2:6
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ide::{Cancellable, JavaStub, StubLine};
use rayon::prelude::*;
use serde_json::{Value, json};
use vfs::{ColumnUnit, FileId, LineIndex};

use super::convert;
use super::handlers::Snapshot;

pub(super) const METHOD: &str = "semadex/javaStubs";

#[derive(serde::Deserialize)]
pub(super) struct Params {
    /// Where to write. Everything else in it is deleted.
    dir: PathBuf,
}

/// The stubs of one file, ready to be put together.
struct FileStubs {
    /// The folder of its source set, inside `dir`.
    folder: PathBuf,
    uri: String,
    text: Arc<str>,
    stubs: Arc<Vec<JavaStub>>,
}

/// Brings `dir` up to date and says which files it created, changed and
/// deleted. `loaded` is false, and nothing is done, before the workspace is
/// loaded.
pub(super) fn handle(snapshot: &Snapshot, params: Params) -> Cancellable<Value> {
    if !snapshot.loaded {
        return Ok(json!({ "loaded": false, "created": [], "changed": [], "deleted": [] }));
    }
    let files: Vec<FileId> = snapshot
        .analysis
        .workspace_files()?
        .into_iter()
        .filter(|file| {
            snapshot
                .paths
                .get(file.index())
                .is_some_and(|path| path.extension().is_some_and(|extension| extension == "kt"))
        })
        .collect();
    let chunk = files
        .len()
        .div_ceil(rayon::current_num_threads().max(1) * 4)
        .max(1);
    let parts: Vec<(Snapshot, &[FileId])> = files
        .chunks(chunk)
        .map(|files| (snapshot.with_analysis_clone(), files))
        .collect();
    let written: Vec<Cancellable<Vec<FileStubs>>> = parts
        .into_par_iter()
        .map(|(snapshot, files)| {
            let mut stubs = Vec::new();
            for file in files {
                stubs.extend(file_stubs(&snapshot, *file)?);
            }
            Ok(stubs)
        })
        .collect();
    let mut wanted: BTreeMap<PathBuf, String> = BTreeMap::new();
    #[allow(clippy::type_complexity)]
    let mut facades: BTreeMap<PathBuf, Vec<(String, Vec<StubLine>, Arc<str>)>> = BTreeMap::new();
    for part in written {
        for file in part? {
            for stub in file.stubs.iter() {
                let path = params.dir.join(&file.folder).join(&stub.path);
                if stub.facade {
                    facades.entry(path).or_default().push((
                        file.uri.clone(),
                        stub.lines.clone(),
                        file.text.clone(),
                    ));
                } else {
                    // The first of two classes of one name.
                    wanted
                        .entry(path)
                        .or_insert_with(|| text_of(&file.uri, &stub.lines, &file.text));
                }
            }
        }
    }
    for (path, parts) in facades {
        wanted.entry(path).or_insert_with(|| joined(parts));
    }
    Ok(update(&params.dir, &wanted))
}

fn file_stubs(snapshot: &Snapshot, file: FileId) -> Cancellable<Option<FileStubs>> {
    let Some(path) = snapshot.paths.get(file.index()) else {
        return Ok(None);
    };
    let (Some(folder), Some(stem), Some(uri)) = (
        source_set_folder(path),
        path.file_stem().and_then(|stem| stem.to_str()),
        snapshot.uri_of_file(file),
    ) else {
        return Ok(None);
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(None);
    };
    let stubs = snapshot.analysis.java_stubs(file, stem)?;
    Ok((!stubs.is_empty()).then(|| FileStubs {
        folder,
        uri: uri.as_str().to_owned(),
        text,
        stubs,
    }))
}

/// Maps an absolute path to a relative path under the stubs directory, preserving Windows drive
/// letters and UNC shares while keeping Unix `/home/me/app` as `home/me/app`. Matches
/// `java-analyzer`'s `kotlin_stubs::stub_rel_path`.
pub(crate) fn stub_rel_path(path: &Path) -> PathBuf {
    use std::path::Prefix;

    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    out.push((drive as char).to_ascii_lowercase().to_string());
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    out.push("unc");
                    out.push(server);
                    out.push(share);
                }
                _ => {}
            },
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::CurDir | Component::ParentDir => {}
        }
    }
    out
}

/// `home/me/app/src/main` for `/home/me/app/src/main/kotlin/a/B.kt`; the
/// folder of the nearest build file and `src/main` for a file laid out
/// another way. `None` for a source set that isn't compiled for the JVM.
fn source_set_folder(path: &Path) -> Option<PathBuf> {
    const OTHER_PLATFORMS: [&str; 12] = [
        "js",
        "wasm",
        "native",
        "ios",
        "macos",
        "linux",
        "mingw",
        "tvos",
        "watchos",
        "apple",
        "androidNative",
        "web",
    ];
    let inner = stub_rel_path(path);
    let mut found = None;
    for folder in inner.ancestors().skip(1) {
        let in_src = folder
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "src");
        if in_src {
            found = Some(folder.to_path_buf());
        }
    }
    if let Some(folder) = found {
        let set = folder.file_name()?.to_str()?;
        let other = OTHER_PLATFORMS.iter().any(|platform| {
            set.strip_prefix(platform)
                .is_some_and(|rest| !rest.starts_with(|next: char| next.is_ascii_lowercase()))
                && set != *platform
        });
        if other {
            return None;
        }
        // A multiplatform module's common code and its JVM code are compiled
        // together: `Okio.kt` in both gives one class.
        let parent = folder.parent()?;
        let kind = ["Main", "Test"].into_iter().find(|kind| {
            set.strip_suffix(kind)
                .is_some_and(|platform| !platform.is_empty() && !platform.starts_with("android"))
        });
        return Some(match kind {
            Some(kind) if is_multiplatform(path) => parent.join(kind.to_ascii_lowercase()),
            _ => folder,
        });
    }
    let module = path.ancestors().skip(1).find(|folder| {
        ["build.gradle.kts", "build.gradle", "pom.xml"]
            .iter()
            .any(|name| folder.join(name).is_file())
    });
    let module = module.or(path.parent())?;
    let module = stub_rel_path(module);
    Some(module.join("src").join("main"))
}

/// Whether `path` is below a `src` with `commonMain` in it.
fn is_multiplatform(path: &Path) -> bool {
    path.ancestors()
        .filter(|folder| folder.file_name().is_some_and(|name| name == "src"))
        .any(|sources| sources.join("commonMain").is_dir())
}

fn text_of(uri: &str, lines: &[StubLine], kotlin: &str) -> String {
    let mut text = format!("//@ {uri}\n");
    write_lines(lines, kotlin, &mut text);
    text
}

fn write_lines(lines: &[StubLine], kotlin: &str, text: &mut String) {
    let index = LineIndex::with_unit(kotlin, ColumnUnit::Utf16);
    for line in lines {
        text.push_str(&line.text);
        if let Some(offset) = line.name_offset {
            let position = convert::position(&index, kotlin, offset as usize);
            let _ = write!(text, " //@ {}:{}", position.line, position.character);
        }
        text.push('\n');
    }
}

/// One class of the top-level functions of several files.
fn joined(mut parts: Vec<(String, Vec<StubLine>, Arc<str>)>) -> String {
    parts.sort_by(|one, other| one.0.cmp(&other.0));
    let count = parts.len();
    let mut text = String::new();
    for (position, (uri, lines, kotlin)) in parts.iter().enumerate() {
        // `package`, `class`, its constructor, … and the closing brace.
        let head = lines
            .iter()
            .position(|line| line.name_offset.is_some())
            .unwrap_or(lines.len());
        let first = if position == 0 { 0 } else { head };
        let last = match position + 1 == count {
            true => lines.len(),
            false => lines.len() - 1,
        };
        let _ = writeln!(text, "//@ {uri}");
        write_lines(&lines[first.min(last)..last], kotlin, &mut text);
    }
    text
}

/// Makes the Java files in `dir` exactly `wanted`, leaving those that are
/// right alone.
fn update(dir: &Path, wanted: &BTreeMap<PathBuf, String>) -> Value {
    let mut deleted = Vec::new();
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "java")
            && !wanted.contains_key(path)
            && std::fs::remove_file(path).is_ok()
        {
            deleted.push(path.to_path_buf());
        }
    }
    let mut created = Vec::new();
    let mut changed = Vec::new();
    for (path, text) in wanted {
        let existing = std::fs::read(path).ok();
        if existing.as_deref() == Some(text.as_bytes()) {
            continue;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::write(path, text).is_err() {
            continue;
        }
        match existing {
            Some(_) => changed.push(path.clone()),
            None => created.push(path.clone()),
        }
    }
    json!({ "loaded": true, "created": created, "changed": changed, "deleted": deleted })
}

#[cfg(test)]
mod tests {
    use super::source_set_folder;
    use std::path::Path;

    #[test]
    fn a_stub_goes_to_the_source_set_of_its_file() {
        let folder = |path: &str| {
            source_set_folder(Path::new(path))
                .map(|folder| folder.display().to_string().replace('\\', "/"))
        };
        assert_eq!(
            folder("/w/app/src/main/kotlin/a/B.kt").as_deref(),
            Some("w/app/src/main")
        );
        assert_eq!(
            folder("/w/app/src/integrationTest/kotlin/a/B.kt").as_deref(),
            Some("w/app/src/integrationTest")
        );
        assert_eq!(folder("/w/app/src/jsMain/kotlin/a/B.kt"), None);
        assert_eq!(
            folder("/w/app/src/jvmMain/kotlin/a/B.kt").as_deref(),
            Some("w/app/src/jvmMain")
        );
    }
}
