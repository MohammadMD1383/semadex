//! `run find` and `run replace`: code by its shape. In `count($a) === 0` the variable stands for any
//! expression, however the code is laid out, and `count` is the function that the code around means.

mod matching;
mod tree;

use matching::{Bindings, Matcher};
use mago_syntax::cst::NodeKind;
use phpantom_lsp::Backend;
use phpantom_lsp::uses::Used;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower_lsp_server::LanguageServer;
use tower_lsp_server::gen_lsp_types::*;
use tree::{Leaf, MANY, Parsed, Role, Tree};

/// So many places are printed; the data has all.
const PRINTED: usize = 100;
/// Parentheses and full names are added until all is as it should be, which takes a few rounds.
const ROUNDS: usize = 6;

#[derive(Debug, Default, PartialEq)]
struct Asked {
    pattern: String,
    replacement: Option<String>,
    paths: Vec<PathBuf>,
    /// The file in which the names of the pattern are read.
    at: Option<PathBuf>,
    /// What class the object is of that a hole stands for.
    types: Vec<(String, String)>,
    apply: bool,
}

impl Asked {
    fn read(args: &[String], replaces: bool, cwd: &Path) -> Result<Asked, String> {
        let mut asked = Asked::default();
        let mut plain = Vec::new();
        let mut all = args.iter();
        while let Some(a) = all.next() {
            match a.as_str() {
                "--at" => asked.at = Some(cwd.join(all.next().ok_or("`--at` needs a file")?)),
                "--type" => {
                    let t = all.next().and_then(|t| t.split_once('=')).ok_or("`--type` needs a placeholder and a class, such as 'a=App\\Cart'")?;
                    asked.types.push((t.0.trim().trim_start_matches('$').to_owned(), t.1.trim().trim_start_matches('\\').to_owned()));
                }
                "--apply" if replaces => asked.apply = true,
                "--json" | "--yaml" => return Err(format!("`{a}` goes before the task: `semadex {a} run …`")),
                a if a.starts_with("--") && !a.contains('$') => return Err(format!("no option `{a}`")),
                a => plain.push(a),
            }
        }
        let mut plain = plain.into_iter();
        asked.pattern = plain.next().ok_or("write a pattern, such as 'count($a) === 0'")?.trim().to_owned();
        if replaces {
            asked.replacement = Some(plain.next().ok_or("write what replaces it, such as '$a === []'")?.trim().to_owned());
        }
        for p in plain {
            let p = cwd.join(p);
            asked.paths.push(crate::process::try_canonical(&p).map_err(|e| format!("{}: {e}; put a pattern in single quotes", p.display()))?);
        }
        Ok(asked)
    }
}

/// Code with holes, ready to compare or to fill.
struct Pattern {
    /// As PHP reads it, with an opening tag.
    text: String,
    parsed: Parsed,
    /// One expression, and not statements.
    is_expression: bool,
}

const OPEN: &str = "<?php ";

impl Pattern {
    fn of(written: &str) -> Result<Pattern, String> {
        Pattern::with(written, None)
    }

    /// New code, in which only what the pattern `known` has stands for other code, and else the
    /// parameters of functions in it are what they are.
    fn with(written: &str, known: Option<&HashSet<String>>) -> Result<Pattern, String> {
        let mut code = String::new();
        let mut rest = written;
        // `...$rest;` is any number of statements.
        while let Some(i) = rest.find("...") {
            let after = rest[i + 3..].trim_start();
            let name: String = after.strip_prefix('$').unwrap_or("").chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let begins = rest[..i].trim_end();
            let begins = begins.is_empty() && code.is_empty() || begins.ends_with(['{', '}', ';', ':']) || begins.is_empty() && code.trim_end().ends_with(';');
            if begins && !name.is_empty() && after[1 + name.len()..].trim_start().starts_with(';') {
                code += &format!("{}${MANY}{name}", &rest[..i]);
                rest = &after[1 + name.len()..];
            } else {
                code += &rest[..i + 3];
                rest = &rest[i + 3..];
            }
        }
        code += rest;
        let ends = code.trim_end().ends_with([';', '}']);
        let as_statements = Parsed::of(&format!("{OPEN}{code}"), true);
        let (text, mut parsed) = if ends && as_statements.error.is_none() { (format!("{OPEN}{code}"), as_statements) } else { (format!("{OPEN}{code};"), Parsed::of(&format!("{OPEN}{code};"), true)) };
        if let Some(e) = &parsed.error {
            return Err(format!("`{written}` is neither an expression nor whole statements: {e}"));
        }
        if let Some(known) = known {
            let mut own = HashSet::new();
            parsed.root.walk(&mut |t| {
                if t.kind == NodeKind::FunctionLikeParameter {
                    own.extend(t.kids.iter().filter_map(|k| k.hole.as_ref()).map(|h| h.name.clone()).filter(|n| !known.contains(n)));
                }
            });
            parsed.root.fill(&own);
        }
        let kids = &parsed.root.kids;
        let is_expression = !text.trim_end().ends_with("};") && !(ends && code.trim_end().ends_with(';')) && kids.len() == 1 && kids[0].kind == NodeKind::ExpressionStatement
            || kids.len() == 1 && kids[0].kind == NodeKind::ExpressionStatement && !code.trim_end().ends_with(';');
        if kids.is_empty() {
            return Err("the pattern is empty".into());
        }
        Ok(Pattern { text, parsed, is_expression })
    }

    fn trees(&self) -> &[Tree] {
        if self.is_expression { &self.parsed.root.kids[0].kids } else { &self.parsed.root.kids }
    }

    /// Where the code begins and ends in `text`.
    fn range(&self) -> (usize, usize) {
        if self.is_expression {
            let t = &self.parsed.root.kids[0];
            // Parentheses around it belong to it.
            (OPEN.len(), t.to - self.text[..t.to].ends_with(';') as usize)
        } else {
            (OPEN.len(), self.text.len())
        }
    }

