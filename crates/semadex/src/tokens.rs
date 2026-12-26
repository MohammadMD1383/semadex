//! Source text of any language as words, texts, numbers and signs. Rough, and enough to see where a statement,
//! an argument or a bracket ends.

/// Words that say what code does. All others are names.
const KEYWORDS: &[&str] = &[
    "abstract", "and", "as", "async", "await", "break", "case", "catch", "chan", "class", "const", "continue", "debugger", "def", "default", "defer", "del", "delete", "do", "elif", "else",
    "enum", "except", "export", "extends", "extern", "false", "final", "finally", "fn", "for", "foreach", "from", "fun", "func", "function", "global", "go", "goto", "guard", "if", "impl",
    "implements", "import", "in", "instanceof", "interface", "internal", "is", "lambda", "let", "loop", "match", "mod", "move", "mut", "namespace", "native", "new", "nil", "None", "not",
    "null", "object", "operator", "or", "override", "package", "pass", "private", "protected", "pub", "public", "raise", "range", "readonly", "ref", "return", "sealed", "select", "self",
    "static", "struct", "super", "suspend", "switch", "synchronized", "template", "this", "throw", "throws", "trait", "true", "True", "False", "try", "type", "typedef", "typeof", "union",
    "unsafe", "use", "using", "val", "var", "virtual", "void", "volatile", "when", "where", "while", "with", "yield",
];

