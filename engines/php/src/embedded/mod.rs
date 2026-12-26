//! HTML, CSS, JavaScript and SQL inside PHP: in the text around the PHP code, in heredocs named
//! after a language, and in queries.
//!
//! What PHP puts in between is not known, so each piece keeps its length and has marks where that
//! stands. A mistake is only told where nothing that PHP could print there would make it right.

mod css;
mod html;
mod script;
mod sql;

use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::walker::MutWalker;
use tower_lsp_server::gen_lsp_types::DiagnosticSeverity as Severity;

use crate::bugs::Bug;

/// Something is printed here.
const PRINTED: u8 = 1;
/// Quotes and dots between the parts of a text.
const GLUE: u8 = 3;
/// A condition or a loop begins or ends here: what follows may be missing or come again.
const BRANCH: u8 = 2;

fn is_mark(b: u8) -> bool {
    b == PRINTED || b == BRANCH
}

/// Code of another language: as long as what it was in the file, where it begins at `from`.
#[derive(Clone)]
struct Piece {
    from: usize,
    text: Vec<u8>,
}

/// A mistake at an offset in the piece, with its length.
struct Mistake {
    at: usize,
    length: usize,
    message: String,
    severity: Severity,
}

impl Piece {
    fn part(&self, from: usize, to: usize) -> Piece {
        Piece { from: self.from + from, text: self.text[from..to].to_vec() }
    }

    fn has(&self, mark: u8) -> bool {
        self.text.contains(&mark)
    }

