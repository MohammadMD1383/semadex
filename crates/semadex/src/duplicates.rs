//! Code that repeats, in one file or across files, also with other names in it.
//!
//! Files are read as words, texts, numbers and signs, which is alike enough in all languages. Two places repeat
//! each other when they differ only in names, one for one, and in constants, and not in many of them.

use crate::error::{Error, Result};
use crate::history;
use crate::session;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::ops::Range;
use std::path::{Path, PathBuf};

/// What is shorter than this repeats by chance, or isn't worth a function.
const TOKENS: usize = 75;
const LINES: usize = 5;
/// Of what repeats all over the project, each place is compared with so many before it.
const COMPARED: usize = 8;
/// So many places of a group and names of a place are shown; the data has all.
const LISTED: usize = 10;
const NAMED: usize = 4;

/// Words that say what code does. All others are names.
const KEYWORDS: &[&str] = &[
    "abstract", "and", "as", "async", "await", "break", "case", "catch", "chan", "class", "const", "continue", "debugger", "def", "default", "defer", "del", "delete", "do", "elif", "else",
    "enum", "except", "export", "extends", "extern", "false", "final", "finally", "fn", "for", "foreach", "from", "fun", "func", "function", "global", "go", "goto", "guard", "if", "impl",
    "implements", "import", "in", "instanceof", "interface", "internal", "is", "lambda", "let", "loop", "match", "mod", "move", "mut", "namespace", "native", "new", "nil", "None", "not",
    "null", "object", "operator", "or", "override", "package", "pass", "private", "protected", "pub", "public", "raise", "range", "readonly", "ref", "return", "sealed", "select", "self",
    "static", "struct", "super", "suspend", "switch", "synchronized", "template", "this", "throw", "throws", "trait", "true", "True", "False", "try", "type", "typedef", "typeof", "union",
    "unsafe", "use", "using", "val", "var", "virtual", "void", "volatile", "when", "where", "while", "with", "yield",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Name,
    /// A text or number.
    Constant,
    /// Keywords and signs.
    Fixed,
}

#[derive(Clone, Copy)]
struct Token {
    kind: Kind,
    /// Which word it is.
    id: u32,
    line: u32,
    /// -1 closes, 1 opens.
    bracket: i8,
}

impl Token {
    fn shape(self) -> u32 {
        match self.kind {
            Kind::Name => 0,
            Kind::Constant => 1,
            Kind::Fixed => self.id + 2,
        }
    }
}

#[derive(Default)]
struct Words {
    ids: HashMap<String, u32>,
    all: Vec<String>,
}

impl Words {
    fn id(&mut self, w: &str) -> u32 {
        if let Some(i) = self.ids.get(w) {
            return *i;
        }
        let i = self.all.len() as u32;
        self.ids.insert(w.to_owned(), i);
        self.all.push(w.to_owned());
        i
    }
}

