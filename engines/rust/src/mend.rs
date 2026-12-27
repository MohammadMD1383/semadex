//! Mends a function that was just extracted, going by what the compiler says about it.
//!
//! rust-analyzer doesn't see variables that only a macro names, passes a reference where a value is needed, and
//! leaves lifetimes out. Each step here changes one thing about the function or its call; the compiler has the
//! last word about all of them.

use crate::cargo::Problem;
use crate::text;
use serde_json::json;
use std::ops::Range;
use syn::spanned::Spanned;

/// The file that a function was extracted in.
pub struct Extracted<'a> {
    pub old: &'a str,
    /// The type of the variable at a place of the old text.
    pub kind: &'a dyn Fn(usize) -> Option<String>,
}

struct Made {
    name: String,
    whole: Range<usize>,
    ident: Range<usize>,
    /// What stands in the brackets.
    params: Range<usize>,
    signature: Range<usize>,
    body: Range<usize>,
    named: Vec<Param>,
    /// Whether it has `<..>` for its own parameters.
    generics: Option<usize>,
    /// It is a method.
    method: bool,
    /// The bodies of the functions before it, the last one innermost.
    around: Vec<Range<usize>>,
    /// What the function that it was taken from declares.
    local: Vec<Local>,
    /// The type parameters it declares.
    own_generics: Vec<String>,
    /// Where the conditions about them begin.
    whose: Option<usize>,
    /// Those of the code around the call.
    generics_around: Vec<Generic>,
    conditions: Vec<String>,
    /// What `Self` is there, the trait of that `impl`, and the types that it sets.
    itself: Option<Itself>,
}

#[derive(Clone)]
struct Itself {
    kind: String,
    of_trait: Option<String>,
    types: Vec<String>,
}

/// `T: Clone`
#[derive(Clone)]
struct Generic {
    name: String,
    written: String,
}

/// Something that is known only inside of a function.
struct Local {
    name: String,
    /// The line that brings it in, if it comes from elsewhere.
    import: Option<String>,
}

/// A function's body.
struct Body {
    range: Range<usize>,
    local: Vec<Local>,
    generics: Vec<Generic>,
    conditions: Vec<String>,
    itself: Option<Itself>,
}

struct Param {
    name: String,
    whole: Range<usize>,
    kind: Range<usize>,
    mutable: bool,
}

type Edits = Vec<(Range<usize>, String)>;

