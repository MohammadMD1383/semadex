//! `.flowconfig` parsing: `[ignore]`, `[untyped]`, `[libs]`, `[options]` (`all`,
//! `module.name_mapper`, `module.system.node.resolve_dirname`, `suppress_comment`).

use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

/// Parsed `.flowconfig` for one project root.
#[derive(Debug, Default, Clone)]
pub struct FlowConfig {
    pub dir: PathBuf,
    /// `all=true` in `[options]`: every JS file under `dir` is Flow unless `@noflow` or ignored.
    pub all: bool,
    /// `[ignore]` patterns (with `<PROJECT_ROOT>` expanded to `dir`).
    pub ignores: Vec<String>,
    /// `[untyped]` patterns (with `<PROJECT_ROOT>` expanded to `dir`).
    pub untyped: Vec<String>,
    /// `[libs]` files and directories.
    pub libs: Vec<PathBuf>,
    /// `module.name_mapper` entries as `(pattern, replacement)`.
    pub mappers: Vec<(String, String)>,
    /// `module.system.node.resolve_dirname` entries.
    pub resolve_dirnames: Vec<String>,
    /// Custom `suppress_comment` patterns from `[options]`.
    pub suppress_comments: Vec<String>,
}

static CACHE: LazyLock<RwLock<HashMap<PathBuf, Option<Arc<FlowConfig>>>>> = LazyLock::new(RwLock::default);

pub fn clear_cache() {
    if let Ok(mut c) = CACHE.write() {
        c.clear();
    }
}

/// The nearest `.flowconfig` above `path` (or inside `path` if `path` is a directory), bounded by `root`.
pub fn for_path(path: &Path, root: &Path) -> Option<Arc<FlowConfig>> {
    let start = if path.is_dir() { path } else { path.parent()? };
    for dir in start.ancestors() {
        if let Some(cfg) = at_dir(dir) {
            return Some(cfg);
        }
        if dir == root {
            break;
        }
    }
    None
}

/// The parsed `.flowconfig` directly inside `dir`, cached.
pub fn at_dir(dir: &Path) -> Option<Arc<FlowConfig>> {
    if let Ok(c) = CACHE.read()
        && let Some(hit) = c.get(dir)
    {
        return hit.clone();
    }
    let file = dir.join(".flowconfig");
    let parsed = std::fs::read_to_string(&file).ok().map(|t| Arc::new(parse(dir, &t)));
    if let Ok(mut c) = CACHE.write() {
        c.insert(dir.to_owned(), parsed.clone());
    }
    parsed
}