fn read(text: &str, ext: &str, words: &mut Words, keywords: &HashSet<&str>, out: &mut Vec<Token>) {
    let b = text.as_bytes();
    let hash = matches!(ext, "py" | "pyi" | "php" | "rb" | "sh");
    let (mut i, mut line, mut first) = (0, 1u32, true);
    // Inside of an `import`, up to the end of its line or its brackets.
    let mut import: Option<i32> = None;
    // The braces after it hold code, not names.
    let mut block = false;
    let letter = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    while i < b.len() {
        let (c, rest) = (b[i], &b[i..]);
        let find = |from: usize, end: &str| text.as_bytes()[from..].windows(end.len()).position(|w| w == end.as_bytes()).map_or(b.len(), |n| from + n + end.len());
        if c == b'\n' {
            (line, first) = (line + 1, true);
            if import == Some(0) {
                import = None;
            }
            i += 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let begins = std::mem::replace(&mut first, false);
        let comment = rest.starts_with(b"//") || (hash && c == b'#' && !rest.starts_with(b"#["));
        if comment {
            i += rest.iter().position(|c| *c == b'\n').unwrap_or(rest.len());
            continue;
        }
        let start = i;
        let (kind, mut bracket) = if rest.starts_with(b"/*") {
            i = find(i + 2, "*/");
            line += lines(&b[start..i]);
            first = begins;
            continue;
        } else if rest.starts_with(b"\"\"\"") || rest.starts_with(b"'''") {
            i = find(i + 3, &text[i..i + 3]);
            (Kind::Constant, 0)
        } else if c == b'\'' && ext == "rs" && rest.get(1).is_some_and(|c| letter(*c)) && rest.get(2) != Some(&b'\'') {
            // A lifetime.
            i += 1;
            (Kind::Fixed, 0)
        } else if matches!(c, b'"' | b'\'' | b'`') {
            i += 1;
            while i < b.len() && b[i] != c && (c == b'`' || b[i] != b'\n') {
                i += if b[i] == b'\\' && !(c == b'`' && ext == "go") { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            (Kind::Constant, 0)
        } else if letter(c) {
            while i < b.len() && letter(b[i]) {
                i += 1;
            }
            let w = &text[start..i];
            if begins && import.is_none() && matches!(w, "import" | "use" | "using" | "package" | "from" | "namespace" | "mod") && b.get(i) != Some(&b'(') {
                import = Some(0);
                block = matches!(w, "namespace" | "mod" | "package");
            }
            (if c.is_ascii_digit() { Kind::Constant } else if keywords.contains(w) { Kind::Fixed } else { Kind::Name }, 0)
        } else {
            i += 1;
            (Kind::Fixed, match c {
                b'(' | b'[' | b'{' => 1,
                b')' | b']' | b'}' => -1,
                _ => 0,
            })
        };
        let own = line;
        line += lines(&b[start..i]);
        if block && c == b'{' {
            import = None;
        }
        if let Some(depth) = &mut import {
            *depth += i32::from(std::mem::take(&mut bracket));
            if c == b';' {
                import = None;
            }
            continue;
        }
        out.push(Token { kind, id: words.id(text.get(start..i).unwrap_or("")), line: own, bracket });
    }
}

fn lines(b: &[u8]) -> u32 {
    b.iter().filter(|c| **c == b'\n').count() as u32
}

/// Where the two places stop to be alike: another shape, or a name that stood for another one before.
struct Pairing {
    to: HashMap<u32, u32>,
    from: HashMap<u32, u32>,
}

impl Pairing {
    fn new() -> Pairing {
        Pairing { to: HashMap::new(), from: HashMap::new() }
    }

    fn fits(&mut self, a: Token, b: Token) -> bool {
        a.kind != Kind::Name || *self.to.entry(a.id).or_insert(b.id) == b.id && *self.from.entry(b.id).or_insert(a.id) == a.id
    }
}

struct Code {
    tokens: Vec<Token>,
    /// Where the tokens of each file are.
    files: Vec<(PathBuf, Range<usize>)>,
}

impl Code {
    fn file(&self, at: usize) -> usize {
        self.files.partition_point(|f| f.1.end <= at)
    }

    /// The parts of a place in which every bracket has its other half, in whole lines and long enough.
    fn whole(&self, r: Range<usize>, least: usize) -> Vec<Range<usize>> {
        let mut open: Vec<usize> = Vec::new();
        let mut alone = Vec::new();
        for i in r.clone() {
            match self.tokens[i].bracket {
                1 => open.push(i),
                -1 if open.pop().is_none() => alone.push(i),
                _ => {}
            }
        }
        alone.extend(open);
        alone.sort_unstable();
        let mut out = Vec::new();
        let mut from = r.start;
        for end in alone.into_iter().chain([r.end]) {
            let (mut a, mut b) = (from, end);
            from = end + 1;
            let line = |i: usize| self.tokens[i].line;
            let whole_file = &self.files[self.file(r.start)].1;
            // Not from the middle of a line, nor up to it.
            if a > whole_file.start && a < b && line(a - 1) == line(a) {
                let first = line(a);
                while a < b && line(a) == first {
                    a += 1;
                }
            }
            if b < whole_file.end && a < b && line(b) == line(b - 1) {
                let last = line(b);
                while a < b && line(b - 1) == last {
                    b -= 1;
                }
            }
            if b - a >= least && (line(b - 1) - line(a)) as usize + 1 >= LINES && self.even(a..b) {
                out.push(a..b);
            }
        }
        out
    }

    /// Cutting at lines may have torn brackets apart.
    fn even(&self, r: Range<usize>) -> bool {
        let mut depth = 0;
        self.tokens[r].iter().all(|t| {
            depth += i32::from(t.bracket);
            depth >= 0
        }) && depth == 0
    }

    /// The names that differ in another place, unless it is too much.
    fn renamed(&self, a: &Range<usize>, b: &Range<usize>) -> Option<Vec<(u32, u32)>> {
        let mut names = BTreeMap::new();
        let (mut all, mut other, mut changed) = (HashSet::new(), Vec::new(), 0);
        let mut pairing = Pairing::new();
        for (x, y) in self.tokens[a.clone()].iter().zip(&self.tokens[b.clone()]) {
            if !pairing.fits(*x, *y) {
                return None;
            }
            changed += usize::from(x.id != y.id);
            if x.kind == Kind::Name {
                all.insert(x.id);
                if x.id != y.id && names.insert(x.id, y.id).is_none() {
                    other.push((x.id, y.id));
                }
            }
        }
        (changed * 5 <= a.len() && other.len() * 2 <= all.len()).then_some(other)
    }
}

const USAGE: &str = "usage: duplicates [PATH..] [--changed [--base REV]] [--tokens N]";

pub fn run(ws: &Workspace, cwd: &Path, args: &[String], limit: usize) -> Result<Value> {
    let (mut asked, mut least, mut changed, mut base) = (Vec::new(), TOKENS, false, "HEAD".to_owned());
    let mut left = args.iter();
    while let Some(a) = left.next() {
        match a.as_str() {
            "--changed" => changed = true,
            "--base" => base = left.next().filter(|b| !b.starts_with('-')).cloned().ok_or_else(|| Error::usage(USAGE))?,
            "--tokens" => least = left.next().and_then(|n| n.parse().ok()).filter(|n| *n >= 10).ok_or_else(|| Error::usage(USAGE))?,
            o if o.starts_with('-') => return Err(Error::usage(USAGE)),
            a => asked.push([cwd.join(a), ws.root.join(a)].iter().find_map(|p| p.canonicalize().ok()).ok_or_else(|| Error::not_found(format!("no such file or folder: {a}")))?),
        }
    }
    if changed {
        asked.extend(history::changed(&ws.root, &base)?);
        if asked.is_empty() {
            return Ok(json!({"ok": true, "text": "no file has changed", "data": {"items": [], "total": 0}}));
        }
    }
    let keywords: HashSet<&str> = KEYWORDS.iter().copied().collect();
    let mut words = Words::default();
    let mut code = Code { tokens: Vec::new(), files: Vec::new() };
    for p in ws.source_files() {
        let Ok(text) = session::read(&p) else { continue };
        let start = code.tokens.len();
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_owned();
        // What nobody wrote by hand is one long line.
        if text.len() > 2000 && text.len() / text.lines().count().max(1) > 300 {
            continue;
        }
        read(&text, &ext, &mut words, &keywords, &mut code.tokens);
        code.files.push((p, start..code.tokens.len()));
    }
    let hit = |r: &Range<usize>| asked.is_empty() || asked.iter().any(|a| code.files[code.file(r.start)].0.starts_with(a));
    let found: Vec<Vec<Range<usize>>> = groups(&code, least).into_iter().filter(|g| g.iter().any(hit)).collect();
    let total = found.len();
    let mut text = Vec::new();
    let mut items = Vec::new();
    for g in found.iter().take(limit) {
        let span = |r: &Range<usize>| (code.tokens[r.start].line, code.tokens[r.end - 1].line);
        let (a, b) = span(&g[0]);
        text.push(format!("{} lines, {} times:", b - a + 1, g.len()));
        let mut places = Vec::new();
        for (n, r) in g.iter().enumerate() {
            let (a, b) = span(r);
            let path = ws.shown(&code.files[code.file(r.start)].0);
            let mut line = format!("  {path}:{a}-{b}");
            let mut place = json!({"path": path, "line": a, "end": b});
            let other = code.renamed(&g[0], r).unwrap_or_default();
            if !other.is_empty() {
                let names: Vec<String> = other.iter().map(|(x, y)| format!("{} is {}", words.all[*x as usize], words.all[*y as usize])).collect();
                let more = if names.len() > NAMED { format!(" and {} more", names.len() - NAMED) } else { String::new() };
                line += &format!("  {}{more}", names[..names.len().min(NAMED)].join(", "));
                place["renamed"] = other.iter().map(|(x, y)| (words.all[*x as usize].clone(), json!(words.all[*y as usize]))).collect();
            }
            if n < LISTED {
                text.push(line);
            }
            places.push(place);
        }
        if g.len() > LISTED {
            text.push(format!("  … and {} more places", g.len() - LISTED));
        }
        items.push(json!({"lines": b - a + 1, "places": places}));
    }
    if total == 0 {
        text.push("no code repeats".into());
    } else if total > items.len() {
        text.push(format!("{} of {total} shown; --limit 0 shows all", items.len()));
    }
    Ok(json!({"ok": true, "text": text.join("\n"), "data": {"items": items, "total": total}}))
}

/// Places that repeat each other, each group sorted and without what a larger one says already.
fn groups(code: &Code, least: usize) -> Vec<Vec<Range<usize>>> {
    // Every repeat of `least` has a window of this length that begins at a multiple of `step`.
    let (window, step) = (least.div_ceil(2), least / 2);
    let shapes: Vec<u32> = code.tokens.iter().map(|t| t.shape()).collect();
    let hasher = RandomState::new();
    let hash = |r: Range<usize>| {
        let mut h = hasher.build_hasher();
        shapes[r].iter().for_each(|s| h.write_u32(*s));
        h.finish()
    };
    // A rolling hash finds candidates, the comparison decides.
    const BASE: u64 = 0x100_0000_01b3;
    let top = (1..window).fold(1u64, |p, _| p.wrapping_mul(BASE));
    let mut seen: HashMap<u64, Vec<usize>> = HashMap::new();
    // Up to where a pair of places at this distance was compared.
    let mut done: HashMap<usize, usize> = HashMap::new();
    let mut by_shape: BTreeMap<(usize, u64), Vec<Range<usize>>> = BTreeMap::new();
    let mut add = |r: Range<usize>| {
        let all = by_shape.entry((r.len(), hash(r.clone()))).or_default();
        if !all.contains(&r) {
            all.push(r);
        }
    };
    for (_, file) in &code.files {
        let mut roll = 0u64;
        for at in file.clone() {
            if at >= file.start + window {
                roll = roll.wrapping_sub(u64::from(shapes[at - window] + 1).wrapping_mul(top));
            }
            roll = roll.wrapping_mul(BASE).wrapping_add(u64::from(shapes[at] + 1));
            if at + 1 < file.start + window {
                continue;
            }
            let j = at + 1 - window;
            for &i in seen.get(&roll).into_iter().flatten().rev().take(COMPARED) {
                if i + window > j || done.get(&(j - i)).is_some_and(|end| *end > j) || shapes[i..i + window] != shapes[j..j + window] {
                    continue;
                }
                let first = &code.files[code.file(i)].1;
                let (mut a, mut b) = (i, i + window);
                let d = j - i;
                while a > first.start && a + d > file.start && b - a < d && shapes[a - 1] == shapes[a + d - 1] {
                    a -= 1;
                }
                while b < first.end && b + d < file.end && b - a < d && shapes[b] == shapes[b + d] {
                    b += 1;
                }
                done.insert(d, b + d);
                // Names have to stand for one another all along.
                let (mut from, mut pairing) = (a, Pairing::new());
                for x in a..=b {
                    if x < b && pairing.fits(code.tokens[x], code.tokens[x + d]) {
                        continue;
                    }
                    if x - from >= least {
                        for r in code.whole(from..x, least) {
                            let other = r.start + d..r.end + d;
                            // Lines may be broken in other places there.
                            if code.renamed(&r, &other).is_some() {
                                add(r);
                                add(other);
                            }
                        }
                    }
                    (from, pairing) = (x, Pairing::new());
                    if x < b {
                        pairing.fits(code.tokens[x], code.tokens[x + d]);
                    }
                }
            }
            if (j - file.start).is_multiple_of(step) {
                seen.entry(roll).or_default().push(j);
            }
        }
    }
    let mut all: Vec<Vec<Range<usize>>> = Vec::new();
    for (_, mut places) in by_shape {
        places.sort_by_key(|r| r.start);
        let mut own: Vec<Range<usize>> = Vec::new();
        for r in places {
            // Alike in shape, but it has to go with the names of the first as well.
            if own.last().is_none_or(|l| l.end <= r.start) && own.first().is_none_or(|f| code.renamed(f, &r).is_some()) {
                own.push(r);
            }
        }
        if own.len() > 1 {
            all.push(own);
        }
    }
    // What saves most goes first. Of the others, those that are mostly new. Every difference costs something,
    // which leaves lists of declarations for later.
    let saved = |g: &Vec<Range<usize>>| {
        let of = |r: &Range<usize>| code.tokens[g[0].clone()].iter().zip(&code.tokens[r.clone()]).filter(|(x, y)| x.id != y.id).count();
        g[1..].iter().map(|r| r.len().saturating_sub(4 * of(r))).sum::<usize>()
    };
    all.sort_by_cached_key(|g| (std::cmp::Reverse(saved(g)), g[0].start));
    let mut told: HashMap<usize, Vec<Range<usize>>> = HashMap::new();
    all.retain(|g| {
        let known = |r: &Range<usize>| {
            let own = told.get(&code.file(r.start)).into_iter().flatten();
            own.map(|t| t.end.min(r.end).saturating_sub(t.start.max(r.start))).any(|both| both * 2 >= r.len())
        };
        let new = g.iter().filter(|r| known(r)).count() * 2 <= g.len();
        if new {
            g.iter().for_each(|r| told.entry(code.file(r.start)).or_default().push(r.clone()));
        }
        new
    });
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "fn total(items: &[Item]) -> u32 {\n    let mut sum = 0;\n    for i in items {\n        if i.price > 10 {\n            sum += i.price * i.count;\n        } else {\n            sum += i.count + fee(i, \"small\");\n        }\n    }\n    println!(\"{}\", sum);\n    sum\n}\n";

    fn found(files: &[&str]) -> Vec<String> {
        let keywords: HashSet<&str> = KEYWORDS.iter().copied().collect();
        let mut words = Words::default();
        let mut code = Code { tokens: Vec::new(), files: Vec::new() };
        for (n, f) in files.iter().enumerate() {
            let start = code.tokens.len();
            read(f, "rs", &mut words, &keywords, &mut code.tokens);
            code.files.push((PathBuf::from(n.to_string()), start..code.tokens.len()));
        }
        let place = |r: &Range<usize>| format!("{}:{}-{}", code.file(r.start), code.tokens[r.start].line, code.tokens[r.end - 1].line);
        groups(&code, 40).iter().map(|g| g.iter().map(place).collect::<Vec<_>>().join(" ")).collect()
    }

    #[test]
    fn a_function_repeats_with_other_names_and_layout() {
        let second = format!("use x::{{\n  a,\n  b,\n}};\n\n// More.\n{}fn z() {{}}\n", FIRST.replace("sum", "all").replace("total", "cost").replace("fee(i, ", "fee(\n  i,\n  /* why */ "));
        assert_eq!(found(&[FIRST, &second]), ["0:1-12 1:7-20"]);
        assert_eq!(found(&[&format!("{FIRST}\n{FIRST}")]), ["0:1-12 0:14-25"]);
        assert_eq!(found(&[FIRST, &format!("mod a {{\n{FIRST}}}\n")]), ["0:1-12 1:2-13"]);
    }

    #[test]
    fn a_part_of_a_function_is_cut_at_its_brackets() {
        let start = FIRST.find("    let mut").unwrap();
        let second = format!("fn other(x: u8, items: &[Item]) {{\n    start(x);\n{}", FIRST[start..].replace("    sum\n}", "    stop(sum);\n}"));
        assert_eq!(found(&[FIRST, &second]), ["0:2-10 1:3-11"]);
    }

    #[test]
    fn other_code_of_the_same_form_does_not() {
        let mixed = FIRST.replace("i.count;", "sum.count;").replace("price", "a").replace("count", "b").replace("Item", "C").replace("sum", "d").replace("fee", "e").replace("total", "f");
        assert_eq!(found(&[FIRST, &mixed]), Vec::<String>::new());
        assert_eq!(found(&[FIRST, "fn a() {}\n"]), Vec::<String>::new());
    }
}