impl Extracted<'_> {
    /// The file's text with something mended, or `None` if nothing here helps.
    pub fn mended(&self, now: &str, problems: &[&Problem]) -> Option<String> {
        let made = Made::find(self.old, now)?;
        let mut edits = Edits::new();
        let mut parameters = Vec::new();
        // What is said about lifetimes besides mostly comes from this.
        let borrows = |p: &&Problem| p.lsp["code"] == json!("E0515") && made.body.contains(&text::offset(now, &p.lsp["range"]["start"]));
        let first: Vec<&Problem> = problems.iter().copied().filter(borrows).collect();
        let problems = if first.is_empty() { problems } else { &first[..] };
        // What the call says about a parameter counts more than what its uses say.
        let call = made.call(now)?;
        let at_call = |p: &&&Problem| call.contains(&text::offset(now, &p.lsp["range"]["start"]));
        for p in problems.iter().filter(at_call).chain(problems.iter().filter(|p| !at_call(p))) {
            let Some(more) = self.mend(now, &made, p) else { continue };
            let about = made.named.iter().find(|q| more.iter().any(|(r, _)| *r == q.kind));
            if about.is_some_and(|q| parameters.contains(&q.name)) {
                continue;
            }
            parameters.extend(about.map(|q| q.name.clone()));
            // What two problems ask for at one place is done once.
            if more.iter().all(|(r, _)| edits.iter().all(|(o, _)| o.end < r.start || r.end < o.start)) {
                edits.extend(more);
            }
        }
        if edits.is_empty() {
            return None;
        }
        edits.sort_by_key(|(r, _)| r.start);
        let mut out = now.to_owned();
        for (r, new) in edits.into_iter().rev() {
            out.replace_range(r, &new);
        }
        Some(out)
    }

    fn mend(&self, now: &str, made: &Made, p: &Problem) -> Option<Edits> {
        let said = p.lsp["message"].as_str()?;
        let at = text::offset(now, &p.lsp["range"]["start"]);
        let code = p.lsp["code"].as_str().unwrap_or("");
        let inside = made.whole.contains(&at);
        let quoted = said.split('`').nth(1).unwrap_or("");
        let call = made.call(now)?;
        // A trait that only the function it came from knows.
        if let Some((_, _, line)) = p.import().filter(|_| code == "E0599") {
            let name = line.trim().trim_end_matches(';').rsplit("::").next().unwrap_or("");
            if let Some(own) = made.local.iter().find(|l| l.name == name).and_then(|l| l.import.as_ref()) {
                return Some(vec![made.first_line(now, own)]);
            }
        }
        match code {
            "E0411" | "E0433" if inside && quoted == "Self" => made.without_self(now),
            "E0403" if inside => made.without_known(),
            "E0425"
            | "E0433"
            | "E0412"
            | "E0422"
            | "E0574"
            | "E0261"
            | "E0531"
            | "E0532"
            | "E0405"
            | "E0404"
            | "E0573"
            | "E0170"
            | "bindings_with_variant_name"
                if inside =>
            {
                match made.local.iter().find(|l| l.name == quoted) {
                    Some(Local { import: Some(line), .. }) => return Some(vec![made.first_line(now, line)]),
                    Some(_) => return made.moved_inside(now, &call),
                    None => {}
                }
                if made.generics_around.iter().any(|g| g.name == quoted) {
                    return made.with_generics(now);
                }
                // `<S as Serializer>` where the code around it writes `S: serde::Serializer`.
                let written = made.generics_around.iter().map(|g| &g.written).chain(&made.conditions);
                let path = written
                    .flat_map(|w| w.split(|c: char| !text::is_name_char(c) && c != ':'))
                    .find(|w| w.strip_suffix(quoted).is_some_and(|b| b.ends_with("::") && b.len() > 2 && !b.starts_with(':')));
                if let Some(path) = path.filter(|_| code != "E0425" && now[at..].starts_with(quoted) && !now[..at].ends_with("::")) {
                    return Some(vec![(at..at + quoted.len(), path.to_owned())]);
                }
                if let Some(path) = outer_path(now, quoted, p).filter(|_| made.signature.contains(&at) && !now[..at].ends_with("::")) {
                    return Some(vec![(at..at + quoted.len(), path)]);
                }
                let variable = code == "E0425" && said.starts_with("cannot find value");
                let Some(kind) = variable.then(|| self.kind_of(quoted, now, &call)).flatten() else {
                    // It may come from a `use some::Kind::*;` in the function.
                    let all: Vec<&String> = made.local.iter().filter(|l| l.name == "*").filter_map(|l| l.import.as_ref()).collect();
                    // Where the compiler knows places to get it from, it has to be one of them.
                    let known: Vec<&str> =
                        p.fixes.iter().flat_map(|f| &f.edits).map(|e| e.2.as_str()).filter(|t| t.contains("use ")).collect();
                    let fits = |l: &str| {
                        let from = l.trim_end_matches("*;").trim_start_matches("use ").rsplit("::").nth(1).unwrap_or("");
                        known.is_empty() || known.iter().any(|k| k.contains(&format!("{from}::{quoted}")))
                    };
                    let new = all.into_iter().find(|l| !now[made.body.clone()].contains(l.as_str()) && fits(l))?;
                    return Some(vec![made.first_line(now, new)]);
                };
                let plain = kind.starts_with('&') || is_scalar(&kind);
                let (param, arg) = match plain {
                    true => (format!("{quoted}: {kind}"), quoted.to_owned()),
                    false if kind == "String" => (format!("{quoted}: &str"), format!("&{quoted}")),
                    false => (format!("{quoted}: &{kind}"), format!("&{quoted}")),
                };
                Some(vec![added(now, &made.params, &param), added(now, &call, &arg)])
            }
            "E0106" if made.signature.contains(&at) => made.with_lifetime(now),
            // It gives a variable another value, and nothing after the call needs that.
            "E0384" | "E0596" if inside && !said.contains("`*") => {
                let q = made.named.iter().find(|q| q.name == quoted && !q.mutable)?;
                let body = made.around.last().filter(|b| b.contains(&call.end))?;
                let again = words(&now[call.end..body.end]).any(|(_, w)| w == q.name);
                let repeated = words(&now[body.start..call.start]).any(|(_, w)| ["loop", "while", "for"].contains(&w));
                (!again && !repeated).then(|| vec![(q.whole.start..q.whole.start, "mut ".to_owned())])
            }
            // The code after the call needs it, or the next round of a loop.
            "E0382" if !inside => {
                let q = made.named.iter().find(|q| q.name == quoted && !now[q.kind.clone()].starts_with('&'))?;
                let arg = argument(now, &call, made.place(q)?).filter(|a| now[a.clone()] == *quoted)?;
                let (change, kind) = (if q.mutable { "mut " } else { "" }, &now[q.kind.clone()]);
                let own = now[q.whole.start..q.kind.start].strip_prefix("mut ").unwrap_or(&now[q.whole.start..q.kind.start]);
                let param = (q.whole.start..q.kind.end, format!("{own}&{change}{kind}"));
                Some(vec![param, (arg.start..arg.start, format!("&{change}"))])
            }
            // Behind a reference where the value itself is needed.
            "E0507" => {
                let q = made.named.iter().find(|q| said.contains(&format!("`*{}`", q.name)))?;
                made.by_value(now, &call, q)
            }
            // Borrowed for a change that the compiler doesn't see any need for.
            "E0596" if call.contains(&at) => {
                let q = made.named.iter().find(|q| q.name == quoted)?;
                made.by_value(now, &call, q)
            }
            // What it returns borrows from something that it was given for good.
            "E0515" if said.contains("function parameter") => {
                let q = made.named.iter().find(|q| q.name == quoted)?;
                let (kind, arg) = (&now[q.kind.clone()], argument(now, &call, made.place(q)?)?);
                if kind.starts_with('&') {
                    return None;
                }
                // `mut a: T` becomes `a: &mut T`.
                let change = if q.mutable { "mut " } else { "" };
                let own = &now[q.whole.start..q.kind.start];
                let whole = q.whole.start..q.kind.end;
                let param = |life: &str| (whole.clone(), format!("{}&{life}{change}{kind}", own.strip_prefix("mut ").unwrap_or(own)));
                let lent = (arg.start..arg.start, format!("&{change}"));
                let written = &now[made.signature.clone()];
                if now[made.params.clone()].contains("'a") {
                    return Some(vec![param("'a "), lent]);
                }
                // With one reference there is nothing to name.
                let mut edits = vec![param(""), lent];
                for (i, _) in written.match_indices("'a") {
                    let at = made.signature.start + i;
                    edits.push(match (now[..at].ends_with(['<', '&']), &now[at + 2..]) {
                        (true, rest) if at == made.ident.end + 1 => (at - 1..at + 2 + rest.starts_with('>') as usize, String::new()),
                        (_, rest) if now[..at].ends_with('&') => (at..at + 2 + rest.starts_with(' ') as usize, String::new()),
                        _ => (at..at + 2, "'_".to_owned()),
                    });
                }
                Some(edits)
            }
            "E0282" | "E0283" | "E0284" if !inside && !made.own_generics.is_empty() => {
                let end = call.start - 1;
                let list: Vec<&str> = made.own_generics.iter().filter(|g| !g.starts_with('\'')).map(String::as_str).collect();
                (now[..end].ends_with(&made.name) && !list.is_empty()).then(|| vec![(end..end, format!("::<{}>", list.join(", ")))])
            }
            "E0594" | "E0596" => {
                let q = made.named.iter().find(|q| said.contains(&format!("`*{}`", q.name)))?;
                let kind = now[q.kind.clone()].strip_prefix('&').filter(|k| !k.starts_with("mut "))?;
                let arg = argument(now, &call, made.place(q)?)?;
                let given = now[arg.clone()].trim().strip_prefix('&')?;
                Some(vec![(q.kind.clone(), format!("&mut {kind}")), (arg.clone(), format!("&mut {given}"))])
            }
            "E0614" if now[at..].starts_with('*') && made.body.contains(&at) => {
                let (_, w) = words(&now[at..]).next()?;
                made.named.iter().any(|q| q.name == w).then(|| vec![(at..at + 1, String::new())])
            }
            "E0277" | "E0308" | "E0608" | "E0614" | "E0599" | "E0369" | "E0618" if made.body.contains(&at) => {
                let end = text::offset(now, &p.lsp["range"]["end"]);
                let is = |(i, w): &(usize, &str)| {
                    let q = made.named.iter().find(|q| q.name == *w && now[q.kind.clone()].starts_with('&'))?;
                    let i = at + i;
                    let before = now[..i].trim_end();
                    (!before.ends_with(['*', '&', '.'])).then_some((i, q))
                };
                let Some((i, q)) = words(now.get(at..end)?).find_map(|w| is(&w)) else { return made.with_conditions(now) };
                // A type that is only known by what it can do can't be copied out of a reference.
                let kind = now[q.kind.clone()].trim_start_matches('&').trim_start_matches("mut ").trim();
                if is_scalar(kind) { Some(vec![(i..i, "*".to_owned())]) } else { made.by_value(now, &call, q) }
            }
            // What it returns borrows from less than it was said to.
            "E0499" | "E0502" | "E0505" | "E0506" | "E0597" | "E0716" if !inside => {
                let back = made.params.end..made.signature.end;
                let less = if now[made.signature.clone()].contains("'b") { "'b" } else { "'static" };
                let at = now[back.clone()].match_indices("'a").map(|(i, _)| back.start + i);
                let mut edits: Edits = at.map(|i| (i..i + 2, less.to_owned())).collect();
                if edits.is_empty() {
                    return None;
                }
                // Nothing needs the name of the other one then.
                let head = made.ident.end..made.params.end;
                for (i, _) in now[head.clone()].match_indices("'a") {
                    let at = head.start + i;
                    let rest = &now[at + 2..];
                    edits.push(match rest.chars().next() {
                        Some('>') if now[..at].ends_with('<') && at < made.params.start => (at - 1..at + 3, String::new()),
                        Some(',') if at < made.params.start => (at..at + 4, String::new()),
                        Some(' ') if now[..at].ends_with('&') => (at..at + 3, String::new()),
                        _ => (at..at + 2, "'_".to_owned()),
                    });
                }
                Some(edits)
            }
            // What it proposes for these may change what the code does, such as a copy that gets the changes.
            "E0382" | "E0384" | "E0505" | "E0499" | "E0502" | "E0515" | "E0597" | "E0716" => None,
            _ => {
                // What the compiler would do, if that is about the new function only.
                let own = |r: &Range<usize>| made.whole.contains(&r.start) || call.contains(&r.start);
                let sure = p.fixes.iter().find_map(|f| {
                    let range = |v: &serde_json::Value| text::offset(now, &v["start"])..text::offset(now, &v["end"]);
                    let edits: Edits = f.edits.iter().map(|(_, r, t)| (range(r), t.clone())).collect();
                    let harmless = |t: &str| !words(t).any(|(_, w)| ["clone", "collect", "to_owned", "mut", "static"].contains(&w));
                    (!edits.is_empty() && edits.iter().all(|(r, t)| own(r) && harmless(t))).then_some(edits)
                });
                sure.filter(|_| p.lsp["severity"] == json!(1))
            }
        }
    }

    fn kind_of(&self, name: &str, now: &str, call: &Range<usize>) -> Option<String> {
        // Up to the call both texts are the same, apart from imports.
        let same = self.old.bytes().zip(now.bytes()).take_while(|(a, b)| a == b).count().min(call.start);
        let start = self.old[..self.old.floor_char_boundary(same)].rfind('\n').map_or(0, |i| i + 1);
        let is = |(i, w): (usize, &str)| (w == name).then_some(i);
        let after = words(&self.old[start..]).filter_map(is).map(|i| start + i).take(4);
        let mut before: Vec<usize> = words(&self.old[..start]).filter_map(is).collect();
        before.reverse();
        after.chain(before.into_iter().take(4)).find_map(|i| (self.kind)(i)).filter(|k| !k.contains(['{', '_']) && !k.contains("impl "))
    }
}

