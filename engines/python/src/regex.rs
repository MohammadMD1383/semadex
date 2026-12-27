//! Regular expressions as Python's `re` reads them, to name what it refuses. It follows
//! `re/_parser.py`, message by message.

use std::collections::HashMap;

/// As many repeats as one can ask for.
const MANY: u64 = u32::MAX as u64;

/// Not an error: the pattern has to be read again as a verbose one.
const VERBOSE: &str = "verbose";

/// What replacements can name: the number of groups with that of the whole, and the names.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Groups {
    pub count: usize,
    pub names: HashMap<String, usize>,
}

#[derive(Clone, Copy)]
pub struct Dialect {
    pub is_bytes: bool,
    /// `re.VERBOSE`: spaces and comments don't count.
    pub is_verbose: bool,
    /// The minor version of Python 3.
    pub version: u8,
}

/// Reads a pattern. What is wrong comes as Python says it.
pub fn read(pattern: &str, dialect: Dialect) -> Result<Groups, String> {
    let mut p = Parser {
        text: Text::new(pattern)?,
        dialect,
        names: HashMap::new(),
        widths: vec![None],
        behind: None,
        asked: Vec::new(),
    };
    if let Err(why) = p.branches(dialect.is_verbose, true) {
        // `(?x)` counts for all of it.
        return if why == VERBOSE { read(pattern, Dialect { is_verbose: true, ..dialect }) } else { Err(why) };
    }
    if p.text.next.is_some() {
        return Err("unbalanced parenthesis".into());
    }
    if let Some(n) = p.asked.iter().find(|n| **n >= p.widths.len()) {
        return Err(format!("invalid group reference {n}"));
    }
    Ok(Groups { count: p.widths.len(), names: p.names })
}

/// Reads what `re.sub` puts in, for a pattern with these groups.
pub fn read_replacement(template: &str, groups: &Groups) -> Result<(), String> {
    let mut t = Text::new(template)?;
    while let Some(this) = t.get() {
        let Some(c) = this.strip_prefix('\\').and_then(|c| c.chars().next()) else { continue };
        match c {
            'g' => {
                if !t.takes("<") {
                    return Err("missing <".into());
                }
                let name = t.until('>', "group name")?;
                if let Ok(n) = name.parse::<usize>() {
                    if n >= groups.count {
                        return Err(format!("invalid group reference {n}"));
                    }
                } else if !is_identifier(&name) {
                    return Err(format!("bad character in group name '{name}'"));
                } else if !groups.names.contains_key(&name) {
                    return Err(format!("unknown group name '{name}'"));
                }
            }
            '0' => _ = t.while_in(2, "01234567"),
            '1'..='9' => {
                let mut digits = c.to_string();
                if t.next_in("0123456789") {
                    digits += &t.get().unwrap_or_default();
                    if digits.chars().all(|c| "01234567".contains(c)) && t.next_in("01234567") {
                        digits += &t.get().unwrap_or_default();
                        if u32::from_str_radix(&digits, 8).unwrap_or(0) > 0o377 {
                            return Err(format!("octal escape value \\{digits} outside of range 0-0o377"));
                        }
                        continue;
                    }
                }
                if digits.parse::<usize>().is_ok_and(|n| n >= groups.count) {
                    return Err(format!("invalid group reference {digits}"));
                }
            }
            c if "abfnrtv\\".contains(c) => {}
            c if c.is_ascii_alphabetic() => return Err(format!("bad escape \\{c}")),
            _ => {}
        }
    }
    Ok(())
}

fn is_identifier(name: &str) -> bool {
    let mut all = name.chars();
    all.next().is_some_and(|c| c == '_' || c.is_alphabetic()) && all.all(|c| c == '_' || c.is_alphanumeric())
}

/// The text in pieces of one character, or of a backslash and one.
struct Text {
    all: Vec<char>,
    at: usize,
    next: Option<String>,
}

impl Text {
    fn new(text: &str) -> Result<Self, String> {
        let mut t = Self { all: text.chars().collect(), at: 0, next: None };
        t.step()?;
        // So that no step after it can fail.
        let mut at = 0;
        while at < t.all.len() {
            if t.all[at] == '\\' {
                at += 1;
                if at == t.all.len() {
                    return Err("bad escape (end of pattern)".into());
                }
            }
            at += 1;
        }
        Ok(t)
    }