/// Parses the contents of a `.flowconfig` located in `dir`.
pub fn parse(dir: &Path, text: &str) -> FlowConfig {
    let mut cfg = FlowConfig { dir: dir.to_owned(), ..FlowConfig::default() };
    let root_str = crate::platform::slash(dir);
    let expand = |s: &str| s.replace("<PROJECT_ROOT>", &root_str);
    let mut section = "";
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = &line[1..line.len() - 1];
            continue;
        }
        match section {
            "ignore" => {
                // `!pattern` negates a previous ignore; keep plain ignore patterns.
                if !line.starts_with('!') {
                    cfg.ignores.push(expand(line));
                }
            }
            "untyped" => {
                cfg.untyped.push(expand(line));
            }
            "libs" => {
                let p = PathBuf::from(expand(line));
                cfg.libs.push(if p.is_absolute() { p } else { dir.join(p) });
            }
            "options" => {
                let Some((k, v)) = line.split_once('=') else { continue };
                let (k, v) = (k.trim(), v.trim());
                match k {
                    "all" => cfg.all = v == "true",
                    "module.name_mapper" => {
                        if let Some((pat, rep)) = parse_mapper(v) {
                            cfg.mappers.push((pat, expand(&rep)));
                        }
                    }
                    "module.system.node.resolve_dirname" => {
                        cfg.resolve_dirnames.push(v.trim_matches(['\'', '"']).to_owned());
                    }
                    "suppress_comment" => {
                        let raw = v.trim_matches(['\'', '"']).replace("\\\\", "\\");
                        cfg.suppress_comments.push(raw);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    cfg
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    s.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')).or_else(|| s.strip_prefix('"').and_then(|s| s.strip_suffix('"'))).unwrap_or(s)
}

fn parse_mapper(v: &str) -> Option<(String, String)> {
    let (lhs, rhs) = v.split_once("->")?;
    Some((unquote(lhs).to_owned(), unquote(rhs).to_owned()))
}

impl FlowConfig {
    /// Whether `file` is matched by `[ignore]`.
    pub fn is_ignored(&self, file: &Path) -> bool {
        let s = crate::platform::slash(file);
        self.ignores.iter().any(|p| matches_flow_regex(p, &s))
    }

    /// Whether `file` is matched by `[untyped]`.
    pub fn is_untyped(&self, file: &Path) -> bool {
        let s = crate::platform::slash(file);
        self.untyped.iter().any(|p| matches_flow_regex(p, &s))
    }

    /// Every `.js` / `.flow` libdef file declared under `[libs]`.
    pub fn lib_files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in &self.libs {
            if entry.is_file() {
                out.push(entry.clone());
            } else if entry.is_dir() {
                collect_libs(entry, &mut out);
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Translates `module.name_mapper` and `resolve_dirname` into tsconfig `paths` entries.
    pub fn ts_paths(&self) -> Map<String, Value> {
        let mut paths = Map::new();
        let dir_prefix = format!("{}/", crate::platform::slash(&self.dir).trim_end_matches('/'));
        let relativize = |t: String| -> String {
            if let Some(rel) = t.strip_prefix(&dir_prefix) {
                format!("./{rel}")
            } else {
                t
            }
        };
        for (pat, rep) in &self.mappers {
            if let Some((key, target)) = mapper_to_ts_path(pat, rep) {
                let target = relativize(target);
                let entry = paths.entry(key).or_insert_with(|| json!([]));
                if let Some(arr) = entry.as_array_mut()
                    && !arr.iter().any(|v| v.as_str() == Some(target.as_str()))
                {
                    arr.push(json!(target));
                }
            }
        }
        for dir in &self.resolve_dirnames {
            if dir == "node_modules" || dir.is_empty() {
                continue;
            }
            let target = relativize(crate::platform::slash(&self.dir.join(dir).join("*")));
            let entry = paths.entry("*".to_owned()).or_insert_with(|| json!([]));
            if let Some(arr) = entry.as_array_mut()
                && !arr.iter().any(|v| v.as_str() == Some(target.as_str()))
            {
                arr.push(json!(target));
            }
        }
        paths
    }

    /// Whether a comment line matches one of the configured `suppress_comment` patterns.
    pub fn is_custom_suppression(&self, comment: &str) -> bool {
        self.suppress_comments.iter().any(|p| matches_flow_regex(p, comment))
    }
}

fn collect_libs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_libs(&p, out);
        } else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "js" | "flow")) {
            out.push(p);
        }
    }
}

/// Converts simple Flow `module.name_mapper` regexes like `^@/(.*)$` or `^@/\(.*\)$` -> `/proj/src/\1`
/// or `^components/(.*)$` -> `/proj/src/components/\1` or `^foo$` -> `/proj/src/foo.js`
/// into tsconfig `paths` entries `("@/*", "./src/*")`.
fn mapper_to_ts_path(pat: &str, rep: &str) -> Option<(String, String)> {
    let p = pat.strip_prefix('^').unwrap_or(pat);
    let p = p.strip_suffix('$').unwrap_or(p);
    // Exact alias (no capture group): `^foo$` -> `/path/to/foo.js`
    if !p.contains('(') && !p.contains('*') && !p.contains('[') && !p.contains('?') && !p.contains('|') && !rep.contains("\\1") {
        let key = p.replace("\\/", "/").replace("\\.", ".");
        return (!key.is_empty()).then(|| (key, rep.to_owned()));
    }
    // Single prefix wildcard: OCaml Str `\(.*\)`/`\(.+\)` or PCRE `(.*)`/`(.+)` -> `target/\1`
    for cap in ["\\(.*\\)", "\\(.+\\)", "(.*)", "(.+)"] {
        if let Some((prefix, suffix)) = p.split_once(cap)
            && !prefix.contains(['(', '[', '|', '*'])
            && !suffix.contains(['(', '[', '|', '*'])
            && rep.contains("\\1")
        {
            let prefix = prefix.replace("\\/", "/").replace("\\.", ".");
            let suffix = suffix.replace("\\/", "/").replace("\\.", ".");
            let key = format!("{prefix}*{suffix}");
            let target = rep.replace("\\1", "*");
            return Some((key, target));
        }
    }
    None
}

