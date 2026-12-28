//! Follows a value: where it comes from and where it goes, through assignments, parameters and returns.
//!
//! The engines say what a name means and where it is used. What happens to it there, whether it is assigned,
//! passed or returned, is read from the tokens around it, in the same way for all languages. A value that is
//! computed from others is where a way ends.

use crate::error::Result;
use crate::text;
use crate::tokens::{self, Kind, Token};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// A place as the engines give it: file, line and character, both from 1.
pub type Spot = (PathBuf, usize, usize);

/// What engines know. Each answer is only about the project.
pub trait Knows {
    /// Where the name at a place is declared; nothing for what comes from a library.
    fn declared(&self, at: &Spot) -> Result<Option<Spot>>;
    /// Where it is used, without the declaration.
    fn used(&self, at: &Spot) -> Result<Vec<Spot>>;
    /// What implements or overrides it.
    fn implemented(&self, at: &Spot) -> Result<Vec<Spot>>;
    /// How a file is named to the user.
    fn shown(&self, path: &Path) -> String;
}

/// Calls that give the same value, or the one inside.
const SAME: &[&str] = &[
    "clone", "cloned", "copied", "unwrap", "expect", "unwrap_or_default", "to_owned", "as_ref", "as_mut", "as_deref", "as_str", "into", "borrow", "requireNotNull", "checkNotNull", "requireNonNull",
    "orElseThrow", "also", "apply",
];
/// What only wraps the value it is given.
const WRAPS: &[&str] = &["Some", "Ok", "Err", "Box", "Arc", "Rc", "requireNotNull", "checkNotNull", "requireNonNull"];
/// What gives the elements of a list one by one.
const ITERATES: &[&str] = &["iter", "iter_mut", "into_iter"];
const CONSTRUCTORS: &[&str] = &["constructor", "__init__", "__construct"];
const FUNCTION: &[&str] = &["fun", "fn", "func", "function", "def"];
const NONE: usize = usize::MAX;

#[derive(Debug, PartialEq)]
/// How a pattern gets from a value to a part of it.
enum Taking {
    /// `Some(x)`
    Whole,
    /// `(a, b)`
    Nth(usize),
    /// A field, or the content of an own type.
    Part,
}

struct Source {
    path: PathBuf,
    text: String,
    ext: String,
    all: Vec<Token>,
    /// The other half of a bracket, and the open bracket around a token.
    mate: Vec<usize>,
    outer: Vec<usize>,
}

