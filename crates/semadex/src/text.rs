//! Positions and edits. Everything a person or an agent sees counts lines and
//! characters from 1; LSP counts lines from 0 and UTF-16 units.

use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

pub fn line(text: &str, n: usize) -> Option<&str> {
    text.split('\n').nth(n).map(|l| l.strip_suffix('\r').unwrap_or(l))
}

/// A line without the space around it and, if it is very long as in minified code, only what is around a column.
pub fn around(line: &str, col: usize) -> String {
    const BEFORE: usize = 100;
    const MOST: usize = 300;
    let short = line.trim();
    if short.len() <= MOST || short.chars().nth(MOST).is_none() {
        return short.to_owned();
    }
    let from = col.saturating_sub(BEFORE + 1);
    let part: String = if line.is_ascii() { line[from.min(line.len())..].chars().take(MOST).collect() } else { line.chars().skip(from).take(MOST).collect() };
    let more = from + part.len() < line.len();
    format!("{}{}{}", if from > 0 { "… " } else { "" }, part.trim(), if more { " …" } else { "" })
}

/// Text whose very long lines are cut.
pub fn narrow(text: &str) -> String {
    const MOST: usize = 1000;
    let cut = |l: &str| match l.char_indices().nth(MOST) {
        Some((at, _)) => format!("{} … ({} more characters)", &l[..at], l[at..].chars().count()),
        None => l.to_owned(),
    };
    text.split('\n').map(cut).collect::<Vec<_>>().join("\n")
}

/// 1-based character column to a 0-based UTF-16 one.
pub fn to_utf16(line: &str, col: usize) -> usize {
    line.chars().take(col.saturating_sub(1)).map(char::len_utf16).sum()
}

/// 0-based UTF-16 column to a 1-based character one.
pub fn from_utf16(line: &str, col: usize) -> usize {
    // A line of minified code can have thousands of names.
    if line.is_ascii() {
        return col.min(line.len()) + 1;
    }
    let mut units = 0;
    line.chars()
        .take_while(|c| {
            let before = units;
            units += c.len_utf16();
            before < col
        })
        .count()
        + 1
}

/// Byte offset of an LSP position; past the end of a line means its end.
pub fn offset(text: &str, pos: &Value) -> usize {
    let (row, col) = (pos["line"].as_u64().unwrap_or(0) as usize, pos["character"].as_u64().unwrap_or(0) as usize);
    let mut start = 0;
    for _ in 0..row {
        match text[start..].find('\n') {
            Some(i) => start += i + 1,
            None => return text.len(),
        }
    }
    in_line(text, start, col)
}

/// Byte offset of a UTF-16 column in the line that starts at `start`.
fn in_line(text: &str, start: usize, col: usize) -> usize {
    let l = line(&text[start..], 0).unwrap_or("");
    let mut units = 0;
    for (i, c) in l.char_indices() {
        if units >= col {
            return start + i;
        }
        units += c.len_utf16();
    }
    start + l.len()
}

/// 1-based column of `name` as a whole word on a line. The one in code, if it also stands in a text or a comment
/// before, as in `log("total", total)` or `@get:JvmName("total") val total = 0`.
pub fn find_word(line: &str, name: &str) -> Option<usize> {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut all = line
        .match_indices(name)
        .map(|(i, _)| i)
        .filter(|i| {
            !line[..*i].chars().next_back().is_some_and(word)
                && !line[i + name.len()..].chars().next().is_some_and(word)
        })
        .peekable();
    let first = *all.peek()?;
    let quoted = quoted(line);
    let i = all.find(|i| !quoted.iter().any(|q| q.contains(i))).unwrap_or(first);
    Some(line[..i].chars().count() + 1)
}

