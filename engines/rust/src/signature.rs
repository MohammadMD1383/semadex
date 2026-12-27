//! Changing the parameters of a function together with all its calls. ridx knows every place where the name
//! stands; what is written there is read here.

use proc_macro2::{Delimiter, Group, Span, TokenStream, TokenTree};
use std::ops::Range;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::Visit;

/// A declaration of the function, in its trait, an `impl`, or on its own.
#[derive(Debug)]
pub struct Declaration {
    /// Between the parentheses.
    inside: Range<usize>,
    /// `&self` and the like.
    receiver: Option<Range<usize>>,
    params: Vec<Param>,
    /// The return type with its arrow, or the empty place for it.
    result: Range<usize>,
    body: Option<Range<usize>>,
    /// Marked with `#[test]` or `#[tokio::test]`, or `main`.
    pub fixed: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct Param {
    name: String,
    whole: Range<usize>,
    kind: Range<usize>,
}

/// What stands at one place with the function's name.
#[derive(Debug)]
pub enum Place {
    Declaration(Declaration),
    /// The place between the parentheses, the arguments, and whether the first one is `self`.
    Call {
        inside: Range<usize>,
        args: Vec<Range<usize>>,
        path: bool,
    },
    Import,
    /// Given to something as a value.
    Value,
    /// In a comment, or in text for a macro.
    Text,
}

/// Bytes of a span. Every span comes from one text that starts at 0.
fn range(s: Span) -> Range<usize> {
    s.byte_range()
}

fn inside(open: Span, close: Span) -> Range<usize> {
    range(open).end..range(close).start
}

struct Finder<'a> {
    at: usize,
    text: &'a str,
    found: Option<Declaration>,
}

impl Finder<'_> {
    fn take(&mut self, attrs: &[syn::Attribute], s: &syn::Signature, body: Option<&syn::Block>) {
        // The rest of a C function's arguments has no name.
        if range(s.ident.span()).start != self.at || s.variadic.is_some() {
            return;
        }
        let mut receiver = None;
        let mut params = Vec::new();
        for i in &s.inputs {
            match i {
                syn::FnArg::Receiver(r) => receiver = Some(range(r.span())),
                syn::FnArg::Typed(t) => {
                    let name = match &*t.pat {
                        syn::Pat::Ident(p) => p.ident.to_string(),
                        p => self.text[range(p.span())].to_owned(),
                    };
                    params.push(Param { name, whole: range(t.span()), kind: range(t.ty.span()) });
                }
            }
        }
        let parens = s.paren_token.span;
        let result = match &s.output {
            syn::ReturnType::Default => range(parens.close()).end..range(parens.close()).end,
            r => range(r.span()),
        };
        let test = attrs.iter().any(|a| a.path().segments.last().is_some_and(|s| s.ident == "test"));
        let main = s.ident == "main" && s.inputs.is_empty();
        let fixed = if test { Some("a test takes no parameters") } else { main.then_some("nobody could pass parameters to `main`") };
        let inside = inside(parens.open(), parens.close());
        self.found = Some(Declaration { inside, receiver, params, result, body: body.map(|b| range(b.span())), fixed });
    }
}

impl<'ast> Visit<'ast> for Finder<'_> {
    fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
        self.take(&f.attrs, &f.sig, Some(&f.block));
        syn::visit::visit_item_fn(self, f);
    }
    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        self.take(&f.attrs, &f.sig, Some(&f.block));
        syn::visit::visit_impl_item_fn(self, f);
    }
    fn visit_trait_item_fn(&mut self, f: &'ast syn::TraitItemFn) {
        self.take(&f.attrs, &f.sig, f.default.as_ref());
        syn::visit::visit_trait_item_fn(self, f);
    }
}

/// A file taken apart.
pub struct Source<'a> {
    text: &'a str,
    tokens: TokenStream,
    file: syn::File,
}

