//! Between LSP positions (line and UTF-16 column), offsets, URIs and files.

use ruff_db::files::{File, FilePath, system_path_to_file};
use ruff_db::notebook_file::{NotebookFile, notebook_file};
use ruff_db::source::{line_index, source_text};
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_source_file::{OneIndexed, PositionEncoding, SourceLocation};
use ruff_text_size::{TextRange, TextSize};
use serde_json::{Value, json};
use ty_project::ProjectDatabase;

/// In a notebook, positions are those in the `.ipynb` file, so that they fit what others read there.
pub fn position(db: &dyn ruff_db::Db, file: File, offset: TextSize) -> Value {
    let text = source_text(db, file);
    if let Some(n) = notebook_file(db, file) {
        let at = n.location(offset, PositionEncoding::Utf16);
        return json!({"line": at.line.to_zero_indexed(), "character": at.character_offset.to_zero_indexed()});
    }
    let at = line_index(db, file).source_location(offset.min(TextSize::of(text.as_str())), text.as_str(), PositionEncoding::Utf16);
    json!({"line": at.line.to_zero_indexed(), "character": at.character_offset.to_zero_indexed()})
}

/// Line and column in the file, in characters, counted from 1.
pub fn line_and_column(db: &dyn ruff_db::Db, file: File, at: TextSize) -> (usize, usize) {
    let location = match notebook_file(db, file) {
        Some(n) => n.location(at, PositionEncoding::Utf32),
        None => line_index(db, file).source_location(at, source_text(db, file).as_str(), PositionEncoding::Utf32),
    };
    (location.line.get(), location.character_offset.get())
}

pub fn line(db: &dyn ruff_db::Db, file: File, at: TextSize) -> usize {
    line_and_column(db, file, at).0
}

pub fn range(db: &dyn ruff_db::Db, file: File, r: TextRange) -> Value {
    json!({"start": position(db, file, r.start()), "end": position(db, file, r.end())})
}

pub fn offset(db: &dyn ruff_db::Db, file: File, position: &Value) -> TextSize {
    let n = |k: &str| OneIndexed::from_zero_indexed(position[k].as_u64().unwrap_or(0) as usize);
    if let Some(notebook) = notebook_file(db, file) {
        return notebook.offset(SourceLocation { line: n("line"), character_offset: n("character") }, PositionEncoding::Utf16);
    }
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

/// A module that can be changed, or a notebook.
pub fn is_code(path: &SystemPath) -> bool {
    matches!(path.extension(), Some("py" | "ipynb"))
}

/// The path of a file on the disk. Standard library stubs that ty carries have none.
pub fn disk_path(db: &dyn ruff_db::Db, file: File) -> Option<&SystemPath> {
    match file.path(db) {
        FilePath::System(p) => Some(p),
        _ => None,
    }
}

/// Puts code into whole cells of a notebook, where it is another.
pub fn replace_cells(db: &dyn ruff_db::Db, file: File, cells: &[(TextRange, String)]) -> Value {
    let source = source_text(db, file);
    let mut out = Vec::new();
    for (at, new) in cells {
        // A cell ends without the line break that a file has at its end.
        if source.as_str()[*at].trim_end_matches('\n') != new.trim_end_matches('\n') {
            replace(db, file, *at, new, &mut out);
        }
    }
    json!(out)
}

/// Whether a place goes over the end of a cell.
pub fn is_across_cells(db: &dyn ruff_db::Db, file: File, at: TextRange) -> bool {
    source_text(db, file).as_notebook().is_some_and(|n| !n.cell_offsets().ranges().any(|c| c.contains_range(at)))
}

/// The number of the cell of a notebook, counted as readers see them, text included.
pub fn cell(db: &dyn ruff_db::Db, file: File, at: TextSize) -> Option<usize> {
    let source = source_text(db, file);
    let line = line_index(db, file).line_index(at);
    Some(source.as_notebook()?.index().cell(line)?.get())
}

/// The edits of LSP for one change of the code.
fn edit(db: &dyn ruff_db::Db, file: File, at: TextRange, new: &str, out: &mut Vec<Value>) {
    let Some(n) = notebook_file(db, file) else {
        out.push(json!({"range": range(db, file, at), "newText": new}));
        return;
    };
    let source = source_text(db, file);
    let Some(cells) = source.as_notebook().map(ruff_notebook::Notebook::cell_offsets) else { return };
    // The line break between two cells is in no cell.
    let Some(cell) = cells.ranges().filter(|c| c.contains_range(at)).last() else {
        let (old, new): (Vec<&str>, Vec<&str>) = (source.as_str()[at].split_inclusive('\n').collect(), new.split_inclusive('\n').collect());
        if old.len() == new.len() {
            let mut start = at.start();
            for (o, n) in old.into_iter().zip(new) {
                edit(db, file, TextRange::at(start, TextSize::of(o)), n, out);
                start += TextSize::of(o);
            }
        }
        return;
    };
    let is_whole = at.end() == cell.end() && !at.is_empty();
    let new = if is_whole { new.strip_suffix('\n').unwrap_or(new) } else { new };
    let raw = TextRange::new(n.to_raw(at.start()), n.to_raw(if is_whole { at.end() - size(1) } else { at.end() }));
    let line = n.raw()[..raw.start().to_usize()].rfind('\n').map_or(0, |i| i + 1);
    let before = &n.raw()[line..raw.start().to_usize()];
    let indent = &before[..before.len() - before.trim_start().len()];
    let escaped = json!(new).to_string();
    let escaped = &escaped[1..escaped.len() - 1];
    // Each line is a string of its own, but in a file that has all of them in one.
    let is_list = before.trim_start().starts_with('"') && !before.trim_start().starts_with("\"source\"");
    let mut text = if is_list { with_lines(escaped, indent) } else { escaped.to_string() };
    // No empty string at the end of the list.
    if is_list && n.raw()[raw.end().to_usize()..].starts_with('"') && let Some(t) = text.strip_suffix(&format!("\",\n{indent}\"")) {
        text = t.to_string();
    }
    out.push(json!({"range": {"start": raw_position(n, raw.start()), "end": raw_position(n, raw.end())}, "newText": text}));
}

/// Ends the string of a list behind each `\n`, and begins the next.
fn with_lines(escaped: &str, indent: &str) -> String {
    let mut out = String::new();
    let mut chars = escaped.chars();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '\\' && let Some(next) = chars.next() {
            out.push(next);
            if next == 'n' {
                out.push_str(&format!("\",\n{indent}\""));
            }
        }
    }
    out
}