/// The parts of a line in quotes, in `/* */`, or after `//`, in any language. A quote that nothing closes is none,
/// such as the one of a lifetime.
fn quoted(line: &str) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    let mut before = ' ';
    let mut rest = line.char_indices();
    while let Some((i, c)) = rest.next() {
        let after = i + c.len_utf8();
        let end = match c {
            '"' => {
                let mut escaped = false;
                let close = line[after..].char_indices().find(|&(_, k)| {
                    let closes = k == '"' && !escaped;
                    escaped = k == '\\' && !escaped;
                    closes
                });
                close.map(|(n, _)| after + n + 1)
            }
            '\'' if !before.is_alphanumeric() => {
                let is_lifetime = matches!(before, '<' | '&')
                    && line[after..].starts_with(|k: char| k.is_alphabetic() || k == '_')
                    && !line[after..].trim_start_matches(|k: char| k.is_alphanumeric() || k == '_').starts_with('\'');
                if is_lifetime {
                    None
                } else {
                    let mut escaped = false;
                    let close = line[after..].char_indices().find(|&(_, k)| {
                        let closes = k == '\'' && !escaped;
                        escaped = k == '\\' && !escaped;
                        closes
                    });
                    close
                        .map(|(n, _)| after + n + 1)
                        .filter(|&end| !line[end..].starts_with(|k: char| k.is_alphanumeric() || k == '_'))
                }
            }
            '/' if line[after..].starts_with('*') => line[after + 1..].find("*/").map(|n| after + 1 + n + 2),
            '/' if line[after..].starts_with('/') => Some(line.len()),
            _ => None,
        };
        before = c;
        if let Some(end) = end {
            out.push(i..end);
            while rest.offset() < end {
                rest.next();
            }
            before = ' ';
        }
    }
    out
}

/// Stands for the byte `0x80`, and those after it for the others that are not part of UTF-8. Reserved for private use.
const RAW: u32 = 0xF780;

fn is_raw(c: char) -> bool {
    (RAW..RAW + 0x80).contains(&(c as u32))
}

/// The text of a file. One in an older encoding, such as Latin-1, is still a file of the project: each byte that is
/// not UTF-8 becomes one character, as it does for the engines, and [`encode`] brings it back.
pub fn decode(bytes: Vec<u8>) -> String {
    let bytes = match String::from_utf8(bytes) {
        Ok(t) => return t,
        Err(e) => e.into_bytes(),
    };
    let mut out = String::with_capacity(bytes.len());
    for part in bytes.utf8_chunks() {
        out.push_str(part.valid());
        out.extend(part.invalid().iter().filter_map(|b| char::from_u32(RAW - 0x80 + u32::from(*b))));
    }
    out
}

pub fn encode(text: &str) -> Cow<'_, [u8]> {
    if !text.contains(is_raw) {
        return Cow::Borrowed(text.as_bytes());
    }
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        if is_raw(c) {
            out.push((c as u32 - RAW + 0x80) as u8);
        } else {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    Cow::Owned(out)
}

/// For a reader: what was not UTF-8 is most likely Latin-1.
pub fn legible(text: String) -> String {
    if !text.contains(is_raw) {
        return text;
    }
    text.chars().map(|c| if is_raw(c) { char::from_u32(c as u32 - RAW + 0x80).unwrap_or(c) } else { c }).collect()
}

/// New text from an engine, which sees `\u{FFFD}` for a byte that is not UTF-8. The bytes come from what it replaces.
fn with_bytes<'a>(new: &'a str, old: &str) -> Result<Cow<'a, str>> {
    let lost = new.matches('\u{FFFD}').count();
    let mut bytes = old.chars().filter(|c| is_raw(*c));
    if lost == 0 {
        return Ok(Cow::Borrowed(new));
    }
    if bytes.clone().count() != lost {
        return Err(Error::usage("this would lose characters of a file that is not UTF-8; nothing was changed. Convert the file to UTF-8 first"));
    }
    Ok(Cow::Owned(new.chars().map(|c| if c == '\u{FFFD}' { bytes.next().unwrap_or(c) } else { c }).collect()))
}

/// Applies LSP text edits. Overlapping edits are an error, never a guess.
///
/// Engines write `\n`; a file with Windows line ends keeps those.
pub fn apply_edits(text: &str, edits: &[Value]) -> Result<String> {
    // A name in a large file can have thousands of places, so the lines are counted once.
    let starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
    let offset = |pos: &Value| {
        let (row, col) = (pos["line"].as_u64().unwrap_or(0) as usize, pos["character"].as_u64().unwrap_or(0) as usize);
        starts.get(row).map_or(text.len(), |start| in_line(text, *start, col))
    };
    let windows = text.find('\n').is_some_and(|at| text[..at].ends_with('\r'));
    let mut list: Vec<(usize, usize, usize, &str)> = edits
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let r = &e["range"];
            (offset(&r["start"]), offset(&r["end"]), i, e["newText"].as_str().unwrap_or(""))
        })
        .collect();
    list.sort_by_key(|e| (e.0, e.1, e.2));
    let whole = !text.contains('\u{FFFD}');
    let (mut out, mut at) = (String::with_capacity(text.len()), 0);
    for (start, end, _, new) in list {
        if start < at || end < start {
            return Err(Error::internal("the engine returned overlapping edits; nothing was changed"));
        }
        out.push_str(&text[at..start]);
        let new = if whole { with_bytes(new, &text[start..end])? } else { Cow::Borrowed(new) };
        if windows && new.contains('\n') {
            out.push_str(&new.replace("\r\n", "\n").replace('\n', "\r\n"));
        } else {
            out.push_str(&new);
        }
        at = end;
    }
    out.push_str(&text[at..]);
    Ok(out)
}