impl<'a> Source<'a> {
    pub fn read(text: &'a str) -> Result<Source<'a>, String> {
        let tokens: TokenStream = text.parse().map_err(|e| format!("{e}"))?;
        let file = syn::parse2(tokens.clone()).map_err(|e| format!("{e}"))?;
        Ok(Source { text, tokens, file })
    }

    pub fn declaration(&self, at: usize) -> Option<Declaration> {
        let mut f = Finder { at, text: self.text, found: None };
        f.visit_file(&self.file);
        f.found
    }

    /// What the name at this offset is part of.
    pub fn place(&self, at: usize) -> Result<Place, String> {
        if let Some(d) = self.declaration(at) {
            return Ok(Place::Declaration(d));
        }
        place(&self.tokens, at, false).unwrap_or(Ok(Place::Text))
    }
}

fn is(t: Option<&TokenTree>, c: char) -> bool {
    matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c)
}

fn place(tokens: &TokenStream, at: usize, import: bool) -> Option<Result<Place, String>> {
    let all: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for (i, t) in all.iter().enumerate() {
        let r = range(t.span());
        if !r.contains(&at) {
            continue;
        }
        // `use` up to the next `;`.
        let import = import || {
            let from = all[..i].iter().rposition(|t| is(Some(t), ';')).map_or(0, |n| n + 1);
            all[from..i].iter().any(|t| matches!(t, TokenTree::Ident(i) if i == "use"))
                && !all[from..i].iter().any(|t| matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Brace))
        };
        let TokenTree::Ident(_) = t else {
            let TokenTree::Group(g) = t else { return Some(Ok(Place::Text)) };
            return place(&g.stream(), at, import);
        };
        if import {
            let renamed = matches!(all.get(i + 1), Some(TokenTree::Ident(a)) if a == "as");
            return Some(if renamed { Err("it is imported under another name".into()) } else { Ok(Place::Import) });
        }
        let path = i > 1 && is(all.get(i - 1), ':');
        let mut next = i + 1;
        if is(all.get(next), ':') && is(all.get(next + 1), ':') && is(all.get(next + 2), '<') {
            let mut depth = 0;
            next += 2;
            while let Some(t) = all.get(next) {
                let arrow = is(all.get(next - 1), '-');
                depth += is(Some(t), '<') as i32 - (is(Some(t), '>') && !arrow) as i32;
                next += 1;
                if depth == 0 {
                    break;
                }
            }
        }
        let Some(TokenTree::Group(g)) =
            all.get(next).filter(|t| matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis))
        else {
            return Some(Ok(Place::Value));
        };
        return Some(arguments(g).map(|args| Place::Call { inside: inside(g.span_open(), g.span_close()), args, path }));
    }
    None
}

fn arguments(g: &Group) -> Result<Vec<Range<usize>>, String> {
    let odd = || "a macro reads its arguments in its own way".to_owned();
    let parser = Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated;
    let all = syn::parse::Parser::parse2(parser, g.stream()).map_err(|_| odd())?;
    // A macro that takes types: `check!(Pipe::ready(_, Interest): Send)`.
    if all.iter().any(|e| matches!(e, syn::Expr::Infer(_))) {
        return Err(odd());
    }
    let tokens: Vec<TokenTree> = g.stream().into_iter().collect();
    // By the commas between them, since the span of an expression need not begin at its first token.
    let mut out = Vec::new();
    let mut from = range(g.span_open()).end;
    let mut commas: Vec<Range<usize>> = all.pairs().filter_map(|p| p.punct().map(|c| range(c.span))).collect();
    commas.push(range(g.span_close()));
    for c in commas {
        let mine = tokens.iter().filter(|t| range(t.span()).start >= from && range(t.span()).end <= c.start);
        let (mut a, mut b) = (usize::MAX, 0);
        for t in mine {
            a = a.min(range(t.span()).start);
            b = b.max(range(t.span()).end);
        }
        if b > 0 {
            out.push(a..b);
        }
        from = c.end;
    }
    Ok(out)
}

/// One parameter of the new list.
#[derive(Debug, PartialEq, Clone)]
struct Wanted {
    name: String,
    kind: Option<String>,
    /// What callers pass, for a new one.
    value: Option<String>,
}

