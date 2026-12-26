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

pub fn uri(p: &Path) -> String {
    let mut s = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => s.push(b as char),
            _ => s.push_str(&format!("%{b:02X}")),
        }
    }
    s
}

/// `None` for what is no file on disk.
pub fn path_of(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?.as_bytes();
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
    String::from_utf8(out).ok().map(PathBuf::from)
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
    }
}