/// The text in a range.
pub fn between(text: &str, range: &Value) -> Option<String> {
    text.get(offset(text, &range["start"])..offset(text, &range["end"])).map(str::to_owned)
}

/// The word that starts at a place, 0-based.
pub fn word_at(text: &str, line0: usize, utf16: usize) -> Option<&str> {
    let l = line(text, line0)?;
    let from = l.char_indices().nth(from_utf16(l, utf16) - 1)?.0;
    let rest = l[from..].trim_start_matches('`');
    let end = rest.find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$'))).unwrap_or(rest.len());
    Some(&rest[..end])
}

fn percent_encode_path(s: &str, out: &mut String) {
    for &b in s.as_bytes() {
        let b = if b == b'\\' { b'/' } else { b };
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
}

fn percent_decode(raw: &[u8]) -> Option<String> {
    let (mut out, mut i) = (Vec::with_capacity(raw.len()), 0);
    while i < raw.len() {
        let hex = (raw[i] == b'%').then(|| raw.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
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
    String::from_utf8(out).ok()
}

/// Converts a filesystem path into a `file:` URI, supporting Unix paths, Windows drive letters,
/// UNC paths (`\\server\share\...`), and Windows verbatim `\\?\` paths.
pub fn uri(path: &Path) -> String {
    uri_str(&path.to_string_lossy())
}

pub(crate) fn uri_str(raw: &str) -> String {
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\").or_else(|| raw.strip_prefix(r"\\?\unc\")) {
        return unc_uri(unc);
    } else if let Some(unc) = raw.strip_prefix(r"\\") {
        if let Some(local) = unc.strip_prefix(r"?\") {
            local
        } else {
            return unc_uri(unc);
        }
    } else {
        raw
    };
    if crate::platform::has_drive_prefix(stripped) {
        let mut s = String::from("file:///");
        let drive = stripped.as_bytes()[0].to_ascii_uppercase() as char;
        s.push(drive);
        s.push(':');
        percent_encode_path(&stripped[2..], &mut s);
        return s;
    }
    let mut s = String::from("file://");
    percent_encode_path(stripped, &mut s);
    s
}

fn unc_uri(after_slashes: &str) -> String {
    let normalized = after_slashes.replace('\\', "/");
    let mut s = String::from("file://");
    percent_encode_path(&normalized, &mut s);
    s
}

/// The path of a `file:` URI; `None` for anything else, such as a class inside a jar.
pub fn path_of(uri: &str) -> Option<PathBuf> {
    path_of_for(uri, cfg!(windows))
}

pub(crate) fn path_of_for(uri: &str, windows: bool) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let (host, path_part) = if let Some(after) = rest.strip_prefix('/') {
        ("", after)
    } else {
        let (h, p) = rest.split_once('/')?;
        (h, p)
    };
    let decoded = percent_decode(path_part.as_bytes())?;
    let is_local = host.is_empty() || host.eq_ignore_ascii_case("localhost");
    if !is_local {
        let host = percent_decode(host.as_bytes())?;
        if windows {
            let p = decoded.replace('/', "\\");
            return Some(PathBuf::from(format!(r"\\{host}\{p}")));
        }
        return Some(PathBuf::from(format!("//{host}/{decoded}")));
    }
    let with_leading = format!("/{decoded}");
    if crate::platform::has_drive_prefix(&decoded) {
        let mut out = String::with_capacity(decoded.len());
        out.push(decoded.as_bytes()[0].to_ascii_uppercase() as char);
        out.push_str(&decoded[1..]);
        if windows {
            out = out.replace('/', "\\");
        }
        return Some(PathBuf::from(out));
    }
    if windows {
        Some(PathBuf::from(with_leading.replace('/', "\\")))
    } else {
        Some(PathBuf::from(with_leading))
    }
}

/// The URI as `uri` writes it. Engines differ in what they escape, such as `@`, `[` or `(`.
pub fn own_uri(uri: &str) -> String {
    path_of(uri).map_or_else(|| uri.to_owned(), |p| self::uri(&p))
}

pub fn position(line0: usize, utf16: usize) -> Value {
    json!({"line": line0, "character": utf16})
}

/// The space before code that is put above the line starting at `at`. In Python, it says what the code belongs to.
pub fn indent_at(content: &str, at: usize) -> &str {
    let is_code = |l: &&str| !l.trim().is_empty();
    let depth = |l: &str| l.len() - l.trim_start().len();
    let (before, after) = content.split_at(at);
    let (above, here) = (before.lines().rfind(is_code).unwrap_or(""), after.lines().find(is_code).unwrap_or(""));
    let on_blank = after.lines().next().is_none_or(|l| l.trim().is_empty());
    let near = if on_blank && depth(above) > depth(here) { above } else { here };
    &near[..depth(near)]
}

/// How many letters to add, drop, change or swap with the next to get from one name to the other.
pub fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut rows = vec![(0..=b.len()).collect::<Vec<_>>()];
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let mut d = (rows[i - 1][j] + 1).min(row[j - 1] + 1).min(rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]));
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(rows[i - 2][j - 2] + 1);
            }
            row.push(d);
        }
        rows.push(row);
    }
    rows[a.len()][b.len()]
}