fn raw_position(n: &NotebookFile, at: TextSize) -> Value {
    let text = &n.raw()[..at.to_usize()];
    let line = text.rfind('\n').map_or(0, |i| i + 1);
    json!({"line": text.matches('\n').count(), "character": text[line..].encode_utf16().count()})
}

pub fn edits(db: &dyn ruff_db::Db, file: File, edits: &[ruff_diagnostics::Edit]) -> Value {
    use ruff_text_size::Ranged;
    let mut out = Vec::new();
    edits.iter().for_each(|e| edit(db, file, e.range(), e.content().unwrap_or(""), &mut out));
    json!(out)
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
    let mut out = Vec::new();
    replace(db, file, TextRange::up_to(TextSize::of(source_text(db, file).as_str())), now, &mut out);
    json!(out)
}

fn replace(db: &dyn ruff_db::Db, file: File, at: TextRange, now: &str, out: &mut Vec<Value>) {
    let source = source_text(db, file);
    let (old, new): (Vec<&str>, Vec<&str>) = (source.as_str()[at].split_inclusive('\n').collect(), now.split_inclusive('\n').collect());
    let starts: Vec<usize> = std::iter::once(0).chain(old.iter().scan(0, |at, l| { *at += l.len(); Some(*at) })).collect();
    for op in similar::capture_diff_slices(similar::Algorithm::Histogram, &old, &new) {
        if op.tag() != similar::DiffTag::Equal {
            let (from, to) = (op.old_range(), op.new_range());
            let place = TextRange::new(at.start() + size(starts[from.start]), at.start() + size(starts[from.end]));
            edit(db, file, place, &new[to].concat(), out);
        }
    }
}

/// The same for changes of parts. In a notebook each cell keeps its own.
pub fn replace_parts(db: &dyn ruff_db::Db, file: File, edits: &[(TextRange, String)]) -> Value {
    let source = source_text(db, file);
    let Some(notebook) = source.as_notebook() else {
        return replace_all(db, file, &crate::cycles::apply(source.as_str(), &edits.to_vec()));
    };
    let cells: Vec<TextRange> = notebook.cell_offsets().ranges().collect();
    let mut parts: Vec<Vec<(TextRange, String)>> = vec![vec![]; cells.len()];
    for (at, new) in edits {
        let mut new = new.as_str();
        // What is new goes to one of them, what goes away is in each.
        let touched: Vec<usize> = (0..cells.len()).filter(|i| if at.is_empty() { cells[*i].contains_inclusive(at.start()) } else { cells[*i].intersect(*at).is_some_and(|x| !x.is_empty()) }).collect();
        let touched = match touched.as_slice() {
            [first, .., last] if at.is_empty() => vec![if new.starts_with('\n') { *first } else { *last }],
            _ => touched,
        };
        for i in touched {
            let within = cells[i].intersect(*at).unwrap_or(*at);
            parts[i].push((within - cells[i].start(), std::mem::take(&mut new).to_string()));
        }
    }
    let now: Vec<(TextRange, String)> = cells.iter().zip(&parts).filter(|(_, p)| !p.is_empty()).map(|(c, p)| (*c, crate::cycles::apply(&source.as_str()[*c], p))).collect();
    replace_cells(db, file, &now)
}

pub fn size(n: usize) -> TextSize {
    TextSize::try_from(n).expect("files are smaller than 4 GB")
}

pub fn append_to_line(db: &dyn ruff_db::Db, file: File, line: &Value, text: &str) -> Value {
    let source = source_text(db, file);
    let at = offset(db, file, &json!({"line": line, "character": 0}));
    let end = source.as_str()[at.to_usize()..].find(['\n', '\r']).map_or(TextSize::of(source.as_str()), |i| at + size(i));
    let mut out = Vec::new();
    edit(db, file, TextRange::empty(end), text, &mut out);
    json!(out)
}

pub fn has_word(text: &str, word: &str) -> bool {
    let is_edge = |c: Option<char>| c.is_none_or(|c| c != '_' && !c.is_alphanumeric());
    text.match_indices(word).any(|(at, _)| is_edge(text[..at].chars().next_back()) && is_edge(text[at + word.len()..].chars().next()))
}
