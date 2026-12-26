//! Reads the small languages inside PHP strings: `sprintf` formats and regular expressions.

/// What a format takes, and what is wrong with it.
pub enum Format {
    /// How many values it needs.
    Takes(usize),
    Wrong(String),
}

pub fn format(f: &str) -> Format {
    let b = f.as_bytes();
    let (mut i, mut next, mut most) = (0, 0, 0);
    let digits = |i: &mut usize| {
        let from = *i;
        while b.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        f[from..*i].parse::<usize>().ok()
    };
    // `3$`, which picks a value by its place.
    let place = |i: &mut usize| {
        let mut j = *i;
        let n = digits(&mut j)?;
        (b.get(j) == Some(&b'$')).then(|| {
            *i = j + 1;
            n
        })
    };
    while i < b.len() {
        i += 1;
        if b[i - 1] != b'%' {
            continue;
        }
        if b.get(i) == Some(&b'%') {
            i += 1;
            continue;
        }
        let at = place(&mut i);
        if at == Some(0) {
            return Format::Wrong("values are counted from 1, not 0".into());
        }
        while let Some(c) = b.get(i) {
            match c {
                b'-' | b'+' | b' ' | b'0' => i += 1,
                b'\'' => i = (i + 2).min(b.len()),
                _ => break,
            }
        }
        // The width, and the precision after a dot.
        for part in 0..2 {
            if part == 1 {
                if b.get(i) != Some(&b'.') {
                    break;
                }
                i += 1;
            }
            if b.get(i) == Some(&b'*') {
                i += 1;
                let n = place(&mut i).unwrap_or_else(|| {
                    next += 1;
                    next
                });
                most = most.max(n);
            } else {
                digits(&mut i);
            }
        }
        if b.get(i) == Some(&b'l') {
            i += 1;
        }
        match b.get(i) {
            None => return Format::Wrong("it ends inside a placeholder".into()),
            Some(b'%') => {}
            Some(b'b' | b'c' | b'd' | b'e' | b'E' | b'f' | b'F' | b'g' | b'G' | b'h' | b'H' | b'o' | b's' | b'u' | b'x' | b'X') => {
                let n = at.unwrap_or_else(|| {
                    next += 1;
                    next
                });
                most = most.max(n);
            }
            Some(_) => return Format::Wrong(format!("there is no placeholder '%{}'", f[i.min(f.len())..].chars().next().unwrap_or(' '))),
        }
        i += 1;
    }
    Format::Takes(most)
}

/// Why PHP can't compile a regular expression, for the mistakes that are easy to see.
pub fn regex(pattern: &str) -> Option<String> {
    let p = pattern.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let Some(open) = p.chars().next() else { return Some("it is empty".into()) };
    if open.is_ascii_alphanumeric() || open == '\\' {
        return Some(format!("it starts with '{open}' instead of a delimiter such as '/'"));
    }
    if !open.is_ascii() || open == '\0' {
        return None;
    }
    let close = match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        c => c,
    };
    let b = p.as_bytes();
    let (mut i, mut depth) = (1, 1);
    while i < b.len() {
        match b[i] as char {
            '\\' => i += 1,
            c if c == close => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            c if c == open => depth += 1,
            _ => {}
        }
        i += 1;
    }
    if i >= b.len() {
        return Some(format!("the delimiter '{close}' at its end is missing"));
    }
    let (body, flags) = (&p[1..i], &p[i + 1..]);
    if let Some(f) = flags.chars().find(|c| !"imsxADSUXJun\r\n ".contains(*c)) {
        return Some(format!("there is no modifier '{f}'"));
    }
    balance(body, flags.contains('x'))
}

fn balance(body: &str, extended: bool) -> Option<String> {
    let b = body.as_bytes();
    let starts = |i: usize, s: &str| b[i..].starts_with(s.as_bytes());
    let after = |i: usize, s: &str| body.get(i..).and_then(|t| t.find(s)).map_or(b.len(), |n| i + n + s.len());
    let (mut i, mut groups) = (0, 0usize);
    // `(?x)` inside turns comments on.
    let extended = extended || body.contains("(?") && body.contains('#');
    while i < b.len() {
        match b[i] {
            b'\\' if starts(i, "\\Q") => i = after(i, "\\E"),
            b'\\' => i += 2,
            b'(' if starts(i, "(?#") => i = after(i, ")"),
            // Verbs such as `(*SKIP)` have names of their own.
            b'(' => {
                groups += 1;
                i += 1;
            }
            b')' => {
                if groups == 0 {
                    return Some("a ')' closes nothing".into());
                }
                groups -= 1;
                i += 1;
            }
            b'[' => {
                i += 1;
                if b.get(i) == Some(&b'^') {
                    i += 1;
                }
                if b.get(i) == Some(&b']') {
                    i += 1;
                }
                loop {
                    match b.get(i) {
                        None => return Some("a '[' is never closed".into()),
                        Some(b']') => break,
                        Some(b'\\') if starts(i, "\\Q") => i = after(i, "\\E"),
                        Some(b'\\') => i += 2,
                        Some(b'[') if [":", ".", "="].iter().any(|k| starts(i + 1, k)) => {
                            let mark = format!("{}]", b[i + 1] as char);
                            let end = after(i + 2, &mark);
                            // `[:` is a class of characters only when it is closed as one.
                            let name = &b[i + 2..end.saturating_sub(2).max(i + 2)];
                            i = if name.iter().all(|c| c.is_ascii_alphabetic() || *c == b'^') && b[i + 2..end].ends_with(mark.as_bytes()) { end } else { i + 1 };
                        }
                        Some(_) => i += 1,
                    }
                }
                i += 1;
            }
            // Can't tell a comment from a `#` that counts.
            b'#' if extended => return None,
            _ => i += 1,
        }
    }
    (groups > 0).then(|| "a '(' is never closed".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let takes = |f: &str| match format(f) {
            Format::Takes(n) => n,
            Format::Wrong(w) => panic!("{f}: {w}"),
        };
        for (f, n) in [("", 0), ("100%%", 0), ("%s %05.2f", 2), ("%2$s %1$s", 2), ("%2$s", 2), ("%'*10s|%-10s", 2), ("%*d", 2), ("%.*f", 2), ("%ld", 1), ("%1$s %s", 1), ("%'%5d", 1)] {
            assert_eq!(takes(f), n, "{f}");
        }
        for f in ["%y", "a%'", "50% yes", "100%", "%0$s", "%é"] {
            assert!(matches!(format(f), Format::Wrong(_)), "{f}");
        }
    }

    #[test]
    fn regexes() {
        for good in ["/a/", " #a#i", "{a{2}}x", "(a(b))", "/[]a]/", "/[^]a(]/", "/\\(/", "/[[:alpha:])]/", "/[[:]/", "/\\Q(\\E/", "/(?#()a/", "~(?<n>a)|\\[~u", "/a # (\n/x", "/[\\]]/", "/é/u", "/a/n", "/a]/"] {
            assert_eq!(regex(good), None, "{good}");
        }
        for bad in ["", "abc", "/abc", "/a/e", "/a/b/", "/(a/", "/a)/", "/[a/", "(a", "/[[:alpha:]/", "/(a[)]/"] {
            assert!(regex(bad).is_some(), "{bad}");
        }
    }
}