/// Lightweight matcher for OCaml/Str-style regexes used in `.flowconfig` `[ignore]`, `[untyped]`,
/// and `suppress_comment`. Avoids adding a regex crate dependency while handling `.*`, `.+`, `^`,
/// `$`, `\.`, `\/`, `(a|b)`, and literal substrings accurately.
pub fn matches_flow_regex(pattern: &str, text: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let anchored_start = pattern.starts_with('^');
    let anchored_end = pattern.ends_with('$') && !pattern.ends_with("\\$");
    let inner = pattern.strip_prefix('^').unwrap_or(pattern);
    let inner = if anchored_end { &inner[..inner.len() - 1] } else { inner };
    let tokens = compile_simple_regex(inner);
    let bytes = text.as_bytes();
    if anchored_start {
        match_here(&tokens, bytes, 0, anchored_end)
    } else {
        (0..=bytes.len()).any(|i| match_here(&tokens, bytes, i, anchored_end))
    }
}

#[derive(Clone)]
enum ReTok {
    Lit(u8),
    Any,
    AnyStar,
    AnyPlus,
    LitStar(u8),
    Alt(Vec<Vec<ReTok>>),
    AltStar(Vec<Vec<ReTok>>),
}

fn compile_simple_regex(pat: &str) -> Vec<ReTok> {
    let mut out = Vec::new();
    let b = pat.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let tok = match b[i] {
            b'\\' if i + 1 < b.len() => {
                i += 1;
                match b[i] {
                    // OCaml Str `\(`, `\|`, `\)` or escapes `\n`, `\t`, `\.`, `\/`
                    b'(' => {
                        let (alts, next) = parse_group(b, i + 1, true);
                        i = next;
                        ReTok::Alt(alts)
                    }
                    b'n' => {
                        i += 1;
                        ReTok::Lit(b'\n')
                    }
                    b't' => {
                        i += 1;
                        ReTok::Lit(b'\t')
                    }
                    c => {
                        i += 1;
                        ReTok::Lit(c)
                    }
                }
            }
            b'(' => {
                let (alts, next) = parse_group(b, i + 1, false);
                i = next;
                ReTok::Alt(alts)
            }
            b'.' => {
                i += 1;
                ReTok::Any
            }
            c => {
                i += 1;
                ReTok::Lit(c)
            }
        };
        if i < b.len() && b[i] == b'*' {
            i += 1;
            match tok {
                ReTok::Any => out.push(ReTok::AnyStar),
                ReTok::Lit(c) => out.push(ReTok::LitStar(c)),
                ReTok::Alt(alts) => out.push(ReTok::AltStar(alts)),
                other => out.push(other),
            }
        } else if i < b.len() && b[i] == b'+' {
            i += 1;
            match tok {
                ReTok::Any => out.push(ReTok::AnyPlus),
                ReTok::Lit(c) => {
                    out.push(ReTok::Lit(c));
                    out.push(ReTok::LitStar(c));
                }
                ReTok::Alt(alts) => {
                    out.push(ReTok::Alt(alts.clone()));
                    out.push(ReTok::AltStar(alts));
                }
                other => out.push(other),
            }
        } else {
            out.push(tok);
        }
    }
    out
}

