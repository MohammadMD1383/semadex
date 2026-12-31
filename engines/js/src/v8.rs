//! What Node writes about a run: how often code ran, and the source maps of what it loaded.

use crate::debug::source_map::percent;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

/// The file of a `file://` address, without what a loader put behind it.
pub fn file(url: &str) -> Option<PathBuf> {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    if base.starts_with("file://") {
        return crate::text::path_of(base);
    }
    if base.starts_with('/') || crate::platform::has_drive_prefix(base) {
        let raw = percent(base);
        let p = if cfg!(windows) && crate::platform::has_drive_prefix(&raw) { PathBuf::from(raw.replace('/', "\\")) } else { PathBuf::from(raw) };
        return Some(crate::platform::normalize_path(p));
    }
    None
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Range {
    pub start_offset: usize,
    pub end_offset: usize,
    pub count: u64,
}

#[derive(Deserialize)]
pub struct Function {
    pub ranges: Vec<Range>,
}

#[derive(Deserialize)]
pub struct Script {
    pub url: String,
    pub functions: Vec<Function>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cached {
    #[serde(default)]
    pub line_lengths: Vec<usize>,
    #[serde(default)]
    pub data: Value,
}

/// One file that a process writes to the folder in `NODE_V8_COVERAGE`.
#[derive(Deserialize)]
pub struct Counts {
    pub result: Vec<Script>,
    #[serde(rename = "source-map-cache", default)]
    pub maps: HashMap<String, Cached>,
}

impl Script {
    /// How often each unit of the text ran. Inner ranges say it better than those around them.
    pub fn times(&self) -> Vec<u64> {
        let mut all: Vec<&Range> = self.functions.iter().flat_map(|f| &f.ranges).collect();
        all.sort_by_key(|r| std::cmp::Reverse(r.end_offset.saturating_sub(r.start_offset)));
        let mut out = vec![0; all.first().map_or(0, |r| r.end_offset)];
        for r in all {
            let end = r.end_offset.min(out.len());
            if let Some(part) = out.get_mut(r.start_offset..end) {
                part.fill(r.count);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_files() {
        assert_eq!(file("file:///a%20b/c.ts?tsx=1"), Some("/a b/c.ts".into()));
        assert_eq!(file("node:fs"), None);
    }

    #[test]
    fn the_innermost_count_is_right() {
        let r = |start_offset, end_offset, count| Range { start_offset, end_offset, count };
        let s = Script { url: String::new(), functions: vec![Function { ranges: vec![r(0, 6, 1)] }, Function { ranges: vec![r(1, 5, 3), r(2, 3, 0)] }] };
        assert_eq!(s.times(), [1, 3, 0, 3, 3, 1]);
    }
}
