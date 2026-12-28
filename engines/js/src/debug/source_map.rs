//! Source maps: from the code that runs to the code that was written, and back.

use serde_json::Value;
use std::path::{Component, Path, PathBuf};

/// A position in the generated code, and what it was made from. All count from 0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    pub line: u32,
    pub column: u32,
    pub source: u32,
    pub source_line: u32,
    pub source_column: u32,
}

pub struct SourceMap {
    pub sources: Vec<PathBuf>,
    /// In the order of the generated code.
    pub mappings: Vec<Mapping>,
}

impl SourceMap {
    /// Reads what a script says about its map: a `data:` URL, or a file next to it.
    pub fn load(script: &Path, url: &str) -> Option<SourceMap> {
        let folder = script.parent()?;
        if let Some(data) = url.strip_prefix("data:") {
            let (kind, data) = data.split_once(',')?;
            let text = inline(kind, data)?;
            return SourceMap::in_folder(&text, folder);
        }
        let target = if url.starts_with("file://") {
            crate::text::path_of(url)?
        } else {
            folder.join(percent(url))
        };
        let file = normal(&target);
        SourceMap::in_folder(&std::fs::read_to_string(&file).ok()?, file.parent()?)
    }

    /// Reads a map that belongs to a file in this folder.
    pub fn in_folder(text: &str, folder: &Path) -> Option<SourceMap> {
        SourceMap::parse(text, |root, s, _| {
            if let Some(p) = s.starts_with("file://").then(|| crate::text::path_of(s)).flatten() {
                normal(&p)
            } else {
                normal(&folder.join(root).join(percent(s)))
            }
        })
    }

    /// `file` finds a source by the map's `sourceRoot`, the name the map gives it, and its text.
    pub fn parse(text: &str, file: impl Fn(&str, &str, Option<&str>) -> PathBuf) -> Option<SourceMap> {
        // Some servers begin it with `)]}'`, so that it can't be loaded as a script.
        let map: Value = serde_json::from_str(text.strip_prefix(")]}'").unwrap_or(text)).ok()?;
        let mut all = SourceMap { sources: Vec::new(), mappings: Vec::new() };
        match map["sections"].as_array() {
            // One map for each part of a bundle.
            Some(parts) => {
                for p in parts {
                    let at = |k: &str| p["offset"][k].as_u64().and_then(|n| u32::try_from(n).ok());
                    all.add(&p["map"], at("line")?, at("column")?, &file)?;
                }
            }
            None => all.add(&map, 0, 0, &file)?,
        }
        all.mappings.sort_by_key(|m| (m.line, m.column));
        Some(all)
    }

    fn add(&mut self, map: &Value, first_line: u32, first_column: u32, file: &impl Fn(&str, &str, Option<&str>) -> PathBuf) -> Option<()> {
        let before = self.sources.len() as i64;
        let root = map["sourceRoot"].as_str().unwrap_or("");
        let source = |(i, s): (usize, &Value)| file(root, s.as_str().unwrap_or(""), map["sourcesContent"][i].as_str());
        self.sources.extend(map["sources"].as_array()?.iter().enumerate().map(source));
        let (mut source, mut source_line, mut source_column) = (before, 0i64, 0i64);
        for (line, l) in map["mappings"].as_str()?.split(';').enumerate() {
            let mut column = if line == 0 { i64::from(first_column) } else { 0 };
            for segment in l.split(',').filter(|s| !s.is_empty()) {
                let n = numbers(segment)?;
                column += n.first()?;
                if let [_, a, b, c, ..] = n[..] {
                    source += a;
                    source_line += b;
                    source_column += c;
                    let at = |n: i64| u32::try_from(n).ok();
                    self.mappings.push(Mapping { line: first_line + line as u32, column: at(column)?, source: at(source)?, source_line: at(source_line)?, source_column: at(source_column)? });
                }
            }
        }
        Some(())
    }

    /// Where code comes from: the file and the line and column in it.
    pub fn original(&self, line: u32, column: u32) -> Option<(&Path, u32, u32)> {
        let i = self.mappings.partition_point(|m| (m.line, m.column) <= (line, column));
        let before = i.checked_sub(1).map(|i| self.mappings[i]).filter(|m| m.line == line);
        let m = before.or_else(|| self.mappings.get(i).copied().filter(|m| m.line == line))?;
        Some((self.sources.get(m.source as usize)?, m.source_line, m.source_column))
    }