    fn step(&mut self) -> Result<(), String> {
        let Some(c) = self.all.get(self.at) else {
            self.next = None;
            return Ok(());
        };
        let mut piece = c.to_string();
        self.at += 1;
        if *c == '\\' {
            piece.push(*self.all.get(self.at).ok_or("bad escape (end of pattern)")?);
            self.at += 1;
        }
        self.next = Some(piece);
        Ok(())
    }

    fn get(&mut self) -> Option<String> {
        let this = self.next.take();
        _ = self.step();
        this
    }

    fn takes(&mut self, piece: &str) -> bool {
        let is_it = self.next.as_deref() == Some(piece);
        if is_it {
            self.get();
        }
        is_it
    }

    fn next_in(&self, set: &str) -> bool {
        self.next.as_deref().is_some_and(|n| set.contains(n))
    }

    fn while_in(&mut self, most: usize, set: &str) -> String {
        let mut out = String::new();
        while out.len() < most && self.next_in(set) {
            out += &self.get().unwrap_or_default();
        }
        out
    }

    fn until(&mut self, end: char, what: &str) -> Result<String, String> {
        let mut out = String::new();
        loop {
            match self.get() {
                None if out.is_empty() => return Err(format!("missing {what}")),
                None => return Err(format!("missing {end}, unterminated name")),
                Some(c) if c == end.to_string() => return if out.is_empty() { Err(format!("missing {what}")) } else { Ok(out) },
                Some(c) => out += &c,
            }
        }
    }

    fn place(&self) -> (usize, Option<String>) {
        (self.at, self.next.clone())
    }

    fn back_to(&mut self, (at, next): (usize, Option<String>)) {
        self.at = at;
        self.next = next;
    }
}

/// The fewest and most characters that a part takes.
type Width = (u64, u64);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `^`, `\b`: a place, not a character.
    Place,
    Repeat,
    Other,
}

struct Parser {
    text: Text,
    dialect: Dialect,
    names: HashMap<String, usize>,
    /// By number; none while the group is open.
    widths: Vec<Option<Width>>,
    /// The number of groups at the start of the look-behind around this.
    behind: Option<usize>,
    /// Groups that conditions ask for.
    asked: Vec<usize>,
}

const HEX: &str = "0123456789abcdefABCDEF";
const OCTAL: &str = "01234567";
const DIGITS: &str = "0123456789";

