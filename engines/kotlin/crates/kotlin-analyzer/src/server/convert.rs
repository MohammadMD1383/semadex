//! LSP ↔ internal: URIs ↔ paths, positions ↔ byte offsets, ranges.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use lsp_types::{Position, Range, Uri};
use syntax::TextRange;
use vfs::{ColumnUnit, LineColumn, LineIndex};

/// How this system writes a file's path, which a `file:` URI spells with
/// `/` whatever it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PathStyle {
    /// `/home/me/A.kt`.
    Unix,
    /// `C:\Users\me\A.kt`, or a share's `\\server\share\A.kt`.
    Windows,
}

impl PathStyle {
    const HOST: PathStyle = if cfg!(windows) {
        PathStyle::Windows
    } else {
        PathStyle::Unix
    };
}

/// The scheme of the library source documents a client reads with
/// `workspace/textDocumentContent` (LSP 3.18) rather than from the disk:
/// a `file:` URI's path under this scheme.
pub const LIBRARY_SCHEME: &str = "kotlin-analyzer-library";

/// The path of a `file:` URI, or of a library document's.
pub fn path_of(uri: &Uri) -> Option<PathBuf> {
    path_text_of(uri.as_str(), PathStyle::HOST).map(PathBuf::from)
}

/// The library document URI of an absolute path: its `file:` URI under
/// [`LIBRARY_SCHEME`].
pub fn library_uri_of(path: &Path) -> Option<Uri> {
    let file_uri = uri_text_of(&path.to_string_lossy(), PathStyle::HOST);
    let after_scheme = file_uri.strip_prefix("file:")?;
    Uri::from_str(&format!("{LIBRARY_SCHEME}:{after_scheme}")).ok()
}

/// The `file:` URI of an absolute path.
pub fn uri_of(path: &Path) -> Option<Uri> {
    Uri::from_str(&uri_text_of(&path.to_string_lossy(), PathStyle::HOST)).ok()
}

/// `path` resolved as the file system has it (symlinks followed) — on
/// Windows without the `\\?\` prefix `canonicalize` adds, so it compares
/// with the paths of clients' URIs.
pub fn canonical(path: &Path) -> Option<PathBuf> {
    let resolved = path.canonicalize().ok()?;
    Some(PathBuf::from(without_verbatim_prefix(
        &resolved.to_string_lossy(),
    )))
}

/// A Windows path without its verbatim prefix: `\\?\C:\x` → `C:\x`,
/// `\\?\UNC\server\x` → `\\server\x`; any other path as it is.
fn without_verbatim_prefix(path: &str) -> String {
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
}