/// How the file can write a trait or type that the new signature names without anything that imports it.
fn outer_path(now: &str, name: &str, p: &Problem) -> Option<String> {
    let known: Vec<&str> = p
        .fixes
        .iter()
        .flat_map(|f| &f.edits)
        .filter_map(|e| e.2.trim().strip_prefix("use ")?.strip_suffix(';'))
        .filter(|path| path.rsplit("::").next() == Some(name))
        .collect();
    let mut outer = Vec::new();
    for i in syn::parse_file(now).ok()?.items {
        if let syn::Item::Use(u) = i {
            imported(&u.tree, "", &mut outer);
        }
    }
    let renamed = outer.into_iter().find(|l| {
        let line = l.import.as_deref().unwrap_or("").trim_start_matches("use ");
        line.split_once(" as ").is_some_and(|(path, _)| known.contains(&path))
    });
    // With several, the compiler decides whether the first is the one that was meant.
    let first = || known.iter().find(|k| k.starts_with("std::")).or(known.first()).map(|k| (*k).to_owned());
    renamed.map(|l| l.name).filter(|n| n != "_").or_else(first)
}

/// The type in what a hover says of a variable.
pub fn kind_in(hover: &str, name: &str) -> Option<String> {
    let line = hover.lines().find(|l| !l.starts_with("```") && !l.trim().is_empty())?.trim();
    let rest = line.strip_prefix("let ").unwrap_or(line);
    let rest = rest.strip_prefix("mut ").unwrap_or(rest).strip_prefix(name)?.strip_prefix(':')?;
    let kind = rest.split(" = ").next()?.trim();
    syn::parse_str::<syn::Type>(kind).ok().map(|_| kind.to_owned())
}