impl Parser {
    fn branches(&mut self, verbose: bool, is_outermost: bool) -> Result<Width, String> {
        let mut width: Option<Width> = None;
        let mut is_first = true;
        loop {
            let (lo, hi) = self.items(verbose, is_outermost && is_first)?;
            is_first = false;
            width = Some(width.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))));
            if !self.text.takes("|") {
                return Ok(width.unwrap_or_default());
            }
        }
    }

    fn items(&mut self, verbose: bool, is_first: bool) -> Result<Width, String> {
        let mut all: Vec<(Kind, Width)> = Vec::new();
        while let Some(this) = self.text.next.clone() {
            if this == "|" || this == ")" {
                break;
            }
            self.text.get();
            if verbose {
                if this.chars().all(|c| " \t\n\r\u{b}\u{c}".contains(c)) {
                    continue;
                }
                if this == "#" {
                    while self.text.get().is_some_and(|c| c != "\n") {}
                    continue;
                }
            }
            match this.as_str() {
                e if e.starts_with('\\') => {
                    let one = self.escape(e)?;
                    all.push(one);
                }
                "[" => {
                    self.set()?;
                    all.push((Kind::Other, (1, 1)));
                }
                "*" | "+" | "?" | "{" => {
                    let (min, max) = match this.as_str() {
                        "*" => (0, MANY),
                        "+" => (1, MANY),
                        "?" => (0, 1),
                        _ => {
                            if self.text.next.as_deref() == Some("}") {
                                all.push((Kind::Other, (1, 1)));
                                continue;
                            }
                            let here = self.text.place();
                            let lo = self.text.while_in(usize::MAX, DIGITS);
                            let hi = if self.text.takes(",") { self.text.while_in(usize::MAX, DIGITS) } else { lo.clone() };
                            if !self.text.takes("}") {
                                self.text.back_to(here);
                                all.push((Kind::Other, (1, 1)));
                                continue;
                            }
                            let number = |n: &str, or: u64| if n.is_empty() { Ok(or) } else { n.parse::<u64>().ok().filter(|n| *n < MANY).ok_or("the repetition number is too large") };
                            let (min, max) = (number(&lo, 0)?, number(&hi, MANY)?);
                            if max < min {
                                return Err("min repeat greater than max repeat".into());
                            }
                            (min, max)
                        }
                    };
                    let Some((kind, (lo, hi))) = all.pop() else { return Err("nothing to repeat".into()) };
                    match kind {
                        Kind::Place => return Err("nothing to repeat".into()),
                        Kind::Repeat => return Err("multiple repeat".into()),
                        Kind::Other => {}
                    }
                    if !self.text.takes("?") && self.dialect.version >= 11 {
                        self.text.takes("+");
                    }
                    all.push((Kind::Repeat, (lo.saturating_mul(min).min(MANY), hi.saturating_mul(max).min(MANY))));
                }
                "(" => match self.group(verbose, is_first && all.is_empty())? {
                    Group::Nothing => {}
                    Group::Is(kind, width) => all.push((kind, width)),
                },
                "^" | "$" => all.push((Kind::Place, (0, 0))),
                _ => all.push((Kind::Other, (1, 1))),
            }
        }
        Ok(all.iter().fold((0, 0), |(a, b), (_, (lo, hi))| ((a + lo).min(MANY), (b + hi).min(MANY))))
    }

    fn group(&mut self, verbose: bool, is_start: bool) -> Result<Group, String> {
        let mut name = None;
        let mut is_kept = true;
        let mut verbose = verbose;
        let end = "unexpected end of pattern";
        if self.text.takes("?") {
            let c = self.text.get().ok_or(end)?;
            match c.as_str() {
                "P" => {
                    if self.text.takes("<") {
                        let n = self.text.until('>', "group name")?;
                        self.is_name(&n)?;
                        name = Some(n);
                    } else if self.text.takes("=") {
                        let n = self.text.until(')', "group name")?;
                        self.is_name(&n)?;
                        let id = *self.names.get(&n).ok_or_else(|| format!("unknown group name '{n}'"))?;
                        return Ok(Group::Is(Kind::Other, self.earlier(id)?));
                    } else {
                        let c = self.text.get().ok_or(end)?;
                        return Err(format!("unknown extension ?P{c}"));
                    }
                }
                ":" => is_kept = false,
                "#" => loop {
                    match self.text.get() {
                        None => return Err("missing ), unterminated comment".into()),
                        Some(c) if c == ")" => return Ok(Group::Nothing),
                        _ => {}
                    }
                },
                "=" | "!" | "<" => {
                    let mut is_behind = false;
                    if c == "<" {
                        let c = self.text.get().ok_or(end)?;
                        if c != "=" && c != "!" {
                            return Err(format!("unknown extension ?<{c}"));
                        }
                        is_behind = true;
                    }
                    let before = self.behind;
                    if is_behind && before.is_none() {
                        self.behind = Some(self.widths.len());
                    }
                    let (lo, hi) = self.branches(verbose, false)?;
                    if is_behind {
                        self.behind = before;
                    }
                    self.close()?;
                    if is_behind && lo != hi {
                        return Err("look-behind requires fixed-width pattern".into());
                    }
                    return Ok(Group::Is(Kind::Other, (0, 0)));
                }
                "(" => {
                    let n = self.text.until(')', "group name")?;
                    let id = if is_identifier(&n) {
                        *self.names.get(&n).ok_or_else(|| format!("unknown group name '{n}'"))?
                    } else {
                        n.parse::<usize>().map_err(|_| format!("bad character in group name '{n}'"))?
                    };
                    if id == 0 {
                        return Err("bad group number".into());
                    }
                    self.asked.push(id);
                    if self.behind.is_some_and(|b| id >= b) {
                        return Err("cannot refer to group defined in the same lookbehind subpattern".into());
                    }
                    let yes = self.items(verbose, false)?;
                    let mut width = (0, yes.1);
                    if self.text.takes("|") {
                        let no = self.items(verbose, false)?;
                        if self.text.next.as_deref() == Some("|") {
                            return Err("conditional backref with more than two branches".into());
                        }
                        width = (yes.0.min(no.0), yes.1.max(no.1));
                    }
                    self.close()?;
                    return Ok(Group::Is(Kind::Other, width));
                }
                ">" if self.dialect.version >= 11 => is_kept = false,
                c if "iLmsxau-".contains(c) => match self.flags(c, verbose, is_start)? {
                    None => {
                        if !is_start && self.dialect.version >= 11 {
                            return Err("global flags not at the start of the expression".into());
                        }
                        return Ok(Group::Nothing);
                    }
                    Some((on, off)) => {
                        is_kept = false;
                        verbose = (verbose || on.contains('x')) && !off.contains('x');
                    }
                },
                c => return Err(format!("unknown extension ?{c}")),
            }
        }
        let id = self.widths.len();
        if is_kept {
            if let Some(n) = name {
                if let Some(old) = self.names.get(&n) {
                    return Err(format!("redefinition of group name '{n}' as group {id}; was group {old}"));
                }
                self.names.insert(n, id);
            }
            self.widths.push(None);
        }
        let width = self.branches(verbose, false)?;
        self.close()?;
        if is_kept {
            self.widths[id] = Some(width);
        }
        Ok(Group::Is(Kind::Other, width))
    }

    fn close(&mut self) -> Result<(), String> {
        if self.text.takes(")") { Ok(()) } else { Err("missing ), unterminated subpattern".into()) }
    }

    fn is_name(&self, name: &str) -> Result<(), String> {
        let is_ascii = !self.dialect.is_bytes || self.dialect.version < 12 || name.is_ascii();
        if is_identifier(name) && is_ascii { Ok(()) } else { Err(format!("bad character in group name '{name}'")) }
    }

    /// The width of a group that something refers to.
    fn earlier(&self, id: usize) -> Result<Width, String> {
        let Some(width) = self.widths.get(id).copied().flatten() else { return Err("cannot refer to an open group".into()) };
        if self.behind.is_some_and(|b| id >= b) {
            return Err("cannot refer to group defined in the same lookbehind subpattern".into());
        }
        Ok(width)
    }

    /// Those that a part turns on and off, or none for `(?i)`, which is about all of it.
    fn flags(&mut self, first: &str, is_verbose: bool, is_start: bool) -> Result<Option<(String, String)>, String> {
        let (mut on, mut off) = (String::new(), String::new());
        let mut c = first.to_string();
        let is_flag = |c: &str| "iLmsxau".contains(c);
        let is_letter = |c: &str| c.chars().all(char::is_alphabetic);
        if c != "-" {
            loop {
                on += &c;
                if self.dialect.is_bytes && c == "u" {
                    return Err("bad inline flags: cannot use 'u' flag with a bytes pattern".into());
                }
                if !self.dialect.is_bytes && c == "L" {
                    return Err("bad inline flags: cannot use 'L' flag with a str pattern".into());
                }
                if on.chars().filter(|c| "aLu".contains(*c)).collect::<std::collections::HashSet<_>>().len() > 1 {
                    return Err("bad inline flags: flags 'a', 'u' and 'L' are incompatible".into());
                }
                c = self.text.get().ok_or("missing -, : or )")?;
                if [")", "-", ":"].contains(&c.as_str()) {
                    break;
                }
                if !is_flag(&c) {
                    return Err(if is_letter(&c) { "unknown flag" } else { "missing -, : or )" }.into());
                }
            }
        }
        if c == ")" {
            if on.contains('x') && !is_verbose && (is_start || self.dialect.version < 11) {
                return Err(VERBOSE.into());
            }
            return Ok(None);
        }
        if c == "-" {
            c = self.text.get().ok_or("missing flag")?;
            if !is_flag(&c) {
                return Err(if is_letter(&c) { "unknown flag" } else { "missing flag" }.into());
            }
            loop {
                off += &c;
                if "aLu".contains(&c) {
                    return Err("bad inline flags: cannot turn off flags 'a', 'u' and 'L'".into());
                }
                c = self.text.get().ok_or("missing :")?;
                if c == ":" {
                    break;
                }
                if !is_flag(&c) {
                    return Err(if is_letter(&c) { "unknown flag" } else { "missing :" }.into());
                }
            }
        }
        if on.chars().any(|c| off.contains(c)) {
            return Err("bad inline flags: flag turned on and off".into());
        }
        Ok(Some((on, off)))
    }

    fn escape(&mut self, escape: &str) -> Result<(Kind, Width), String> {
        let one = Ok((Kind::Other, (1, 1)));
        let c = escape.chars().nth(1).unwrap_or('\\');
        match c {
            'A' | 'b' | 'B' | 'Z' => Ok((Kind::Place, (0, 0))),
            'z' if self.dialect.version >= 14 => Ok((Kind::Place, (0, 0))),
            'd' | 'D' | 's' | 'S' | 'w' | 'W' | 'a' | 'f' | 'n' | 'r' | 't' | 'v' | '\\' => one,
            'x' | 'u' | 'U' | 'N' => self.code(c).map(|_| (Kind::Other, (1, 1))),
            '0' => {
                self.text.while_in(2, OCTAL);
                one
            }
            '1'..='9' => {
                let mut digits = c.to_string();
                if self.text.next_in(DIGITS) {
                    digits += &self.text.get().unwrap_or_default();
                    if digits.chars().all(|c| OCTAL.contains(c)) && self.text.next_in(OCTAL) {
                        digits += &self.text.get().unwrap_or_default();
                        return octal(&digits).map(|_| (Kind::Other, (1, 1)));
                    }
                }
                let id: usize = digits.parse().unwrap_or(usize::MAX);
                if id >= self.widths.len() {
                    return Err(format!("invalid group reference {digits}"));
                }
                Ok((Kind::Other, self.earlier(id)?))
            }
            c if c.is_ascii_alphabetic() => Err(format!("bad escape \\{c}")),
            _ => one,
        }
    }

    /// `\x41`, `\u0041`, `\N{DIGIT ONE}`: the number, where that is known.
    fn code(&mut self, c: char) -> Result<Option<u32>, String> {
        let length = match c {
            'x' => 2,
            'u' if !self.dialect.is_bytes => 4,
            'U' if !self.dialect.is_bytes => 8,
            'N' if !self.dialect.is_bytes => {
                if !self.text.takes("{") {
                    return Err("missing {".into());
                }
                return self.text.until('}', "character name").map(|_| None);
            }
            _ => return Err(format!("bad escape \\{c}")),
        };
        let digits = self.text.while_in(length, HEX);
        if digits.len() != length {
            return Err(format!("incomplete escape \\{c}{digits}"));
        }
        let code = u32::from_str_radix(&digits, 16).unwrap_or(0);
        if code > 0x10_FFFF { Err(format!("bad escape \\{c}{digits}")) } else { Ok(Some(code)) }
    }

    /// What stands between `[` and `]`.
    fn set(&mut self) -> Result<(), String> {
        let open = "unterminated character set";
        self.text.takes("^");
        let mut is_first = true;
        loop {
            let this = self.text.get().ok_or(open)?;
            if this == "]" && !is_first {
                return Ok(());
            }
            is_first = false;
            let from = self.member(&this)?;
            if self.text.takes("-") {
                let that = self.text.get().ok_or(open)?;
                if that == "]" {
                    return Ok(());
                }
                let to = self.member(&that)?;
                match (from, to) {
                    (Member::Class, _) | (_, Member::Class) => return Err(format!("bad character range {this}-{that}")),
                    (Member::One(Some(a)), Member::One(Some(b))) if b < a => return Err(format!("bad character range {this}-{that}")),
                    _ => {}
                }
            }
        }
    }

    fn member(&mut self, piece: &str) -> Result<Member, String> {
        let Some(c) = piece.strip_prefix('\\').and_then(|c| c.chars().next()) else {
            return Ok(Member::One(piece.chars().next().map(u32::from)));
        };
        Ok(match c {
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => Member::Class,
            'a' => Member::One(Some(7)),
            'b' => Member::One(Some(8)),
            'f' => Member::One(Some(12)),
            'n' => Member::One(Some(10)),
            'r' => Member::One(Some(13)),
            't' => Member::One(Some(9)),
            'v' => Member::One(Some(11)),
            'x' | 'u' | 'U' | 'N' => Member::One(self.code(c)?),
            '0'..='7' => {
                let digits = c.to_string() + &self.text.while_in(2, OCTAL);
                Member::One(Some(octal(&digits)?))
            }
            c if c.is_ascii_alphanumeric() => return Err(format!("bad escape \\{c}")),
            c => Member::One(Some(u32::from(c))),
        })
    }
}