fn parse_group(b: &[u8], start: usize, escaped: bool) -> (Vec<Vec<ReTok>>, usize) {
    let mut depth = 1usize;
    let mut i = start;
    let mut parts = Vec::new();
    let mut cur = start;
    while i < b.len() {
        if escaped && b[i] == b'\\' && i + 1 < b.len() {
            match b[i + 1] {
                b'(' => {
                    depth += 1;
                    i += 2;
                    continue;
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        parts.push(&b[cur..i]);
                        return (parts.into_iter().map(|p| compile_simple_regex(std::str::from_utf8(p).unwrap_or(""))).collect(), i + 2);
                    }
                    i += 2;
                    continue;
                }
                b'|' if depth == 1 => {
                    parts.push(&b[cur..i]);
                    cur = i + 2;
                    i += 2;
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        } else if !escaped {
            match b[i] {
                b'\\' if i + 1 < b.len() => {
                    i += 2;
                    continue;
                }
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        parts.push(&b[cur..i]);
                        return (parts.into_iter().map(|p| compile_simple_regex(std::str::from_utf8(p).unwrap_or(""))).collect(), i + 1);
                    }
                }
                b'|' if depth == 1 => {
                    parts.push(&b[cur..i]);
                    cur = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    parts.push(&b[cur..]);
    (parts.into_iter().map(|p| compile_simple_regex(std::str::from_utf8(p).unwrap_or(""))).collect(), b.len())
}

fn match_here(tokens: &[ReTok], text: &[u8], pos: usize, anchored_end: bool) -> bool {
    let mut budget = 10_000usize;
    match_bounded(tokens, text, pos, anchored_end, &mut budget)
}

fn match_bounded(tokens: &[ReTok], text: &[u8], pos: usize, anchored_end: bool, budget: &mut usize) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    let Some((first, rest)) = tokens.split_first() else {
        return !anchored_end || pos == text.len();
    };
    match first {
        ReTok::Lit(c) => pos < text.len() && text[pos] == *c && match_bounded(rest, text, pos + 1, anchored_end, budget),
        ReTok::Any => pos < text.len() && match_bounded(rest, text, pos + 1, anchored_end, budget),
        ReTok::AnyStar => (pos..=text.len()).rev().any(|next| match_bounded(rest, text, next, anchored_end, budget)),
        ReTok::AnyPlus => (pos + 1..=text.len()).rev().any(|next| match_bounded(rest, text, next, anchored_end, budget)),
        ReTok::LitStar(c) => {
            let mut end = pos;
            while end < text.len() && text[end] == *c {
                end += 1;
            }
            (pos..=end).rev().any(|next| match_bounded(rest, text, next, anchored_end, budget))
        }
        ReTok::Alt(branches) => branches.iter().any(|branch| {
            let mut joined = branch.clone();
            joined.extend_from_slice(rest);
            match_bounded(&joined, text, pos, anchored_end, budget)
        }),
        ReTok::AltStar(branches) => {
            // Try matching 0 or more repetitions of `branches`, with bounded steps.
            if match_bounded(rest, text, pos, anchored_end, budget) {
                return true;
            }
            // Fast path for `(.|\n)*` (matches any byte)
            let any_byte = branches.iter().any(|b| b.len() == 1 && matches!(b[0], ReTok::Any));
            if any_byte {
                return (pos + 1..=text.len()).rev().any(|next| match_bounded(rest, text, next, anchored_end, budget));
            }
            branches.iter().any(|branch| {
                let mut joined = branch.clone();
                joined.push(ReTok::AltStar(branches.clone()));
                joined.extend_from_slice(rest);
                match_bounded(&joined, text, pos, anchored_end, budget)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flowconfig_sections_and_mappers() {
        let dir = Path::new("/proj");
        let cfg = parse(
            dir,
            r#"
[ignore]
<PROJECT_ROOT>/dist/.*
.*/__mocks__/.*

[untyped]
<PROJECT_ROOT>/legacy/.*

[libs]
flow-typed

[options]
all=true
module.name_mapper='^@/(.*)$' -> '<PROJECT_ROOT>/src/\1'
module.name_mapper='^@shared/\(.*\)$' -> '<PROJECT_ROOT>/shared/\1'
module.name_mapper='^config$' -> '<PROJECT_ROOT>/src/config.js'
module.system.node.resolve_dirname=node_modules
module.system.node.resolve_dirname=src
suppress_comment=\\(.\\|\n\\)*\\$CustomSuppress
"#,
        );
        assert!(cfg.all);
        assert!(cfg.is_ignored(Path::new("/proj/dist/a.js")));
        assert!(cfg.is_ignored(Path::new("/proj/src/__mocks__/x.js")));
        assert!(!cfg.is_ignored(Path::new("/proj/src/a.js")));
        assert!(cfg.is_untyped(Path::new("/proj/legacy/old.js")));
        assert_eq!(cfg.libs, [PathBuf::from("/proj/flow-typed")]);
        let paths = cfg.ts_paths();
        assert_eq!(paths["@/*"], json!(["./src/*"]));
        assert_eq!(paths["@shared/*"], json!(["./shared/*"]));
        assert_eq!(paths["config"], json!(["./src/config.js"]));
        assert_eq!(paths["*"], json!(["./src/*"]));
        assert!(cfg.is_custom_suppression("// $CustomSuppress error"));
    }
}