    /// The code with something in place of each mark: `one` once, then `rest` as often as there is room.
    fn filled(&self, one: &[u8], rest: u8) -> String {
        let mut out = Vec::with_capacity(self.text.len());
        let mut before = 0;
        for b in &self.text {
            if is_mark(*b) {
                out.push(one.get(before).copied().unwrap_or(rest));
                before += 1;
            } else {
                out.push(*b);
                before = 0;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// The mistake that stays whatever is printed: `check` gives where the first one is, and which.
    fn certain(&self, fills: &[(&[u8], u8)], check: impl Fn(&str) -> Option<(usize, usize, String)>) -> Option<(usize, usize, String)> {
        let first = fills.first()?;
        let found = check(&self.filled(first.0, first.1))?;
        if self.text.iter().any(|b| is_mark(*b)) {
            // Beside something printed anything can be meant.
            let is_beside = |mut all: &mut dyn Iterator<Item = &u8>| Iterator::find(&mut all, |b| !b.is_ascii_whitespace()).is_some_and(|b| is_mark(*b));
            let (from, to) = (found.0.min(self.text.len()), (found.0 + found.1).min(self.text.len()));
            if is_beside(&mut self.text[..from].iter().rev()) || is_beside(&mut self.text[from..].iter()) || is_beside(&mut self.text[to..].iter()) {
                return None;
            }
            if !fills[1..].iter().all(|f| check(&self.filled(f.0, f.1)).is_some_and(|other| other.0 == found.0)) {
                return None;
            }
        }
        Some(found)
    }
}

pub fn check(text: &str, program: &Program<'_>) -> Vec<Bug> {
    let mut finder = Finder { text, shown: Vec::new(), queries: Vec::new(), documents: Vec::new(), known: Default::default() };
    finder.walk_program(program, &mut ());
    let mut out = Vec::new();
    let mut tell = |piece: &Piece, code: &'static str, all: Vec<Mistake>| {
        for m in all {
            let from = (piece.from + m.at).min(text.len());
            let to = (from + m.length.max(1)).min(text.len());
            out.push(Bug { at: Span::new(program.file_id, (from as u32).into(), (to as u32).into()), code, message: m.message, severity: m.severity });
        }
    };
    // A template of another language, in which `{{ $a }}` stands for something else.
    let is_template = finder.shown.iter().any(|(from, to)| text[*from..*to].contains("{{") || text[*from..*to].contains("{%"));
    if let (Some(first), false) = (finder.shown.first(), is_template) {
        let page = page(text, first.0, &finder.shown);
        html::check(&page, &mut tell);
    }
    for (kind, piece) in &finder.documents {
        match kind.as_str() {
            "HTML" => html::check(piece, &mut tell),
            "CSS" | "STYLE" => tell(piece, "css_syntax", css::check(piece)),
            "JS" | "JAVASCRIPT" => tell(piece, "javascript_syntax", script::check(piece, script::Kind::Any).into_iter().collect()),
            _ => tell(piece, "sql_syntax", sql::check(piece, true).into_iter().collect()),
        }
    }
    for (piece, is_sure) in &finder.queries {
        tell(piece, "sql_syntax", sql::check(piece, *is_sure).into_iter().collect());
    }
    out
}

/// All that is outside of PHP, with marks for what is inside.
fn page(text: &str, from: usize, shown: &[(usize, usize)]) -> Piece {
    let mut out: Vec<u8> = Vec::with_capacity(text.len() - from);
    let mut at = from;
    let fill = |out: &mut Vec<u8>, code: &str| {
        let mark = if branches(code) { BRANCH } else { PRINTED };
        out.extend(code.bytes().map(|b| if b == b'\n' && mark == BRANCH { b'\n' } else { mark }));
    };
    for (start, end) in shown {
        if *start > at {
            fill(&mut out, &text[at..*start]);
        }
        out.extend(&text.as_bytes()[(*start).max(at)..*end]);
        at = (*end).max(at);
    }
    if at < text.len() {
        fill(&mut out, &text[at..]);
    }
    Piece { from, text: out }
}

/// Whether PHP code decides about what comes after it. Words in a text count too, which only makes
/// the checks more careful.
fn branches(code: &str) -> bool {
    const WORDS: [&str; 24] = [
        "if", "else", "elseif", "endif", "for", "endfor", "foreach", "endforeach", "while", "endwhile", "do", "switch", "case", "default", "endswitch", "return", "exit", "die", "goto",
        "function", "fn", "break", "continue", "match",
    ];
    code.contains(['{', '}']) || code.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$').any(|w| WORDS.contains(&w.to_ascii_lowercase().as_str()))
}

/// Copies the inside of a text as what PHP makes of it, at the same length.
fn copy(text: &[u8], (start, end): (usize, usize), from: usize, out: &mut [u8], escapes: &[u8]) {
    let mut i = start;
    while i < end {
        let next = if i + 1 < end { text[i + 1] } else { 0 };
        let is_name = |i: Option<&u8>| i.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        // `"rdb\$relations"` is one name.
        if text[i] == b'\\' && next == b'$' && escapes.contains(&next) && i > start && is_name(text.get(i - 1)) && is_name(text.get(i + 2)) {
            out[i - from..i + 2 - from].fill(b'_');
            i += 2;
        } else if text[i] == b'\\' && escapes.contains(&next) {
            out[i - from] = b' ';
            out[i + 1 - from] = if matches!(next, b'n' | b'r' | b't') { b' ' } else { next };
            i += 2;
        } else {
            out[i - from] = text[i];
            i += 1;
        }
    }
}

/// `%s` and `%1$d` are places that `sprintf` fills.
/// So does `{{NAME}}`, which other code replaces.
fn mark_places(text: &mut [u8]) {
    for i in 1..text.len() {
        if text[i - 1..].starts_with(b"{{") {
            let end = i + 1 + text[i + 1..].iter().take_while(|b| b.is_ascii_alphanumeric() || b"_. ".contains(b)).count();
            if end > i + 1 && text[end..].starts_with(b"}}") {
                text[i - 1..end + 2].fill(PRINTED);
            }
        }
    }
    for i in 0..text.len() {
        if text[i] != b'%' {
            continue;
        }
        let end = i + 1 + text[i + 1..].iter().take_while(|b| b.is_ascii_digit() || **b == b'$').count();
        if text.get(end).is_some_and(|b| b"sdiufF".contains(b)) && !text.get(end + 1).is_some_and(u8::is_ascii_alphanumeric) {
            text[i..=end].fill(PRINTED);
        }
    }
}

struct Finder<'x> {
    text: &'x str,
    /// Where HTML is.
    shown: Vec<(usize, usize)>,
    /// Queries, and whether they are given to something that runs them.
    queries: Vec<(Piece, bool)>,
    documents: Vec<(String, Piece)>,
    /// Texts that are part of a query already.
    known: std::collections::HashSet<Span>,
}

/// Which argument is a query.
fn runs_query(call: &str) -> Option<usize> {
    Some(match call.to_ascii_lowercase().as_str() {
        "query" | "exec" | "prepare" | "get_results" | "get_row" | "get_var" | "get_col" | "executequery" | "executestatement" | "executeupdate" | "fetchassociative" | "fetchallassociative"
        | "fetchone" | "fetchfirstcolumn" | "fetchnumeric" | "multi_query" | "real_query" | "querysingle" => 0,
        "mysqli_query" | "mysqli_prepare" | "mysqli_multi_query" | "mysqli_real_query" | "pg_query" => 1,
        _ => return None,
    })
}

impl Finder<'_> {
    /// A text put together from literals and values, with the same length.
    fn text_piece(&mut self, e: &Expression<'_>) -> Option<Piece> {
        let span = e.span();
        let (from, to) = (span.start.offset as usize, span.end.offset as usize);
        let mut out = vec![PRINTED; to - from];
        let mut has_text = false;
        self.fill(e, from, &mut out, &mut has_text);
        // Nothing is between `'stats_'` and `$year` in `'stats_' . $year`.
        for i in 1..out.len() {
            if out[i] == GLUE && is_mark(out[i - 1]) {
                out[i] = out[i - 1];
            }
        }
        for i in (1..out.len()).rev() {
            if out[i - 1] == GLUE && is_mark(out[i]) {
                out[i - 1] = out[i];
            }
        }
        out.iter_mut().filter(|b| **b == GLUE).for_each(|b| *b = b' ');
        mark_places(&mut out);
        has_text.then_some(Piece { from, text: out })
    }