/// `b, a, c: String = String::new() -> u8`.
#[derive(Debug, PartialEq)]
pub struct Change {
    params: Vec<Wanted>,
    result: Option<String>,
}

impl Change {
    pub fn read(list: &str) -> Result<Change, String> {
        let bad = |e: String| format!("`{list}` is no list of parameters, such as `b, a, c: u8 = 1`: {e}");
        let tokens: TokenStream = list.parse().map_err(|e| bad(format!("{e}")))?;
        let mut all: Vec<TokenTree> = tokens.into_iter().collect();
        // Brackets around all of it are fine too.
        if let Some(TokenTree::Group(g)) =
            all.first().filter(|t| matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis))
            && (all.len() == 1 || is(all.get(1), '-'))
        {
            let g = g.clone();
            let rest = all.split_off(1);
            all = g.stream().into_iter().collect();
            all.extend(rest);
        }
        let (mut depth, mut start) = (0, None);
        let mut parts: Vec<Vec<TokenTree>> = vec![Vec::new()];
        let mut result = None;
        for (i, t) in all.iter().enumerate() {
            if depth == 0 && is(Some(t), '-') && is(all.get(i + 1), '>') && !in_function_type(parts.last().expect("never empty")) {
                start = all.get(i + 2).map(|t| range(t.span()).start);
                break;
            }
            let arrow = i > 0 && is(all.get(i - 1), '-');
            depth += is(Some(t), '<') as i32 - (is(Some(t), '>') && !arrow) as i32;
            if depth == 0 && is(Some(t), ',') {
                parts.push(Vec::new());
            } else {
                parts.last_mut().expect("never empty").push(t.clone());
            }
        }
        if let Some(s) = start {
            result = Some(list[s..].trim().to_owned());
        }
        let source = |t: &[TokenTree]| match (t.first(), t.last()) {
            (Some(a), Some(b)) => list[range(a.span()).start..range(b.span()).end].to_owned(),
            _ => String::new(),
        };
        let mut params = Vec::new();
        for p in parts.iter().filter(|p| !p.is_empty()) {
            let colon = p.iter().position(|t| is(Some(t), ':'));
            let equals = p.iter().position(|t| is(Some(t), '=')).unwrap_or(p.len());
            let name = source(&p[..colon.unwrap_or(equals)]);
            if matches!(name.as_str(), "self" | "&self" | "&mut self" | "mut self") {
                continue;
            }
            let kind = colon.map(|c| source(&p[c + 1..equals]));
            if name.is_empty() || kind.as_deref() == Some("") {
                return Err(bad("a name and a type belong to each other".into()));
            }
            params.push(Wanted { name, kind, value: p.get(equals + 1..).map(source).filter(|v| !v.is_empty()) });
        }
        if let Some(twice) = params.iter().enumerate().find(|(i, p)| params[..*i].iter().any(|o| o.name == p.name)) {
            return Err(format!("`{}` is there twice", twice.1.name));
        }
        Ok(Change { params, result })
    }
}

/// `f: fn(u8)` before an arrow: the arrow belongs to it.
fn in_function_type(part: &[TokenTree]) -> bool {
    let word =
        |t: Option<&TokenTree>| matches!(t, Some(TokenTree::Ident(i)) if ["fn", "Fn", "FnMut", "FnOnce"].contains(&i.to_string().as_str()));
    matches!(part.last(), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis)
        && word(part.get(part.len().wrapping_sub(2)))
}

/// Where each new parameter comes from: an old one by its number, or its text and the value for callers.
#[derive(Debug)]
pub struct Plan {
    from: Vec<Result<usize, Wanted>>,
    kinds: Vec<Option<String>>,
    result: Option<String>,
    old: usize,
}