fn octal(digits: &str) -> Result<u32, String> {
    let code = u32::from_str_radix(digits, 8).unwrap_or(0);
    if code > 0o377 { Err(format!("octal escape value \\{digits} outside of range 0-0o377")) } else { Ok(code) }
}

enum Member {
    /// `\d`.
    Class,
    One(Option<u32>),
}

enum Group {
    /// A comment, or flags for all.
    Nothing,
    Is(Kind, Width),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prints what is wrong with each line of the file that `SEMADEX_PATTERNS` names, for a comparison with Python.
    #[test]
    fn as_python_reads_them() {
        let Ok(file) = std::env::var("SEMADEX_PATTERNS") else { return };
        let version = std::env::var("SEMADEX_VERSION").ok().and_then(|v| v.parse().ok()).unwrap_or(13);
        let patterns: Vec<String> = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let said: Vec<Option<String>> = patterns.iter().map(|p| read(p, Dialect { is_bytes: false, is_verbose: false, version }).err()).collect();
        std::fs::write(file + ".said", serde_json::to_string(&said).unwrap()).unwrap();
    }

    #[test]
    fn names_what_python_refuses() {
        let wrong = |p: &str| read(p, Dialect { is_bytes: false, is_verbose: false, version: 12 }).err().unwrap_or_default();
        for (pattern, why) in [
            ("(a", "missing ), unterminated subpattern"),
            ("a)", "unbalanced parenthesis"),
            ("[a", "unterminated character set"),
            ("*a", "nothing to repeat"),
            ("a**", "multiple repeat"),
            ("a{3,2}", "min repeat greater than max repeat"),
            (r"\q", r"bad escape \q"),
            ("a\\", "bad escape (end of pattern)"),
            (r"(a)\2", "invalid group reference 2"),
            ("(?<=a+)b", "look-behind requires fixed-width pattern"),
            ("(?P<a>x)(?P<a>y)", "redefinition of group name 'a' as group 2; was group 1"),
            ("[z-a]", "bad character range z-a"),
            (r"[\w-a]", r"bad character range \w-a"),
            ("(?<a>x)", "unknown extension ?<a"),
            ("a(?i)b", "global flags not at the start of the expression"),
        ] {
            assert_eq!(wrong(pattern), why, "{pattern}");
        }
        for pattern in ["", "a{,3}", "a{", "x{a}", "[]a]", "[^]a]", "(?x) ( a # (\n )", r"(?P<q>['x]).*?(?P=q)", "(?<=a|b)c", "(?i:a)(?-i:b)", "(a)?(?(1)b|c)", r"[\w-]", "a++", "(?>a)", r"\101\0", r"[\]-a]", "$^"] {
            assert_eq!(wrong(pattern), "", "{pattern}");
        }
        let groups = read("(a)(?P<b>c)", Dialect { is_bytes: false, is_verbose: false, version: 12 }).unwrap();
        let wrong = |t: &str| read_replacement(t, &groups).err().unwrap_or_default();
        assert_eq!([r"\1\2\g<b>\g<0>\n\.", r"\3", r"\g<c>", r"\q", r"\g"].map(wrong), ["", "invalid group reference 3", "unknown group name 'c'", r"bad escape \q", "missing <"]);
    }
}