    fn fill(&mut self, e: &Expression<'_>, from: usize, out: &mut [u8], has_text: &mut bool) {
        let text = self.text.as_bytes();
        let range = |s: Span| (s.start.offset as usize, s.end.offset as usize);
        match e {
            Expression::Literal(Literal::String(s)) => {
                let (start, end) = range(s.span());
                let double = self.text.as_bytes()[start] == b'"';
                out[start - from] = GLUE;
                out[end - 1 - from] = GLUE;
                copy(text, (start + 1, end - 1), from, out, if double { b"\\\"$nrt" } else { b"\\'" });
                *has_text = true;
                self.known.insert(s.span());
            }
            Expression::CompositeString(c @ (CompositeString::Interpolated(_) | CompositeString::Document(_))) => {
                let (start, end) = range(c.span());
                let (first, last, escapes): (usize, usize, &[u8]) = match c {
                    CompositeString::Document(d) => (range(d.open).1, range(d.close).0, if matches!(d.kind, DocumentKind::Nowdoc) { b"" } else { b"\\$nrt" }),
                    _ => (start + 1, end - 1, b"\\\"$nrt"),
                };
                let edge = if matches!(c, CompositeString::Document(_)) { b' ' } else { GLUE };
                out[start - from..first - from].fill(edge);
                // The line break before the end of a heredoc belongs to none of its parts.
                let last = first + text[first..last].trim_ascii_end().len();
                out[last - from..end - from].fill(edge);
                // Nor does the indentation that PHP takes away.
                let mut is_indent = matches!(c, CompositeString::Document(_));
                for i in first..last {
                    is_indent = text[i].is_ascii_whitespace() && (is_indent || text[i] == b'\n') && matches!(c, CompositeString::Document(_));
                    if is_indent {
                        out[i - from] = text[i];
                    }
                }
                for p in c.parts().iter() {
                    if let StringPart::Literal(l) = p {
                        let (a, z) = range(l.span);
                        copy(text, (a, z.min(last).max(a)), from, out, escapes);
                    }
                }
                *has_text = true;
                self.known.insert(c.span());
            }
            Expression::Parenthesized(p) => {
                let (start, end) = range(p.span());
                let inner = range(p.expression.span());
                out[start - from..inner.0 - from].fill(GLUE);
                out[inner.1 - from..end - from].fill(GLUE);
                self.fill(p.expression, from, out, has_text);
            }
            Expression::Binary(b) if matches!(b.operator, BinaryOperator::StringConcat(_)) => {
                let is_text = |e: &Expression<'_>| matches!(e, Expression::Literal(Literal::String(_)) | Expression::CompositeString(_) | Expression::Parenthesized(_) | Expression::Binary(_));
                if is_text(b.lhs) || is_text(b.rhs) {
                    out[range(b.lhs.span()).1 - from..range(b.rhs.span()).0 - from].fill(GLUE);
                }
                self.fill(b.lhs, from, out, has_text);
                self.fill(b.rhs, from, out, has_text);
                self.known.insert(b.span());
            }
            _ => {}
        }
    }

