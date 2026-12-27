//! Named arguments in examples: `shop(size=1)` in docstrings, comments and documentation.

use std::ops::Range;

/// How the text around a call says what it calls.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Before<'a> {
    Nothing,
    /// `cart` of `cart.add(size=1)`.
    Path(&'a str),
    /// `Cart().add(size=1)`.
    Other,
}

fn is_word(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Where `name` is given in a call of `function`, and what stands before the function.
pub fn named<'a>(text: &'a str, function: &str, name: &str) -> Vec<(Range<usize>, Before<'a>)> {
    let mut out = Vec::new();
    for (i, _) in text.match_indices(function) {
        let after = i + function.len();
        if text[..i].ends_with(is_word) || !text[after..].starts_with('(') {
            continue;
        }
        // Its own definition.
        if ["def", "class"].iter().any(|w| text[..i].trim_end().ends_with(w)) {
            continue;
        }
        let before = match text[..i].strip_suffix('.') {
            None => Before::Nothing,
            Some(b) => {
                let path = b.trim_end_matches(|c| is_word(c) || c == '.').len();
                if path == b.len() || b[..path].ends_with([')', ']']) { Before::Other } else { Before::Path(&b[path..]) }
            }
        };
        out.extend(argument(text, after, name).map(|r| (r, before)));
    }
    out
}

/// `name=` between the brackets that open here, not in others inside.
fn argument(text: &str, open: usize, name: &str) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let (mut depth, mut i) = (0usize, open);
    while i < bytes.len().min(open + 4000) {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return None;
                }
            }
            quote @ (b'"' | b'\'') => {
                // One that doesn't end on its line is an apostrophe.
                let line = text[i + 1..].find('\n').map_or(text.len(), |n| i + 1 + n);
                if let Some(n) = bytes[i + 1..line].iter().position(|b| *b == quote) {
                    i += n + 1;
                }
            }
            b'#' => i = text[i..].find('\n').map_or(text.len(), |n| i + n),
            _ if depth == 1 && bytes[i..].starts_with(name.as_bytes()) && !text[..i].ends_with(|c| is_word(c) || c == '.') => {
                let end = i + name.len();
                let rest = text[end..].trim_start_matches(' ');
                if !text[end..].starts_with(is_word) && rest.starts_with('=') && !rest.starts_with("==") {
                    return Some(i..end);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether the text imports the name from somewhere that is not one of these packages.
pub fn is_imported_from_elsewhere(text: &str, name: &str, packages: &[&str]) -> bool {
    text.lines().map(|l| l.trim_start_matches([' ', '\t', '>', '.', '#'])).any(|l| {
        let Some((from, names)) = l.strip_prefix("from ").and_then(|l| l.split_once(" import ")) else { return false };
        let top = from.trim().split('.').next().unwrap_or("");
        names.split([',', '(', ')', ' ']).any(|n| n == name) && !top.is_empty() && !packages.contains(&top)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_named_arguments() {
        fn all(text: &str) -> Vec<(usize, Before<'_>)> {
            named(text, "go", "size").into_iter().map(|(r, b)| (r.start, b)).collect()
        }
        assert_eq!(all("go(size=1)"), [(3, Before::Nothing)]);
        assert_eq!(all(">>> a.b.go(1, f(size=2), \"size=\",\n...   size = 3)"), [(40, Before::Path("a.b"))]);
        assert_eq!(all("A(1).go(size=1)"), [(8, Before::Other)]);
        assert_eq!(all("go(size==1) go(a.size=1) ego(size=1) go(x) size=1 go(resize=1) def go(size=1)"), []);
        assert_eq!(all("go(it's, size=1)").len(), 1);
        assert!(is_imported_from_elsewhere(">>> from json import dumps", "dumps", &["shop"]));
        assert!(!is_imported_from_elsewhere("from shop.a import dumps", "dumps", &["shop"]));
    }
}
