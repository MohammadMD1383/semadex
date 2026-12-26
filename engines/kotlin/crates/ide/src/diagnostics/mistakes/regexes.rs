//! semadex: whether `java.util.regex.Pattern` takes a text. It only says no to
//! what it certainly throws on: brackets that don't match, a repetition with
//! nothing to repeat, an unknown escape.

/// Checks a pattern compiled without `COMMENTS` and `LITERAL`.
pub(super) fn check(pattern: &str) -> Result<(), String> {
    let chars: Vec<char> = pattern.chars().collect();
    // With `(?x)` white space and comments don't count.
    if inline_comments(&chars) {
        return Ok(());
    }
    let mut depth = 0usize;
    // Whether a repetition may follow, and whether one was just read.
    let mut repeatable = false;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                let next = *chars.get(i + 1).ok_or("it ends with a single `\\`")?;
                if next == 'Q' {
                    let end = (i + 2..chars.len())
                        .find(|&at| chars[at] == '\\' && chars.get(at + 1) == Some(&'E'));
                    i = end.map_or(chars.len(), |at| at + 2);
                    repeatable = true;
                    continue;
                }
                if next.is_ascii_alphabetic() && !"tnrfaedDsSwWbBAGZzhHvVRXkpPxucNE".contains(next)
                {
                    return Err(format!("`\\{next}` means nothing"));
                }
                i += 2;
                if matches!(next, 'p' | 'P' | 'k' | 'x' | 'N')
                    && matches!(chars.get(i), Some('{' | '<'))
                {
                    let close = if chars[i] == '{' { '}' } else { '>' };
                    let end = (i..chars.len()).find(|&at| chars[at] == close);
                    i = end.ok_or(format!("`{close}` is missing"))? + 1;
                } else if next == 'c' {
                    i += 1;
                }
                repeatable = true;
            }
            '[' => {
                i = class_end(&chars, i)?;
                repeatable = true;
            }
            '(' => {
                depth += 1;
                i += 1;
                repeatable = false;
                if chars.get(i) == Some(&'?') {
                    i += 1;
                    let named =
                        chars.get(i) == Some(&'<') && !matches!(chars.get(i + 1), Some('=' | '!'));
                    if named {
                        let end = (i..chars.len()).find(|&at| chars[at] == '>');
                        i = end.ok_or("the name of a group has no end")? + 1;
                    } else {
                        while i < chars.len() && (chars[i].is_ascii_alphabetic() || chars[i] == '-')
                        {
                            i += 1;
                        }
                        while matches!(chars.get(i), Some(':' | '=' | '!' | '>' | '<')) {
                            i += 1;
                            // What comes after `(?:` belongs to the group.
                            if chars[i - 1] != '<' {
                                break;
                            }
                        }
                    }
                }
            }
            ')' => {
                if depth == 0 {
                    return Err("a `)` has no `(`".to_owned());
                }
                depth -= 1;
                i += 1;
                repeatable = true;
            }
            c @ ('*' | '+' | '?') => {
                if !repeatable {
                    return Err(format!("nothing comes before `{c}` to repeat"));
                }
                i += 1;
                if matches!(chars.get(i), Some('?' | '+')) {
                    i += 1;
                }
                // Java takes `a{2}{3}` but not `a**`.
                repeatable = false;
                if matches!(chars.get(i), Some('*' | '+' | '?')) {
                    return Err(format!("nothing comes before `{}` to repeat", chars[i]));
                }
                if chars.get(i) == Some(&'{') {
                    return Ok(());
                }
            }
            '{' => {
                if !repeatable {
                    // Android and older versions differ here.
                    return Ok(());
                }
                let end = (i..chars.len())
                    .find(|&at| chars[at] == '}')
                    .ok_or("a `{` has no `}`")?;
                let inside: String = chars[i + 1..end].iter().collect();
                let mut parts = inside.splitn(2, ',');
                let is_number =
                    |it: &str| !it.is_empty() && it.chars().all(|it| it.is_ascii_digit());
                let low = parts.next().unwrap_or_default();
                let high = parts.next();
                if !is_number(low) || high.is_some_and(|it| !it.is_empty() && !is_number(it)) {
                    return Err(format!(
                        "`{{{inside}}}` is not a number of repetitions; write `\\{{` for the character"
                    ));
                }
                if let (Ok(low), Some(Ok(high))) = (
                    low.parse::<u32>(),
                    high.filter(|it| !it.is_empty()).map(str::parse::<u32>),
                ) {
                    if high < low {
                        return Err(format!("`{{{inside}}}` ends below its start"));
                    }
                }
                i = end + 1;
                if matches!(chars.get(i), Some('?' | '+')) {
                    i += 1;
                }
                repeatable = true;
            }
            '|' => {
                i += 1;
                repeatable = false;
            }
            '^' => {
                i += 1;
                // `^*` is taken by some versions.
                repeatable = true;
            }
            _ => {
                i += 1;
                repeatable = true;
            }
        }
    }
    if depth > 0 {
        return Err("a `(` has no `)`".to_owned());
    }
    Ok(())
}