/// What an expression comes to.
#[derive(Debug, Clone, PartialEq)]
enum Part {
    /// The last name of `a.b.c`.
    Name(usize),
    /// A call, by the name that is called.
    Call(usize),
    /// Where the way ends, and why.
    End(Range<usize>, &'static str),
}

/// An expression, and which of its several values.
type Given = (Range<usize>, Option<usize>);

/// What happens to a value.
#[derive(Debug, Clone, PartialEq)]
enum Fate {
    /// It is given to what this name stands for.
    Assigned(usize),
    /// Argument of a call: the name called, the position, or the name of the parameter.
    Passed(usize, usize, Option<String>),
    /// Result of the function with this name, or this one of several.
    Returned(usize, Option<usize>),
    End(&'static str),
    /// Patterns take it apart, or its elements one by one, and these names stand for what they find.
    Taken(&'static str, Vec<usize>),
    /// One of its members is used, or it is tested.
    Read,
}

impl Source {
    fn new(path: PathBuf, text: String) -> Source {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_owned();
        let all = tokens::read(&text, &ext);
        let (mut mate, mut outer, mut open) = (vec![NONE; all.len()], vec![NONE; all.len()], Vec::new());
        for (i, t) in all.iter().enumerate() {
            if t.bracket(&text) < 0
                && let Some(o) = open.pop()
            {
                (mate[o], mate[i]) = (i, o);
            }
            outer[i] = open.last().copied().unwrap_or(NONE);
            if t.bracket(&text) > 0 {
                open.push(i);
            }
        }
        Source { path, text, ext, all, mate, outer }
    }

    fn is(&self, exts: &[&str]) -> bool {
        exts.contains(&self.ext.as_str())
    }

    fn js(&self) -> bool {
        self.is(&["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte"])
    }

    /// The text of a token, or nothing outside of the file.
    fn w(&self, i: usize) -> &str {
        self.all.get(i).map_or("", |t| &self.text[t.start..t.end])
    }

    fn kind(&self, i: usize) -> Option<Kind> {
        self.all.get(i).map(|t| t.kind)
    }

    fn name(&self, i: usize) -> bool {
        self.kind(i) == Some(Kind::Name)
    }

    fn line(&self, i: usize) -> u32 {
        self.all.get(i).map_or(u32::MAX, |t| t.line)
    }

    fn token_at(&self, line: usize, col: usize) -> Option<usize> {
        let l = text::line(&self.text, line - 1)?;
        let start = l.as_ptr() as usize - self.text.as_ptr() as usize;
        let at = start + l.char_indices().nth(col - 1).map_or(l.len(), |(i, _)| i);
        let i = self.all.partition_point(|t| t.end <= at);
        self.all.get(i).filter(|t| t.start <= at).map(|_| i)
    }

    fn spot(&self, i: usize) -> Spot {
        let t = self.all[i];
        let start = self.text[..t.start].rfind('\n').map_or(0, |n| n + 1);
        (self.path.clone(), t.line as usize, self.text[start..t.start].chars().count() + 1)
    }

    fn code(&self, r: &Range<usize>) -> String {
        let one: String = self.text[self.all[r.start].start..self.all[r.end - 1].end].split_whitespace().collect::<Vec<_>>().join(" ");
        if one.chars().count() > 80 { one.chars().take(79).chain(['…']).collect() } else { one }
    }

    fn member_sign(&self, i: usize) -> bool {
        matches!(self.w(i), "." | "?." | "::" | "?->") || (self.w(i) == "->" && self.ext == "php")
    }

    /// Whether a line may end a statement here, without a sign for it.
    fn by_lines(&self) -> bool {
        self.js() || self.is(&["kt", "kts", "go", "py", "pyi"])
    }

    /// Whether a new statement begins with a token.
    fn begins(&self, i: usize) -> bool {
        if i == 0 || matches!(self.w(i - 1), ";" | "{") {
            return true;
        }
        if self.w(i - 1) == "}" {
            return !self.member_sign(i) && !matches!(self.w(i), "=" | ")" | "]" | "}" | "," | "else" | "catch" | "finally" | "as" | "??" | "?:" | "||" | "&&" | ":" | "==" | "!=" | "=>" | "(");
        }
        let goes_on = self.member_sign(i) || matches!(self.w(i), "?:" | "??" | "&&" | "||" | "?" | ":" | "+" | "*" | "/" | "%" | "=" | "==" | "|" | ")" | "]" | "}" | "," | "else");
        let open = matches!(self.w(i - 1), "=" | ":=" | "(" | "[" | "," | "." | "?." | "+" | "-" | "*" | "/" | "%" | "&&" | "||" | "??" | "?:" | "?" | ":" | "=>" | "->" | "|" | "&" | "==" | "!=" | "<" | "return")
            && !(self.w(i - 1) == ":" && self.is(&["py", "pyi"]));
        self.by_lines() && self.line(i) != self.line(i - 1) && !goes_on && !open && !(self.w(i) == "{" && !self.js())
    }

    /// Where an expression ends that begins at a token.
    fn end(&self, from: usize) -> usize {
        let mut i = from;
        while i < self.all.len() {
            if i > from && self.outer[i] == self.outer[from] && self.begins(i) {
                return i;
            }
            match self.w(i) {
                ")" | "]" | "}" | ";" | "," => return i,
                "(" | "[" | "{" if self.mate[i] != NONE => i = self.mate[i] + 1,
                _ => i += 1,
            }
        }
        i
    }

    /// The first token of the statement around one, inside the same bracket.
    fn begin(&self, at: usize) -> usize {
        let mut i = at;
        while i > 0 && !self.begins(i) {
            match self.w(i - 1) {
                "(" | "[" => break,
                ")" | "]" if self.mate[i - 1] != NONE => i = self.mate[i - 1],
                _ => i -= 1,
            }
        }
        i
    }

    /// The bracket after a name that is called or declared with parameters, behind its type arguments.
    fn call_bracket(&self, name: usize) -> Option<usize> {
        let mut i = name + 1;
        if self.w(i) == "?." || self.w(i) == "::" {
            i += 1;
        }
        if self.w(i) == "<" || (self.w(i) == "[" && self.ext == "go") {
            i = self.after_types(i)?;
        }
        (self.w(i) == "(" && self.mate[i] != NONE).then_some(i)
    }

    /// Behind `<A, B>`.
    fn after_types(&self, from: usize) -> Option<usize> {
        if self.w(from) == "[" {
            return Some(self.mate[from] + 1).filter(|m| *m != 0);
        }
        let mut depth = 0;
        for i in from..self.all.len().min(from + 60) {
            match self.w(i) {
                "<" => depth += 1,
                ">" => depth -= 1,
                ";" | "{" | "}" | "==" | "&&" | "||" => return None,
                _ => {}
            }
            if depth == 0 {
                return Some(i + 1);
            }
        }
        None
    }

    /// The name before a bracket, over type arguments.
    fn called(&self, bracket: usize) -> Option<usize> {
        let mut i = bracket.checked_sub(1)?;
        if self.w(i) == ">" {
            let mut depth = 0;
            loop {
                match self.w(i) {
                    ">" => depth += 1,
                    "<" => depth -= 1,
                    ";" | "{" | "}" => return None,
                    _ => {}
                }
                i = i.checked_sub(1)?;
                if depth == 0 {
                    break;
                }
            }
            if self.w(i) == "::" {
                i -= 1;
            }
        } else if self.w(i) == "]" && self.ext == "go" {
            i = self.mate[i].checked_sub(1)?;
        }
        (self.name(i) || self.w(i) == "super" || self.w(i) == "this").then_some(i)
    }

    /// The parts between the commas of a bracket.
    fn list(&self, open: usize) -> Vec<Range<usize>> {
        let (close, mut out, mut from, mut i) = (self.mate[open], Vec::new(), open + 1, open + 1);
        let mut types = 0;
        while i < close {
            match self.w(i) {
                "(" | "[" | "{" if self.mate[i] != NONE => i = self.mate[i],
                // `Map<A, B> x`, but not `a < b`.
                "<" if self.after_types(i).is_some_and(|e| e <= close && (self.name(e) || matches!(self.w(e), "(" | "," | ")" | "?" | "=" | "::" | "."))) => types += 1,
                ">" if types > 0 => types -= 1,
                "," if types == 0 => {
                    out.push(from..i);
                    from = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        if from < close {
            out.push(from..close);
        }
        out
    }

    /// The name of a parameter in its part of the list.
    fn parameter(&self, r: &Range<usize>) -> Option<usize> {
        let top = |i: &usize| self.outer[*i] == self.outer[r.start];
        let names = || r.clone().filter(top).filter(|i| self.name(*i));
        let value = r.clone().filter(top).find(|i| self.w(*i) == "=").unwrap_or(r.end);
        match self.ext.as_str() {
            "java" => names().rfind(|i| *i < value),
            "php" => names().find(|i| self.w(*i).starts_with('$')),
            "go" => names().next(),
            _ => {
                let colon = r.clone().filter(top).find(|i| self.w(*i) == ":").unwrap_or(value);
                names().rfind(|i| *i < colon)
            }
        }
    }

    fn is_self(&self, r: &Range<usize>) -> bool {
        self.is(&["rs", "py", "pyi"]) && r.clone().any(|i| self.w(i) == "self" || self.w(i) == "cls") && r.len() < 5
    }

    /// The parameters of a declaration, without the object itself.
    fn parameters(&self, name: usize) -> Vec<Range<usize>> {
        let Some(open) = self.parameter_bracket(name) else { return Vec::new() };
        let mut all = self.list(open);
        if all.first().is_some_and(|p| self.is_self(p)) {
            all.remove(0);
        }
        all
    }

    /// Where the parameters of a declared name begin, also of `const f = (a) => ...`.
    fn parameter_bracket(&self, name: usize) -> Option<usize> {
        if let Some(o) = self.call_bracket(name) {
            return Some(o);
        }
        let mut i = name + 1;
        if self.w(i) == ":" && self.js() && matches!(self.w(name.checked_sub(1)?), "const" | "let" | "var" | "readonly") {
            i = (i..self.end(i)).find(|x| self.w(*x) == "=" && self.outer[*x] == self.outer[name])?;
        }
        if !matches!(self.w(i), "=" | ":=") {
            return None;
        }
        i += 1;
        let first = i;
        while matches!(self.w(i), "async" | "function" | "func" | "fn") {
            i += 1;
        }
        let word = i > first && self.w(i - 1) != "async";
        if self.w(i) == "<" {
            i = self.after_types(i)?;
        }
        (self.w(i) == "(" && self.mate[i] != NONE && (word || matches!(self.w(self.mate[i] + 1), "=>" | ":"))).then_some(i)
    }

    /// Whether a function, method or class with parameters is declared by this name.
    fn is_function(&self, name: usize) -> bool {
        let before = if name == 0 { "" } else { self.w(name - 1) };
        let Some(open) = self.parameter_bracket(name) else { return false };
        if self.call_bracket(name).is_none() {
            return true;
        }
        if FUNCTION.contains(&before) || matches!(before, "class" | "record") || CONSTRUCTORS.contains(&self.w(name)) && before != "." {
            return true;
        }
        if FUNCTION.contains(&self.w(self.begin(name))) || self.is(&["kt", "kts", "go", "rs", "py", "pyi", "php"]) {
            let start = self.begin(name);
            // `fun <T> Cart.total(`, `func (c *Cart) total(`, behind `public static` as well.
            return (start..name).any(|i| FUNCTION.contains(&self.w(i)) && self.outer[i] == self.outer[name]) && !(start..name).any(|i| matches!(self.w(i), "=" | ":="));
        }
        let next = self.w(self.mate[open] + 1);
        if self.js() {
            return (next == "{" || next == ":") && !matches!(before, "." | "new" | "=" | "return" | "(" | "," | "?" | ":" | "?." | "&&" | "||");
        }
        // Java: a type or a modifier is before it, or it is a constructor.
        let typed = name > 0 && (self.name(name - 1) || matches!(before, ">" | "]" | "void" | "public" | "protected" | "private" | "}" | "{" | ";"));
        typed && (matches!(next, "{" | "throws") || (next == ";" && !matches!(before, "}" | "{" | ";" | "return")))
    }

    /// The function around a token, by its name; `None` for one without a name.
    fn function_around(&self, at: usize) -> Option<usize> {
        if self.is(&["py", "pyi"]) {
            let col = |i: usize| self.spot(i).2;
            let mut least = col(self.begin(at));
            return (0..at).rev().find(|i| {
                let first = *i == 0 || self.line(*i) != self.line(*i - 1);
                let here = first && col(*i) < least && self.outer[*i] == NONE;
                if here {
                    least = col(*i);
                }
                here && (self.w(*i) == "def" || self.w(*i) == "async")
            }).map(|i| if self.w(i) == "async" { i + 2 } else { i + 1 });
        }
        let mut o = self.outer[at];
        // `fun f() = value` and `(a) => value` have no brackets around it.
        if let Some(f) = self.expression_body(at) {
            return f;
        }
        while o != NONE {
            if self.w(o) == "{" {
                if let Some(f) = self.function_of(o) {
                    return f;
                }
            } else if let Some(f) = self.expression_body(o) {
                return f;
            }
            o = self.outer[o];
        }
        None
    }

    /// The function whose whole body is the expression around a token. `Some(None)` for one without a name.
    fn expression_body(&self, at: usize) -> Option<Option<usize>> {
        let start = self.begin(at);
        let arrow = (start..at).rev().find(|i| self.outer[*i] == self.outer[at] && self.w(*i) == "=>");
        if let Some(a) = arrow.filter(|_| self.js() || self.ext == "php") {
            return Some(self.arrow_bracket(a).and_then(|o| self.arrow_name(o)));
        }
        let kotlin = self.is(&["kt", "kts"]);
        let is = (start..at).find(|i| self.outer[*i] == self.outer[at] && self.w(*i) == "=").filter(|_| kotlin)?;
        (start..is).find(|i| self.w(*i) == "fun")?;
        (start..is).find(|i| self.name(*i) && self.is_function(*i)).map(Some)
    }

    /// The parameters before an `=>`, over the type of the result.
    fn arrow_bracket(&self, arrow: usize) -> Option<usize> {
        let close = (arrow.saturating_sub(20)..arrow).rev().take_while(|i| !matches!(self.w(*i), ";" | "=" | "=>")).find(|i| self.w(*i) == ")")?;
        Some(self.mate[close]).filter(|o| *o != NONE)
    }

    /// `f` of `const f = (a) =>`.
    fn arrow_name(&self, open: usize) -> Option<usize> {
        let start = self.begin(open);
        (start..open).find(|i| self.name(*i) && self.parameter_bracket(*i) == Some(open))
    }

    /// The function a `{` is the body of: `None` if it is another block, `Some(None)` without a name.
    fn function_of(&self, brace: usize) -> Option<Option<usize>> {
        let before = brace.checked_sub(1)?;
        match self.w(before) {
            "=>" => {
                return if self.ext == "rs" { None } else { Some(self.arrow_bracket(before).and_then(|o| self.arrow_name(o))) };
            }
            "->" if self.ext == "java" => return Some(None),
            "|" if self.ext == "rs" => return Some(None),
            _ => {}
        }
        // Back over a result type or `throws` to the parameters.
        let mut i = before;
        for _ in 0..40 {
            if self.w(i) == ")" && self.mate[i] != NONE {
                let open = self.mate[i];
                if let Some(n) = self.called(open).filter(|n| self.is_function(*n)) {
                    return Some(Some(n));
                }
                let word = open.checked_sub(1).map_or("", |b| self.w(b));
                if FUNCTION.contains(&word) {
                    return Some(self.arrow_name(open));
                }
                if self.kind(open.wrapping_sub(1)) == Some(Kind::Keyword) && word != "use" {
                    return None;
                }
                i = open;
            }
            if matches!(self.w(i), ";" | "{" | "}" | "=" | "else" | "try") {
                return None;
            }
            i = i.checked_sub(1)?;
        }
        None
    }

    /// What an expression comes to: names, calls, or where the way ends.
    fn parts(&self, r: Range<usize>) -> Vec<Part> {
        let mut out = Vec::new();
        self.split(r, &mut out, 0);
        out
    }

    fn split(&self, r: Range<usize>, out: &mut Vec<Part>, depth: usize) {
        let (mut a, mut b) = (r.start, r.end.min(self.all.len()));
        if a >= b || depth > 12 {
            return;
        }
        let top: Vec<usize> = {
            let mut v = Vec::new();
            let mut i = a;
            while i < b {
                v.push(i);
                i = if self.mate[i] != NONE && self.mate[i] > i { self.mate[i] } else { i + 1 };
            }
            v
        };
        let find = |s: &[&str]| top.iter().copied().find(|i| s.contains(&self.w(*i)));
        let first = self.w(a).to_owned();
        // Branches.
        if matches!(first.as_str(), "if" | "when" | "match" | "switch" | "try" | "unsafe") {
            let mut any = false;
            for (n, &i) in top.iter().enumerate().filter(|(_, i)| self.w(**i) == "{" && self.mate[**i] != NONE) {
                any = true;
                let arms: Vec<usize> = (i + 1..self.mate[i]).filter(|x| self.outer[*x] == i && matches!(self.w(*x), "->" | "=>")).collect();
                if matches!(first.as_str(), "when" | "match" | "switch") {
                    arms.iter().for_each(|x| self.arm(x + 1, out, depth));
                } else if n > 0 {
                    self.last(i, out, depth);
                }
            }
            // `if (a) b else c`
            if first == "if" && self.w(a + 1) == "(" && self.w(self.mate[a + 1] + 1) != "{" {
                let from = self.mate[a + 1] + 1;
                let other = top.iter().copied().find(|i| *i > from && self.w(*i) == "else");
                self.split(from..other.unwrap_or(b), out, depth + 1);
                any = true;
            }
            if let Some(e) = top.iter().copied().rfind(|i| self.w(*i) == "else").filter(|e| self.w(e + 1) != "{") {
                self.split(e + 1..b, out, depth + 1);
            }
            if any {
                return;
            }
        }
        let python = self.is(&["py", "pyi"]);
        if python && let (Some(i), Some(e)) = (find(&["if"]), find(&["else"])) {
            self.split(a..i, out, depth + 1);
            return self.split(e + 1..b, out, depth + 1);
        }
        if !self.is(&["kt", "kts", "rs", "go"])
            && let Some(q) = find(&["?"])
            && let Some(c) = top.iter().copied().rfind(|i| *i > q && self.w(*i) == ":")
        {
            self.split(q + 1..c, out, depth + 1);
            return self.split(c + 1..b, out, depth + 1);
        }
        let either: &[&str] = if self.js() { &["??", "||"] } else if python { &["or"] } else { &["??", "?:"] };
        if let Some(i) = find(either) {
            self.split(a..i, out, depth + 1);
            // `?: return` goes away.
            if !matches!(self.w(i + 1), "return" | "throw" | "continue" | "break") {
                self.split(i + 1..b, out, depth + 1);
            }
            return;
        }
        // What is around the value and doesn't change it.
        if let Some(i) = find(&["as", "satisfies"]).filter(|i| *i > a) {
            b = i;
        }
        while a < b && matches!(self.w(a), "&" | "*" | "mut" | "await" | "..." | "move" | "ref") {
            a += 1;
        }
        while b > a && matches!(self.w(b - 1), "!!" | "!" | "?") {
            b -= 1;
        }
        if a >= b {
            return;
        }
        if self.w(a) == "(" && self.mate[a] != NONE {
            if self.mate[a] == b - 1 {
                if self.ext == "rs" && self.list(a).len() > 1 {
                    return out.push(Part::End(a..b, "several values"));
                }
                return self.split(a + 1..b - 1, out, depth + 1);
            }
            // `(Cart) x`
            let next = self.mate[a] + 1;
            if self.is(&["java", "php"]) && (self.name(next) || matches!(self.w(next), "(" | "this" | "new")) {
                return self.split(next..b, out, depth + 1);
            }
        }
        out.extend(self.chain(a..b, depth));
    }

    /// The value of a branch: up to the next one, or what its block ends with.
    fn arm(&self, from: usize, out: &mut Vec<Part>, depth: usize) {
        if self.w(from) == "{" && self.mate[from] != NONE && !self.js() {
            self.last(from, out, depth);
        } else if !matches!(self.w(from), "throw" | "return" | "panic" | "unreachable" | "continue" | "break") {
            self.split(from..self.end(from), out, depth + 1);
        }
    }

    /// The value a block ends with.
    fn last(&self, open: usize, out: &mut Vec<Part>, depth: usize) {
        if let Some(r) = self.last_statement(open).filter(|r| !matches!(self.w(r.start), "return" | "throw" | "continue" | "break")) {
            self.split(r, out, depth + 1);
        }
    }

    fn last_statement(&self, open: usize) -> Option<Range<usize>> {
        let close = self.mate[open];
        let (mut i, mut from) = (open + 1, open + 1);
        while i < close {
            if self.begins(i) {
                from = i;
            }
            i = if self.mate[i] != NONE && self.mate[i] > i { self.mate[i] } else { i + 1 };
        }
        (from < close && self.w(close - 1) != ";").then_some(from..close)
    }

    /// `a.b.c`, `a.b(x)?.c()`: what is last says what it is.
    fn chain(&self, r: Range<usize>, depth: usize) -> Vec<Part> {
        let (a, mut b) = (r.start, r.end);
        let end = |why| vec![Part::End(r.clone(), why)];
        if self.w(a) == "new" {
            return end("a new object");
        }
        let template = self.w(a).contains("${") || (self.is(&["kt", "kts", "php"]) && self.w(a).starts_with('"') && self.w(a).contains('$'));
        if r.len() == 1 && self.kind(a) == Some(Kind::Constant) && template {
            return end("a text made of values");
        }
        if r.len() == 1 && (self.kind(a) == Some(Kind::Constant) || matches!(self.w(a), "null" | "nil" | "None" | "true" | "false" | "True" | "False")) {
            return end("a constant");
        }
        if r.len() == 1 && matches!(self.w(a), "this" | "self") {
            return end("the object itself");
        }
        if r.len() == 2 && self.w(a) == "-" && self.kind(a + 1) == Some(Kind::Constant) {
            return end("a constant");
        }
        let mut i = a;
        // The last name, and the bracket behind it if it is called.
        let mut last: Option<(usize, Option<usize>)> = None;
        let mut before_same = None;
        while i < b {
            if !(self.name(i) || matches!(self.w(i), "this" | "self" | "super" | "class")) {
                return if i == a && matches!(self.w(i), "[" | "{") { end("a new object") } else { end("computed") };
            }
            let bracket = self.call_bracket(i).filter(|o| *o < b);
            let same = bracket.is_some() && SAME.contains(&self.w(i)) && last.is_some();
            if !same {
                (last, before_same) = (Some((i, bracket)), None);
            } else if before_same.is_none() {
                before_same = Some(i);
            }
            i = bracket.map_or(i + 1, |o| self.mate[o] + 1);
            while i < b && matches!(self.w(i), "!!" | "!" | "?") {
                i += 1;
            }
            // `f(x) { ... }`
            if i < b && self.w(i) == "{" && self.is(&["kt", "kts"]) && self.mate[i] != NONE {
                if bracket.is_none() {
                    return end("the result of a call with a lambda");
                }
                i = self.mate[i] + 1;
            }
            if i < b && self.w(i) == "[" {
                return end("an element");
            }
            if i < b && self.member_sign(i) {
                i += 1;
            } else if i < b {
                return end(if self.w(i) == "{" { "a new object" } else { "computed" });
            }
        }
        if let Some(s) = before_same {
            b = s - 1;
        }
        let Some((name, bracket)) = last else { return end("computed") };
        match bracket {
            None if self.name(name) => vec![Part::Name(name)],
            None => end("the object itself"),
            Some(o) => {
                // `Some(x)`, `Box::new(x)`
                let wrapper = WRAPS.contains(&self.w(name)) || (self.w(name) == "new" && name >= 2 && WRAPS.contains(&self.w(name - 2)));
                let inside = self.list(o);
                if wrapper && let [one] = &inside[..] {
                    let mut out = Vec::new();
                    self.split(one.clone(), &mut out, depth + 1);
                    return out;
                }
                debug_assert!(b > a);
                vec![Part::Call(name)]
            }
        }
    }

    /// The values a function returns; of `return a, b` one or all. Each comes with which of several
    /// values it is to be asked for, as in `return f()`.
    fn results(&self, name: usize, which: Option<usize>) -> Option<Vec<(Part, Option<usize>)>> {
        let open = self.parameter_bracket(name)?;
        let mut out = Vec::new();
        let close = self.mate[open];
        let mut pick = |r: Range<usize>| {
            let mut from = r.start;
            let mut all = Vec::new();
            while from < r.end {
                let e = self.end(from).min(r.end);
                all.push(from..e);
                if self.w(e) != "," || self.ext == "rs" {
                    break;
                }
                from = e + 1;
            }
            let mut parts = Vec::new();
            if let Some(one) = which.and_then(|n| self.nth(all.first()?.clone(), n)).filter(|_| self.ext == "rs") {
                self.split(one, &mut parts, 0);
                return out.extend(parts.into_iter().map(|p| (p, None)));
            }
            match (which, &all[..]) {
                (_, []) => {}
                (_, [one]) => self.split(one.clone(), &mut parts, 0),
                (Some(n), _) => all.get(n).cloned().into_iter().for_each(|r| self.split(r, &mut parts, 0)),
                (None, [first, .., last]) => parts.push(Part::End(first.start..last.end, "several values")),
            }
            let which = which.filter(|_| all.len() == 1);
            out.extend(parts.into_iter().map(|p| (p, which)));
        };
        if self.is(&["py", "pyi"]) {
            for i in (close..self.all.len()).filter(|i| self.w(*i) == "return" && self.function_around(*i) == Some(name)) {
                if self.line(i + 1) == self.line(i) {
                    pick(i + 1..self.all.len());
                }
            }
            return Some(out);
        }
        let mut i = close + 1;
        while i < self.all.len() && !matches!(self.w(i), "{" | ";" | "=" | "=>" | "}") {
            i = if self.w(i) == "(" && self.mate[i] != NONE { self.mate[i] + 1 } else { i + 1 };
        }
        match self.w(i) {
            "=" | "=>" if self.w(i + 1) != "{" || self.is(&["kt", "kts"]) => {
                let mut parts = Vec::new();
                self.split(i + 1..self.end(i + 1), &mut parts, 0);
                out.extend(parts.into_iter().map(|p| (p, which)));
                return Some(out);
            }
            "=>" => i += 1,
            "{" => {}
            _ => return None,
        }
        let end = self.mate[i];
        if end == NONE {
            return None;
        }
        for x in (i + 1..end).filter(|x| self.w(*x) == "return") {
            if self.function_around(x) == Some(name) && !matches!(self.w(x + 1), ";" | "}" | "@") && (self.line(x + 1) == self.line(x) || !self.by_lines()) {
                pick(x + 1..end);
            }
        }
        if self.ext == "rs" {
            let mut parts = Vec::new();
            let one = which.and_then(|n| self.nth(self.last_statement(i)?, n));
            let which = which.filter(|_| one.is_none());
            match one {
                Some(one) => self.split(one, &mut parts, 0),
                None => self.last(i, &mut parts, 0),
            }
            out.extend(parts.into_iter().map(|p| (p, which)));
        }
        Some(out)
    }

    /// The value given to a name here: the range of it, and which of several it is.
    fn value(&self, name: usize) -> Option<std::result::Result<Given, &'static str>> {
        let mut i = name + 1;
        if self.ext == "rs" && let Some(v) = self.taken(name) {
            return Some(v);
        }
        // `for (Item i : items)`, `for i in items`
        let start = self.begin(name);
        if matches!(self.w(start), "for" | "foreach") || (self.outer[name] != NONE && matches!(self.w(self.outer[name].wrapping_sub(1)), "for" | "foreach")) {
            let loops = (name..self.all.len().min(name + 12)).find(|x| matches!(self.w(*x), ":" | "in" | "of" | "range" | ";" | "{" | "="));
            if loops.is_some_and(|x| !matches!(self.w(x), ";" | "{" | "=")) {
                return Some(Err("each element of a loop"));
            }
        }
        if self.ext == "php" && self.outer[name] != NONE && self.w(self.outer[name].wrapping_sub(1)) == "foreach" {
            return Some(Err("each element of a loop"));
        }
        // `{ total: value }`
        let before = name.checked_sub(1).map_or("", |b| self.w(b));
        if self.w(i) == ":" && matches!(before, "{" | ",") && self.outer[name] != NONE && self.w(self.outer[name]) == "{" && self.is_literal(self.outer[name]) {
            return Some(Ok((i + 1..self.end(i + 1), None)));
        }
        if self.w(i) == ":" || (self.ext == "go" && !matches!(self.w(i), "=" | ":=" | ",")) {
            // A type, up to the value.
            let end = self.end(i + 1);
            i = (i..end).find(|x| self.w(*x) == "=" && self.outer[*x] == self.outer[name])?;
        }
        match self.w(i) {
            "=" | ":=" => {
                let v = i + 1..self.end(i + 1);
                // One value for several names: `a, err := f()`.
                let index = (start..name).filter(|x| self.w(*x) == "," && self.outer[*x] == self.outer[name]).count();
                let several = index > 0 && self.is(&["go", "py", "pyi"]);
                Some(Ok((v, several.then_some(index))))
            }
            // Not among arguments: `f(a, strict=True)` gives `a` nothing.
            "," if self.is(&["go", "py", "pyi"]) && self.outer[name] == self.outer[start] && (self.outer[name] == NONE || self.w(self.outer[name]) == "{") => {
                let is = (i..self.all.len()).take_while(|x| *x == i || !self.begins(*x)).find(|x| matches!(self.w(*x), "=" | ":=") && self.outer[*x] == self.outer[name])?;
                let index = (start..name).filter(|x| self.w(*x) == "," && self.outer[*x] == self.outer[name]).count();
                Some(Ok((is + 1..self.end(is + 1), Some(index))))
            }
            "+=" | "-=" | "*=" | "/=" | "%=" | "|=" | "&=" | "^=" | "??=" | "**=" | "++" | "--" => Some(Err("changed in place")),
            _ if matches!(before, "++" | "--") => Some(Err("changed in place")),
            _ => {
                // `let (a, b) = value`, `const { a } = value`, `Some(x) = value`
                let mut o = self.outer[name];
                while o != NONE {
                    let before = o.checked_sub(1);
                    let own = before.is_none_or(|b| match self.w(o) {
                        "(" => self.ext == "rs" || self.called(o).is_none(),
                        "[" => !self.name(b) && !matches!(self.w(b), ")" | "]"),
                        _ => true,
                    });
                    if own && self.mate[o] != NONE && self.w(self.mate[o] + 1) == "=" {
                        return Some(Err("part of another value"));
                    }
                    o = self.outer[o];
                }
                None
            }
        }
    }

    /// Rust: what a name in a pattern stands for, or a field that is written without its value.
    fn taken(&self, name: usize) -> Option<std::result::Result<Given, &'static str>> {
        if self.shorthand(name) {
            return Some(Ok((name..name + 1, None)));
        }
        let (mut value, path) = self.pattern_value(name)?;
        // `let x = 5` is the same in all languages.
        if path.is_empty() && self.w(value.start - 1) == "=" {
            return None;
        }
        let mut which = None;
        for step in path {
            match step {
                Taking::Whole => {}
                // What is around it, which is as far as the way is known.
                Taking::Part => break,
                Taking::Nth(n) => match self.nth(value.clone(), n) {
                    Some(r) => value = r,
                    None if which.is_none() => which = Some(n),
                    None => return Some(Err("part of another value")),
                },
            }
        }
        Some(Ok((value, which)))
    }

    /// Rust: whether a name stands in a `use`.
    fn imported(&self, name: usize) -> bool {
        let mut i = name;
        while self.ext == "rs" && self.outer[i] != NONE && self.w(self.outer[i]) == "{" && self.w(self.outer[i].wrapping_sub(1)) == "::" {
            i = self.outer[i];
        }
        self.ext == "rs" && (self.begin(i)..i).any(|x| self.w(x) == "use")
    }

    /// Rust: `Order { price }`
    fn shorthand(&self, name: usize) -> bool {
        let o = self.outer[name];
        self.ext == "rs"
            && o != NONE
            && self.w(o) == "{"
            && matches!(self.w(name - 1), "{" | ",")
            && matches!(self.w(name + 1), "}" | ",")
            && self.is_literal(o)
            && self.pattern_value(name).is_none()
    }

    /// Rust: the variable or parameter that `Order { price }` takes, which engines answer with the field.
    fn local(&self, name: usize) -> Option<usize> {
        let word = self.w(name);
        for i in (0..name).rev().filter(|i| self.outer[*i] == NONE || self.mate[self.outer[*i]] > name || self.w(self.outer[*i]) != "{") {
            if self.w(i) == word && !self.member_sign(i.wrapping_sub(1)) && (self.pattern_value(i).is_some() || self.w(i - 1) == "|" || (self.outer[i] != NONE && self.called(self.outer[i]).is_some_and(|f| self.is_function(f)) && self.w(i + 1) == ":")) {
                return Some(i);
            }
            if FUNCTION.contains(&self.w(i)) && self.outer[i] != self.outer[name] {
                return None;
            }
        }
        None
    }

    /// Of a name in a pattern, the value the pattern is held against, and the way from there to the name.
    fn pattern_value(&self, name: usize) -> Option<(Range<usize>, Vec<Taking>)> {
        if self.w(name.wrapping_sub(1)) == "::" || matches!(self.w(name + 1), "::" | "(" | "{" | "!" | ".") || !self.w(name).starts_with(|c: char| c.is_lowercase() || c == '_') {
            return None;
        }
        let (mut p, mut path) = (name, Vec::new());
        loop {
            let o = self.outer[p];
            let mut i = if self.mate[p] != NONE && self.mate[p] > p { self.mate[p] + 1 } else { p + 1 };
            // Behind the pattern, at the same level.
            while i < self.all.len() && !matches!(self.w(i), "=" | "=>" | "in" | "if" | "," | ";" | "}" | ")" | "]" | "." | "+" | "-" | "*" | "/" | "?") {
                i = if matches!(self.w(i), "(" | "[" | "{") && self.mate[i] != NONE { self.mate[i] + 1 } else { i + 1 };
            }
            let before = |words: &[&str]| {
                let mut b = p;
                while b > 0 && !matches!(self.w(b - 1), ";" | "{" | "}" | "," | "(" | "=" | "=>") {
                    b = if matches!(self.w(b - 1), ")" | "]") && self.mate[b - 1] != NONE { self.mate[b - 1] } else { b - 1 };
                    if words.contains(&self.w(b)) {
                        return true;
                    }
                }
                false
            };
            let value = match self.w(i) {
                "=" if before(&["let"]) => {
                    // `if let a = b {`, `let a = b else {`
                    let open = (i + 1..self.end(i + 1)).find(|x| self.outer[*x] == self.outer[i] && (self.w(*x) == "else" || self.w(*x) == "&&" || (self.w(*x) == "{" && self.conditional(i))));
                    Some(i + 1..open.unwrap_or_else(|| self.end(i + 1)))
                }
                "in" if before(&["for"]) => {
                    let mut end = (i + 1..self.all.len()).find(|x| self.w(*x) == "{" && self.outer[*x] == self.outer[i])?;
                    if end > i + 5 && self.w(end - 1) == ")" && ITERATES.contains(&self.w(end - 3)) && self.w(end - 4) == "." {
                        end -= 4;
                    }
                    Some(i + 1..end)
                }
                "=>" | "if" if o != NONE && self.w(o) == "{" && !before(&["if"]) => {
                    let word = self.match_of(o)?;
                    Some(word + 1..o)
                }
                _ => None,
            };
            if let Some(v) = value {
                path.reverse();
                return Some((v, path));
            }
            if o == NONE || !matches!(self.w(o), "(" | "[" | "{") || self.mate[o] == NONE {
                return None;
            }
            // Statements, and not `Name { field }`.
            if self.w(o) == "{" && !self.w(o.wrapping_sub(1)).starts_with(char::is_uppercase) {
                return None;
            }
            path.push(match self.w(o) {
                "(" if matches!(self.w(o.wrapping_sub(1)), "Some" | "Ok") => Taking::Whole,
                "(" if !self.name(o.wrapping_sub(1)) => match self.list(o) {
                    all if all.len() > 1 => Taking::Nth(all.iter().position(|r| r.contains(&p))?),
                    _ => Taking::Whole,
                },
                _ => Taking::Part,
            });
            p = o;
        }
    }

    /// Whether the `=` belongs to `if let` or `while let`.
    fn conditional(&self, is: usize) -> bool {
        let mut b = is;
        while b > 0 && !matches!(self.w(b - 1), ";" | "{" | "}" | "," | "=>") {
            b = if matches!(self.w(b - 1), ")" | "]") && self.mate[b - 1] != NONE { self.mate[b - 1] } else { b - 1 };
            if self.w(b) == "let" {
                return matches!(self.w(b.wrapping_sub(1)), "if" | "while" | "&&");
            }
        }
        false
    }

    /// The `match` whose arms a brace holds.
    fn match_of(&self, brace: usize) -> Option<usize> {
        let mut b = brace;
        while b > 0 && !matches!(self.w(b - 1), ";" | "{" | "}" | "," | "=" | "=>" | "(" | "[") {
            b = if matches!(self.w(b - 1), ")" | "]") && self.mate[b - 1] != NONE { self.mate[b - 1] } else { b - 1 };
            if self.w(b) == "match" {
                return Some(b);
            }
        }
        None
    }

    /// Of `(a, b)`, also in `Some` or `Ok`, one.
    fn nth(&self, r: Range<usize>, n: usize) -> Option<Range<usize>> {
        let mut r = r;
        while r.start < r.end && (self.w(r.start) == "&" || (matches!(self.w(r.start), "Some" | "Ok") && self.w(r.start + 1) == "(")) {
            r = if self.w(r.start) == "&" { r.start + 1..r.end } else if self.mate[r.start + 1] + 1 == r.end { r.start + 2..r.end - 1 } else { return None };
        }
        if r.start >= r.end || self.w(r.start) != "(" || self.mate[r.start] == NONE || self.mate[r.start] + 1 != r.end {
            return None;
        }
        let all = self.list(r.start);
        all.get(n).filter(|_| all.len() > 1).cloned()
    }

    /// Rust: the name that a pattern gives the value, or one of several.
    fn bound(&self, r: Range<usize>, which: Option<usize>) -> Option<usize> {
        let (mut a, b) = (r.start, r.end);
        while a < b && matches!(self.w(a), "if" | "while" | "let" | "for" | "mut" | "ref" | "&" | "&&" | "|") {
            a += 1;
        }
        let o = if matches!(self.w(a), "Some" | "Ok") { a + 1 } else { a };
        if a >= b || self.w(o) != "(" || self.mate[o] == NONE {
            let plain = self.name(a) && self.w(a).starts_with(char::is_lowercase) && (a + 1 == b || self.w(a + 1) == "if" || self.w(a + 1) == "@");
            return plain.then_some(a);
        }
        let all = self.list(o);
        match (&all[..], which) {
            ([one], _) => self.bound(one.clone(), which),
            (_, Some(n)) if o == a => self.bound(all.get(n)?.clone(), None),
            _ => None,
        }
    }

    /// Rust: the names that the arms of a `match` give the value.
    fn bound_by_arms(&self, brace: usize, which: Option<usize>) -> Vec<usize> {
        let (mut out, mut from, mut i) = (Vec::new(), brace + 1, brace + 1);
        while i < self.mate[brace] {
            if self.w(i) == "=>" {
                out.extend(self.bound(from..i, which));
                i = if self.w(i + 1) == "{" && self.mate[i + 1] != NONE { self.mate[i + 1] + 1 } else { self.end(i + 1) };
                if self.w(i) == "," {
                    i += 1;
                }
                from = i;
            } else {
                i = if matches!(self.w(i), "(" | "[" | "{") && self.mate[i] != NONE { self.mate[i] + 1 } else { i + 1 };
            }
        }
        out
    }

    /// Whether a `{` holds the fields of an object, and not statements.
    fn is_literal(&self, brace: usize) -> bool {
        let start = self.begin(brace);
        if (start..brace).any(|i| matches!(self.w(i), "struct" | "enum" | "union" | "interface" | "class" | "trait" | "impl") || (self.w(i) == "type" && self.w(i + 1) != ":")) || self.function_of(brace).is_some() {
            return false;
        }
        if self.js() {
            return !matches!(brace.checked_sub(1).map_or("", |b| self.w(b)), ")" | ";" | "{" | "}" | "else" | "try" | "do" | "");
        }
        let word = (self.value_start(brace)..brace).any(|i| matches!(self.w(i), "match" | "if" | "for" | "while" | "switch" | "loop" | "range"));
        !word && self.is(&["go", "rs"]) && brace > 0 && (self.name(brace - 1) || matches!(self.w(brace - 1), ">" | "]"))
    }

    /// What happens to the value whose last token before `after` is a use of a name.
    fn fate(&self, name: usize, after: usize, which: Option<usize>) -> Fate {
        let mut which = which;
        if self.kind(name) == Some(Kind::Constant) {
            return Fate::End("put into a text");
        }
        // From the first token of `this.a.b`.
        let mut a = name;
        while a >= 2 && self.member_sign(a - 1) {
            let b = a - 2;
            a = match self.w(b) {
                ")" | "]" if self.mate[b] != NONE => {
                    let o = self.mate[b];
                    self.called(o).unwrap_or(o)
                }
                _ => b,
            };
        }
        let mut b = after;
        for _ in 0..20 {
            let prev = a.checked_sub(1).map_or("", |p| self.w(p));
            let next = self.w(b);
            if self.member_sign(b) {
                match self.call_bracket(b + 1).filter(|_| SAME.contains(&self.w(b + 1))) {
                    Some(o) => b = self.mate[o] + 1,
                    // `for x in list.iter() {`
                    None if self.ext == "rs" && ITERATES.contains(&self.w(b + 1)) && self.w(b + 2) == "(" && self.w(b + 4) == "{" && self.begins_with(a, "in") => b += 4,
                    None => return Fate::Read,
                }
                continue;
            }
            if next == "!!" || (next == "!" && self.js()) || (next == "?" && self.ext == "rs") {
                b += 1;
                continue;
            }
            if next == "[" || next == "(" {
                return Fate::Read;
            }
            if matches!(next, "as" | "satisfies") && self.outer[b] == self.outer[a] && self.ext != "py" {
                b += 2;
                while self.w(b) == "." || self.w(b) == "?" || self.w(b) == "<" {
                    b = if self.w(b) == "<" { self.after_types(b).unwrap_or(b + 1) } else if self.w(b) == "." { b + 2 } else { b + 1 };
                }
                continue;
            }
            if next == "..." {
                b += 1;
                continue;
            }
            // `return a, b`
            let start = self.begin(a);
            if self.is(&["go", "py", "pyi"]) && self.w(start) == "return" && matches!(prev, "return" | ",") && matches!(next, "," | ";" | "}" | "") | self.begins(b) && self.outer[start] == self.outer[a] {
                let index = (start..a).filter(|x| self.w(*x) == "," && self.outer[*x] == self.outer[a]).count();
                let several = (next == "," || index > 0).then_some(index);
                return self.function_around(start).map_or(Fate::End("the result of a lambda"), |f| Fate::Returned(f, several.or(which)));
            }
            if self.ext == "rs" && next == "{" && self.outer[a] == self.outer[b] {
                match prev {
                    "match" => return Fate::Taken("matched as", self.bound_by_arms(b, which)),
                    "in" => return Fate::Taken("each element is", self.pattern_before(a - 1, "for").and_then(|r| self.bound(r, None)).into_iter().collect()),
                    "=" => return Fate::Taken("matched as", self.pattern_before(a - 1, "let").and_then(|r| self.bound(r, which)).into_iter().collect()),
                    _ => {}
                }
            }
            let ends = matches!(next, "" | ";" | "," | ")" | "]" | "}") || (self.begins(b) && next != "{") || (self.ext == "rs" && next == "else" && prev == "=");
            // The arm of a `match` or `when`.
            if ends && prev == if self.ext == "rs" { "=>" } else { "->" } && self.is(&["rs", "kt", "kts"]) && self.outer[a] != NONE {
                match self.choice(self.outer[a]) {
                    Some(whole) => (a, b) = whole,
                    None => return Fate::End("the result of a lambda"),
                }
                continue;
            }
            if matches!(prev, "&" | "*" | "mut" | "await" | "..." | "move" | "new") {
                let p2 = a.checked_sub(2).map_or("", |p| self.w(p));
                let binary = matches!(prev, "&" | "*") && a >= 2 && (self.name(a - 2) || matches!(self.kind(a - 2), Some(Kind::Constant)) || matches!(p2, ")" | "]"));
                if !binary {
                    a -= 1;
                    continue;
                }
            }
            // Either way of a branch.
            let either = matches!(prev, "??" | "?:" | "else") || (prev == "||" && self.js()) || (matches!(next, "??" | "?:" | "else") && !ends) || (next == "||" && self.js());
            let ternary = !self.is(&["kt", "kts", "rs", "go", "py"]) && (prev == "?" || (prev == ":" && self.has_question(a)));
            if either || ternary {
                let from = self.value_start(a);
                let to = self.end(b.max(a));
                // Not for a branch that is a statement.
                if from < a || to > b {
                    let grown = (from, to);
                    if grown == (a, b) {
                        return Fate::End("computed with");
                    }
                    (a, b) = grown;
                    continue;
                }
            }
            if prev == "(" && next == ")" {
                match self.called(a - 1) {
                    None if matches!(a.checked_sub(2).map_or("", |p| self.w(p)), "if" | "while" | "switch" | "when" | "match" | "for" | "synchronized" | "catch") => return Fate::Read,
                    None => {
                        (a, b) = (a - 1, b + 1);
                        continue;
                    }
                    Some(_) => {}
                }
            }
            if !ends {
                return if matches!(next, "==" | "!=" | "===" | "!==" | "<" | ">" | "<=" | ">=" | "&&" | "{" | "?" | "in" | "is" | "instanceof" | "||") { Fate::Read } else { Fate::End("computed with") };
            }
            let o = self.outer[a];
            let in_call = o != NONE && self.w(o) == "(";
            let named = in_call && matches!(prev, "=" | ":") && a >= 3 && self.name(a - 2) && matches!(self.w(a - 3), "(" | ",");
            if in_call && (matches!(prev, "(" | ",") || named) {
                let Some(callee) = self.called(o) else {
                    return match self.w(o.wrapping_sub(1)) {
                        ")" | "]" => Fate::End("passed to a function value"),
                        // `(a, b)`
                        _ if self.ext == "rs" && which.is_none() => {
                            which = self.list(o).iter().position(|r| r.contains(&a));
                            (a, b) = (o, self.mate[o] + 1);
                            continue;
                        }
                        _ if self.kind(o.wrapping_sub(1)) == Some(Kind::Keyword) => Fate::Read,
                        _ => Fate::End("part of another value"),
                    };
                };
                if WRAPS.contains(&self.w(callee)) || (self.w(callee) == "new" && callee >= 2 && WRAPS.contains(&self.w(callee - 2))) {
                    a = if self.w(callee) == "new" { callee - 2 } else { callee };
                    b = self.mate[o] + 1;
                    continue;
                }
                let index = self.list(o).iter().position(|r| r.contains(&a)).unwrap_or(0);
                return Fate::Passed(callee, index, named.then(|| self.w(a - 2).to_owned()));
            }
            if prev == ":" && a >= 2 && o != NONE && self.w(o) == "{" && self.name(a - 2) && self.is_literal(o) {
                return Fate::Assigned(a - 2);
            }
            if o != NONE && matches!(prev, "{" | ",") && matches!(next, "}" | ",") && (self.w(o) == "[" || self.is_literal(o)) || matches!(prev, "[") || (prev == "," && o != NONE && self.w(o) == "[") {
                // `{ total }` is a field of that name, which engines don't always know as such.
                return Fate::End("part of a new object");
            }
            if prev == "return" {
                return self.function_around(a - 1).map_or(Fate::End("the result of a lambda"), |f| Fate::Returned(f, which));
            }
            if matches!(prev, "=" | ":=") {
                return self.target(a - 1, which);
            }
            if prev == "=>" && self.ext != "rs" {
                return self.function_around(a).map_or(Fate::End("the result of a lambda"), |f| Fate::Returned(f, which));
            }
            // What a block ends with.
            if next == "}" && o != NONE && self.is(&["rs", "kt", "kts"]) && self.begins(a) {
                if self.ext == "rs" && let Some(f) = self.function_of(o) {
                    return f.map_or(Fate::End("the result of a lambda"), |f| Fate::Returned(f, which));
                }
                if matches!(o.checked_sub(1).map_or("", |p| self.w(p)), "=>" | "->") {
                    (a, b) = (o, self.mate[o] + 1);
                    continue;
                }
                match self.choice(o) {
                    Some(whole) => (a, b) = whole,
                    None => return Fate::End("the result of a block"),
                }
                continue;
            }
            if matches!(prev, "throw" | "raise") {
                return Fate::End("thrown");
            }
            if matches!(prev, "in" | "of" | "range") || (prev == ":" && self.ext == "java") {
                return Fate::End("each element is used");
            }
            return if matches!(prev, "==" | "!=" | "===" | "!==" | "<" | ">" | "<=" | ">=" | "&&" | "!" | "if" | "while" | "match" | "switch" | "when" | "in" | "is" | "->") || self.begins(a) { Fate::Read } else { Fate::End("computed with") };
        }
        Fate::Read
    }

    /// Whether this word stands before a value, behind signs like `&`.
    fn begins_with(&self, a: usize, word: &str) -> bool {
        (0..a).rev().map(|i| self.w(i)).find(|w| !matches!(*w, "&" | "mut" | "*")) == Some(word)
    }

    /// The pattern between a word and the sign behind it.
    fn pattern_before(&self, sign: usize, word: &str) -> Option<Range<usize>> {
        let from = (0..sign).rev().take_while(|i| !matches!(self.w(*i), ";" | "}")).find(|i| self.w(*i) == word)?;
        let colon = (from..sign).find(|i| self.w(*i) == ":" && self.outer[*i] == self.outer[from]);
        Some(from + 1..colon.unwrap_or(sign))
    }

    /// The `if` or `match` around a block or a branch, as an expression.
    fn choice(&self, brace: usize) -> Option<(usize, usize)> {
        let mut start = self.value_start(brace);
        // `if let Some(a) = b {`
        while self.ext == "rs" && start > 0 && self.w(start - 1) == "=" && self.conditional(start - 1) {
            start = (0..start - 1).rev().find(|i| matches!(self.w(*i), "if" | "while" | "match") && self.outer[*i] == self.outer[brace])?;
        }
        let word = (start..brace).find(|i| self.outer[*i] == self.outer[brace] && matches!(self.w(*i), "if" | "match" | "when" | "try" | "unsafe"))?;
        Some((word, self.end(word)))
    }

    /// Whether a `:` before a token belongs to `a ? b : c`.
    fn has_question(&self, a: usize) -> bool {
        (self.begin(a)..a).any(|i| self.w(i) == "?" && self.outer[i] == self.outer[a])
    }

    /// Where the expression begins that a branch is part of.
    fn value_start(&self, a: usize) -> usize {
        let start = self.begin(a);
        let mut i = a;
        while i > start {
            if matches!(self.w(i - 1), "=" | ":=" | "(" | "[" | "," | "return" | "=>" | "{") {
                break;
            }
            i = if matches!(self.w(i - 1), ")" | "]" | "}") && self.mate[i - 1] != NONE { self.mate[i - 1] } else { i - 1 };
        }
        i
    }

    /// What is on the left of an `=`.
    fn target(&self, is: usize, which: Option<usize>) -> Fate {
        if self.ext == "rs" && let Some(r) = self.pattern_before(is, "let") && self.outer[r.start] == self.outer[is] && self.w(r.start) != "mut" && !self.name(r.start) | (self.w(r.start + 1) == "(") {
            return self.bound(r, which).map_or(Fate::End("taken apart"), Fate::Assigned);
        }
        let start = self.begin(is);
        let top = |i: &usize| self.outer[*i] == self.outer[is];
        if self.is(&["kt", "kts"]) && (start..is).filter(top).any(|i| self.w(i) == "fun") {
            let f = (start..is).find(|i| self.name(*i) && self.is_function(*i));
            return f.map_or(Fate::End("the result of a function"), |f| Fate::Returned(f, which));
        }
        let colon = (start..is).filter(top).find(|i| self.w(*i) == ":").filter(|_| !self.is(&["java", "php", "go"]));
        let last = colon.unwrap_or(is).wrapping_sub(1);
        let commas: Vec<usize> = (start..is).filter(top).filter(|i| self.w(*i) == ",").collect();
        if !commas.is_empty() {
            let end = |n: usize| commas.get(n).copied().unwrap_or(is).wrapping_sub(1);
            return match which.map(end).filter(|t| self.name(*t)) {
                Some(t) if self.w(t) == "_" => Fate::Read,
                Some(t) => Fate::Assigned(t),
                None => Fate::End("part of several values"),
            };
        }
        match self.w(last) {
            "]" => Fate::End("put into"),
            "_" => Fate::Read,
            _ if self.name(last) => Fate::Assigned(last),
            // Go: `var a int = b`
            _ => (start..is).filter(top).find(|i| self.name(*i)).filter(|_| self.ext == "go").map_or(Fate::End("taken apart"), Fate::Assigned),
        }
    }
}

/// One step of the way.
struct Step {
    file: usize,
    token: usize,
    how: String,
    /// Where the way ends here, and the code that says so.
    code: Option<String>,
    next: Vec<usize>,
}

/// What to look at next.
enum Todo {
    /// Where the values of a declared name come from, the one with this number of several.
    Values(usize, usize, Option<usize>),
    /// Where they go.
    Uses(usize, usize, Option<usize>),
}

pub struct Flow<'a> {
    knows: &'a dyn Knows,
    files: Vec<Rc<Source>>,
    by_path: HashMap<PathBuf, usize>,
    steps: Vec<Step>,
    seen: HashSet<(usize, usize, bool)>,
    /// Steps not taken because there are enough.
    left_out: bool,
    limit: usize,
}

type Place = (usize, usize);

const ABOVE: &str = ", as above";

/// Whether a path is that of a test, by the habits of all languages.
fn of_tests(path: &str) -> bool {
    path.split(['/', '\\']).any(|p| {
        let name = p.split('.').next().unwrap_or(p);
        matches!(name, "test" | "tests" | "__tests__") || name.ends_with("Test") || name.ends_with("Tests") || name.ends_with("_test") || name.starts_with("test_") || p.contains(".test.") || p.contains(".spec.")
    })
}

impl<'a> Flow<'a> {
    pub fn new(knows: &'a dyn Knows, limit: usize) -> Flow<'a> {
        Flow { knows, files: Vec::new(), by_path: HashMap::new(), steps: Vec::new(), seen: HashSet::new(), left_out: false, limit }
    }

    fn file(&mut self, p: &Path) -> Option<usize> {
        if let Some(i) = self.by_path.get(p) {
            return Some(*i);
        }
        let text = crate::session::read(p).ok()?;
        self.files.push(Rc::new(Source::new(p.to_owned(), text)));
        self.by_path.insert(p.to_owned(), self.files.len() - 1);
        Some(self.files.len() - 1)
    }

    fn place(&mut self, s: &Spot) -> Option<Place> {
        let f = self.file(&s.0)?;
        Some((f, self.files[f].token_at(s.1, s.2)?))
    }

    fn declared(&mut self, at: Place) -> Result<Option<Place>> {
        let here = self.files[at.0].spot(at.1);
        Ok(self.knows.declared(&here)?.and_then(|s| self.place(&s)).map(|p| self.name_in(p)))
    }

    /// Some engines point to the first word of a declaration.
    fn name_in(&self, p: Place) -> Place {
        let s = &self.files[p.0];
        let mut i = p.1;
        while !s.name(i) && i < p.1 + 6 && s.kind(i) == Some(Kind::Keyword) {
            i += 1;
        }
        if s.name(i) { (p.0, i) } else { p }
    }

    fn used(&mut self, at: Place) -> Result<Vec<Place>> {
        let here = self.files[at.0].spot(at.1);
        let all = self.knows.used(&here)?;
        let mut all: Vec<Place> = all.iter().filter_map(|s| self.place(s)).filter(|p| *p != at).collect();
        all.dedup();
        all.retain(|p| !self.files[p.0].imported(p.1));
        // What the program does comes before its tests.
        all.sort_by_key(|p| of_tests(&self.knows.shown(&self.files[p.0].path)));
        Ok(all)
    }

    fn implemented(&mut self, at: Place) -> Result<Vec<Place>> {
        let here = self.files[at.0].spot(at.1);
        let all = self.knows.implemented(&here).unwrap_or_default();
        let all: Vec<Place> = all.iter().filter_map(|s| self.place(s)).filter(|p| *p != at).collect();
        Ok(all.into_iter().map(|p| self.name_in(p)).collect())
    }

    fn step(&mut self, under: usize, at: Place, how: impl Into<String>, code: Option<String>) -> Option<usize> {
        if self.steps.len() > self.limit {
            self.left_out = true;
            return None;
        }
        let how = how.into();
        // One line for several declarations that a call may reach.
        if let Some(n) = self.steps[under].next.last().copied()
            && let s = &self.steps[n]
            && (s.file, s.token) == at
            && s.how.strip_suffix(ABOVE).unwrap_or(&s.how) == how
        {
            return Some(n);
        }
        self.steps.push(Step { file: at.0, token: at.1, how, code, next: Vec::new() });
        let n = self.steps.len() - 1;
        self.steps[under].next.push(n);
        Some(n)
    }

    /// The way of what is declared at a place, as a tree. `back` asks where it comes from.
    pub fn follow(&mut self, at: &Spot, back: bool) -> Result<Option<Value>> {
        let Some(asked) = self.place(at) else { return Ok(None) };
        let from = self.declared(asked)?.unwrap_or(asked);
        self.steps.clear();
        self.seen.clear();
        self.left_out = false;
        self.steps.push(Step { file: from.0, token: from.1, how: String::new(), code: None, next: Vec::new() });
        self.seen.insert((from.0, from.1, back));
        let mut todo = VecDeque::from([(0, if back { Todo::Values(from.0, from.1, None) } else { Todo::Uses(from.0, from.1, None) })]);
        while let Some((step, what)) = todo.pop_front() {
            match what {
                Todo::Values(f, t, which) => self.values(step, (f, t), which, &mut todo)?,
                Todo::Uses(f, t, which) => self.uses(step, (f, t), which, &mut todo)?,
            }
            if self.left_out {
                break;
            }
        }
        Ok(Some(json!({"steps": self.tree(0), "more": self.left_out})))
    }

    fn tree(&self, n: usize) -> Value {
        let one = |i: &usize| {
            let s = &self.steps[*i];
            let f = &self.files[s.file];
            let (path, line, col) = f.spot(s.token);
            let text = text::line(&f.text, line - 1).unwrap_or("").trim();
            let mut v = json!({"path": self.knows.shown(&path), "line": line, "col": col, "how": s.how, "text": text});
            if let Some(c) = &s.code {
                v["value"] = json!(c);
            }
            if !s.next.is_empty() {
                v["steps"] = self.tree(*i);
            }
            v
        };
        self.steps[n].next.iter().map(one).collect()
    }

    /// Goes on with the parts of an expression.
    fn parts(&mut self, under: usize, file: usize, parts: Vec<Part>, how: &str, which: Option<usize>, todo: &mut VecDeque<(usize, Todo)>) -> Result<()> {
        for p in parts {
            let s = self.files[file].clone();
            match p {
                Part::End(r, why) => {
                    self.step(under, (file, r.start), format!("{how}: {why}"), Some(s.code(&r)));
                }
                Part::Name(t) | Part::Call(t) => {
                    let call = matches!(p, Part::Call(_));
                    let to = self.declared((file, t))?;
                    let word = s.w(t).to_owned();
                    let Some(to) = to else {
                        let why = if call { "what a library returns" } else { "from a library" };
                        self.step(under, (file, t), format!("{how}: {why}"), Some(word));
                        continue;
                    };
                    let what = if call { format!("{how} from {word}()") } else { format!("{how} from {word}") };
                    let there = self.files[to.0].clone();
                    if call && !there.is_function(to.1) {
                        let class = there.ext == "rs" && word.starts_with(char::is_uppercase) || to.1 > 0 && matches!(there.w(to.1 - 1), "class" | "object" | "struct" | "enum" | "record" | "interface");
                        self.step(under, (file, t), format!("{how}: {}", if class { "a new object" } else { "what a function value returns" }), Some(word));
                        continue;
                    }
                    if call && to.1 > 0 && matches!(there.w(to.1 - 1), "class" | "record") {
                        self.step(under, (file, t), format!("{how}: a new object"), Some(word));
                        continue;
                    }
                    let before = self.steps.len();
                    let Some(n) = self.step(under, (file, t), what, None) else { return Ok(()) };
                    if self.seen.insert((to.0, to.1, true)) {
                        todo.push_back((n, Todo::Values(to.0, to.1, which)));
                    } else if self.steps.len() > before {
                        self.steps[n].how += ABOVE;
                    }
                }
            }
        }
        Ok(())
    }

    /// Everything that gives a declared name its value.
    fn values(&mut self, under: usize, at: Place, which: Option<usize>, todo: &mut VecDeque<(usize, Todo)>) -> Result<()> {
        let s = self.files[at.0].clone();
        if s.is_function(at.1) {
            let mut bodies = vec![at];
            let own = s.results(at.1, which);
            if own.is_none() {
                bodies = self.implemented(at)?;
            }
            for b in bodies {
                let there = self.files[b.0].clone();
                for (part, which) in there.results(b.1, which).unwrap_or_default() {
                    self.parts(under, b.0, vec![part], "returned", which, todo)?;
                }
            }
            return Ok(());
        }
        if let Some((function, index)) = self.parameter_of(at) {
            self.arguments(under, at, function, index, todo)?;
        } else if s.ext == "rs" && matches!(s.w(at.1.wrapping_sub(1)), "|" | ",") && (at.1..s.all.len()).find(|i| matches!(s.w(*i), "|" | "=" | ";" | "{" | "=>")).is_some_and(|i| s.w(i) == "|") && s.pattern_value(at.1).is_none() {
            self.step(under, at, "a parameter of a closure", Some(s.w(at.1).to_owned()));
        } else if s.ext != "rs" && s.outer[at.1] != NONE && s.w(s.outer[at.1]) == "(" && s.mate[s.outer[at.1]] != NONE && s.w(s.mate[s.outer[at.1]] + 1) == "=>" {
            self.step(under, at, "a parameter of a lambda", Some(s.w(at.1).to_owned()));
        }
        let mut all = vec![at];
        all.extend(self.used(at)?);
        let parameter = self.parameter_of(at).is_some();
        for p in all {
            let there = self.files[p.0].clone();
            let o = there.outer[p.1];
            // `f(name = value)` was found with the calls.
            if parameter && p != at && o != NONE && there.w(o) == "(" && there.called(o).is_some_and(|f| !there.is_function(f)) {
                continue;
            }
            if there.shorthand(p.1) {
                let Some(local) = there.local(p.1) else { continue };
                if (p.0, local) != at
                    && let Some(n) = self.step(under, p, format!("assigned from {}", there.w(local)), None)
                {
                    if self.seen.insert((p.0, local, true)) {
                        todo.push_back((n, Todo::Values(p.0, local, None)));
                    } else if !self.steps[n].how.ends_with(ABOVE) {
                        self.steps[n].how += ABOVE;
                    }
                }
                continue;
            }
            match there.value(p.1) {
                None => {}
                Some(Err(why)) => {
                    // Of a pattern, all of it.
                    let mut around = there.outer[p.1];
                    let mut whole = p.1;
                    while around != NONE && there.mate[around] != NONE && matches!(there.w(there.mate[around] + 1), "=" | "}" | "," | ")" | "]") {
                        if there.w(there.mate[around] + 1) == "=" {
                            whole = around;
                        }
                        around = there.outer[around];
                    }
                    let r = there.begin(whole)..there.end(whole).max(whole + 1);
                    self.step(under, p, why, Some(there.code(&r)));
                }
                Some(Ok((r, which))) => {
                    // The default of a parameter.
                    let how = match there.w(r.start.wrapping_sub(1)) {
                        _ if p == at && parameter => "default",
                        _ if there.ext == "rs" && there.pattern_value(p.1).is_some_and(|(_, way)| way.contains(&Taking::Part)) => "taken",
                        "in" if there.ext == "rs" => "each element",
                        "match" if there.ext == "rs" => "matched",
                        _ => "assigned",
                    };
                    // `a, b = 1, 2`
                    let mut parts = there.parts(r.clone());
                    if let Some(n) = which.filter(|_| there.w(r.end) == ",") {
                        let mut from = r.start;
                        for _ in 0..n {
                            from = there.end(from) + 1;
                        }
                        parts = there.parts(from..there.end(from));
                    }
                    self.parts(under, p.0, parts, how, which, todo)?;
                }
            }
        }
        Ok(())
    }

    /// The function a name is a parameter of, and the number of it.
    fn parameter_of(&self, at: Place) -> Option<(usize, usize)> {
        let s = &self.files[at.0];
        let open = s.outer[at.1];
        if open == NONE || s.w(open) != "(" {
            return None;
        }
        let f = s.called(open).filter(|f| s.is_function(*f)).or_else(|| s.arrow_name(open).filter(|f| s.is_function(*f)))?;
        let index = s.parameters(f).iter().position(|r| s.parameter(r) == Some(at.1))?;
        Some((f, index))
    }

    /// What callers pass for a parameter.
    fn arguments(&mut self, under: usize, at: Place, function: usize, index: usize, todo: &mut VecDeque<(usize, Todo)>) -> Result<()> {
        let s = self.files[at.0].clone();
        let name = s.w(at.1).trim_start_matches('$').to_owned();
        let mut calls = self.used((at.0, function))?;
        let class = (0..function).rev().find(|i| s.w(*i) == "class" && s.name(i + 1)).map(|i| i + 1).filter(|_| CONSTRUCTORS.contains(&s.w(function)));
        if let Some(class) = class.filter(|_| !calls.iter().any(|c| self.files[c.0].call_bracket(c.1).is_some())) {
            calls = self.used((at.0, class))?;
        }
        let has_self = s.parameter_bracket(function).is_some_and(|o| s.list(o).first().is_some_and(|p| s.is_self(p)));
        for c in calls {
            let there = self.files[c.0].clone();
            let Some(o) = there.call_bracket(c.1) else {
                // As a type it is mentioned in many places.
                let makes = CONSTRUCTORS.contains(&s.w(function)) || s.w(function).starts_with(char::is_uppercase);
                if !makes && c.1 > 0 && !there.is_function(c.1) && !matches!(there.w(there.begin(c.1)), "import" | "use" | "from") {
                    self.step(under, c, "passed on as a function", Some(there.w(c.1).to_owned()));
                }
                continue;
            };
            if there.is_function(c.1) {
                continue;
            }
            let args = there.list(o);
            let sign = |r: &Range<usize>| r.len() > 2 && there.w(r.start) == name && matches!(there.w(r.start + 1), "=" | ":");
            let shift = usize::from(has_self && c.1 > 0 && there.w(c.1 - 1) == "::");
            let one = args.iter().find(|r| sign(r)).map(|r| r.start + 2..r.end);
            let by_place = args.get(index + shift).filter(|r| !(r.len() > 2 && there.name(r.start) && (there.w(r.start + 1) == "=" || there.w(r.start + 1) == ":")));
            let how = format!("passed to {}", s.w(class.unwrap_or(function)));
            match one.or_else(|| by_place.cloned()) {
                Some(r) => self.parts(under, c.0, there.parts(r), &how, None, todo)?,
                // The default counts, which is looked at with the parameter itself.
                None if there.w(there.mate[o] + 1) == "{" && index >= args.len() && there.is(&["kt", "kts"]) => {
                    self.step(under, c, format!("{how}: a lambda"), None);
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Everything that happens to a declared name, or to what a function returns.
    fn uses(&mut self, under: usize, at: Place, which: Option<usize>, todo: &mut VecDeque<(usize, Todo)>) -> Result<()> {
        let function = self.files[at.0].is_function(at.1) && !matches!(self.files[at.0].w(at.1.wrapping_sub(1)), "class" | "record");
        for u in self.used(at)? {
            let s = self.files[u.0].clone();
            let mut after = u.1 + 1;
            if s.shorthand(u.1) {
                if (u.0, s.local(u.1).unwrap_or(NONE)) == at {
                    match self.declared(u)?.filter(|f| *f != at) {
                        Some(field) => self.go_on(under, u, format!("assigned to {}", s.w(u.1)), field, None, todo),
                        None => _ = self.step(under, u, "part of a new object", None),
                    }
                }
                continue;
            }
            if function {
                match s.call_bracket(u.1).filter(|_| !s.is_function(u.1)) {
                    Some(o) => after = s.mate[o] + 1,
                    None => continue,
                }
            } else if s.value(u.1).is_some() {
                continue;
            }
            match s.fate(u.1, after, which.filter(|_| function)) {
                Fate::Read => {}
                Fate::End(why) => {
                    self.step(under, u, why, None);
                }
                Fate::Assigned(t) => {
                    let to = self.declared((u.0, t))?.unwrap_or((u.0, t));
                    self.go_on(under, u, format!("assigned to {}", s.w(t)), to, None, todo);
                }
                Fate::Taken(how, names) => {
                    for t in names {
                        self.go_on(under, u, format!("{how} {}", s.w(t)), (u.0, t), None, todo);
                    }
                }
                Fate::Returned(f, which) => self.go_on(under, u, format!("returned by {}()", s.w(f)), (u.0, f), which, todo),
                Fate::Passed(callee, index, name) => {
                    let word = s.w(callee).to_owned();
                    let Some(to) = self.declared((u.0, callee))? else {
                        self.step(under, u, format!("passed to {word}() of a library"), None);
                        continue;
                    };
                    let count = s.call_bracket(callee).map_or(0, |o| s.list(o).len());
                    let to = self.constructor(to, count);
                    let shift = usize::from(callee > 0 && s.w(callee - 1) == "::" && {
                        let there = &self.files[to.0];
                        there.parameter_bracket(to.1).is_some_and(|o| there.list(o).first().is_some_and(|p| there.is_self(p)))
                    });
                    let mut targets = vec![to];
                    if self.files[to.0].results(to.1, None).is_none() && !matches!(self.files[to.0].w(to.1.wrapping_sub(1)), "class" | "record") {
                        targets.extend(self.implemented(to)?);
                    }
                    let mut found = false;
                    for t in targets {
                        let there = self.files[t.0].clone();
                        let all = there.parameters(t.1);
                        let by_name = name.as_ref().and_then(|n| all.iter().filter_map(|r| there.parameter(r)).find(|p| there.w(*p).trim_start_matches('$') == n));
                        // The last one takes all that are left.
                        let by_place = || all.get(index.checked_sub(shift)?).or(all.last().filter(|_| index >= all.len())).and_then(|r| there.parameter(r));
                        let to = if name.is_some() { by_name } else { by_place() };
                        if let Some(p) = to {
                            found = true;
                            self.go_on(under, u, format!("passed to {word}() as {}", there.w(p)), (t.0, p), None, todo);
                        }
                    }
                    if !found {
                        self.step(under, u, format!("passed to {word}()"), None);
                    }
                }
            }
        }
        Ok(())
    }

    fn go_on(&mut self, under: usize, at: Place, how: String, to: Place, which: Option<usize>, todo: &mut VecDeque<(usize, Todo)>) {
        let before = self.steps.len();
        let Some(n) = self.step(under, at, how, None) else { return };
        if self.seen.insert((to.0, to.1, false)) {
            if let Some(plain) = self.steps[n].how.strip_suffix(ABOVE) {
                self.steps[n].how = plain.to_owned();
            }
            todo.push_back((n, Todo::Uses(to.0, to.1, which)));
        } else if self.steps.len() > before {
            self.steps[n].how += ABOVE;
        }
    }

    /// Of a class that is called, its constructor with room for so many arguments.
    fn constructor(&self, at: Place, count: usize) -> Place {
        let s = &self.files[at.0];
        if at.1 == 0 || !matches!(s.w(at.1 - 1), "class" | "enum" | "record") || s.call_bracket(at.1).is_some() {
            return at;
        }
        let Some(open) = (at.1..s.all.len()).find(|i| s.w(*i) == "{" || (s.w(*i) == ":" && s.is(&["py", "pyi"]))) else { return at };
        let end = if s.w(open) == "{" { s.mate[open] } else { s.all.len() };
        let is = |i: &usize| (s.w(*i) == s.w(at.1) || CONSTRUCTORS.contains(&s.w(*i))) && s.is_function(*i);
        let all: Vec<usize> = (open..end.min(s.all.len())).filter(is).collect();
        let fits = all.iter().copied().find(|c| s.parameters(*c).len() == count);
        (at.0, fits.or(all.first().copied()).unwrap_or(at.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One file in which a name means the first of it that is declared, or `// name` lines point elsewhere.
    struct Names {
        path: PathBuf,
        text: String,
    }

    impl Names {
        fn all(&self, name: &str) -> Vec<Spot> {
            let s = Source::new(self.path.clone(), self.text.clone());
            (0..s.all.len()).filter(|i| s.w(*i) == name).map(|i| s.spot(i)).collect()
        }

        fn word(&self, at: &Spot) -> String {
            let s = Source::new(self.path.clone(), self.text.clone());
            s.w(s.token_at(at.1, at.2).unwrap()).to_owned()
        }
    }

    impl Knows for Names {
        fn declared(&self, at: &Spot) -> Result<Option<Spot>> {
            let word = self.word(at);
            Ok(self.all(&word).into_iter().next().filter(|_| !word.starts_with("lib")))
        }
        fn used(&self, at: &Spot) -> Result<Vec<Spot>> {
            Ok(self.all(&self.word(at)).into_iter().skip(1).collect())
        }
        fn implemented(&self, _: &Spot) -> Result<Vec<Spot>> {
            Ok(Vec::new())
        }
        fn shown(&self, _: &Path) -> String {
            String::new()
        }
    }

    /// `line how` of every step, indented.
    fn way(ext: &str, text: &str, name: &str, back: bool) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("a.{ext}"));
        std::fs::write(&path, text).unwrap();
        let k = Names { path, text: text.to_owned() };
        let at = k.all(name)[0].clone();
        let v = Flow::new(&k, 100).follow(&at, back).unwrap().unwrap();
        fn list(v: &Value, depth: usize, out: &mut Vec<String>) {
            for s in v.as_array().into_iter().flatten() {
                let value = s["value"].as_str().map_or(String::new(), |v| format!(" `{v}`"));
                out.push(format!("{}{} {}{value}", "  ".repeat(depth), s["line"], s["how"].as_str().unwrap()));
                list(&s["steps"], depth + 1, out);
            }
        }
        let mut out = Vec::new();
        list(&v["steps"], 0, &mut out);
        out
    }

    #[test]
    fn java() {
        let text = "class Cart {\n  private int total;\n  Cart(int start) { this.total = start; }\n  int read() { return (total); }\n  static void main() {\n    int first = Integer.libParse(\"1\");\n    Cart c = new Cart(first);\n    c.total = c.big ? 5 : c.read();\n    int shown = c.read();\n    libPrint(shown);\n    int more = shown + 1;\n  }\n}\n";
        assert_eq!(
            way("java", text, "total", true),
            ["3 assigned from start", "  7 passed to Cart from first", "    6 assigned: what a library returns `libParse`", "8 assigned: a constant `5`", "8 assigned from read()", "  4 returned from total, as above"]
        );
        assert_eq!(way("java", text, "first", false), ["7 passed to Cart() as start", "  3 assigned to total", "    4 returned by read()", "      8 assigned to total, as above", "      9 assigned to shown", "        10 passed to libPrint() of a library", "        11 computed with"]);
    }

    #[test]
    fn kotlin() {
        let text = "class Cart(val total: Int, name: String = \"x\")\nfun size(n: Int): Int = if (n > 2) n else limit\nval limit = 7\nfun main() {\n    val c = Cart(name = \"y\", total = size(3))\n    val got = c.total ?: return\n    libPrint(got)\n    var other = size(limit)\n    other += 1\n}\n";
        assert_eq!(way("kt", text, "total", true), ["5 passed to Cart from size()", "  2 returned from n", "    5 passed to size: a constant `3`", "    8 passed to size from limit, as above", "  2 returned from limit", "    3 assigned: a constant `7`"]);
        assert_eq!(way("kt", text, "other", true), ["8 assigned from size()", "  2 returned from n", "    5 passed to size: a constant `3`", "    8 passed to size from limit, as above", "  2 returned from limit", "    3 assigned: a constant `7`", "9 changed in place `other += 1`"]);
        assert_eq!(way("kt", text, "total", false), ["6 assigned to got", "  7 passed to libPrint() of a library"]);
    }

    #[test]
    fn typescript() {
        let text = "export const pay = async (sum: number, note?: string): Promise<number> => {\n  const all = { amount: sum, note }\n  return all.amount\n}\nfunction start(input: string) {\n  const wanted = Number.libParse(input) || 1\n  const paid = await pay(wanted)\n  const { x } = libRead(paid)\n  return [1].map((v) => x)\n}\n";
        assert_eq!(way("ts", text, "paid", true), ["7 assigned from pay()", "  3 returned from amount", "    2 assigned from sum", "      7 passed to pay from wanted", "        6 assigned: what a library returns `libParse`", "        6 assigned: a constant `1`"]);
        assert_eq!(way("ts", text, "wanted", false), ["7 passed to pay() as sum", "  2 assigned to amount", "    3 returned by pay()", "      7 assigned to paid", "        8 passed to libRead() of a library"]);
        assert_eq!(way("ts", "const wait: Fn = async <T>(ms: number) => libSleep(ms);\nwait(5);\n", "ms", true), ["2 passed to wait: a constant `5`"]);
        assert_eq!(way("ts", text, "x", true), ["8 part of another value `const { x } = libRead(paid)`"]);
    }

    #[test]
    fn go_and_python() {
        let text = "package a\n\nfunc load(name string) (int, error) {\n\tif name == \"\" {\n\t\treturn 0, libErr\n\t}\n\tsize := libLen(name)\n\treturn size, nil\n}\n\nfunc main() {\n\tcount, fault := load(\"x\")\n\tlibPrint(count, fault)\n}\n";
        assert_eq!(way("go", text, "count", true), ["12 assigned from load()", "  5 returned: a constant `0`", "  8 returned from size", "    7 assigned: what a library returns `libLen`"]);
        let through = text.replace("load(\"x\")", "outer()").replace("func main", "func outer() (int, error) {\n\treturn load(\"y\")\n}\n\nfunc main");
        assert_eq!(way("go", &through, "fault", true), ["16 assigned from outer()", "  12 returned from load()", "    5 returned: from a library `libErr`", "    8 returned: a constant `nil`"]);
        assert_eq!(way("go", text, "fault", true), ["12 assigned from load()", "  5 returned: from a library `libErr`", "  8 returned: a constant `nil`"]);
        assert_eq!(way("go", text, "size", false), ["8 returned by load()", "  12 assigned to count", "    13 passed to libPrint() of a library"]);
        let text = "class Cart:\n    def __init__(self, total=0):\n        self.sum = total\n\n    def read(self):\n        def inner():\n            return 9\n        return self.sum\n\ndef main():\n    c = Cart(total=5)\n    seen = c.read() if c else None\n    libprint(seen)\n";
        assert_eq!(way("py", text, "seen", true), ["12 assigned from read()", "  8 returned from sum", "    3 assigned from total", "      11 passed to Cart: a constant `5`", "      2 default: a constant `0`", "12 assigned: a constant `None`"]);
        let text = "def main():\n    fault = libFault()\n    libEnd(fault, strict=True)\n    fault, other = 1, 2\n";
        assert_eq!(way("py", text, "fault", true), ["2 assigned: what a library returns `libFault`", "4 assigned: a constant `1`"]);
    }

    #[test]
    fn rust_patterns() {
        let text = "fn pair(n: u32) -> (u32, u32) {\n    (n, 7)\n}\nfn main() {\n    let (a, b) = pair(3);\n    let (c, d): (u32, u32) = (b, a);\n    if let Some(e) = Some(&c) {\n        libprint(e);\n    }\n    let g = match d {\n        0 => 1,\n        big if big > 3 => big,\n        other => other,\n    };\n    let Some(h) = libread(g) else { return };\n    for item in h.iter() {\n        libprint(item);\n    }\n    libeach(|z: u32, y| z + y);\n}\n";
        assert_eq!(way("rs", text, "e", true), ["7 assigned from c", "  6 assigned from b", "    5 assigned from pair()", "      2 returned: a constant `7`"]);
        assert_eq!(way("rs", text, "other", true), ["10 matched from d", "  6 assigned from a", "    5 assigned from pair()", "      2 returned from n", "        5 passed to pair: a constant `3`"]);
        assert_eq!(way("rs", text, "item", true), ["16 each element from h", "  15 assigned: what a library returns `libread`"]);
        assert_eq!(way("rs", text, "h", false), ["16 each element is item", "  17 passed to libprint() of a library"]);
        assert_eq!(way("rs", text, "d", false), ["10 matched as big", "  12 assigned to g", "    15 passed to libread() of a library", "10 matched as other", "  13 assigned to g, as above"]);
        assert_eq!(way("rs", text, "a", false), ["6 assigned to d", "  10 matched as big", "    12 assigned to g", "      15 passed to libread() of a library", "  10 matched as other", "    13 assigned to g, as above"]);
        let arms = "fn lex(start: char) -> Token {\n    match start {\n        'a' => { libone(start) }\n        _ if libtwo(start) => return start,\n        _ => Token { start },\n    }\n}\nfn main() {\n    lex('x');\n}\n";
        assert_eq!(way("rs", arms, "start", true), ["9 passed to lex: a constant `'x'`"]);
        assert_eq!(way("rs", text, "z", true), ["19 a parameter of a closure `z`"]);
        assert_eq!(way("rs", text, "y", true), ["19 a parameter of a closure `y`"]);
    }

    #[test]
    fn rust_and_php() {
        let text = "struct Cart { total: u32 }\nimpl Cart {\n    fn new(start: u32) -> Option<Self> {\n        Some(Cart { total: start })\n    }\n    fn read(&self, plus: u32) -> u32 {\n        match plus {\n            0 => self.total,\n            _ => { let a = 1; a }\n        }\n    }\n}\nfn main() {\n    let first = 4;\n    let c = Cart::new(first).unwrap();\n    let got = c.read(first);\n    libprint(&got);\n}\n";
        assert_eq!(way("rs", text, "got", true), ["16 assigned from read()", "  8 returned from total", "    4 assigned from start", "      15 passed to new from first", "        14 assigned: a constant `4`", "  9 returned from a", "    9 assigned: a constant `1`"]);
        assert_eq!(way("rs", text, "first", false), ["15 passed to new() as start", "  4 assigned to total", "    8 returned by read()", "      16 assigned to got", "        17 passed to libprint() of a library", "16 passed to read() as plus"]);
        let text = "<?php\nfunction pay(int $sum, $note = null) {\n    $all = $sum;\n    return $all ?? $note;\n}\n$got = pay(5, note: 'x');\necho $got;\n";
        assert_eq!(way("php", text, "$got", true), ["6 assigned from pay()", "  4 returned from $all", "    3 assigned from $sum", "      6 passed to pay: a constant `5`", "  4 returned from $note", "    6 passed to pay: a constant `'x'`", "    2 default: a constant `null`"]);
    }
}