impl Declaration {
    /// The parameters as they are, without `self`.
    pub fn list(&self, text: &str) -> String {
        self.params.iter().map(|p| text[p.whole.clone()].split_whitespace().collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join(", ")
    }

    pub fn plan(&self, text: &str, c: &Change) -> Result<Plan, String> {
        let mut from = Vec::new();
        let mut kinds = Vec::new();
        for w in &c.params {
            match self.params.iter().position(|p| p.name == w.name || text[p.whole.clone()].starts_with(&format!("{}:", w.name))) {
                Some(i) => {
                    if w.value.is_some() {
                        return Err(format!("`{}` is there already, so callers have a value for it", w.name));
                    }
                    let same = |k: &String| k.split_whitespace().eq(text[self.params[i].kind.clone()].split_whitespace());
                    kinds.push(w.kind.clone().filter(|k| !same(k)));
                    from.push(Ok(i));
                }
                None if w.kind.is_none() => {
                    return Err(format!(
                        "there is no parameter `{}`; a new one needs a type and a value for the callers, as in `{}: u8 = 1`",
                        w.name, w.name
                    ));
                }
                None => {
                    kinds.push(None);
                    from.push(Err(w.clone()));
                }
            }
        }
        let p = Plan { from, kinds, result: c.result.clone(), old: self.params.len() };
        if !p.moves() && p.kinds.iter().all(Option::is_none) && p.result.is_none() {
            return Err("nothing would change; give the new parameters as the name, as in `b, a, c: u8 = 1`".into());
        }
        Ok(p)
    }
}

impl Plan {
    /// Whether callers have to change.
    fn moves(&self) -> bool {
        self.from.len() != self.old || self.from.iter().enumerate().any(|(i, f)| !matches!(f, Ok(n) if *n == i))
    }

    fn removed(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.old).filter(|i| !self.from.iter().any(|f| matches!(f, Ok(n) if n == i)))
    }
}

/// A piece of the file that is replaced.
#[derive(Debug, PartialEq)]
pub struct Edit {
    pub at: Range<usize>,
    pub text: String,
}