/// The words of a command line, as a shell would split it. Nothing is replaced in them.
pub fn words(line: &str) -> Vec<String> {
    let (mut out, mut word, mut quote) = (Vec::new(), None::<String>, None);
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => out.extend(word.take()),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (Some(q), c) if c == q => quote = None,
            // Inside quotes a backslash stands for itself, unless it is before what it can escape.
            (None, '\\') => word.get_or_insert_default().extend(chars.next()),
            (Some('"'), '\\') if matches!(chars.peek(), Some('"' | '\\')) => word.get_or_insert_default().extend(chars.next()),
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    out.extend(word);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn of_a_very_long_line_only_a_part_is_shown() {
        assert_eq!(around("  short line ", 3), "short line");
        let long = format!("{}name{}", "a;".repeat(500), "b;".repeat(500));
        let shown = around(&long, 1001);
        assert!(shown.starts_with("… a;") && shown.contains("a;nameb;") && shown.ends_with(" …") && shown.chars().count() < 310, "{shown}");
        assert_eq!(around(&long.replace('b', "é"), 1001).chars().count(), shown.chars().count());
        assert!(around(&long, 1).starts_with("a;a;"));
        assert_eq!(narrow(&format!("ab\n{}", "é".repeat(1001))), format!("ab\n{} … (1 more characters)", "é".repeat(1000)));
    }

    #[test]
    fn code_put_in_belongs_to_what_is_around_it() {
        let content = "def f():\n    a = 1\n\ndef g():\n    return 2\n";
        assert_eq!(super::indent_at(content, 9), "    ");
        assert_eq!(super::indent_at(content, 19), "    ");
        assert_eq!(super::indent_at(content, 20), "");
        assert_eq!(super::indent_at("", 0), "");
    }

    #[test]
    fn columns_round_trip_through_utf16() {
        let l = "a𝒳é = 1";
        for col in 1..=l.chars().count() {
            assert_eq!(from_utf16(l, to_utf16(l, col)), col);
        }
        assert_eq!(to_utf16(l, 3), 3);
    }

    #[test]
    fn names_have_a_distance() {
        assert_eq!(distance("total", "total"), 0);
        assert_eq!(distance("totl", "total"), 1);
        assert_eq!(distance("toatl", "total"), 1);
        assert_eq!(distance("", "abc"), 3);
    }

    #[test]
    fn uris_compare() {
        assert_eq!(own_uri("file:///a@1/[id]/(b)/%C3%A9.go"), uri(Path::new("/a@1/[id]/(b)/é.go")));
        assert_eq!(own_uri("jar:x!/A.class"), "jar:x!/A.class");
    }

    #[test]
    fn words_are_whole() {
        assert_eq!(find_word("getName(); name", "name"), Some(12));
        assert_eq!(find_word("rename", "name"), None);
        assert_eq!(find_word(r#"log("a \" name", name)"#, "name"), Some(18));
        assert_eq!(find_word("@get:JvmName(\"name\") val name = 0", "name"), Some(26));
        assert_eq!(find_word("log('é', 'name', /* name */ name)", "name"), Some(29));
        assert_eq!(find_word("fn f<'a>(name: &'a str) { name }", "name"), Some(10));
        assert_eq!(find_word("fn f<'a, 'b>(name: &'a str, other: &'b str) { name }", "name"), Some(14));
        assert_eq!(find_word("fn f<'a>(s: &'a str, name: char) { let c = ' '; }", "name"), Some(22));
        assert_eq!(find_word("don't(name, 'x', name)", "name"), Some(7));
        assert_eq!(find_word("import name from \"name\"", "name"), Some(8));
        assert_eq!(find_word("log(\"name\")", "name"), Some(6));
        assert_eq!(find_word("log(\"name\") // name", "name"), Some(6));
        assert_eq!(find_word("x = \"https://name\" + name", "name"), Some(22));
    }

    #[test]
    fn bytes_that_are_not_utf8_come_back() {
        let bytes = b"caf\xe9 \xc3\xa9\n\xff\xfe one\n".to_vec();
        let text = decode(bytes.clone());
        assert_eq!(*encode(&text), bytes);
        assert_eq!((legible(text.clone()).as_str(), to_utf16(&text, 6)), ("café é\nÿþ one\n", 5));
        let edit = |from: u64, to: u64, new: &str| json!([{"range": {"start": {"line": 0, "character": from}, "end": {"line": 0, "character": to}}, "newText": new}]);
        let change = |e: Value| apply_edits(&text, e.as_array().unwrap()).map(|t| encode(&t).into_owned());
        assert_eq!(change(edit(0, 4, "tea \u{FFFD}")).unwrap(), b"tea \xe9 \xc3\xa9\n\xff\xfe one\n");
        assert!(change(edit(0, 0, "\u{FFFD}")).unwrap_err().message.contains("not UTF-8"));
        // Moved to another file.
        assert!(apply_edits("", edit(0, 0, "\u{FFFD}").as_array().unwrap()).is_err());
        assert_eq!(decode("é\u{FFFD}".into()), "é\u{FFFD}");
    }

    #[test]
    fn edits_apply_in_one_pass_and_never_overlap() {
        let e = |a, b, c, d, t: &str| json!({"range": {"start": position(a, b), "end": position(c, d)}, "newText": t});
        let t = "ab\r\ncd\n";
        assert_eq!(apply_edits(t, &[e(1, 0, 1, 2, "X"), e(0, 1, 0, 1, "-")]).unwrap(), "a-b\r\nX\n");
        // Windows line ends stay, whatever the engine writes.
        assert_eq!(apply_edits(t, &[e(1, 0, 1, 0, "x\ny\r\n")]).unwrap(), "ab\r\nx\r\ny\r\ncd\n");
        assert!(apply_edits(t, &[e(0, 0, 1, 1, ""), e(0, 1, 0, 2, "")]).is_err());
        assert_eq!(apply_edits(t, &[e(0, 0, 9, 0, "new")]).unwrap(), "new");
    }

    #[test]
    fn uris_round_trip() {
        let p = Path::new("/a b/ü%/x+y.kt");
        assert_eq!(path_of(&uri(p)).unwrap(), p);
        assert_eq!(path_of("jar:file:///x.jar!/A.class"), None);
        // Windows drive letters, verbatim prefixes, percent-encoded colons, spaces, and UNC shares.
        assert_eq!(uri_str(r"c:\my project\a b\x.rs"), "file:///C:/my%20project/a%20b/x.rs");
        assert_eq!(uri_str(r"\\?\C:\my project\x.rs"), "file:///C:/my%20project/x.rs");
        assert_eq!(uri_str(r"\\server\share\a b\x.rs"), "file://server/share/a%20b/x.rs");
        assert_eq!(uri_str(r"\\?\UNC\server\share\a b\x.rs"), "file://server/share/a%20b/x.rs");
        assert_eq!(path_of_for("file:///c%3A/my%20project/x.rs", true).unwrap(), PathBuf::from(r"C:\my project\x.rs"));
        assert_eq!(path_of_for("file://localhost/C:/my%20project/x.rs", true).unwrap(), PathBuf::from(r"C:\my project\x.rs"));
        assert_eq!(path_of_for("file://server/share/a%20b/x.rs", true).unwrap(), PathBuf::from(r"\\server\share\a b\x.rs"));
        assert_eq!(own_uri("file:///c%3A/my%20project/x.rs"), "file:///C:/my%20project/x.rs");
    }

    #[test]
    fn a_command_line_has_words() {
        assert_eq!(words(r#"pytest  -k 'a or b' "x \"y\" \d" '' a\ b"#), ["pytest", "-k", "a or b", r#"x "y" \d"#, "", "a b"]);
        assert_eq!(words(r#""C:\Program Files\App\run.exe" --flag "C:\my dir\a.py""#), [r"C:\Program Files\App\run.exe", "--flag", r"C:\my dir\a.py"]);
        assert!(words("  ").is_empty());
    }
}
