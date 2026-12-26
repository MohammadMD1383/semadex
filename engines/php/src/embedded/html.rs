//! HTML: tags, attributes, and the scripts and styles in them.

use super::script::Kind;
use super::{BRANCH, Mistake, PRINTED, Piece, css, is_mark, mistake, script};
use std::collections::{HashMap, HashSet};
use tower_lsp_server::gen_lsp_types::DiagnosticSeverity as Severity;

/// Elements that have no end.
const VOID: &[&str] = &["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr", "keygen", "frame", "command"];
/// Elements that end by themselves where another begins or the one around them ends.
const OPTIONAL: &[&str] = &["html", "head", "body", "li", "dt", "dd", "p", "rt", "rp", "optgroup", "option", "colgroup", "caption", "thead", "tbody", "tfoot", "tr", "td", "th"];

struct Attribute {
    name: String,
    at: usize,
    value: Option<(usize, usize)>,
}

struct Tag {
    name: String,
    at: usize,
    ends: bool,
    /// `/>`
    closed: bool,
    attributes: Vec<Attribute>,
    /// Something in it comes from PHP.
    printed: bool,
}

pub fn check(p: &Piece, tell: &mut dyn FnMut(&Piece, &'static str, Vec<Mistake>)) {
    let text = &p.text;
    let mut found = Vec::new();
    let warn = |at: usize, length: usize, message: String| mistake((at, length, format!("HTML: {message}")), Severity::Warning);
    let mut tags: Vec<Tag> = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let Some(next) = text[at..].iter().position(|b| *b == b'<') else { break };
        at += next;
        if text[at..].starts_with(b"<!--") {
            match text[at + 4..].windows(3).position(|w| w == b"-->") {
                Some(end) => at += end + 7,
                None => {
                    if !text.iter().any(|b| is_mark(*b)) {
                        found.push(warn(at, 4, "the comment is not closed".into()));
                    }
                    break;
                }
            }
            continue;
        }
        let ends = text.get(at + 1) == Some(&b'/');
        let name_at = at + 1 + ends as usize;
        if !text.get(name_at).is_some_and(u8::is_ascii_alphabetic) {
            at += 1;
            continue;
        }
        let Some((tag, end)) = tag(p, at, name_at, ends) else {
            // An attribute whose quote is missing swallows the rest of the page.
            if !text[at..].iter().any(|b| is_mark(*b)) {
                found.push(warn(at, name_at - at, "this tag is not closed; is a quote missing?".into()));
            }
            break;
        };
        at = end;
        if !tag.ends {
            let mut seen = HashSet::new();
            for a in &tag.attributes {
                if !tag.printed && !seen.insert(a.name.clone()) {
                    found.push(warn(a.at, a.name.len(), format!("the attribute `{}` is given twice", a.name)));
                }
                if let Some((from, to)) = a.value {
                    let value = attribute(&p.part(from, to));
                    if a.name == "style" {
                        tell(&value, "css_syntax", css::declarations(&value));
                    } else if a.name.starts_with("on") && a.name.len() > 4 && a.name.bytes().all(|b| b.is_ascii_alphabetic()) {
                        tell(&value, "javascript_syntax", script::check(&value, Kind::Handler).into_iter().collect());
                    }
                }
            }
        }
        if !tag.ends && !tag.closed && ["script", "style", "textarea", "title", "xmp", "noscript"].contains(&tag.name.as_str()) && tag.name != "noscript" {
            let close = format!("</{}", tag.name);
            let Some(length) = text[at..].windows(close.len()).position(|w| w.eq_ignore_ascii_case(close.as_bytes())) else {
                if !text[at..].contains(&BRANCH) {
                    found.push(warn(tag.at, tag.name.len() + 1, format!("`<{}>` is not closed", tag.name)));
                }
                break;
            };
            let inside = p.part(at, at + length);
            let kind = tag.attributes.iter().find(|a| a.name == "type").map(|a| a.value.map_or(String::new(), |(from, to)| String::from_utf8_lossy(&text[from..to]).trim().to_ascii_lowercase()));
            match (tag.name.as_str(), kind.as_deref()) {
                ("script", None | Some("" | "text/javascript" | "application/javascript" | "text/ecmascript")) => tell(&inside, "javascript_syntax", script::check(&inside, Kind::Script).into_iter().collect()),
                ("script", Some("module")) => tell(&inside, "javascript_syntax", script::check(&inside, Kind::Module).into_iter().collect()),
                ("script", Some("application/json" | "application/ld+json" | "importmap")) if !inside.text.iter().any(|b| is_mark(*b)) => {
                    let code = String::from_utf8_lossy(&inside.text);
                    if let Err(e) = serde_json::from_str::<serde_json::Value>(&code)
                        && !code.trim().is_empty()
                    {
                        let line = code.split_inclusive('\n').take(e.line() - 1).map(str::len).sum::<usize>();
                        let words = e.to_string();
                        let message = format!("JSON: {}", words.split(" at line").next().unwrap_or(""));
                        tell(&inside, "json_syntax", vec![mistake((line + e.column().saturating_sub(1), 1, message), Severity::Warning)]);
                    }
                }
                ("style", None | Some("" | "text/css")) => tell(&inside, "css_syntax", css::check(&inside)),
                _ => {}
            }
            at += length;
        }
        tags.push(tag);
    }
    found.extend(nesting(p, &tags).into_iter().map(|(at, length, message)| warn(at, length, message)));
    tell(p, "html_syntax", found);
}