/// Words that are names elsewhere, and the languages that they are not in.
fn only_in(word: &str) -> &'static [&'static str] {
    match word {
        "and" | "or" | "global" => &["py", "php"],
        "def" | "del" | "elif" | "except" | "from" | "lambda" | "None" | "not" | "pass" | "raise" | "True" | "False" | "with" => &["py"],
        "chan" | "defer" | "func" | "go" | "nil" | "range" | "select" => &["go"],
        "fun" | "internal" | "object" | "operator" | "override" | "sealed" | "suspend" | "val" | "when" => &["kt", "kts"],
        "impl" | "loop" | "mod" | "move" | "mut" | "pub" | "ref" | "unsafe" => &["rs"],
        "fn" | "match" | "trait" | "use" => &["rs", "php"],
        "type" => &["go", "rs"],
        "let" => &["rs", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte"],
        "is" => &["kt", "kts", "py"],
        "in" => &["kt", "kts", "py", "rs", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte"],
        "new" | "delete" | "native" | "synchronized" | "volatile" | "virtual" | "typedef" | "template" | "union" | "using" => &["java", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte", "php"],
        _ => &[],
    }
}

/// The languages whose words are known well enough for that.
const KNOWN: &[&str] = &["java", "kt", "kts", "py", "pyi", "go", "rs", "php", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte"];

/// Signs of several characters, longest first.
const SIGNS: &[&str] = &[
    "...", "===", "!==", "??=", "?->", "**=", "<=>", "==", "!=", "<=", ">=", "=>", "->", ":=", "+=", "-=", "*=", "/=", "%=", "|=", "&=", "^=", "::", "?.", "??", "?:", "&&", "||", "++", "--",
    "!!", "..", "<-",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Name,
    /// A text or number.
    Constant,
    Keyword,
    Sign,
}

#[derive(Debug, Clone, Copy)]
pub struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
    /// Counted from 1.
    pub line: u32,
}

impl Token {
    /// 1 opens a bracket, -1 closes one.
    pub fn bracket(self, text: &str) -> i8 {
        match (self.kind, &text[self.start..self.end]) {
            (Kind::Sign, "(" | "[" | "{") => 1,
            (Kind::Sign, ")" | "]" | "}") => -1,
            _ => 0,
        }
    }
}

/// The tokens of a file with this extension, without comments.
pub fn read(text: &str, ext: &str) -> Vec<Token> {
    let keywords: std::collections::HashSet<&str> = KEYWORDS.iter().copied().collect();
    let b = text.as_bytes();
    let hash = matches!(ext, "py" | "pyi" | "php" | "rb" | "sh");
    let letter = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    let after = |from: usize, end: &str| b.get(from..).and_then(|r| r.windows(end.len()).position(|w| w == end.as_bytes())).map_or(b.len(), |n| from + n + end.len());
    // `a.type` is a name in all of them.
    let member = |out: &Vec<Token>| out.last().is_some_and(|t| matches!(&text[t.start..t.end], "." | "?." | "?->") || (ext == "php" && &text[t.start..t.end] == "->"));
    let mut out: Vec<Token> = Vec::new();
    let (mut i, mut line) = (0, 1);
    while i < b.len() {
        let (c, rest, start) = (b[i], &b[i..], i);
        if c.is_ascii_whitespace() {
            line += u32::from(c == b'\n');
            i += 1;
            continue;
        }
        if rest.starts_with(b"//") && ext != "py" || hash && c == b'#' && !rest.starts_with(b"#[") {
            i += rest.iter().position(|c| *c == b'\n').unwrap_or(rest.len());
            continue;
        }
        let comment = rest.starts_with(b"/*");
        let kind = if comment {
            // They nest in Rust and Kotlin.
            let mut depth = 1;
            i += 2;
            while depth > 0 && i < b.len() {
                match &b[i..] {
                    [b'*', b'/', ..] => (depth, i) = (depth - 1, i + 2),
                    [b'/', b'*', ..] if matches!(ext, "rs" | "kt" | "kts") => (depth, i) = (depth + 1, i + 2),
                    _ => i += 1,
                }
            }
            Kind::Sign
        } else if let Some(end) = (ext == "rs").then(|| raw_text(rest)).flatten() {
            i = end.map_or(b.len(), |n| i + n);
            Kind::Constant
        } else if ext != "rs" && (rest.starts_with(b"\"\"\"") || rest.starts_with(b"'''")) {
            i = after(i + 3, &text[i..i + 3]);
            Kind::Constant
        } else if c == b'\'' && ext == "rs" && rest.get(1).is_some_and(|c| letter(*c)) && rest.get(2) != Some(&b'\'') {
            // A lifetime.
            i += 1;
            Kind::Sign
        } else if matches!(c, b'"' | b'\'' | b'`') {
            i += 1;
            while i < b.len() && b[i] != c && (matches!(c, b'`') || matches!(ext, "rs" | "php") || b[i] != b'\n') {
                i += if b[i] == b'\\' && !(c == b'`' && ext == "go") { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            // Kotlin quotes names with it.
            if c == b'`' && ext == "kt" { Kind::Name } else { Kind::Constant }
        } else if letter(c) {
            while i < b.len() && letter(b[i]) {
                i += 1;
            }
            match &text[start..i] {
                _ if c.is_ascii_digit() => Kind::Constant,
                w if keywords.contains(w) && !member(&out) && (!KNOWN.contains(&ext) || only_in(w).is_empty() || only_in(w).contains(&ext)) => Kind::Keyword,
                _ => Kind::Name,
            }
        } else {
            i += SIGNS.iter().find(|s| rest.starts_with(s.as_bytes())).map_or(1, |s| s.len());
            Kind::Sign
        };
        // An escape at the very end, or one before a letter of several bytes.
        while !text.is_char_boundary(i) {
            i += 1;
        }
        i = i.min(b.len());
        if !comment {
            out.push(Token { kind, start, end: i, line });
        }
        line += b[start..i].iter().filter(|c| **c == b'\n').count() as u32;
    }
    out
}

/// Of Rust's `r"\"`, `br#"a"#`, `b"x"` and `b'x'`, the length up to the end of it, `None` if there is no end.
fn raw_text(rest: &[u8]) -> Option<Option<usize>> {
    let word = rest.iter().take(3).take_while(|c| c.is_ascii_lowercase()).count();
    let raw = match &rest[..word] {
        b"r" | b"br" | b"cr" => true,
        b"b" | b"c" => false,
        _ => return None,
    };
    let signs = if raw { rest[word..].iter().take_while(|c| **c == b'#').count() } else { 0 };
    let open = word + signs;
    let quote = *rest.get(open)?;
    if quote != b'"' && (raw || quote != b'\'' || &rest[..word] != b"b") {
        return None;
    }
    let mut i = open + 1;
    while i < rest.len() {
        if !raw && rest[i] == b'\\' {
            i += 2;
        } else if rest[i] == quote && rest[i + 1..].iter().take_while(|c| **c == b'#').count() >= signs {
            return Some(Some(i + 1 + signs));
        } else {
            i += 1;
        }
    }
    Some(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str, ext: &str) -> Vec<String> {
        read(text, ext).iter().map(|t| format!("{}{}", &text[t.start..t.end], if t.kind == Kind::Constant { "!" } else { "" })).collect()
    }

    #[test]
    fn comments_and_texts_are_told_from_code() {
        assert_eq!(words("a // b\n/* c\n */ d?.e(\"/* x\", 'y\\'') == 1.5", "ts"), ["a", "d", "?.", "e", "(", "\"/* x\"!", ",", "'y\\''!", ")", "==", "1!", ".", "5!"]);
        assert_eq!(words(r##"r"\" r#"a"b"# b'"' b"\"" r#type c"x" /* a /* b */ c */ ''"##, "rs").join(" "), r##"r"\"! r#"a"b"#! b'"'! b"\""! r # type c"x"! ''!"##);
        assert_eq!(words("fn f<'a>(x: &'a str) { 'b' }", "rs").join(" "), "fn f < ' a > ( x : & ' a str ) { 'b'! }");
        assert_eq!(words("# no\nx = '''a\n''' // 2", "py"), ["x", "=", "'''a\n'''!", "/", "/", "2!"]);
        assert_eq!(read("a\n\"\"\"\n\n\"\"\"\nb", "kt").iter().map(|t| t.line).collect::<Vec<_>>(), [1, 2, 5]);
        assert_eq!(words("\"open \\é", "java"), ["\"open \\é!"]);
    }
}