/// The edits for one file. `places` are offsets of the name.
pub fn edits(text: &str, places: &[usize], plan: &Plan, shown: impl Fn(usize) -> String) -> Result<Vec<Edit>, String> {
    let source = Source::read(text).map_err(|e| format!("{} can't be read: {e}", shown(0)))?;
    let mut lists: Vec<(Range<usize>, Vec<Piece>)> = Vec::new();
    let mut out = Vec::new();
    for &at in places {
        match source.place(at).map_err(|e| format!("{e}, at {}", shown(at)))? {
            Place::Import | Place::Text => {}
            Place::Value if !plan.moves() => {}
            Place::Value => return Err(format!("it is passed on as a value at {}, where the parameters can't change", shown(at))),
            Place::Declaration(d) => {
                if d.params.len() != plan.old {
                    return Err(format!("it has other parameters at {}", shown(at)));
                }
                if let Some(b) = &d.body {
                    for i in plan.removed() {
                        if let Some(used) = mention(text, b, &d.params[i].name) {
                            return Err(format!("`{}` is still used at {}", d.params[i].name, shown(used)));
                        }
                    }
                }
                let mut pieces: Vec<Piece> = d.receiver.iter().cloned().map(Piece::Old).collect();
                for (f, kind) in plan.from.iter().zip(&plan.kinds) {
                    pieces.push(match (f, kind) {
                        (Ok(i), None) => Piece::Old(d.params[*i].whole.clone()),
                        (Ok(i), Some(k)) => Piece::New(format!("{}{k}", &text[d.params[*i].whole.start..d.params[*i].kind.start])),
                        (Err(w), _) => Piece::New(format!("{}: {}", w.name, w.kind.as_deref().unwrap_or("_"))),
                    });
                }
                lists.push((d.inside, pieces));
                if let Some(r) = &plan.result {
                    let new = if r == "()" { String::new() } else { format!("-> {r}") };
                    let space = if d.result.is_empty() && !new.is_empty() { " " } else { "" };
                    out.push(Edit { at: d.result, text: format!("{space}{new}") });
                }
            }
            Place::Call { .. } if !plan.moves() => {}
            Place::Call { inside, args, path } => {
                // `Cart::add(&mut cart, item)`.
                let first = usize::from(path && args.len() == plan.old + 1);
                if args.len() != plan.old + first {
                    return Err(format!("the call at {} has {} arguments instead of {}", shown(at), args.len(), plan.old));
                }
                for i in plan.removed() {
                    let gone = &text[args[i + first].clone()];
                    if does_something(gone) {
                        return Err(format!("the argument `{gone}` at {} may do more than give a value, and would be gone", shown(at)));
                    }
                }
                let kept: Vec<usize> = plan.from.iter().filter_map(|f| f.as_ref().ok().copied()).collect();
                for (n, &i) in kept.iter().enumerate() {
                    for &j in kept[n + 1..].iter().filter(|j| **j < i) {
                        let (one, two) = (&text[args[j + first].clone()], &text[args[i + first].clone()]);
                        if crate::keeps::order_matters(one, two) {
                            return Err(format!(
                                "the arguments `{one}` and `{two}` at {} would be computed in another order, which can change what the \
                                 program does; put the first one into a variable before the call",
                                shown(at)
                            ));
                        }
                    }
                }
                for (n, f) in plan.from.iter().enumerate() {
                    let Err(w) = f else { continue };
                    let Some(val) = w.value.as_deref().filter(|v| crate::keeps::has_effects(v)) else { continue };
                    for later in plan.from[n + 1..].iter().filter_map(|f| f.as_ref().ok().copied()) {
                        let existing = &text[args[later + first].clone()];
                        if crate::keeps::order_matters(val, existing) {
                            return Err(format!(
                                "the new argument `{val}` would be computed before `{existing}` at {}, which can change what the \
                                 program does; put `{existing}` into a variable before the call",
                                shown(at)
                            ));
                        }
                    }
                }
                let mut pieces: Vec<Piece> = args[..first].iter().cloned().map(Piece::Old).collect();
                for f in &plan.from {
                    pieces.push(match f {
                        Ok(i) => Piece::Old(args[i + first].clone()),
                        Err(w) => Piece::New(w.value.clone().ok_or_else(|| {
                            format!(
                                "the call at {} needs a value for `{}`; write it behind the type, as in `{}: {} = …`",
                                shown(at),
                                w.name,
                                w.name,
                                w.kind.as_deref().unwrap_or("u8")
                            )
                        })?),
                    });
                }
                lists.push((inside, pieces));
            }
        }
    }
    lists.sort_by_key(|(r, _)| (r.start, std::cmp::Reverse(r.end)));
    lists.dedup_by(|a, b| a.0 == b.0);
    let mut end = 0;
    for (r, _) in &lists {
        if r.start >= end {
            let new = written(text, r, &lists).map_err(|at| format!("there is a comment between the parameters at {}", shown(at)))?;
            if new != text[r.clone()] {
                out.push(Edit { at: r.clone(), text: new });
            }
            end = r.end;
        }
    }
    out.sort_by_key(|e| e.at.start);
    Ok(out)
}

/// Whether a function with `self` is called what stands there.
pub fn is_method(text: &str, at: usize) -> bool {
    struct Find(usize, bool);
    impl<'a> Visit<'a> for Find {
        fn visit_signature(&mut self, s: &'a syn::Signature) {
            self.1 |= range(s.ident.span()).contains(&self.0) && s.receiver().is_some();
        }
    }
    let line = &text[text[..at.min(text.len())].rfind('\n').map_or(0, |n| n + 1)..at.min(text.len())];
    if !line.trim_end().ends_with("fn") {
        return false;
    }
    let Ok(file) = syn::parse_file(text) else { return false };
    let mut f = Find(at, false);
    f.visit_file(&file);
    f.1
}

/// Where the struct is named that has the field at a place of `S { field: value }`, also in a pattern.
pub fn struct_with_field(text: &str, at: usize) -> Option<usize> {
    struct Find(usize, Option<usize>);
    impl Find {
        fn look<'a>(&mut self, path: &syn::Path, mut fields: impl Iterator<Item = &'a syn::Member>) {
            if fields.any(|m| matches!(m, syn::Member::Named(i) if range(i.span()).contains(&self.0))) {
                self.1 = path.segments.last().map(|s| range(s.ident.span()).start);
            }
        }
    }
    impl<'a> Visit<'a> for Find {
        fn visit_expr_struct(&mut self, s: &'a syn::ExprStruct) {
            self.look(&s.path, s.fields.iter().map(|f| &f.member));
            syn::visit::visit_expr_struct(self, s);
        }
        fn visit_pat_struct(&mut self, s: &'a syn::PatStruct) {
            self.look(&s.path, s.fields.iter().map(|f| &f.member));
            syn::visit::visit_pat_struct(self, s);
        }
    }
    let mut f = Find(at, None);
    f.visit_file(&syn::parse_file(text).ok()?);
    f.1
}