    fn holes(&self) -> Vec<(usize, usize, String, bool)> {
        let mut out: Vec<(usize, usize, String, bool)> = Vec::new();
        self.parsed.root.walk(&mut |t| {
            if let Some(h) = &t.hole
                && !out.iter().any(|(from, to, ..)| *from <= t.from && t.to <= *to)
            {
                let to = if t.kind == NodeKind::ExpressionStatement && !self.text[..t.to].ends_with(';') { t.to + self.text[t.to..].find(';').map_or(0, |i| i + 1) } else { t.to };
                out.push((t.from, to, h.name.clone(), h.many));
            }
        });
        out
    }

    fn names(&self) -> Vec<(usize, usize, Role, String)> {
        let mut out = Vec::new();
        self.parsed.root.walk(&mut |t| {
            if let Leaf::Name { role, written, .. } = &t.leaf {
                out.push((t.from, t.to, *role, written.clone()));
            }
        });
        out
    }

    /// Words that code of this shape has to have.
    fn words(&self) -> Vec<String> {
        let mut out = BTreeSet::new();
        self.parsed.root.walk(&mut |t| match &t.leaf {
            Leaf::Member(m) => {
                out.insert(m.to_ascii_lowercase());
            }
            // An alias can stand for a class.
            Leaf::Name { role: Role::Function | Role::Constant, written, .. } => {
                out.insert(written.rsplit('\\').next().unwrap_or("").to_ascii_lowercase());
            }
            _ => {}
        });
        out.into_iter().collect()
    }
}

/// A place in a file.
struct Match {
    from: usize,
    to: usize,
    holes: BTreeMap<String, (usize, usize)>,
    objects: BTreeMap<String, usize>,
    names: BTreeMap<(Role, String), String>,
    members: Vec<usize>,
    /// Holes whose code comes with the layout around it.
    loose: BTreeSet<String>,
    /// Those that do something when they run, in the order in which they do.
    acting: Vec<String>,
    /// The classes that the members it names are of.
    of: BTreeSet<String>,
}

struct Found {
    uri: String,
    path: PathBuf,
    text: String,
    comments: Vec<(usize, usize)>,
    matches: Vec<Match>,
    /// The object could be of the class, but nothing tells.
    unsure: Vec<usize>,
}

/// What functions and constants mean, each looked up once.
struct Meanings<'b> {
    b: &'b Backend,
    known: RefCell<HashMap<(Role, String), bool>>,
}

impl Meanings<'_> {
    fn of(&self, t: &Tree) -> String {
        let Leaf::Name { role, written, full, imported } = &t.leaf else { return String::new() };
        if *role == Role::Class || *imported || written.contains('\\') || !full.contains('\\') {
            return full.clone();
        }
        let exists = *self.known.borrow_mut().entry((*role, full.clone())).or_insert_with(|| match role {
            Role::Function => self.b.file_of_function(full).is_some(),
            _ => self.b.constant_exists(&[full]),
        });
        if exists { full.clone() } else { written.clone() }
    }
}

fn collect<'t>(m: &Matcher<'_>, p: &Pattern, t: &'t Tree, out: &mut Vec<(usize, usize, Bindings<'t>)>) {
    if p.is_expression {
        if t.is_expression {
            let mut b = Bindings::default();
            if m.matches(&p.trees()[0], t, &mut b) {
                out.push((t.from, t.to, b));
            }
        }
    } else {
        let mut i = 0;
        while i < t.kids.len() {
            let run = t.kids[i..].iter().take_while(|k| k.is_statement).count();
            let mut b = Bindings::default();
            match m.begins(p.trees(), &t.kids[i..i + run], t, &mut b) {
                Some(n) => {
                    out.push((t.kids[i].from, t.kids[i + n - 1].to, b));
                    i += n;
                }
                None => i += 1,
            }
        }
    }
    t.kids.iter().for_each(|k| collect(m, p, k, out));
}

fn search(b: &Backend, uri: &str, path: &Path, p: &Pattern, words: &[String]) -> Option<Found> {
    let text = b.text_of_file(uri)?;
    let lower = text.to_ascii_lowercase();
    if !words.iter().all(|w| lower.contains(w.as_str())) {
        return None;
    }
    let parsed = Parsed::of(&text, false);
    let meanings = Meanings { b, known: RefCell::default() };
    let meaning = |t: &Tree| meanings.of(t);
    let mut all = Vec::new();
    collect(&Matcher { meaning: &meaning }, p, &parsed.root, &mut all);
    if all.is_empty() {
        return None;
    }
    all.sort_by_key(|(from, to, _)| (*from, std::cmp::Reverse(*to)));
    let matches = all
        .into_iter()
        .map(|(from, to, found)| {
            let mut acting: Vec<(usize, String)> =
                found.holes.iter().filter(|(_, b)| b.trees.iter().any(|t| t.acts())).map(|(n, b)| (b.range().0, n.clone())).collect();
            acting.sort();
            Match {
                from,
                to,
                holes: found.holes.iter().map(|(n, b)| (n.clone(), (b.range().0.max(from), b.range().1.min(to).max(from)))).collect(),
                loose: found.holes.iter().filter(|(_, b)| b.all.is_some()).map(|(n, _)| n.clone()).collect(),
                objects: found.objects,
                names: found.names,
                members: found.members,
                acting: acting.into_iter().map(|(_, n)| n).collect(),
                of: BTreeSet::new(),
            }
        })
        .collect();
    Some(Found { uri: uri.to_owned(), path: path.to_owned(), text: text.to_string(), comments: parsed.comments, matches, unsure: Vec::new() })
}

fn is_a(b: &Backend, class: &str, wanted: &str) -> bool {
    let mut open = vec![class.to_owned()];
    let mut seen = HashSet::new();
    while let Some(c) = open.pop() {
        if c.eq_ignore_ascii_case(wanted) {
            return true;
        }
        if seen.insert(c.to_ascii_lowercase())
            && let Some(info) = b.class_named(&c)
        {
            open.extend(info.used_traits.iter().chain(&info.parent_class).chain(&info.interfaces).map(|n| n.trim_start_matches('\\').to_owned()));
        }
    }
    false
}