fn is_scalar(kind: &str) -> bool {
    let known =
        ["bool", "char", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64", "()"];
    known.contains(&kind)
}

fn words(t: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let from = at + t[at..].find(text::is_name_char)?;
        at = t[from..].find(|c| !text::is_name_char(c)).map_or(t.len(), |n| from + n);
        Some((from, &t[from..at]))
    })
}

/// Words, and lifetimes with their quote.
fn names(t: &str) -> impl Iterator<Item = &str> {
    words(t).map(|(i, w)| if t[..i].ends_with('\'') { &t[i - 1..i + w.len()] } else { w })
}

/// One more in a list, given what stands in its brackets.
fn added(now: &str, list: &Range<usize>, new: &str) -> (Range<usize>, String) {
    let old = now[list.clone()].trim_end();
    let at = list.start + old.len();
    let comma = if old.trim().is_empty() || old.ends_with(',') { "" } else { ", " };
    (at..at, format!("{comma}{new}"))
}

/// Where the n-th argument stands.
fn argument(now: &str, call: &Range<usize>, n: usize) -> Option<Range<usize>> {
    let (mut depth, mut from, mut seen) = (0, call.start, 0);
    for (i, c) in now[call.clone()].char_indices().map(|(i, c)| (call.start + i, c)).chain([(call.end, ',')]) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                if seen == n {
                    let whole = &now[from..i];
                    let start = from + (whole.len() - whole.trim_start().len());
                    return (start < i).then(|| start..start + whole.trim().len());
                }
                (seen, from) = (seen + 1, i + 1);
            }
            _ => {}
        }
    }
    None
}

