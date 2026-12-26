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

pub fn range(text: &str, start: usize, end: usize) -> Value {
    json!({"start": position(text, start), "end": position(text, end)})
}

/// Where each line begins, for many questions about one large text.
pub struct Index<'a> {
    text: &'a str,
    lines: Vec<usize>,
}

impl<'a> Index<'a> {
    pub fn new(text: &'a str) -> Self {
        Index { text, lines: std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect() }
    }

    pub fn offset(&self, pos: &Value) -> usize {
        let line = pos["line"].as_u64().unwrap_or(0) as usize;
        let Some(&start) = self.lines.get(line) else { return self.text.len() };
        start + offset(&self.text[start..], &json!({"character": pos["character"]}))
    }

    pub fn position(&self, offset: usize) -> Value {
        let line = self.lines.partition_point(|l| *l <= offset) - 1;
        json!({"line": line, "character": self.text[self.lines[line]..offset].encode_utf16().count()})
    }

    pub fn range(&self, start: usize, end: usize) -> Value {
        json!({"start": self.position(start), "end": self.position(end)})
    }
}

pub fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The identifier that contains or ends at an offset.
pub fn word_at(text: &str, at: usize) -> &str {
    let start = text[..at].rfind(|c| !is_name_char(c)).map_or(0, |i| i + text[i..].chars().next().map_or(1, char::len_utf8));
    let end = text[at..].find(|c| !is_name_char(c)).map_or(text.len(), |i| at + i);
    &text[start..end]
}

/// Where `word` stands on its own and not inside a longer name.
pub fn mentions<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(word).map(|(i, _)| i).filter(move |&i| {
        !text[..i].ends_with(is_name_char) && !text[i + word.len()..].starts_with(is_name_char)
    })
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

/// `None` for what is no file on disk, such as the libraries inside tsrs.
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
        let t = "é.$foo_1(b)";
        for at in [3, 5, 9] {
            assert_eq!(word_at(t, at), "$foo_1");
        }
        assert_eq!(word_at("()", 1), "");
    }

    #[test]
    fn uris_keep_odd_paths() {
        let p = Path::new("/a b/[id]/é%.ts");
        assert_eq!(path_of(&uri(p)).unwrap(), p);
        assert_eq!(path_of("bundled:///libs/lib.d.ts"), None);
    }
}
