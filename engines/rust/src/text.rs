//! Positions, URIs and names.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Byte offset of an LSP position, clamped to the text.
pub fn offset(text: &str, pos: &Value) -> usize {
    let (line, col) = (pos["line"].as_u64().unwrap_or(0) as usize, pos["character"].as_u64().unwrap_or(0) as usize);
    let start = match line {
        0 => 0,
        n => text.match_indices('\n').nth(n - 1).map_or(text.len(), |(i, _)| i + 1),
    };
    let mut units = 0;
    for (i, c) in text[start..].char_indices() {
        if units >= col || c == '\n' {
            return start + i;
        }
        units += c.len_utf16();
    }
    text.len()
}

pub fn position(text: &str, offset: usize) -> Value {
    let before = &text[..offset];
    let line = before.matches('\n').count();
    let col = before[before.rfind('\n').map_or(0, |i| i + 1)..].encode_utf16().count();
    json!({"line": line, "character": col})
}

pub fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The identifier that contains or ends at an offset.
pub fn word_at(text: &str, at: usize) -> &str {
    let start = text[..at].rfind(|c| !is_name_char(c)).map_or(0, |i| i + text[i..].chars().next().map_or(1, char::len_utf8));
    let end = text[at..].find(|c| !is_name_char(c)).map_or(text.len(), |i| at + i);
    &text[start..end]
}

/// End of the name that an offset is in.
pub fn name_end(text: &str, at: usize) -> usize {
    text[at..].find(|c: char| !is_name_char(c)).map_or(text.len(), |i| at + i)
}

fn has_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn encode_uri_segment(s: &str, out: &mut String, keep_colon: bool) {
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b':' if keep_colon && i == 1 => out.push(':'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
}

pub fn uri(p: &Path) -> String {
    let raw = p.to_string_lossy();
    let mut s = String::from("file://");
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\").or_else(|| raw.strip_prefix(r"\\?\unc\")) {
        let slash = unc.replace('\\', "/");
        encode_uri_segment(&slash, &mut s, false);
        return s;
    }
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    if let Some(unc) = clean.strip_prefix(r"\\") {
        let slash = unc.replace('\\', "/");
        encode_uri_segment(&slash, &mut s, false);
        return s;
    }
    if has_drive(clean) {
        s.push('/');
        let slash = clean.replace('\\', "/");
        encode_uri_segment(&slash, &mut s, true);
        return s;
    }
    encode_uri_segment(clean, &mut s, false);
    s
}

/// `None` for what is no file on disk.
pub fn path_of(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").filter(|r| r.starts_with('/')).unwrap_or(rest);
    let raw = rest.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = (raw[i] == b'%').then(|| raw.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(raw[i]);
                i += 1;
            }
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if !decoded.starts_with('/') {
        // UNC file URI: file://server/share/path
        let unc = format!(r"\\{}", decoded.replace('/', r"\"));
        return Some(PathBuf::from(unc));
    }
    let stripped = decoded.strip_prefix('/').filter(|r| has_drive(r));
    if let Some(drive) = stripped {
        #[cfg(windows)]
        return Some(PathBuf::from(drive.replace('/', r"\")));
        #[cfg(not(windows))]
        return Some(PathBuf::from(drive));
    }
    Some(PathBuf::from(decoded))
}

/// Strips Windows extended-length (`\\?\`, `\\?\UNC\`) prefixes so paths compare equal with LSP URIs.
pub fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\").or_else(|| s.strip_prefix(r"\\?\unc\")) {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p
}

/// Canonicalizes a path without the Windows `\\?\` verbatim prefix.
pub fn canonical(p: &Path) -> std::io::Result<PathBuf> {
    p.canonicalize().map(strip_verbatim)
}

/// Whether two paths name the same location across verbatim prefixes, separators, and Windows case.
pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let p = canonical(p).unwrap_or_else(|_| strip_verbatim(p.to_path_buf()));
        let s = p.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_owned();
        if cfg!(windows) { s.to_ascii_lowercase() } else { s }
    };
    norm(a) == norm(b)
}

/// The files of a project, without those that git leaves out and those that Cargo made.
pub fn files_below(root: &Path) -> impl Iterator<Item = PathBuf> {
    let all = ignore::WalkBuilder::new(root)
        .require_git(false)
        .filter_entry(|d| {
            let p = d.path();
            !(p.join("CACHEDIR.TAG").is_file() || d.file_name() == "target" && p.with_file_name("Cargo.toml").is_file() && d.depth() > 0)
        })
        .build();
    all.flatten().map(ignore::DirEntry::into_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_count_utf16_units() {
        let t = "a\n𝒳é = x\n";
        let p = json!({"line": 1, "character": 3});
        assert_eq!(&t[offset(t, &p)..], " = x\n");
        assert_eq!(position(t, offset(t, &p)), p);
        assert_eq!(offset(t, &json!({"line": 9, "character": 0})), t.len());
    }

    #[test]
    fn a_name_is_found_from_its_start_middle_and_end() {
        let t = "é.xfoo_1(b)";
        for at in [3, 5, 9] {
            assert_eq!(word_at(t, at), "xfoo_1");
        }
        assert_eq!(word_at("()", 1), "");
    }

    #[test]
    fn uris_keep_odd_paths() {
        let p = Path::new("/a b/[id]/é%.rs");
        assert_eq!(path_of(&uri(p)).unwrap(), p);
        assert_eq!(path_of("untitled:x.rs"), None);
        assert_eq!(uri(Path::new(r"C:\my app\a.rs")), "file:///C:/my%20app/a.rs");
        assert_eq!(uri(Path::new(r"\\?\C:\my app\a.rs")), "file:///C:/my%20app/a.rs");
        assert_eq!(uri(Path::new(r"\\server\share\a b.rs")), "file://server/share/a%20b.rs");
        let drive = path_of("file:///C%3A/my%20app/a.rs").unwrap();
        assert_eq!(drive.to_string_lossy().replace('\\', "/"), "C:/my app/a.rs");
        let unc = path_of("file://server/share/a%20b.rs").unwrap();
        assert_eq!(unc, PathBuf::from(r"\\server\share\a b.rs"));
        assert!(same_path(Path::new(r"\\?\C:\work\proj"), Path::new("C:/work/proj/")));
        assert_eq!(strip_verbatim(PathBuf::from(r"\\?\UNC\server\share\x")), PathBuf::from(r"\\server\share\x"));
    }
}