impl Made {
    fn find(old: &str, now: &str) -> Option<Made> {
        let file = syn::parse_file(now).ok()?;
        let known: std::collections::HashSet<&str> = words(old).map(|w| w.1).collect();
        let mut finder = Finder { text: now, known, bodies: Vec::new(), found: None, of_impl: None };
        syn::visit::visit_file(&mut finder, &file);
        let mut m = finder.found?;
        let start = m.call(now)?.start;
        let mut around: Vec<Body> = finder.bodies.into_iter().filter(|b| b.range.contains(&start) && b.range != m.body).collect();
        around.sort_by_key(|b| b.range.start);
        m.around = around.iter().map(|b| b.range.clone()).collect();
        // A function inside of another one doesn't see the parameters of that one.
        if let Some(b) = around.last() {
            (m.generics_around, m.conditions, m.itself) = (b.generics.clone(), b.conditions.clone(), b.itself.clone());
        }
        m.local = around.into_iter().flat_map(|b| b.local).collect();
        Some(m)
    }

    /// What stands in the brackets of its call.
    fn call(&self, now: &str) -> Option<Range<usize>> {
        let at = words(now).find(|(i, w)| *w == self.name && *i != self.ident.start)?.0 + self.name.len();
        let mut open = at;
        if now[at..].starts_with("::<") {
            open += now[at..].find('(')?;
        }
        let mut depth = 0;
        for (i, c) in now[open..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' if depth == 1 => return Some(open + 1..open + i),
                ')' => depth -= 1,
                _ if depth == 0 => return None,
                _ => {}
            }
        }
        None
    }

    /// Its place among the arguments. That of a method's object is not one.
    fn place(&self, q: &Param) -> Option<usize> {
        self.named.iter().position(|o| o.whole == q.whole)
    }

    fn by_value(&self, now: &str, call: &Range<usize>, q: &Param) -> Option<Edits> {
        let kind = now[q.kind.clone()].strip_prefix('&')?;
        let kind = kind.strip_prefix("mut ").unwrap_or(kind).trim();
        let arg = argument(now, call, self.place(q)?)?;
        let given = now[arg.clone()].strip_prefix('&')?;
        let given = given.strip_prefix("mut ").unwrap_or(given);
        let mut edits = vec![(q.kind.clone(), kind.to_owned()), (arg.clone(), given.to_owned())];
        for (i, w) in words(&now[self.body.clone()]) {
            let i = self.body.start + i;
            if w == q.name && now[..i].ends_with('*') {
                edits.push((i - 1..i, String::new()));
            }
        }
        Some(edits)
    }

    /// One lifetime for all references of the signature.
    fn with_lifetime(&self, now: &str) -> Option<Edits> {
        let written = &now[self.signature.clone()];
        if written.contains("'a") {
            return None;
        }
        let mut edits = Edits::new();
        match self.generics {
            Some(at) => edits.push((at..at, "'a, ".to_owned())),
            None => edits.push((self.ident.end..self.ident.end, "<'a>".to_owned())),
        }
        for (i, _) in written.match_indices('&') {
            let at = self.signature.start + i + 1;
            if !now[at..].starts_with('\'') {
                edits.push((at..at, "'a ".to_owned()));
            }
        }
        // `&'a mut Formatter<'b>`: one lifetime for both would borrow the thing for as long as it lives.
        let unnamed = |r: &Range<usize>| now[r.clone()].match_indices("'_").map(|(i, _)| r.start + i).collect::<Vec<_>>();
        let (given, back) = (unnamed(&self.params), unnamed(&(self.params.end..self.signature.end)));
        let two = !given.is_empty() && now[self.params.clone()].contains('&');
        edits.extend(given.iter().map(|at| (*at..at + 2, if two { "'b" } else { "'a" }.to_owned())));
        edits.extend(back.iter().enumerate().map(|(n, at)| (*at..at + 2, if two && n % 2 == 1 { "'b" } else { "'a" }.to_owned())));
        if two {
            edits[0].1 = edits[0].1.replace("'a", "'a, 'b");
        }
        Some(edits)
    }

    /// Declares the type parameters of the `impl` or the function around the call that it names, with what they can do.
    fn with_generics(&self, now: &str) -> Option<Edits> {
        let all = &self.generics_around;
        let mut needed: Vec<&str> = Vec::new();
        let mut todo: Vec<&str> = names(&now[self.whole.clone()]).collect();
        let mut conditions: Vec<&String> = Vec::new();
        while let Some(w) = todo.pop() {
            if needed.contains(&w) || !all.iter().any(|g| g.name == w) || self.own_generics.iter().any(|g| g == w) {
                continue;
            }
            needed.push(w);
            for c in self.conditions.iter().filter(|c| names(c).any(|n| n == w)) {
                if !conditions.contains(&c) && !names(c).any(|n| n == "Self") {
                    conditions.push(c);
                    todo.extend(names(c));
                }
            }
            todo.extend(all.iter().filter(|g| g.name == w).flat_map(|g| names(&g.written)).filter(|n| *n != w));
        }
        // In the order of their declaration, where lifetimes come first.
        let list: Vec<&str> = all.iter().filter(|g| needed.contains(&g.name.as_str())).map(|g| g.written.as_str()).collect();
        if list.is_empty() {
            return None;
        }
        let list = list.join(", ");
        let mut edits = match self.generics {
            // Lifetimes of its own come before.
            Some(at) if now[at..].starts_with('\'') => return None,
            Some(at) => vec![(at..at, format!("{list}, "))],
            None => vec![(self.ident.end..self.ident.end, format!("<{list}>"))],
        };
        if !conditions.is_empty() {
            let list: Vec<&str> = conditions.iter().map(|c| c.as_str()).collect();
            edits.push(match self.whose {
                Some(at) => (at..at, format!(" {},", list.join(", "))),
                None => (self.signature.end..self.body.start, self.conditions_text(now, &list)),
            });
        }
        Some(edits)
    }

    /// Writes out what `Self` was where the code came from.
    fn without_self(&self, now: &str) -> Option<Edits> {
        let own = self.itself.as_ref().filter(|_| !self.method)?;
        let mut edits = Edits::new();
        for (i, _) in words(&now[self.whole.clone()]).filter(|w| w.1 == "Self") {
            let at = self.whole.start + i;
            let member = now[at + 4..].strip_prefix("::").and_then(|r| words(r).next()).map(|w| w.1);
            let new = match (member, &own.of_trait) {
                (Some(m), Some(t)) if own.types.iter().any(|k| k == m) => format!("<{} as {t}>", own.kind),
                (Some(_), _) => format!("<{}>", own.kind),
                _ => own.kind.clone(),
            };
            edits.push((at..at + 4, new));
        }
        (!edits.is_empty()).then_some(edits)
    }

    /// Leaves out the type parameters that its `impl` declares already.
    fn without_known(&self) -> Option<Edits> {
        let known = |n: &str| self.generics_around.iter().any(|g| g.name == n);
        // The conditions are those of the `impl` too.
        if self.own_generics.is_empty() || !self.own_generics.iter().all(|g| known(g)) {
            return None;
        }
        let mut edits = vec![(self.ident.end..self.params.start - 1, String::new())];
        if let Some(at) = self.whose {
            edits.push((at - "where".len()..self.body.start, String::new()));
        }
        Some(edits)
    }

    /// Asks of the type parameters what the `impl` that the code came from asks.
    fn with_conditions(&self, now: &str) -> Option<Edits> {
        let own = &now[self.signature.clone()];
        let of_list = self.generics_around.iter().map(|g| &g.written).filter(|w| w.contains(": ") && !w.starts_with("const "));
        let new = of_list.chain(&self.conditions).filter(|c| !own.contains(c.as_str()));
        let mut new: Vec<&str> = new.map(String::as_str).filter(|c| !names(c).any(|n| n == "Self")).collect();
        new.dedup();
        if !self.method || self.whose.is_some() || new.is_empty() {
            return None;
        }
        Some(vec![(self.signature.end..self.body.start, self.conditions_text(now, &new))])
    }

    fn conditions_text(&self, now: &str, list: &[&str]) -> String {
        let start = now[..self.whole.start].rfind('\n').map_or(0, |i| i + 1);
        let indent = &now[start..start + now[start..].len() - now[start..].trim_start().len()];
        let lines: String = list.iter().map(|c| format!("{indent}    {c},\n")).collect();
        format!("\n{indent}where\n{lines}{indent}")
    }

    /// Puts a line at the start of its body.
    fn first_line(&self, now: &str, line: &str) -> (Range<usize>, String) {
        let at = self.body.start + 1;
        let rest = &now[at..self.body.end];
        let gap = &rest[..rest.len() - rest.trim_start().len()];
        (at..at, if gap.contains('\n') { format!("{gap}{line}") } else { format!(" {line}") })
    }

    /// Puts it into the function it came from, which declares something that it needs.
    fn moved_inside(&self, now: &str, call: &Range<usize>) -> Option<Edits> {
        let body = self.around.first().filter(|b| !(b.start < self.whole.start && self.whole.end < b.end))?;
        if self.method || !body.contains(&call.start) {
            return None;
        }
        let line = |i: usize| now[..i].rfind('\n').map_or(0, |n| n + 1);
        let start = line(self.whole.start);
        let end = self.whole.end + now[self.whole.end..].starts_with('\n') as usize;
        // With the empty line before it.
        let cut = if now[..start].ends_with("\n\n") { start - 1 } else { start };
        let inner = body.start + 1;
        let first = now[inner..].find(|c: char| !c.is_whitespace())? + inner;
        let (indent, own) = (&now[line(first)..first], &now[start..self.whole.start]);
        let shift = |l: &str| match l.strip_prefix(own) {
            Some(l) if !l.trim().is_empty() => format!("{indent}{l}"),
            _ => l.to_owned(),
        };
        let moved: Vec<String> = now[start..self.whole.end].lines().map(shift).collect();
        Some(vec![(line(first)..line(first), format!("{}\n\n", moved.join("\n"))), (cut..end, String::new())])
    }
}