    /// Where a whole line comes from, unless many were packed into it.
    pub fn line(&self, line: u32) -> Option<(&Path, u32)> {
        let from = self.mappings.partition_point(|m| m.line < line);
        let here = || self.mappings[from..].iter().take_while(|m| m.line == line);
        let (first, last) = (here().map(|m| m.source_line).min()?, here().map(|m| m.source_line).max()?);
        (last - first <= 5).then_some((self.sources.get(here().next()?.source as usize)?, first))
    }

    /// Where the code of a line, or of the next line that has any, went.
    pub fn generated(&self, file: &Path, line: u32) -> Option<(u32, u32)> {
        let source = self.sources.iter().position(|s| s == file)? as u32;
        let of = |m: &&Mapping| m.source == source && m.source_line >= line;
        self.mappings.iter().filter(of).min_by_key(|m| (m.source_line, m.line, m.column)).map(|m| (m.line, m.column))
    }
}

/// The text of a `data:` URL.
pub fn inline(kind: &str, data: &str) -> Option<String> {
    if kind.ends_with(";base64") { String::from_utf8(base64(data)?).ok() } else { Some(percent(data)) }
}

/// The numbers of one segment, in base 64 with the sign in the last bit.
fn numbers(segment: &str) -> Option<Vec<i64>> {
    let mut out = Vec::new();
    let (mut n, mut shift) = (0i64, 0);
    for c in segment.bytes() {
        let d = digit(c)? as i64;
        n |= (d & 31).checked_shl(shift)?;
        shift += 5;
        if d & 32 == 0 {
            out.push(if n & 1 == 1 { -(n >> 1) } else { n >> 1 });
            (n, shift) = (0, 0);
        }
    }
    Some(out)
}

fn digit(c: u8) -> Option<u8> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    })
}

pub fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut n) = (0u32, 0);
    for c in text.bytes().filter(|c| *c != b'=' && !c.is_ascii_whitespace()) {
        bits = bits << 6 | u32::from(digit(c)?);
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
    }
    Some(out)
}

pub fn percent(text: &str) -> String {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let code = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten().and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn normal(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_go_both_ways() {
        // `const a = 1;` on line 0, and `f(a);` on line 2 of the source, moved to line 1.
        let text = r#"{"version":3,"sources":["../src/a.ts"],"mappings":"AAAA,MAAM;AAEN,EAAE"}"#;
        let m = SourceMap::in_folder(text, Path::new("/p/dist")).unwrap();
        let a = Path::new("/p/src/a.ts");
        assert_eq!(m.original(1, 0).map(|o| (o.0, o.1)), Some((a, 2)));
        assert_eq!(m.original(0, 7).map(|o| (o.1, o.2)), Some((0, 6)));
        assert_eq!(m.generated(a, 1), Some((1, 0)));
        assert_eq!(m.generated(a, 3), None);
    }

    #[test]
    fn a_bundle_has_a_map_for_each_part() {
        let part = |s: &str| format!(r#"{{"version":3,"sources":["{s}"],"mappings":"AAAA;AACA"}}"#);
        let text = format!(r#"{{"version":3,"sections":[{{"offset":{{"line":0,"column":0}},"map":{}}},{{"offset":{{"line":5,"column":4}},"map":{}}}]}}"#, part("a.ts"), part("b.ts"));
        let m = SourceMap::in_folder(&text, Path::new("/p")).unwrap();
        assert_eq!(m.original(1, 0), Some((Path::new("/p/a.ts"), 1, 0)));
        assert_eq!(m.original(5, 9), Some((Path::new("/p/b.ts"), 0, 0)));
        assert_eq!(m.generated(Path::new("/p/b.ts"), 1), Some((6, 0)));
    }

    #[test]
    fn data_urls_are_read() {
        assert_eq!(base64("aGk=").unwrap(), b"hi");
        assert_eq!(percent("a%20b%"), "a b%");
        assert_eq!(numbers("2HwcqxB"), Some(vec![123, 456, 789]));
    }
}