/// Where a struct or variant, named at a place, declares a field.
pub fn field_of(text: &str, at: usize, name: &str) -> Option<usize> {
    struct Find<'n>(usize, &'n str, Option<usize>);
    impl Find<'_> {
        fn look(&mut self, of: &syn::Ident, fields: &syn::Fields) {
            if range(of.span()).contains(&self.0) {
                self.2 = fields.iter().filter_map(|f| f.ident.as_ref()).find(|i| *i == self.1).map(|i| range(i.span()).start);
            }
        }
    }
    impl<'a> Visit<'a> for Find<'_> {
        fn visit_item_struct(&mut self, s: &'a syn::ItemStruct) {
            self.look(&s.ident, &s.fields);
        }
        fn visit_variant(&mut self, v: &'a syn::Variant) {
            self.look(&v.ident, &v.fields);
        }
    }
    let mut f = Find(at, name, None);
    f.visit_file(&syn::parse_file(text).ok()?);
    f.2
}

#[derive(Debug)]
enum Piece {
    Old(Range<usize>),
    New(String),
}

/// The new text of a list. Calls can be arguments of each other. An error is the place of a comment that would be lost.
fn written(text: &str, r: &Range<usize>, lists: &[(Range<usize>, Vec<Piece>)]) -> Result<String, usize> {
    let pieces = &lists.iter().find(|(l, _)| l == r).expect("one of them").1;
    let old = &text[r.clone()];
    // What is between the pieces has to be commas and space only, else a comment would go.
    let first_line = old.len() - old.trim_start().len();
    let lines = old[..first_line].contains('\n');
    if ["//", "/*"].iter().any(|c| outside(old, c)) {
        return Err(r.start);
    }
    let mut all = Vec::new();
    for p in pieces {
        all.push(match p {
            Piece::New(t) => t.clone(),
            Piece::Old(o) => {
                let (mut t, mut from) = (String::new(), o.start);
                for (l, _) in lists.iter().filter(|(l, _)| l != r && l.start >= o.start && l.end <= o.end) {
                    if l.start >= from {
                        t.push_str(&text[from..l.start]);
                        t.push_str(&written(text, l, lists)?);
                        from = l.end;
                    }
                }
                t + &text[from..o.end]
            }
        });
    }
    if all.is_empty() {
        return Ok(String::new());
    }
    Ok(if lines {
        let indent = &old[..first_line];
        let last = &old[old.trim_end().len()..];
        format!("{indent}{},{last}", all.join(&format!(",{}", &indent[indent.rfind('\n').unwrap_or(0)..])))
    } else {
        all.join(", ")
    })
}

/// Whether a comment begins outside of any token.
fn outside(text: &str, mark: &str) -> bool {
    let Ok(tokens) = text.parse::<TokenStream>() else { return true };
    fn flat(t: TokenStream, out: &mut Vec<Range<usize>>) {
        for t in t {
            match t {
                TokenTree::Group(g) => {
                    // Comments inside of an argument move with it.
                    out.push(range(g.span()));
                }
                t => out.push(range(t.span())),
            }
        }
    }
    let mut spans = Vec::new();
    flat(tokens, &mut spans);
    text.match_indices(mark).any(|(i, _)| !spans.iter().any(|s| s.contains(&i)))
}