    fn call(&mut self, name: &[u8], arguments: &ArgumentList<'_>) {
        let Some(n) = runs_query(&String::from_utf8_lossy(name)) else { return };
        let all: Vec<_> = arguments.arguments.iter().collect();
        // `pg_query` takes the query alone, too.
        let Some(a) = all.get(n).or(if n == 1 && all.len() == 1 { all.first() } else { None }) else { return };
        if a.is_positional()
            && let Some(p) = self.text_piece(a.value())
        {
            self.queries.push((p, true));
        }
    }

    fn text(&mut self, e: &Expression<'_>) {
        if self.known.contains(&e.span()) {
            return;
        }
        if let Some(p) = self.text_piece(e)
            && sql::is_query(&p)
        {
            self.queries.push((p, false));
        }
    }
}

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Finder<'_> {
    fn walk_in_inline(&mut self, i: &'ast Inline<'arena>, _: &mut ()) {
        if i.kind == InlineKind::Text {
            self.shown.push((i.span.start.offset as usize, i.span.end.offset as usize));
        }
    }

    fn walk_in_function_call(&mut self, c: &'ast FunctionCall<'arena>, _: &mut ()) {
        if let Expression::Identifier(i) = c.function {
            let name = i.value();
            self.call(name.strip_prefix(b"\\").unwrap_or(name), &c.argument_list);
        }
    }
    fn walk_in_method_call(&mut self, c: &'ast MethodCall<'arena>, _: &mut ()) {
        if let ClassLikeMemberSelector::Identifier(i) = &c.method {
            // `exec` and `query` can be anything; only a text that looks like SQL is taken for it there.
            self.call(i.value, &c.argument_list);
        }
    }

    fn walk_in_expression(&mut self, e: &'ast Expression<'arena>, _: &mut ()) {
        match e {
            Expression::CompositeString(CompositeString::Document(d)) => {
                let label = String::from_utf8_lossy(d.label).to_ascii_uppercase();
                if ["HTML", "CSS", "STYLE", "JS", "JAVASCRIPT", "SQL", "MYSQL", "PGSQL"].contains(&label.as_str()) && !self.known.contains(&e.span()) {
                    let Some(mut p) = self.text_piece(e) else { return };
                    // The marks of a heredoc are no code.
                    let inside = (d.open.end.offset - d.open.start.offset) as usize;
                    p = p.part(inside, p.text.len() - (d.close.end.offset - d.close.start.offset) as usize);
                    self.documents.push((label, p));
                } else {
                    self.text(e);
                }
            }
            Expression::Literal(Literal::String(_)) | Expression::CompositeString(CompositeString::Interpolated(_)) | Expression::Binary(Binary { operator: BinaryOperator::StringConcat(_), .. }) => self.text(e),
            _ => {}
        }
    }
}

fn mistake((at, length, message): (usize, usize, String), severity: Severity) -> Mistake {
    Mistake { at, length, message, severity }
}