struct Finder<'a> {
    text: &'a str,
    known: std::collections::HashSet<&'a str>,
    bodies: Vec<Body>,
    found: Option<Made>,
    /// The `impl` it is in.
    of_impl: Option<(syn::Generics, Itself)>,
}

impl Finder<'_> {
    fn look(&mut self, whole: Range<usize>, sig: &syn::Signature, block: &syn::Block, method: bool) {
        let mut local = Vec::new();
        for s in &block.stmts {
            let syn::Stmt::Item(i) = s else { continue };
            let name = match i {
                syn::Item::Fn(i) => &i.sig.ident,
                syn::Item::Struct(i) => &i.ident,
                syn::Item::Enum(i) => &i.ident,
                syn::Item::Const(i) => &i.ident,
                syn::Item::Static(i) => &i.ident,
                syn::Item::Type(i) => &i.ident,
                syn::Item::Trait(i) => &i.ident,
                syn::Item::Use(u) => {
                    let global = if u.leading_colon.is_some() { "::" } else { "" };
                    imported(&u.tree, global, &mut local);
                    continue;
                }
                _ => continue,
            };
            local.push(Local { name: name.to_string(), import: None });
        }
        let body = block.span().byte_range();
        let of_impl = self.of_impl.as_ref().filter(|_| method);
        let (mut generics, mut conditions) = (Vec::new(), Vec::new());
        for g in of_impl.map(|i| &i.0).into_iter().chain([&sig.generics]) {
            generics.extend(g.params.iter().map(|p| self.generic(p)));
            let all = g.where_clause.iter().flat_map(|w| &w.predicates);
            conditions.extend(all.map(|p| self.text[p.span().byte_range()].to_owned()));
        }
        generics.sort_by_key(|g| !g.written.starts_with('\''));
        self.bodies.push(Body { range: body.clone(), local, generics, conditions, itself: of_impl.map(|i| i.1.clone()) });
        if self.found.is_some() || self.known.contains(sig.ident.to_string().as_str()) {
            return;
        }
        let named = sig.inputs.iter().filter_map(|i| match i {
            syn::FnArg::Typed(t) => {
                let (name, mutable) = match &*t.pat {
                    syn::Pat::Ident(p) => (p.ident.to_string(), p.mutability.is_some()),
                    _ => (String::new(), false),
                };
                Some(Param { name, whole: t.span().byte_range(), kind: t.ty.span().byte_range(), mutable })
            }
            _ => None,
        });
        self.found = Some(Made {
            name: sig.ident.to_string(),
            ident: sig.ident.span().byte_range(),
            params: sig.paren_token.span.open().byte_range().end..sig.paren_token.span.close().byte_range().start,
            signature: sig.span().byte_range(),
            body,
            named: named.collect(),
            generics: sig.generics.lt_token.map(|t| t.span().byte_range().end),
            method,
            whole,
            around: Vec::new(),
            local: Vec::new(),
            own_generics: sig.generics.params.iter().map(|p| self.generic(p).name).collect(),
            whose: sig.generics.where_clause.as_ref().map(|w| w.where_token.span().byte_range().end),
            generics_around: Vec::new(),
            conditions: Vec::new(),
            itself: None,
        });
    }

    fn generic(&self, p: &syn::GenericParam) -> Generic {
        let whole = p.span().byte_range();
        let (name, end) = match p {
            syn::GenericParam::Lifetime(l) => (l.lifetime.to_string(), whole.end),
            // Functions have no defaults.
            syn::GenericParam::Type(t) => (t.ident.to_string(), t.default.as_ref().map_or(whole.end, |d| d.0.span().byte_range().start)),
            syn::GenericParam::Const(c) => (c.ident.to_string(), c.default.as_ref().map_or(whole.end, |d| d.0.span().byte_range().start)),
        };
        Generic { name, written: self.text[whole.start..end].trim_end().to_owned() }
    }
}

