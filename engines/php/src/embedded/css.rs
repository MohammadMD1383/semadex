//! CSS in `<style>`, in `style` attributes and in heredocs. Browsers skip what they can't read, so
//! nothing here is an error.

use super::{BRANCH, Mistake, Piece, is_mark, mistake};
use tower_lsp_server::gen_lsp_types::DiagnosticSeverity as Severity;

struct Scanner<'x> {
    p: &'x Piece,
    at: usize,
    found: Vec<Mistake>,
}

pub fn check(p: &Piece) -> Vec<Mistake> {
    if p.has(BRANCH) {
        return Vec::new();
    }
    let mut s = Scanner { p, at: 0, found: Vec::new() };
    s.rules(None, false);
    s.found
}

/// The value of a `style` attribute.
pub fn declarations(p: &Piece) -> Vec<Mistake> {
    if p.has(BRANCH) {
        return Vec::new();
    }
    let mut s = Scanner { p, at: 0, found: Vec::new() };
    s.rules(None, true);
    s.found
}

impl Scanner<'_> {
    fn tell(&mut self, at: usize, length: usize, message: &str) {
        self.found.push(mistake((at, length, format!("CSS: {message}")), Severity::Warning));
    }

    /// Rules and declarations up to the `}` that closes what `open` opened. `inside` a rule are declarations.
    fn rules(&mut self, open: Option<usize>, inside: bool) {
        let text = &self.p.text;
        let mut begin = self.at;
        let mut brackets: Vec<(usize, u8)> = Vec::new();
        // What the piece since `begin` has: a colon outside of brackets, and something printed.
        let (mut colon, mut printed) = (None, false);
        while self.at < text.len() {
            let b = text[self.at];
            match b {
                b'/' if text[self.at..].starts_with(b"/*") => {
                    let end = text[self.at + 2..].windows(2).position(|w| w == b"*/");
                    let Some(end) = end else {
                        self.tell(self.at, 2, "the comment is not closed");
                        self.at = text.len();
                        return;
                    };
                    if text[begin..self.at].iter().all(u8::is_ascii_whitespace) {
                        begin = self.at + end + 4;
                    }
                    self.at += end + 4;
                    continue;
                }
                b'"' | b'\'' => {
                    let mut i = self.at + 1;
                    while i < text.len() && text[i] != b && text[i] != b'\n' {
                        i += 1 + (text[i] == b'\\') as usize;
                    }
                    if i >= text.len() || text[i] != b {
                        self.tell(self.at, 1, "the text is not closed on this line");
                    }
                    self.at = i;
                }
                b'(' | b'[' => {
                    // An address needs no quotes: `url(data:image/png;base64,…)`.
                    if b == b'(' && text[..self.at].to_ascii_lowercase().ends_with(b"url") && !text[self.at + 1..].trim_ascii_start().starts_with(b"\"") && !text[self.at + 1..].trim_ascii_start().starts_with(b"'") {
                        self.at += text[self.at..].iter().position(|b| *b == b')').unwrap_or(0);
                    } else {
                        brackets.push((self.at, b));
                    }
                }
                b')' | b']' => {
                    if brackets.pop().is_none_or(|(_, o)| (o == b'(') != (b == b')')) && !printed {
                        self.tell(self.at, 1, &format!("`{}` closes nothing", b as char));
                    }
                }
                b':' if brackets.is_empty() && colon.is_none() => colon = Some(self.at),
                b'{' => {
                    self.bracket_left(&mut brackets, printed);
                    let open = self.at;
                    self.at += 1;
                    let is_at = text[begin..open].trim_ascii_start().starts_with(b"@");
                    let holds_rules = is_at && !["@font-face", "@page", "@property", "@counter-style", "@view-transition"].iter().any(|r| text[begin..open].trim_ascii_start().starts_with(r.as_bytes()));
                    self.rules(Some(open), !holds_rules || inside);
                    (begin, colon, printed) = (self.at, None, false);
                    continue;
                }
                b';' | b'}' if brackets.is_empty() || b == b'}' => {
                    self.bracket_left(&mut brackets, printed);
                    if inside {
                        self.declaration(begin, self.at, colon, printed);
                    }
                    if b == b'}' {
                        if open.is_none() && !self.p.text.iter().any(|b| is_mark(*b)) {
                            self.tell(self.at, 1, "`}` closes nothing");
                        } else if open.is_some() {
                            self.at += 1;
                            return;
                        }
                    }
                    (begin, colon, printed) = (self.at + 1, None, false);
                }
                b if is_mark(b) => printed = true,
                _ => {}
            }
            self.at += 1;
        }
        match open {
            Some(o) if !self.p.text.iter().any(|b| is_mark(*b)) => self.tell(o, 1, "`{` is not closed"),
            None if inside => self.declaration(begin, text.len(), colon, printed),
            _ => {}
        }
    }

    fn bracket_left(&mut self, brackets: &mut Vec<(usize, u8)>, printed: bool) {
        if let Some((at, b)) = brackets.first().copied()
            && !printed
        {
            self.tell(at, 1, &format!("`{}` is not closed", b as char));
        }
        brackets.clear();
    }

    fn declaration(&mut self, from: usize, to: usize, colon: Option<usize>, printed: bool) {
        let to = to.min(self.p.text.len());
        let code = &self.p.text[from.min(to)..to];
        let trimmed = code.trim_ascii();
        // `@apply a b;` and old tricks such as `*zoom: 1` are left alone.
        if printed || trimmed.is_empty() || trimmed.starts_with(b"@") {
            return;
        }
        let start = from + code.len() - code.trim_ascii_start().len();
        let Some(colon) = colon else {
            self.tell(start, trimmed.len().min(40), "a `:` is missing in this declaration");
            return;
        };
        let (name, value) = (self.p.text[start..colon].trim_ascii(), self.p.text[colon + 1..to].trim_ascii());
        if name.iter().any(u8::is_ascii_whitespace) && !name.contains(&b'/') {
            self.tell(start, name.len(), "a `;` is missing before this, or the name of the property is wrong");
        } else if value.is_empty() && !name.starts_with(b"--") {
            self.tell(start, name.len(), "this property has no value");
        } else if let Some(again) = value.iter().position(|b| *b == b':')
            && value[..again].contains(&b'\n')
            && !value.contains(&b'(')
            && !value.contains(&b'"')
            && !value.contains(&b'\'')
        {
            self.tell(start, name.len(), "a `;` is missing after this declaration");
        }
    }
}