fn full_class(b: &Backend, written: &str) -> Result<String, String> {
    let written = written.trim_start_matches('\\');
    if written.contains('\\') || b.class_named(written).is_some() {
        return if b.class_named(written).is_some() { Ok(written.to_owned()) } else { Err(format!("there is no class {written}")) };
    }
    let all = b.classes_called(written);
    match &all[..] {
        [] => Err(format!("there is no class {written}")),
        [one] => Ok(one.clone()),
        _ => Err(format!("{written} can be {}; write the full name", all.join(", "))),
    }
}

/// Keeps the places where the objects are of the classes asked for, and notes whose members are named.
fn look_at_types(b: &Backend, f: &mut Found, types: &[(String, String)]) {
    if types.is_empty() && f.matches.iter().all(|m| m.members.is_empty()) {
        return;
    }
    let mut owners: HashMap<usize, Vec<String>> = HashMap::new();
    for (at, used) in b.uses_in(&f.uri) {
        if let Used::Member { owners: o, in_comment: false, .. } = used {
            owners.insert(at as usize, o);
        }
    }
    let of = |at: &usize| owners.get(at).map(Vec::as_slice).unwrap_or_default();
    let mut unsure = Vec::new();
    f.matches.retain(|m| {
        types.iter().all(|(name, class)| {
            let all = m.objects.get(name).map(of).unwrap_or_default();
            if all.is_empty() {
                unsure.push(m.from);
            }
            !all.is_empty() && all.iter().all(|o| is_a(b, o, class))
        })
    });
    for m in &mut f.matches {
        if let Some(at) = m.members.last() {
            m.of = of(at).iter().cloned().collect();
        }
    }
    f.unsure = unsure;
}

/// A piece of the new text whose meaning has to survive.
enum Kept {
    /// It has to stay one expression. The first is the match, and with a second one what fills a hole.
    Expression(usize, Option<usize>),
    Name(Role, usize, usize, String),
    /// Where the new code of a match is.
    Place(usize),
}

struct Written {
    text: String,
    each: BTreeMap<usize, String>,
    places: Vec<(usize, usize, usize)>,
}

enum Wrong {
    Places(Vec<(usize, String)>),
    Somewhere(String),
}

struct Writer<'a> {
    b: &'a Backend,
    f: &'a Found,
    new: &'a Pattern,
    /// What the names in the new code have to mean.
    names: Vec<(usize, usize, Role, String)>,
    holes: Vec<(usize, usize, String, bool)>,
    left: BTreeSet<usize>,
    /// Those that need parentheses, and names that need to be written in full.
    wrapped: HashSet<(usize, Option<usize>)>,
    full: HashSet<(usize, usize)>,
}