fn imported(t: &syn::UseTree, path: &str, out: &mut Vec<Local>) {
    let mut add = |name: String, what: String| out.push(Local { name, import: Some(format!("use {path}{what};")) });
    match t {
        syn::UseTree::Path(p) => imported(&p.tree, &format!("{path}{}::", p.ident), out),
        syn::UseTree::Name(n) => add(n.ident.to_string(), n.ident.to_string()),
        syn::UseTree::Rename(n) => add(n.rename.to_string(), format!("{} as {}", n.ident, n.rename)),
        syn::UseTree::Glob(_) => add("*".to_owned(), "*".to_owned()),
        syn::UseTree::Group(g) => g.items.iter().for_each(|t| imported(t, path, out)),
    }
}

impl<'a> syn::visit::Visit<'a> for Finder<'_> {
    fn visit_item_fn(&mut self, f: &'a syn::ItemFn) {
        self.look(f.span().byte_range(), &f.sig, &f.block, false);
        syn::visit::visit_item_fn(self, f);
    }

    fn visit_item_impl(&mut self, i: &'a syn::ItemImpl) {
        let written = |r: Range<usize>| self.text[r].to_owned();
        let types = i.items.iter().filter_map(|i| if let syn::ImplItem::Type(t) = i { Some(t.ident.to_string()) } else { None });
        let itself = Itself {
            kind: written(i.self_ty.span().byte_range()),
            of_trait: i.trait_.as_ref().map(|t| written(t.0.span().byte_range())),
            types: types.collect(),
        };
        let before = self.of_impl.replace((i.generics.clone(), itself));
        syn::visit::visit_item_impl(self, i);
        self.of_impl = before;
    }

    fn visit_impl_item_fn(&mut self, f: &'a syn::ImplItemFn) {
        self.look(f.span().byte_range(), &f.sig, &f.block, true);
        syn::visit::visit_impl_item_fn(self, f);
    }
}