/// The path a `file:` URI (or a library document's) names, as `style`
/// writes it: its host, when it has one (not `localhost`), is a Windows
/// share's server.
fn path_text_of(uri: &str, style: PathStyle) -> Option<String> {
    let after_scheme = uri
        .strip_prefix("file:")
        .or_else(|| uri.strip_prefix(LIBRARY_SCHEME)?.strip_prefix(':'))?;
    let rest = after_scheme.strip_prefix("//")?;
    let (host, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, "/"),
    };
    let decoded = percent_decode(path);
    let local = host.is_empty() || host.eq_ignore_ascii_case("localhost");
    match style {
        PathStyle::Unix => local.then_some(decoded),
        PathStyle::Windows if !local => Some(format!(r"\\{host}{}", decoded.replace('/', r"\"))),
        PathStyle::Windows => {
            let path = decoded.strip_prefix('/').unwrap_or(&decoded);
            Some(with_upper_case_drive(&path.replace('/', r"\")))
        }
    }
}

/// `c:\x` → `C:\x`: clients spell a drive either way, and a file must be
/// one file whichever they use.
fn with_upper_case_drive(path: &str) -> String {
    let mut characters = path.chars();
    let drive = characters.next();
    let has_drive =
        drive.is_some_and(|drive| drive.is_ascii_alphabetic()) && characters.next() == Some(':');
    match drive {
        Some(drive) if has_drive => format!("{}{}", drive.to_ascii_uppercase(), &path[1..]),
        _ => path.to_owned(),
    }
}

/// The `file:` URI of `path`, an absolute path as `style` writes it.
fn uri_text_of(path: &str, style: PathStyle) -> String {
    let (host, spelled) = match style {
        PathStyle::Unix => (String::new(), path.to_owned()),
        PathStyle::Windows => {
            let path = without_verbatim_prefix(path);
            match path.strip_prefix(r"\\") {
                Some(share) => {
                    let (server, rest) = share.split_once('\\').unwrap_or((share, ""));
                    (server.to_owned(), format!("/{}", rest.replace('\\', "/")))
                }
                None => (
                    String::new(),
                    format!("/{}", with_upper_case_drive(&path).replace('\\', "/")),
                ),
            }
        }
    };
    // `:` stays as it is, so a drive reads `C:` — as most clients write it.
    let keeps = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte);
    let drive_colon = style == PathStyle::Windows;
    let mut encoded = format!("file://{host}");
    for byte in spelled.bytes() {
        if keeps(byte) || (drive_colon && byte == b':') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escape = bytes[index] == b'%' && index + 2 < bytes.len();
        if escape {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(value) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                decoded.push(value);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub fn offset(text: &str, position: Position, unit: ColumnUnit) -> usize {
    LineIndex::with_unit(text, unit).offset(
        text,
        LineColumn {
            line: position.line,
            column: position.character,
        },
    )
}

/// `text` after `changes`, in order: each replaces its range (positions in
/// the text as the changes before it left it), or the whole text when it
/// has none.
pub fn apply_changes(
    text: &str,
    changes: Vec<lsp_types::TextDocumentContentChangeEvent>,
    unit: ColumnUnit,
) -> String {
    let mut text = text.to_owned();
    for change in changes {
        match change.range {
            Some(range) => {
                let index = LineIndex::with_unit(&text, unit);
                let start = index.offset(&text, line_column(range.start));
                let end = index.offset(&text, line_column(range.end)).max(start);
                text.replace_range(start..end, &change.text);
            }
            None => text = change.text,
        }
    }
    text
}

fn line_column(position: Position) -> LineColumn {
    LineColumn {
        line: position.line,
        column: position.character,
    }
}

pub fn position(index: &LineIndex, text: &str, offset: usize) -> Position {
    let line_column = index.line_column(text, offset);
    Position::new(line_column.line, line_column.column)
}

pub fn range(index: &LineIndex, text: &str, range: TextRange) -> Range {
    Range::new(
        position(index, text, range.start as usize),
        position(index, text, range.end as usize),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(
        start: (u32, u32),
        end: (u32, u32),
        text: &str,
    ) -> lsp_types::TextDocumentContentChangeEvent {
        lsp_types::TextDocumentContentChangeEvent {
            range: Some(Range::new(
                Position::new(start.0, start.1),
                Position::new(end.0, end.1),
            )),
            range_length: None,
            text: text.to_owned(),
        }
    }

    #[test]
    fn changes_apply_in_order_counting_columns_in_utf16() {
        let text = "val a = 1\nval 😀b = \"x\"\n";
        let changed = apply_changes(
            text,
            vec![
                // After the emoji (two UTF-16 units): `b` → `bee`.
                change((1, 6), (1, 7), "bee"),
                // On the text as the first change left it.
                change((1, 13), (1, 14), "yy"),
                change((0, 4), (0, 5), "alpha"),
                // Across lines: the line break and `val`.
                change((0, 13), (1, 3), ";"),
            ],
            ColumnUnit::Utf16,
        );
        assert_eq!(changed, "val alpha = 1; 😀bee = \"yy\"\n");
    }

    #[test]
    fn a_change_without_a_range_replaces_the_text() {
        let whole = lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "class B".to_owned(),
        };
        assert_eq!(
            apply_changes("class A", vec![whole], ColumnUnit::Utf16),
            "class B"
        );
    }

    #[test]
    fn windows_paths_and_uris_round_trip_with_drives_and_shares() {
        let windows = PathStyle::Windows;
        let path = r"C:\Users\me\Мои проекты\A B.kt";
        let uri = uri_text_of(path, windows);
        assert_eq!(
            uri,
            "file:///C:/Users/me/%D0%9C%D0%BE%D0%B8%20%D0%BF%D1%80%D0%BE%D0%B5%D0%BA%D1%82%D1%8B/A%20B.kt"
        );
        assert_eq!(path_text_of(&uri, windows).as_deref(), Some(path));
        // VS Code's spelling: a lower-case drive, its colon encoded.
        assert_eq!(
            path_text_of("file:///c%3A/Users/me/A.kt", windows).as_deref(),
            Some(r"C:\Users\me\A.kt")
        );
        // A share: the URI's host is its server.
        let share = r"\\build\sources\A.kt";
        assert_eq!(uri_text_of(share, windows), "file://build/sources/A.kt");
        assert_eq!(
            path_text_of("file://build/sources/A.kt", windows).as_deref(),
            Some(share)
        );
        // What `canonicalize` gives: the same file.
        assert_eq!(
            uri_text_of(r"\\?\c:\Users\me\A.kt", windows),
            "file:///C:/Users/me/A.kt"
        );
        assert_eq!(
            without_verbatim_prefix(r"\\?\UNC\build\sources"),
            r"\\build\sources"
        );
    }

    #[test]
    fn a_unix_uri_names_a_local_file_only() {
        let unix = PathStyle::Unix;
        assert_eq!(
            path_text_of("file:///home/me/A.kt", unix).as_deref(),
            Some("/home/me/A.kt")
        );
        assert_eq!(
            path_text_of("file://localhost/home/me/A.kt", unix).as_deref(),
            Some("/home/me/A.kt")
        );
        assert_eq!(path_text_of("file://elsewhere/home/me/A.kt", unix), None);
        assert_eq!(path_text_of("https://example.com/A.kt", unix), None);
    }

    // A Unix path; Windows' have their own test above.
    #[cfg(unix)]
    #[test]
    fn paths_and_uris_round_trip_with_spaces_and_cyrillic() {
        let path = Path::new("/Users/me/Мои проекты/A B.kt");
        let uri = uri_of(path).unwrap();
        assert!(uri.as_str().starts_with("file:///Users/me/"));
        assert_eq!(path_of(&uri).unwrap(), path);
    }

    #[cfg(unix)]
    #[test]
    fn a_library_document_names_the_path_its_file_uri_does() {
        let path = Path::new("/Users/me/.cache/kotlin-analyzer/library-sources/Мой jar/A.kt");
        let uri = library_uri_of(path).unwrap();
        let file_uri = uri_of(path).unwrap();
        assert_eq!(
            uri.as_str(),
            file_uri
                .as_str()
                .replacen("file:", "kotlin-analyzer-library:", 1)
        );
        assert_eq!(path_of(&uri).unwrap(), path);
        assert_eq!(
            path_text_of("kotlin-analyzer-libraryx:///A.kt", PathStyle::Unix),
            None
        );
    }
}