impl Writer<'_> {
    /// The matches directly inside a range.
    fn inside(&self, from: usize, to: usize, not: Option<usize>) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        for (i, m) in self.f.matches.iter().enumerate() {
            if Some(i) != not && from <= m.from && m.to <= to && !self.left.contains(&i) && out.last().is_none_or(|l| self.f.matches[*l].to <= m.from) {
                out.push(i);
            }
        }
        out
    }

    /// The code of a range with everything in it replaced.
    fn range(&self, from: usize, to: usize, not: Option<usize>, out: &mut String, kept: &mut Vec<(usize, usize, Kept)>) {
        let mut at = from;
        for i in self.inside(from, to, not) {
            let m = &self.f.matches[i];
            *out += &self.f.text[at..m.from];
            self.one(i, out, kept);
            at = m.to;
        }
        *out += &self.f.text[at..to];
    }

    fn one(&self, i: usize, out: &mut String, kept: &mut Vec<(usize, usize, Kept)>) {
        let m = &self.f.matches[i];
        let wrap = self.wrapped.contains(&(i, None));
        if wrap {
            out.push('(');
        }
        let start = out.len();
        let (from, to) = self.new.range();
        let line = self.f.text[..m.from].rfind('\n').map_or(0, |n| n + 1);
        let indent: String = self.f.text[line..].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        let fixed = |s: &str| s.replace('\n', &format!("\n{indent}"));
        enum Piece<'p> {
            Hole(usize, &'p (usize, usize, String, bool)),
            Name(usize, &'p (usize, usize, Role, String)),
        }
        let mut pieces: Vec<(usize, usize, Piece<'_>)> = self.holes.iter().enumerate().map(|(n, h)| (h.0, h.1, Piece::Hole(n, h))).collect();
        pieces.extend(self.names.iter().enumerate().map(|(n, h)| (h.0, h.1, Piece::Name(n, h))));
        pieces.sort_by_key(|p| p.0);
        let mut at = from;
        for (begin, end, piece) in pieces {
            if begin < at || end > to {
                continue;
            }
            *out += &fixed(&self.new.text[at..begin]);
            at = end;
            match piece {
                Piece::Hole(n, (_, _, name, many)) => {
                    let (mut a, mut z) = m.holes[name];
                    if m.loose.contains(name) {
                        // The layout comes from the code.
                        out.truncate(out.trim_end().len());
                        at += self.new.text[at..to].len() - self.new.text[at..to].trim_start().len();
                        let code = &self.f.text[a..z];
                        if begin == from {
                            a += code.len() - code.trim_start().len();
                        }
                        if at == to {
                            z = a.max(z - (code.len() - code.trim_end().len()));
                        }
                    } else if *many && a == z {
                        // `f($a, ...$rest)` with nothing left has a comma too many.
                        let kept_length = out.trim_end().trim_end_matches(',').len();
                        if out.trim_end().ends_with(',') {
                            out.truncate(kept_length);
                        } else {
                            let after = &self.new.text[at..];
                            at += after.len() - after.trim_start().strip_prefix(',').map_or(after, str::trim_start).len();
                        }
                        continue;
                    }
                    let wrap = self.wrapped.contains(&(i, Some(n)));
                    if wrap {
                        out.push('(');
                    }
                    let start = out.len();
                    self.range(a, z, Some(i), out, kept);
                    let is_statement = self.new.text[begin..end].ends_with(';');
                    if !*many && !is_statement {
                        kept.push((start, out.len(), Kept::Expression(i, Some(n))));
                    }
                    if wrap {
                        out.push(')');
                    }
                }
                Piece::Name(n, (_, _, role, written)) => {
                    let wanted = m.names.get(&(*role, written.clone())).cloned().unwrap_or_else(|| self.meant(*role, written));
                    let start = out.len();
                    if self.full.contains(&(i, n)) {
                        out.push('\\');
                        *out += &wanted;
                    } else {
                        *out += written;
                    }
                    kept.push((start, out.len(), Kept::Name(*role, i, n, wanted)));
                }
            }
        }
        *out += &fixed(&self.new.text[at..to]);
        kept.push((start, out.len(), Kept::Place(i)));
        if self.new.is_expression {
            kept.push((start, out.len(), Kept::Expression(i, None)));
        }
        if wrap {
            out.push(')');
        }
    }

    fn meant(&self, role: Role, written: &str) -> String {
        match role {
            Role::Class => full_class(self.b, written).unwrap_or_else(|_| written.trim_start_matches('\\').to_owned()),
            _ => written.trim_start_matches('\\').to_owned(),
        }
    }

    /// The new text of the file, and of each match. An error is about the file as a whole.
    fn write(&mut self) -> Result<Written, Wrong> {
        for _ in 0..ROUNDS {
            let (mut out, mut kept) = (String::new(), Vec::new());
            self.range(0, self.f.text.len(), None, &mut out, &mut kept);
            let parsed = Parsed::of(&out, false);
            let mut expressions: HashSet<(usize, usize)> = HashSet::new();
            let mut names: HashMap<usize, String> = HashMap::new();
            let mut bare: HashSet<(usize, usize)> = HashSet::new();
            let meanings = Meanings { b: self.b, known: RefCell::default() };
            parsed.root.walk(&mut |t| {
                bare.extend(t.refused(&out));
                if t.is_expression || t.selects || matches!(t.leaf, Leaf::Variable(_)) {
                    expressions.insert((t.from, t.to));
                }
                if matches!(t.leaf, Leaf::Name { .. }) {
                    names.insert(t.from, meanings.of(t));
                }
            });
            let mut fine = true;
            let mut wrong = Vec::new();
            for (from, to, k) in &kept {
                match k {
                    Kept::Place(_) => {}
                    Kept::Expression(i, hole) => {
                        // Parentheses around it are not part of the tree.
                        let (mut a, mut z) = (*from, *to);
                        while !expressions.contains(&(a, z)) && out[a..z].starts_with('(') && out[a..z].ends_with(')') {
                            let inner = &out[a + 1..z - 1];
                            (a, z) = (a + 1 + inner.len() - inner.trim_start().len(), z - 1 - (inner.len() - inner.trim_end().len()));
                            if a >= z {
                                break;
                            }
                        }
                        if !expressions.contains(&(a, z)) || bare.contains(&(*from, *to)) {
                            if !self.wrapped.insert((*i, *hole)) {
                                wrong.push((*i, "an expression can't stand there, such as in a text".to_owned()));
                                continue;
                            }
                            fine = false;
                        }
                    }
                    Kept::Name(role, i, n, wanted) => {
                        let same = names.get(from).is_some_and(|got| got == wanted || *role != Role::Constant && got.eq_ignore_ascii_case(wanted));
                        if !same {
                            if !self.full.insert((*i, *n)) {
                                wrong.push((*i, format!("nothing there means `{wanted}`")));
                                continue;
                            }
                            fine = false;
                        }
                    }
                }
            }
            if !wrong.is_empty() {
                return Err(Wrong::Places(wrong));
            }
            if !fine {
                continue;
            }
            if let Some(e) = parsed.error {
                return Err(Wrong::Somewhere(e));
            }
            let mut each = BTreeMap::new();
            for i in self.inside(0, self.f.text.len(), None) {
                let mut text = String::new();
                self.one(i, &mut text, &mut Vec::new());
                each.insert(i, text);
            }
            let places = kept.iter().filter_map(|(from, to, k)| if let Kept::Place(i) = k { Some((*from, *to, *i)) } else { None }).collect();
            return Ok(Written { text: out, each, places });
        }
        Err(Wrong::Somewhere("it can't be written so that it keeps its meaning".into()))
    }
}

/// Each error with where it is.
fn errors_of(b: &Backend, text: &str) -> BTreeMap<String, Vec<(usize, usize)>> {
    let mut out: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    for d in crate::compile::check(b, text).0.iter().filter(|d| d.severity == Some(DiagnosticSeverity::Error)) {
        let at = |p: Position| crate::text::offset(text, p.line, p.character);
        out.entry(crate::text::message(d).to_owned()).or_default().push((at(d.range.start), at(d.range.end)));
    }
    out
}

/// The errors that are new, each with a place.
fn worse(before: &BTreeMap<String, Vec<(usize, usize)>>, after: BTreeMap<String, Vec<(usize, usize)>>) -> Vec<(String, (usize, usize))> {
    after.into_iter().filter(|(m, all)| before.get(m).map_or(0, Vec::len) < all.len()).flat_map(|(m, all)| all.into_iter().map(move |at| (m.clone(), at))).collect()
}

/// What a file becomes, and the places that stay as they are, each with the reason.
type Rewritten = (String, BTreeMap<usize, String>, Vec<(usize, String)>);

/// Code that would stand in a function that does not have its variables, or has others of that name.
fn out_of_reach(f: &Found, m: &Match, new: &Pattern) -> Option<String> {
    fn look(t: &Tree, f: &Found, m: &Match, own: &[(Vec<String>, bool)]) -> Option<String> {
        if let Some(h) = &t.hole {
            let (from, to) = *m.holes.get(&h.name)?;
            for v in variables(&f.text[from..to]) {
                for (names, sees) in own {
                    if names.contains(&v) {
                        return Some(format!("`{v}` in it would mean the parameter of the new function"));
                    }
                    if !sees {
                        return Some(format!("the new function around it doesn't have `{v}`"));
                    }
                }
            }
            return None;
        }
        let mut own = own.to_vec();
        if matches!(t.kind, NodeKind::Closure | NodeKind::ArrowFunction) {
            let mut names = Vec::new();
            t.kids.iter().filter(|k| matches!(k.kind, NodeKind::FunctionLikeParameterList | NodeKind::ClosureUseClause)).for_each(|k| {
                k.walk(&mut |p| {
                    if p.kind == NodeKind::FunctionLikeParameter {
                        names.extend(p.kids.iter().filter_map(|k| if let Leaf::Variable(v) = &k.leaf { Some(v.clone()) } else { None }));
                    }
                })
            });
            own.push((names, t.kind == NodeKind::ArrowFunction));
        }
        t.kids.iter().find_map(|k| look(k, f, m, &own))
    }
    look(&new.parsed.root, f, m, &[])
}

/// The variables of an expression, `$this` and those that are everywhere aside.
fn variables(code: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    Parsed::of(&format!("{OPEN}{code};"), false).root.walk(&mut |t| {
        if let Leaf::Variable(v) = &t.leaf
            && tree::is_hole(v)
        {
            out.insert(v.clone());
        }
    });
    out
}

fn rewrite(b: &Backend, f: &Found, new: &Pattern) -> Rewritten {
    let holes = new.holes();
    let mut left: Vec<(usize, String)> = Vec::new();
    for (i, m) in f.matches.iter().enumerate() {
        let kept = |c: &(usize, usize)| holes.iter().filter_map(|h| m.holes.get(&h.2)).any(|(a, z)| *a <= c.0 && c.1 <= *z);
        if f.comments.iter().any(|c| m.from <= c.0 && c.1 <= m.to && !kept(c)) {
            left.push((i, "a comment in it would be lost".into()));
        } else if let Some(why) = out_of_reach(f, m, new) {
            left.push((i, why));
        }
    }
    let before = errors_of(b, &f.text);
    let judged = |left: &[(usize, String)]| {
        let skip: BTreeSet<usize> = left.iter().map(|(i, _)| *i).collect();
        let written = Writer { b, f, new, names: new.names(), holes: holes.clone(), left: skip, wrapped: HashSet::new(), full: HashSet::new() }.write()?;
        let wrong = worse(&before, errors_of(b, &written.text));
        let Some((why, _)) = wrong.first() else { return Ok(written) };
        // The innermost place around an error is the cause, or else those in it.
        let mut blamed: BTreeMap<usize, String> = BTreeMap::new();
        for (why, (from, to)) in &wrong {
            let around = written.places.iter().filter(|(a, z, _)| a <= from && from < z).min_by_key(|(a, z, _)| z - a);
            let causes: Vec<_> = around.map_or_else(|| written.places.iter().filter(|(a, _, _)| from <= a && a < to).collect(), |one| vec![one]);
            blamed.extend(causes.into_iter().map(|(_, _, i)| (*i, why.clone())));
        }
        Err(if blamed.is_empty() { Wrong::Somewhere(why.clone()) } else { Wrong::Places(blamed.into_iter().collect()) })
    };
    let written = loop {
        match judged(&left) {
            Ok(w) => break Some(w),
            Err(Wrong::Places(some)) => left.extend(some),
            Err(Wrong::Somewhere(_)) => break None,
        }
    };
    let written = written.unwrap_or_else(|| {
        // One of them or some together are wrong. The others needn't stay for that.
        let mut open = vec![(0..f.matches.len()).filter(|i| !left.iter().any(|(l, _)| l == i)).collect::<Vec<_>>()];
        let mut wrong = Vec::new();
        while let Some(some) = open.pop() {
            let others: Vec<(usize, String)> = (0..f.matches.len()).filter(|i| !some.contains(i)).map(|i| (i, String::new())).collect();
            match judged(&others) {
                Ok(_) => {}
                Err(Wrong::Somewhere(why)) if some.len() == 1 => wrong.push((some[0], why)),
                Err(Wrong::Places(all)) if some.len() == 1 => wrong.extend(all),
                Err(_) => {
                    let (a, b) = some.split_at(some.len() / 2);
                    open.extend([a.to_vec(), b.to_vec()]);
                }
            }
        }
        left.extend(wrong);
        judged(&left).unwrap_or_else(|wrong| {
            let why = match wrong {
                Wrong::Somewhere(why) => why,
                Wrong::Places(all) => all.into_iter().next().map(|(_, why)| why).unwrap_or_default(),
            };
            left = (0..f.matches.len()).map(|i| (i, why.clone())).collect();
            Written { text: f.text.clone(), each: BTreeMap::new(), places: Vec::new() }
        })
    });
    left.sort();
    (written.text, written.each, left)
}

fn first_line(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("").to_owned();
    if lines.next().is_some() { format!("{first} …") } else { first }
}

fn counted(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Errors of files as they are on disk now. Each is opened for that, as an editor would.
async fn check(b: &Backend, files: &[(String, String)]) -> BTreeMap<String, BTreeMap<String, usize>> {
    let mut out = BTreeMap::new();
    for (uri, text) in files {
        let Ok(id) = uri.parse::<Uri>() else { continue };
        let is_open = b.open_files().read().contains_key(uri);
        if is_open {
            let change = TextDocumentContentChangeEvent::TextDocumentContentChangeWholeDocument(TextDocumentContentChangeWholeDocument { text: text.clone() });
            b.did_change(DidChangeTextDocumentParams { text_document: VersionedTextDocumentIdentifier { text_document_identifier: TextDocumentIdentifier { uri: id.clone() }, version: i32::MAX }, content_changes: vec![change] }).await;
        } else {
            b.did_open(DidOpenTextDocumentParams { text_document: TextDocumentItem { uri: id.clone(), language_id: "php".into(), version: 1, text: text.clone() } }).await;
        }
        let ask = DocumentDiagnosticParams {
            text_document: TextDocumentIdentifier { uri: id.clone() },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let mut found = BTreeMap::new();
        if let Ok(DocumentDiagnosticReport::RelatedFullDocumentDiagnosticReport(r)) = crate::diagnostic(b, ask).await {
            for d in r.full_document_diagnostic_report.items.iter().filter(|d| d.severity == Some(DiagnosticSeverity::Error)) {
                *found.entry(crate::text::message(d).to_owned()).or_insert(0) += 1;
            }
        }
        out.insert(uri.clone(), found);
        if !is_open {
            b.did_close(DidCloseTextDocumentParams { text_document: TextDocumentIdentifier { uri: id } }).await;
        }
    }
    out
}

pub async fn run(b: &Backend, replaces: bool, args: Vec<String>, cwd: PathBuf) -> Result<Value, String> {
    let mut asked = Asked::read(&args, replaces, &cwd)?;
    let pattern = Pattern::of(&asked.pattern)?;
    if pattern.trees().iter().all(|t| t.hole.is_some()) {
        return Err("a placeholder alone is like all code; write something around it, such as 'count($a) === 0'".into());
    }
    let known: HashSet<String> = pattern.holes().into_iter().map(|h| h.2).collect();
    let new = asked.replacement.as_deref().map(|r| Pattern::with(r, Some(&known))).transpose()?;
    if let Some(new) = &new {
        if new.is_expression != pattern.is_expression {
            return Err("an expression can only be replaced by an expression, and statements by statements; statements end with `;`".into());
        }
        if let Some(h) = new.holes().iter().find(|h| !known.contains(&h.2)) {
            return Err(format!("`${}` is not in the pattern, so nothing tells what it stands for", h.2));
        }
        let many: HashSet<String> = pattern.holes().into_iter().filter(|h| h.3).map(|h| h.2).collect();
        if let Some(h) = new.holes().iter().find(|h| h.3 != many.contains(&h.2)) {
            return Err(format!("`...${}` stands for any number and `${}` for one; write it the same way in both", h.2, h.2));
        }
    }
    if !b.project_ready().await {
        return Err("the engine is stopping".into());
    }
    let root = b.workspace_root().read().clone().unwrap_or_else(|| cwd.clone());
    let shown = |f: &Path| crate::process::slash(f.strip_prefix(&root).unwrap_or(f));

    let (mut found, new) = tokio::task::block_in_place(|| -> Result<_, String> {
        for (name, class) in &mut asked.types {
            if !known.contains(name) {
                return Err(format!("`${name}` is not in the pattern"));
            }
            *class = full_class(b, class)?;
        }
        // The names of the new code have to be found before anything is written.
        for (_, _, role, written) in new.iter().flat_map(Pattern::names) {
            if role == Role::Class && !pattern.names().iter().any(|n| n.2 == role && n.3 == written) {
                full_class(b, &written)?;
            }
        }
        let is_asked = |f: &Path| asked.paths.is_empty() || asked.paths.iter().any(|p| f.starts_with(p));
        let files: Vec<(String, PathBuf)> = b.files_of_project().into_iter().map(|u| (crate::graph::path_of(&u), u)).filter(|(p, _)| is_asked(p)).map(|(p, u)| (u, p)).collect();
        let words = pattern.words();
        let next = AtomicUsize::new(0);
        let all = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..std::thread::available_parallelism().map_or(2, |n| n.get()).min(files.len()) {
                let work = || {
                    while let Some((uri, path)) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let one = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let mut f = search(b, uri, path, &pattern, &words)?;
                            look_at_types(b, &mut f, &asked.types);
                            Some(f)
                        }));
                        if let Ok(Some(f)) = one {
                            all.lock().unwrap_or_else(|e| e.into_inner()).push(f);
                        }
                    }
                };
                let _ = std::thread::Builder::new().stack_size(phpantom_lsp::PARSE_WORKER_STACK_SIZE).spawn_scoped(scope, work);
            }
        });
        let mut all = all.into_inner().unwrap_or_else(|e| e.into_inner());
        all.sort_by(|a: &Found, b| a.path.cmp(&b.path));
        Ok((all, new))
    })?;
    if let Some((name, _)) = asked.types.iter().find(|(n, _)| found.iter().any(|f| f.matches.iter().any(|m| !m.objects.contains_key(n))) || !is_object(&pattern, n)) {
        return Err(format!("the class of `${name}` is only known where the pattern names a member of it, as in `${name}->total()`"));
    }

    settle_names(b, &mut found, &pattern, asked.at.as_deref(), &shown)?;
    found.retain(|f| !f.matches.is_empty() || !f.unsure.is_empty());

    let (mut lines, mut data, mut left_out, mut writes) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut files = 0;
    let mut owners: BTreeMap<String, usize> = BTreeMap::new();
    for f in &found {
        let place = |at: usize| {
            let line = f.text[..at].rfind('\n').map_or(0, |n| n + 1);
            (f.text[..at].matches('\n').count() + 1, f.text[line..at].chars().count() + 1)
        };
        files += !f.matches.is_empty() as usize;
        let done = new.as_ref().map(|new| tokio::task::block_in_place(|| rewrite(b, f, new)));
        for (i, m) in f.matches.iter().enumerate() {
            let (line, column) = place(m.from);
            let at = format!("{}:{line}:{column}", shown(&f.path));
            let old = &f.text[m.from..m.to];
            let mut item = json!({"file": shown(&f.path), "line": line, "column": column, "text": old});
            let of = if m.members.is_empty() { None } else { Some(if m.of.is_empty() { "unknown".to_owned() } else { m.of.iter().cloned().collect::<Vec<_>>().join("|") }) };
            if let Some(of) = &of {
                *owners.entry(of.clone()).or_default() += 1;
                item["of"] = json!(m.of);
            }
            let Some((_, each, left)) = &done else {
                lines.push(format!("{at}  {}", first_line(old)));
                data.push(item);
                continue;
            };
            if let Some((_, why)) = left.iter().find(|(l, _)| *l == i) {
                left_out.push((format!("{at}  {}: {why}", first_line(old)), json!({"file": shown(&f.path), "line": line, "column": column, "text": old, "why": why})));
                continue;
            }
            // The one around it has the new text of both.
            let Some(text) = each.get(&i) else { continue };
            item["new"] = json!(text);
            let mut note = String::new();
            let uses: Vec<String> = new.iter().flat_map(|n| n.holes()).map(|h| h.2).collect();
            for a in &m.acting {
                let (from, to) = m.holes[a];
                let code = first_line(&f.text[from..to]);
                match uses.iter().filter(|u| *u == a).count() {
                    0 => note = format!("`{code}` no longer runs"),
                    1 => {}
                    n => note = format!("`{code}` runs {n} times now"),
                }
            }
            let order: Vec<&String> = uses.iter().filter(|u| m.acting.contains(u)).collect();
            if note.is_empty() && order.len() == m.acting.len() && !order.iter().zip(&m.acting).all(|(a, b)| *a == b) {
                note = "what stands in it runs in another order now".into();
            }
            let mut said = format!("{at}\n- {}\n+ {}", old.replace('\n', "\n- "), text.replace('\n', "\n+ "));
            if !note.is_empty() {
                item["note"] = json!(note);
                said += &format!("\n  note: {note}");
            }
            lines.push(said);
            data.push(item);
        }
        if let Some((text, ..)) = done
            && text != f.text
        {
            writes.push((f, text));
        }
    }

    let count = data.len();
    let mut out = lines.iter().take(PRINTED).cloned().collect::<Vec<_>>().join("\n");
    if count > PRINTED {
        out += &format!("\n… and {} more; name a file or folder, or take --json", count - PRINTED);
    }
    if count == 0 && left_out.is_empty() {
        out = format!("no code like `{}`", asked.pattern);
    }
    let places = format!("{} in {}", counted(count, "place"), counted(files, "file"));
    let mut answer = json!({"count": count, "files": files, "matches": data, "left": left_out.iter().map(|l| l.1.clone()).collect::<Vec<_>>()});
    if !left_out.is_empty() {
        out += &format!("\n\nleft as they are:\n{}", left_out.iter().take(PRINTED).map(|l| l.0.clone()).collect::<Vec<_>>().join("\n"));
    }
    if asked.apply && !writes.is_empty() {
        let old: Vec<(String, String)> = writes.iter().map(|(f, _)| (f.uri.clone(), f.text.clone())).collect();
        let before = check(b, &old).await;
        for (f, text) in &writes {
            std::fs::write(&f.path, text).map_err(|e| format!("{}: {e}", f.path.display()))?;
        }
        let changes = old.iter().filter_map(|(u, _)| Some(FileEvent { uri: u.parse().ok()?, kind: FileChangeType::Changed })).collect();
        b.did_change_watched_files(DidChangeWatchedFilesParams { changes }).await;
        let now: Vec<(String, String)> = writes.iter().map(|(f, text)| (f.uri.clone(), text.clone())).collect();
        let after = check(b, &now).await;
        let mut errors = Vec::new();
        for (f, _) in &writes {
            let (Some(before), Some(after)) = (before.get(&f.uri), after.get(&f.uri)) else { continue };
            errors.extend(after.iter().filter(|(m, n)| before.get(*m).copied().unwrap_or(0) < **n).map(|(m, _)| format!("{}: {m}", shown(&f.path))));
        }
        out += &format!("\n\nreplaced {places}\n");
        out += &if errors.is_empty() { "no new errors in these files".to_owned() } else { format!("new errors:\n{}", errors.join("\n")) };
        answer["applied"] = json!(true);
        answer["new_errors"] = json!(errors);
    } else if count > 0 {
        out += &format!("\n\n{places}{}", if new.is_some() { "; `--apply` writes the changes" } else { "" });
    }
    let unsure: Vec<String> = found.iter().flat_map(|f| f.unsure.iter().map(|at| format!("{}:{}", shown(&f.path), f.text[..*at].matches('\n').count() + 1))).collect();
    if !unsure.is_empty() {
        answer["class_unknown"] = json!(unsure);
        let some: Vec<&str> = unsure.iter().take(10).map(String::as_str).collect();
        out += &format!("\n{} with an object of unknown class not counted: {}{}", counted(unsure.len(), "place"), some.join(", "), if unsure.len() > 10 { ", …" } else { "" });
    }
    if owners.len() > 1 && asked.types.is_empty() {
        let mut all: Vec<(&String, &usize)> = owners.iter().collect();
        all.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
        let some: Vec<String> = all.iter().take(8).map(|(c, n)| format!("{c} {n}")).collect();
        let hole = pattern.holes().into_iter().find(|h| is_object(&pattern, &h.2)).map(|h| h.2);
        let hint = hole.map(|h| format!("; `--type '{h}=CLASS'` keeps those of one class")).unwrap_or_default();
        out += &format!("\nthe member is of {}{}{hint}", some.join(", "), if all.len() > 8 { " and others" } else { "" });
    }
    Ok(json!({"ok": count > 0, "text": out.trim(), "data": answer}))
}