fn inline_comments(chars: &[char]) -> bool {
    chars.windows(3).enumerate().any(|(at, it)| {
        it[0] == '('
            && it[1] == '?'
            && chars[at + 2..]
                .iter()
                .take_while(|it| it.is_ascii_alphabetic() || **it == '-')
                .any(|it| *it == 'x')
    })
}

/// Where the character class that starts at `at` ends.
fn class_end(chars: &[char], at: usize) -> Result<usize, String> {
    let mut i = at + 1;
    if chars.get(i) == Some(&'^') {
        i += 1;
    }
    // Java takes `[]a]` as a class with `]` in it.
    if chars.get(i) == Some(&']') {
        i += 1;
    }
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                if chars.get(i + 1) == Some(&'Q') {
                    let end = (i + 2..chars.len())
                        .find(|&at| chars[at] == '\\' && chars.get(at + 1) == Some(&'E'));
                    i = end.map_or(chars.len(), |at| at + 2);
                } else {
                    i += 2;
                }
            }
            '[' => i = class_end(chars, i)?,
            ']' => return Ok(i + 1),
            low if chars.get(i + 1) == Some(&'-')
                && !matches!(chars.get(i + 2), None | Some(']' | '[' | '\\' | '&')) =>
            {
                let high = chars[i + 2];
                if high < low {
                    return Err(format!("the range `{low}-{high}` ends below its start"));
                }
                i += 3;
            }
            _ => i += 1,
        }
    }
    Err("a `[` has no `]`".to_owned())
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn what_java_takes_is_right() {
        for pattern in [
            "",
            "a*",
            "a+?",
            "a{2}",
            "a{2,}",
            "a{2,3}+",
            "(?:a|b)*",
            "(?<name>a)\\k<name>",
            "(?<=a)b",
            "(?<!a)b",
            "(?i)a",
            "(?s:.)",
            "[a-z&&[^x]]",
            "[]a]",
            "[^]]",
            "\\Q(((\\E+",
            "\\p{L}+",
            "\\x{1F600}",
            "\\cA",
            "[\\w.-]+",
            "(?!a).*",
            "^*",
            "|a",
            "()",
            "(|a)",
            "a|",
            "\\R",
            "[+*]",
            "[(]",
            "\\\\",
            "(?x) a # (",
            "$",
            "^\\s*$",
            "(?>a+)b",
            "\\N{LATIN SMALL LETTER A}",
            "}",
            "]",
            "a}",
            "(?m)^",
            "(?-i)a",
            "[a-]",
            "[-a]",
            "[\\d-z]",
        ] {
            assert_eq!(check(pattern), Ok(()), "{pattern}");
        }
    }

    #[test]
    fn what_java_throws_on_is_told() {
        for pattern in [
            "(a", "a)", "[a", "*a", "+", "?", "a**", "a|*", "(*a)", "\\y", "\\", "a{x}", "a{3,2}",
            "[z-a]", "(?<name", "\\p{L", "a{1", "[a[b]",
        ] {
            assert!(check(pattern).is_err(), "{pattern}");
        }
    }
}