/// Reads a tag; gives where it ends.
fn tag(p: &Piece, at: usize, name_at: usize, ends: bool) -> Option<(Tag, usize)> {
    let text = &p.text;
    let mut i = name_at;
    while i < text.len() && !text[i].is_ascii_whitespace() && !matches!(text[i], b'>' | b'/') {
        i += 1;
    }
    let mut tag = Tag { name: String::from_utf8_lossy(&text[name_at..i]).to_ascii_lowercase(), at, ends, closed: false, attributes: Vec::new(), printed: false };
    loop {
        match *text.get(i)? {
            b'>' => break,
            b'/' => {
                tag.closed = text.get(i + 1) == Some(&b'>');
                i += 1;
            }
            b if b.is_ascii_whitespace() => i += 1,
            b if is_mark(b) => i += 1,
            _ => {
                let from = i;
                while i < text.len() && !text[i].is_ascii_whitespace() && !matches!(text[i], b'>' | b'/' | b'=') || i == from {
                    i += 1;
                }
                let name = &text[from..i.min(text.len())];
                let is_printed = name.iter().any(|b| is_mark(*b));
                let mut a = Attribute { name: String::from_utf8_lossy(name).to_ascii_lowercase(), at: from, value: None };
                let mut j = i;
                while text.get(j).is_some_and(u8::is_ascii_whitespace) {
                    j += 1;
                }
                if text.get(j) == Some(&b'=') {
                    j += 1;
                    while text.get(j).is_some_and(u8::is_ascii_whitespace) {
                        j += 1;
                    }
                    let quote = *text.get(j)?;
                    let (from, to) = if matches!(quote, b'"' | b'\'') {
                        let end = text[j + 1..].iter().position(|b| *b == quote)? + j + 1;
                        i = end + 1;
                        (j + 1, end)
                    } else {
                        i = j;
                        while i < text.len() && !text[i].is_ascii_whitespace() && text[i] != b'>' {
                            i += 1;
                        }
                        (j, i)
                    };
                    a.value = Some((from, to));
                }
                if !is_printed {
                    tag.attributes.push(a);
                }
            }
        }
    }
    tag.printed = text[at..i].contains(&BRANCH) || text[name_at..i].contains(&PRINTED) && tag.name.bytes().any(is_mark);
    Some((tag, i + 1))
}

/// A value without the names for characters, at the same length.
fn attribute(p: &Piece) -> Piece {
    let mut p = p.clone();
    for (name, is) in [("&quot;", b'"'), ("&#039;", b'\''), ("&#39;", b'\''), ("&apos;", b'\''), ("&amp;", b'&'), ("&lt;", b'<'), ("&gt;", b'>')] {
        let mut from = 0;
        while let Some(i) = p.text[from..].windows(name.len()).position(|w| w == name.as_bytes()) {
            let at = from + i;
            p.text[at..at + name.len()].fill(b' ');
            // `&amp;&amp;` has to stay together.
            p.text[at + name.len() - 1] = is;
            from = at + name.len();
        }
    }
    // `&#x28;` and `&#40;`.
    let mut from = 0;
    while let Some(i) = p.text[from..].windows(2).position(|w| w == b"&#") {
        let at = from + i;
        from = at + 2;
        let Some(length) = p.text[at..].iter().take(10).position(|b| *b == b';') else { continue };
        let number = String::from_utf8_lossy(&p.text[at + 2..at + length]).to_ascii_lowercase();
        let code = number.strip_prefix('x').map_or_else(|| number.parse().ok(), |hex| u8::from_str_radix(hex, 16).ok());
        let Some(is) = code.filter(|c| c.is_ascii() && !is_mark(*c)) else { continue };
        p.text[at..=at + length].fill(b' ');
        p.text[at + length] = is;
        from = at + length;
    }
    p
}

/// Elements that are closed and not open, or open and not closed. Only a whole page tells: another
/// file may close what a part of one opens.
fn nesting(p: &Piece, tags: &[Tag]) -> Vec<(usize, usize, String)> {
    let is_whole = !p.has(BRANCH) && tags.first().is_some_and(|t| t.name == "html" && !t.ends) && tags.last().is_some_and(|t| t.name == "html" && t.ends);
    let mut out = Vec::new();
    if !is_whole || tags.iter().any(|t| t.name.bytes().any(is_mark)) {
        return out;
    }
    let mut open: Vec<&Tag> = Vec::new();
    let mut foreign = 0;
    for t in tags {
        foreign += (t.name == "svg" || t.name == "math") as i32 * if t.ends { -1 } else { 1 };
        if VOID.contains(&t.name.as_str()) || t.closed && foreign > 0 || t.closed && t.name.contains('-') {
            continue;
        }
        if !t.ends {
            open.push(t);
            continue;
        }
        match open.iter().rposition(|o| o.name == t.name) {
            Some(i) => {
                for o in open.drain(i..).skip(1) {
                    if !OPTIONAL.contains(&o.name.as_str()) {
                        out.push((o.at, o.name.len() + 1, format!("`<{}>` is not closed before `</{}>`", o.name, t.name)));
                    }
                }
            }
            None if t.name == "p" || t.name == "br" => {}
            None => out.push((t.at, t.name.len() + 2, format!("`</{}>` closes nothing", t.name))),
        }
    }
    // One element printed as a part explains any of these.
    if p.has(PRINTED) {
        let mut balance: HashMap<&str, i32> = HashMap::new();
        for t in tags {
            *balance.entry(&t.name).or_default() += if t.ends { -1 } else { 1 };
        }
        let said = |m: &str| m.split(['<', '/', '>']).any(|w| balance.get(w).is_some_and(|n| *n != 0));
        out.retain(|(_, _, m)| !said(m));
    }
    out
}