/// Whether the pattern names a member of what a hole stands for.
fn is_object(p: &Pattern, name: &str) -> bool {
    let mut is = false;
    p.parsed.root.walk(&mut |t| {
        let members = matches!(t.kind, NodeKind::MethodCall | NodeKind::NullSafeMethodCall | NodeKind::PropertyAccess | NodeKind::NullSafePropertyAccess | NodeKind::StaticMethodCall | NodeKind::StaticPropertyAccess | NodeKind::ClassConstantAccess);
        is |= members && t.kids.first().and_then(|k| k.hole.as_ref()).is_some_and(|h| h.name == name);
    });
    is
}

/// A name of the pattern has to mean one thing: what it means in `--at`, or what all places agree on.
fn settle_names(b: &Backend, found: &mut [Found], p: &Pattern, at: Option<&Path>, shown: &dyn Fn(&Path) -> String) -> Result<(), String> {
    let names: BTreeSet<(Role, String)> = p.names().into_iter().map(|n| (n.2, n.3)).collect();
    if names.is_empty() {
        return Ok(());
    }
    let mut meanings: BTreeMap<&(Role, String), BTreeMap<String, usize>> = BTreeMap::new();
    for n in &names {
        for m in found.iter().flat_map(|f| &f.matches) {
            if let Some(full) = m.names.get(n) {
                *meanings.entry(n).or_default().entry(full.to_ascii_lowercase()).or_default() += 1;
            }
        }
    }
    for (n, all) in meanings.into_iter().filter(|(_, all)| all.len() > 1) {
        let wanted = match at {
            Some(f) => {
                let text = std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
                let mut here = BTreeSet::new();
                let meanings = Meanings { b, known: RefCell::default() };
                Parsed::of(&text, false).root.walk(&mut |t| {
                    if let Leaf::Name { role, written, .. } = &t.leaf
                        && *role == n.0
                        && written.eq_ignore_ascii_case(&n.1)
                    {
                        here.insert(meanings.of(t).to_ascii_lowercase());
                    }
                });
                here.into_iter().find(|h| all.contains_key(h)).ok_or_else(|| format!("{} doesn't use the name `{}`", shown(f), n.1))?
            }
            None => {
                let real = |lower: &str| found.iter().flat_map(|f| &f.matches).filter_map(|m| m.names.get(n)).find(|f| f.eq_ignore_ascii_case(lower)).cloned().unwrap_or_default();
                let list: Vec<String> = all.iter().map(|(f, c)| format!("\\{}: {}", real(f), counted(*c, "place"))).collect();
                return Err(format!("`{}` means several things here; write the one you mean in full\n{}", n.1, list.join("\n")));
            }
        };
        for f in found.iter_mut() {
            f.matches.retain(|m| m.names.get(n).is_none_or(|full| full.eq_ignore_ascii_case(&wanted)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::tree::is_hole;
    use super::*;

    fn found(pattern: &str, code: &str) -> Vec<String> {
        let p = Pattern::of(pattern).unwrap();
        let parsed = Parsed::of(code, false);
        assert_eq!(parsed.error, None);
        let meaning = |t: &Tree| match &t.leaf {
            Leaf::Name { full, .. } => full.clone(),
            _ => String::new(),
        };
        let mut all = Vec::new();
        collect(&Matcher { meaning: &meaning }, &p, &parsed.root, &mut all);
        all.iter().map(|(from, to, _)| code[*from..*to].to_owned()).collect()
    }

    #[test]
    fn code_is_found_by_its_shape() {
        let code = "<?php\nif (count( $x /* all */ ) === 0 && \\count(f($y),) === 0 && count($x) == 0) { }\n";
        assert_eq!(found("count($a) === 0", code), ["count( $x /* all */ ) === 0", "\\count(f($y),) === 0"]);
        assert_eq!(found("$a === $a", "<?php f(1) === f( 1 ); $b === $c;"), ["f(1) === f( 1 )"]);
        assert_eq!(found("f(...$all)", "<?php f(); f(1, ...$b); g();"), ["f()", "f(1, ...$b)"]);
        assert_eq!(found("f($a, ...$rest, null)", "<?php f(1, null); f(1); f(1, 2, 3, null);"), ["f(1, null)", "f(1, 2, 3, null)"]);
        assert_eq!(found("array($a, 'x')", "<?php [1, \"x\"]; [1, 'y'];"), ["[1, \"x\"]"]);
        assert_eq!(found("$a->$m()", "<?php $x->go(); $x->go(1); $x?->go();"), ["$x->go()"]);
        assert_eq!(found("$this->go()", "<?php $this->GO(); $x->go();"), ["$this->GO()"]);
        assert_eq!(found("$_GET[$a]", "<?php $_GET['x']; $x['x'];"), ["$_GET['x']"]);
        assert_eq!(found("$c::$all", "<?php A::$all; A::$some;"), ["A::$all"]);
        assert_eq!(found("fn($x) => $x->$m()", "<?php fn($o) => $o->id(); fn($o) => $p->id();"), ["fn($o) => $o->id()"]);
        assert_eq!(found("$c::$m()", "<?php A::$m(); A::go(); A::$x;"), ["A::$m()", "A::go()"]);
        assert_eq!(found("[$a, $b]", "<?php [$x, $y] = [$y, $x]; foreach ($all as [$k, $v]) { }"), ["[$y, $x]"]);
        assert_eq!(found("[$a, $b] = $c", "<?php list($x, $y) = $z;"), ["list($x, $y) = $z"]);
        assert_eq!(found("foreach ($a as $v) { }", "<?php foreach ($x as &$y) { } foreach ($x as $y) { }"), ["foreach ($x as $y) { }"]);
        assert_eq!(found("(int) $a", "<?php (int)$b; (string) $b;"), ["(int)$b"]);
    }

    #[test]
    fn statements_are_found_by_their_shape() {
        let code = "<?php\nfunction f($a) {\n    if ($a) return true;\n    return false;\n}\nif ($b) { g(); return true; } else { }\n";
        assert_eq!(found("if ($c) { return true; } return false;", code), ["if ($a) return true;\n    return false;"]);
        assert_eq!(found("if ($c) { ...$any; return true; } else { }", code), ["if ($b) { g(); return true; } else { }"]);
        assert_eq!(found("return $a;", code).len(), 3);
        assert_eq!(found("foreach ($all as $k => $v) { $one; }", "<?php foreach (f() as $a => $b) echo $a; foreach ($x as $y) { h(); }"), ["foreach (f() as $a => $b) echo $a;"]);
    }

    #[test]
    fn a_pattern_is_an_expression_or_statements() {
        assert!(Pattern::of("count($a)").unwrap().is_expression);
        assert!(!Pattern::of("count($a);").unwrap().is_expression);
        assert!(Pattern::of("function () { return 1; }").unwrap().is_expression);
        assert!(!Pattern::of("if ($a) { return 1; }").unwrap().is_expression);
        assert!(Pattern::of("if ($a").is_err());
        assert!(!is_hole("$_POST") && is_hole("$_x") && !is_hole("$this"));
    }
}
