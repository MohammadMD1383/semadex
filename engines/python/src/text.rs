//! Between LSP positions (line and UTF-16 column), offsets, URIs and files.

use ruff_db::files::{File, FilePath, system_path_to_file};
use ruff_db::source::{line_index, source_text};
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_source_file::{OneIndexed, PositionEncoding, SourceLocation};
use ruff_text_size::{TextRange, TextSize};
use serde_json::{Value, json};
use ty_project::ProjectDatabase;

pub fn position(db: &dyn ruff_db::Db, file: File, offset: TextSize) -> Value {
    let text = source_text(db, file);
    let at = line_index(db, file).source_location(offset.min(TextSize::of(text.as_str())), text.as_str(), PositionEncoding::Utf16);
    json!({"line": at.line.to_zero_indexed(), "character": at.character_offset.to_zero_indexed()})
}

pub fn range(db: &dyn ruff_db::Db, file: File, r: TextRange) -> Value {
    json!({"start": position(db, file, r.start()), "end": position(db, file, r.end())})
}

pub fn offset(db: &dyn ruff_db::Db, file: File, position: &Value) -> TextSize {
    let n = |k: &str| OneIndexed::from_zero_indexed(position[k].as_u64().unwrap_or(0) as usize);
    let text = source_text(db, file);
    let index = line_index(db, file);
    let line = n("line");
    if line.to_zero_indexed() >= index.line_count() {
        return TextSize::of(text.as_str());
    }
    let at = SourceLocation { line, character_offset: n("character") };
    index.offset(at, text.as_str(), PositionEncoding::Utf16).min(TextSize::of(text.as_str()))
}

pub fn offsets(db: &dyn ruff_db::Db, file: File, range: &Value) -> TextRange {
    let (a, b) = (offset(db, file, &range["start"]), offset(db, file, &range["end"]));
    TextRange::new(a.min(b), a.max(b))
}

pub fn path_of(uri: &str) -> Option<SystemPathBuf> {
    SystemPathBuf::from_path_buf(url::Url::parse(uri).ok()?.to_file_path().ok()?).ok()
}

pub fn uri_of(path: &SystemPath) -> String {
    url::Url::from_file_path(path.as_std_path()).map(|u| u.to_string()).unwrap_or_default()
}

/// The project that a file belongs to, and the file.
pub fn find<'a>(projects: &'a [ProjectDatabase], uri: &str) -> Option<(&'a ProjectDatabase, File)> {
    let path = path_of(uri)?;
    let db = project_of(projects, &path)?;
    Some((db, system_path_to_file(db, &path).ok()?))
}

pub fn project_of<'a>(projects: &'a [ProjectDatabase], path: &SystemPath) -> Option<&'a ProjectDatabase> {
    use ty_project::Db;
    let root = |db: &ProjectDatabase| db.project().root(db).to_path_buf();
    projects.iter().filter(|db| path.starts_with(root(db))).max_by_key(|db| root(db).as_str().len()).or(projects.first())
}

/// The path of a file on the disk. Standard library stubs that ty carries have none.
pub fn disk_path(db: &dyn ruff_db::Db, file: File) -> Option<&SystemPath> {
    match file.path(db) {
        FilePath::System(p) => Some(p),
        _ => None,
    }
}

pub fn edits(db: &dyn ruff_db::Db, file: File, edits: &[ruff_diagnostics::Edit]) -> Value {
    use ruff_text_size::Ranged;
    edits.iter().map(|e| json!({"range": range(db, file, e.range()), "newText": e.content().unwrap_or("")})).collect()
}

/// Standard library stubs are written to a folder, so that others can read them. ty knows them by
/// their own path.
pub fn vendored(db: &ProjectDatabase, file: File) -> File {
    let inner = || {
        let root = ty_ide::cached_vendored_root(db)?;
        let path = ty_ide::map_system_to_vendored(&root, disk_path(db, file)?)?;
        ruff_db::files::vendored_path_to_file(db, path).ok()
    };
    inner().unwrap_or(file)
}

/// Edits that turn the file into this text, for the lines that differ.
pub fn replace_all(db: &dyn ruff_db::Db, file: File, now: &str) -> Value {
    let source = source_text(db, file);
    let before = source.as_str();
    if before == now {
        return json!([]);
    }
    let whole_line = |i: usize| i == 0 || before.as_bytes()[i - 1] == b'\n';
    let mut start = before.bytes().zip(now.bytes()).take_while(|(a, b)| a == b).count();
    while !(whole_line(start) && now.is_char_boundary(start)) {
        start -= 1;
    }
    let most = before.len().min(now.len()) - start;
    let mut end = before.bytes().rev().zip(now.bytes().rev()).take(most).take_while(|(a, b)| a == b).count();
    while end > 0 && !whole_line(before.len() - end) {
        end -= 1;
    }
    let old = TextRange::new(size(start), size(before.len() - end));
    json!([{"range": range(db, file, old), "newText": now[start..now.len() - end]}])
}

pub fn size(n: usize) -> TextSize {
    TextSize::try_from(n).expect("files are smaller than 4 GB")
}

pub fn append_to_line(db: &dyn ruff_db::Db, file: File, line: &Value, text: &str) -> Value {
    let source = source_text(db, file);
    let n = line.as_u64().unwrap_or(0) as usize;
    let width = source.as_str().lines().nth(n).map_or(0, |l| l.encode_utf16().count());
    let at = json!({"line": n, "character": width});
    json!([{"range": {"start": at, "end": at}, "newText": text}])
}
