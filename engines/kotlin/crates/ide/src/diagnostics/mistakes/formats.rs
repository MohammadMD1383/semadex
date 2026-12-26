//! What `java.util.Formatter` and date patterns make of a text.

/// A `%…` that takes a value.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Placeholder {
    /// Which value, from 0.
    pub index: usize,
    pub conversion: char,
}

/// The placeholders of a format, or what is wrong with it.
pub(super) fn placeholders(format: &str) -> Result<Vec<Placeholder>, String> {
    let chars: Vec<char> = format.chars().collect();
    let mut found = Vec::new();
    let mut ordinary = 0;
    let mut last = None;
    let mut at = 0;
    let digits = |at: &mut usize| {
        let start = *at;
        while chars.get(*at).is_some_and(char::is_ascii_digit) {
            *at += 1;
        }
        chars[start..*at].iter().collect::<String>()
    };
    while at < chars.len() {
        at += 1;
        if chars[at - 1] != '%' {
            continue;
        }
        let start = at;
        let number = digits(&mut at);
        let mut index = None;
        if chars.get(at) == Some(&'$') && !number.is_empty() {
            index = Some(number.parse::<usize>().ok().and_then(|n| n.checked_sub(1)));
            at += 1;
        } else {
            at = start;
        }
        let mut same_again = false;
        while let Some(flag) = chars.get(at).filter(|c| "-#+ 0,(<".contains(**c)) {
            same_again |= *flag == '<';
            at += 1;
        }
        digits(&mut at);
        if chars.get(at) == Some(&'.') {
            at += 1;
            if digits(&mut at).is_empty() {
                return Err("a `.` in this format has no number behind it".to_owned());
            }
        }
        let Some(&conversion) = chars.get(at) else {
            return Err("this format ends within a `%`; a percent sign is `%%`".to_owned());
        };
        at += 1;
        if !"bBhHsScCdoxXeEfgGaAtT%n".contains(conversion) {
            return Err(format!(
                "`%{conversion}` is no format; a percent sign is `%%`"
            ));
        }
        if matches!(conversion, 't' | 'T') {
            at += 1;
        }
        if matches!(conversion, '%' | 'n') {
            continue;
        }
        let index = match index {
            Some(index) => index,
            None if same_again => last,
            None => {
                ordinary += 1;
                Some(ordinary - 1)
            }
        };
        let index = index.ok_or("this format asks for a value before the first")?;
        last = Some(index);
        found.push(Placeholder { index, conversion });
    }
    Ok(found)
}

/// Whether the conversion throws on a value of the class.
pub(super) fn refuses(conversion: char, class: &str) -> bool {
    let is_whole = matches!(
        class,
        "kotlin.Int" | "kotlin.Long" | "kotlin.Short" | "kotlin.Byte" | "java.math.BigInteger"
    );
    let is_fraction = matches!(
        class,
        "kotlin.Double" | "kotlin.Float" | "java.math.BigDecimal"
    );
    let is_other = matches!(class, "kotlin.String" | "kotlin.Boolean");
    match conversion {
        'd' | 'o' | 'x' | 'X' => is_other || is_fraction || class == "kotlin.Char",
        'e' | 'E' | 'f' | 'g' | 'G' | 'a' | 'A' => is_other || is_whole || class == "kotlin.Char",
        'c' | 'C' => is_other || is_fraction,
        _ => false,
    }
}

/// What is wrong with the letters of a date pattern.
pub(super) fn wrong_date_letter(pattern: &str) -> Option<&'static str> {
    // What is in quotes is text.
    let letters: String = pattern.split('\'').step_by(2).collect::<Vec<_>>().join(" ");
    let has = |letter: char| letters.contains(letter);
    let mut months = 0;
    let mut before = ' ';
    for c in letters.chars() {
        months += usize::from(c == 'M' && before != 'M');
        before = c;
    }
    let of_week = ['w', 'W', 'e', 'u'].into_iter().any(has);
    let has_hour = ['H', 'h', 'K', 'k'].into_iter().any(has);
    if has('Y') && !of_week && ['M', 'd', 'L'].into_iter().any(has) {
        return Some("`Y` is the year of the week, which differs around New Year; the year is `y`");
    }
    if has('D') && has('M') {
        return Some("`D` is the day of the year; the day of the month is `d`");
    }
    let is_date = has('d') && (has('y') || has('u'));
    if has('m') && is_date && !has_hour && !has('s') && !has('M') {
        return Some("`m` is the minute; the month is `M`");
    }
    (has_hour && !has('m') && months > 1).then_some("`M` is the month; the minute is `m`")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_count_as_java_counts_them() {
        let indices = |format: &str| -> Vec<usize> {
            let found = placeholders(format).unwrap();
            found.into_iter().map(|one| one.index).collect()
        };
        assert_eq!(indices("%s and %d%n100%%"), [0, 1]);
        assert_eq!(indices("%2$s %1$s %<s"), [1, 0, 0]);
        assert_eq!(indices("%-10.3f|%08X|%,d"), [0, 1, 2]);
        assert_eq!(indices("%tY-%<tm"), [0, 0]);
        assert!(placeholders("%q").is_err());
        assert!(placeholders("50%").is_err());
        assert!(placeholders("%<s").is_err());
    }

    #[test]
    fn letters_of_dates() {
        for right in [
            "yyyy-MM-dd'T'HH:mm:ss",
            "HH:mm",
            "YYYY-'W'ww",
            "dd 'DAY' MM",
            "D",
            "mm:ss",
        ] {
            assert_eq!(wrong_date_letter(right), None, "{right}");
        }
        for wrong in ["YYYY-MM-dd", "yyyy-MM-DD", "yyyy-mm-dd", "yyyy-MM-dd HH:MM"] {
            assert!(wrong_date_letter(wrong).is_some(), "{wrong}");
        }
    }
}
