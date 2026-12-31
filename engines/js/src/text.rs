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

fn encode_uri_segment(out: &mut String, s: &str, keep_colon: bool) {
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b':' if keep_colon => out.push(':'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
}

pub fn uri(p: &Path) -> String {
    let clean = crate::platform::normalize_path(p.to_path_buf());
    let raw = clean.to_string_lossy();
    let mut s = String::from("file://");
    if let Some(unc) = raw.strip_prefix(r"\\") {
        let converted = unc.replace('\\', "/");
        if let Some((host, rest)) = converted.split_once('/') {
            s.push_str(host);
            s.push('/');
            encode_uri_segment(&mut s, rest, false);
        } else {
            s.push_str(&converted);
        }
        return s;
    }
    let converted = if cfg!(windows) || crate::platform::has_drive_prefix(&raw) {
        raw.replace('\\', "/")
    } else {
        raw.into_owned()
    };
    if crate::platform::has_drive_prefix(&converted) {
        s.push('/');
        s.push(converted.as_bytes()[0].to_ascii_uppercase() as char);
        s.push(':');
        encode_uri_segment(&mut s, &converted[2..], false);
    } else {
        encode_uri_segment(&mut s, &converted, false);
    }
    s
}

/// `None` for what is no file on disk, such as the libraries inside tsrs.
pub fn path_of(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let (authority, path_part) = if let Some(rest) = raw.strip_prefix("localhost/") {
        ("", format!("/{rest}"))
    } else if raw.starts_with('/') {
        ("", raw.to_owned())
    } else if let Some((host, rest)) = raw.split_once('/') {
        (host, format!("/{rest}"))
    } else {
        return None;
    };
    let bytes = path_part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| bytes.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        let unc = format!("//{authority}{decoded}");
        return Some(if cfg!(windows) { PathBuf::from(unc.replace('/', "\\")) } else { PathBuf::from(unc) });
    }
    if let Some(rest) = decoded.strip_prefix('/')
        && crate::platform::has_drive_prefix(rest)
    {
        let mut p = String::with_capacity(rest.len());
        p.push(rest.as_bytes()[0].to_ascii_uppercase() as char);
        p.push_str(&rest[1..]);
        return Some(if cfg!(windows) { PathBuf::from(p.replace('/', "\\")) } else { PathBuf::from(p) });
    }
    Some(PathBuf::from(decoded))
}

/// Canonicalizes `file://` URIs (e.g. `file:///c%3A/...` from tsrs) in both string values and object keys.
pub fn normalize_uris(v: &mut Value) {
    match v {
        Value::String(s) => {
            if s.starts_with("file://")
                && !s.contains(char::is_whitespace)
                && let Some(p) = path_of(s)
            {
                *s = uri(&p);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(normalize_uris),
        Value::Object(o) => {
            if o.keys().any(|k| k.starts_with("file://") && !k.contains(char::is_whitespace)) {
                let entries: Vec<(String, Value)> = std::mem::take(o)
                    .into_iter()
                    .map(|(k, mut val)| {
                        normalize_uris(&mut val);
                        let nk = if k.starts_with("file://") && !k.contains(char::is_whitespace) {
                            path_of(&k).map(|p| uri(&p)).unwrap_or(k)
                        } else {
                            k
                        };
                        (nk, val)
                    })
                    .collect();
                for (k, val) in entries {
                    o.insert(k, val);
                }
            } else {
                o.values_mut().for_each(normalize_uris);
            }
        }
        _ => {}
    }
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
        assert_eq!(uri(Path::new(r"C:\my proj\a.ts")), "file:///C:/my%20proj/a.ts");
        assert_eq!(path_of("file:///c%3A/my%20proj/a.ts").unwrap().to_string_lossy().replace('\\', "/"), "C:/my proj/a.ts");
        assert_eq!(uri(Path::new(r"\\server\share\a b.ts")), "file://server/share/a%20b.ts");
        assert_eq!(path_of("file://server/share/a%20b.ts").unwrap().to_string_lossy().replace('\\', "/"), "//server/share/a b.ts");
        let mut v = json!({"uri": "file:///c%3A/my%20proj/a.ts", "changes": {"file:///c%3A/b.ts": [{"newText": "x"}]}});
        normalize_uris(&mut v);
        assert_eq!(v["uri"], "file:///C:/my%20proj/a.ts");
        assert!(v["changes"].get("file:///C:/b.ts").is_some());
    }
}