/// Where a variable is used in a piece of code, also in `format!("{name}")`.
fn mention(text: &str, body: &Range<usize>, name: &str) -> Option<usize> {
    let bare = name.trim_start_matches("mut ").trim_start_matches("ref ");
    let t = &text[body.clone()];
    t.match_indices(bare)
        .map(|(i, _)| i)
        .find(|i| {
            let (before, after) = (&t[..*i], &t[i + bare.len()..]);
            let letter = |c: char| c.is_alphanumeric() || c == '_';
            let line = &before[before.rfind('\n').map_or(0, |n| n + 1)..];
            let field = before.ends_with('.') && !before.ends_with("..") || before.ends_with("::") || after.starts_with("::");
            !before.ends_with(letter) && !after.starts_with(letter) && !field && !line.trim_start().starts_with("//")
        })
        .map(|i| body.start + i)
}

/// Whether leaving out an argument could change what the program does.
fn does_something(arg: &str) -> bool {
    const HARMLESS: [&str; 29] = [
        "clone",
        "len",
        "to_string",
        "into",
        "to_owned",
        "as_ref",
        "as_str",
        "as_mut",
        "iter",
        "new",
        "default",
        "to_vec",
        "from",
        "is_empty",
        "borrow",
        "as_bytes",
        "as_slice",
        "cloned",
        "copied",
        "as_deref",
        "as_path",
        "with_capacity",
        "path",
        "name",
        "id",
        "to_path_buf",
        "into_bytes",
        "into_string",
        "as_os_str",
    ];
    struct Calls(bool);
    impl<'ast> Visit<'ast> for Calls {
        fn visit_expr(&mut self, e: &'ast syn::Expr) {
            let known = |i: &syn::Ident| HARMLESS.iter().any(|h| i == h) || i.to_string().starts_with(char::is_uppercase);
            self.0 |= match e {
                syn::Expr::MethodCall(c) => !known(&c.method),
                syn::Expr::Call(c) => !matches!(&*c.func, syn::Expr::Path(p) if p.path.segments.last().is_some_and(|s| known(&s.ident))),
                syn::Expr::Macro(m) => !m.mac.path.segments.last().is_some_and(|s| s.ident == "vec" || s.ident == "format"),
                syn::Expr::Try(_)
                | syn::Expr::Await(_)
                | syn::Expr::Assign(_)
                | syn::Expr::Return(_)
                | syn::Expr::Break(_)
                | syn::Expr::Yield(_) => true,
                // Not run here.
                syn::Expr::Closure(_) | syn::Expr::Async(_) => return,
                _ => false,
            };
            syn::visit::visit_expr(self, e);
        }
    }
    let Ok(e) = syn::parse_str::<syn::Expr>(arg) else { return true };
    let mut c = Calls(false);
    c.visit_expr(&e);
    c.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = r#"
use crate::other::run;
/// Like [`run`].
trait Go {
    fn run(&self, a: u8, b: &str);
}
impl Go for Cart {
    fn run(&self, first: u8, _b: &str) { println!("{first}"); }
}
fn main() {
    c.run(1, "x,)");
    Go::run(&c, x.len() as u8, |a, b| a + b);
    println!("{}", c.run(c.run(2, "in"), "out"));
    c.run::<Vec<u8>>(
        3,
        "lines", // why
    );
    c.run(
        3,
        "lines",
    );
}
"#;

    fn apply(code: &str, places: &[usize], list: &str) -> Result<String, String> {
        let source = Source::read(code).unwrap();
        let d = places.iter().find_map(|p| source.declaration(*p)).unwrap();
        let plan = d.plan(code, &Change::read(list)?)?;
        let line = |at: usize| format!("line {}", code[..at].matches('\n').count() + 1);
        let mut new = code.to_owned();
        for e in edits(code, places, &plan, line)?.into_iter().rev() {
            new.replace_range(e.at, &e.text);
        }
        Ok(new)
    }

    fn all(code: &str) -> Vec<usize> {
        code.match_indices("run").map(|(i, _)| i).collect()
    }

    #[test]
    fn declarations_and_calls_change_together() {
        assert_eq!(apply(CODE, &all(CODE), "b, a, c: u8 = 0").unwrap_err(), "there is a comment between the parameters at line 14");
        let code = CODE.replace(" // why", "");
        let new = apply(&code, &all(&code), "b, a, c: u8 = 0").unwrap();
        for line in [
            "    fn run(&self, b: &str, a: u8, c: u8);",
            "    fn run(&self, _b: &str, first: u8, c: u8) {",
            "    c.run(\"x,)\", 1, 0);",
            "    Go::run(&c, |a, b| a + b, x.len() as u8, 0);",
            "c.run(\"out\", c.run(\"in\", 2, 0), 0));",
            "    c.run(\n        \"lines\",\n        3,\n        0,\n    );",
        ] {
            assert!(new.contains(line), "{line}\n{new}");
        }
    }

    #[test]
    fn what_would_break_is_refused() {
        let code = CODE.replace(" // why", "");
        assert_eq!(apply(&code, &all(&code), "b").unwrap_err(), "`first` is still used at line 8");
        assert_eq!(
            apply(&code, &all(&code), "a, b, c: u8").unwrap_err(),
            "the call at line 11 needs a value for `c`; write it behind the type, as in `c: u8 = …`"
        );
        assert!(apply(&code, &all(&code), "a, x").unwrap_err().starts_with("there is no parameter `x`"));
        assert!(apply(&code, &all(&code), "a, b").unwrap_err().starts_with("nothing would change"));
        let value = "fn run(a: u8) {}\nfn f() { v.map(run); }";
        assert_eq!(apply(value, &all(value), "").unwrap_err(), "it is passed on as a value at line 2, where the parameters can't change");
        let call = "fn run(a: u8) {}\nfn f() { run(next()); }";
        assert!(apply(call, &all(call), "").unwrap_err().contains("may do more than give a value"));
        assert_eq!(apply("fn run(a: u8) {}\nfn f() { run(b.len()); }", &[3, 26], "").unwrap(), "fn run() {}\nfn f() { run(); }");
        for (a, b, fine) in [
            ("x()", "y()", false),
            ("x()?", "y", true),
            ("v.pop()", "v.len()", false),
            ("next(&mut n)", "n", false),
            ("v.pop()", "w.len()", true),
            ("&a.b", "c.clone()", true),
            ("|| x()", "y()", true),
            ("{ n += 1; n }", "n", false),
        ] {
            let code = format!("fn run(a: u8, b: u8) {{}}\nfn f() {{ run({a}, {b}); }}");
            let new = apply(&code, &[3, 34], "b, a");
            assert_eq!(new.is_ok(), fine, "{a}, {b}: {new:?}");
        }
        for (added, existing, fine) in [
            ("y()", "x()", false),
            ("0", "x()", true),
            ("y()", "n", true),
            ("next(&mut n)", "n", false),
        ] {
            let code = format!("fn run(a: u8) {{}}\nfn f() {{ run({existing}); }}");
            let new = apply(&code, &[3, 27], &format!("c: u8 = {added}, a"));
            assert_eq!(new.is_ok(), fine, "{added}, {existing}: {new:?}");
        }
        let types = "fn run(a: u8) {}\ncheck!(run(_): Send);";
        assert_eq!(apply(types, &all(types), "a, b: u8 = 1").unwrap_err(), "a macro reads its arguments in its own way, at line 2");
        assert_eq!(
            apply("#[test] fn run() {}", &[11], "").unwrap_err(),
            "nothing would change; give the new parameters as the name, as in `b, a, c: u8 = 1`"
        );
        let alias = "use a::run as go;\nfn run(a: u8) {}";
        assert_eq!(apply(alias, &all(alias), "").unwrap_err(), "it is imported under another name, at line 1");
    }

    #[test]
    fn types_and_the_result_change_too() {
        let code = "pub fn run(a: u8) -> u8 { a }";
        assert_eq!(apply(code, &[7], "a: u16 -> Result<u16, E>").unwrap(), "pub fn run(a: u16) -> Result<u16, E> { a }");
        assert_eq!(
            apply("fn run(a: u8) {}", &[3], "(a, f: fn(u8) -> u8, m: Map<u8, u8>) -> u8").unwrap(),
            "fn run(a: u8, f: fn(u8) -> u8, m: Map<u8, u8>) -> u8 {}"
        );
    }
}
