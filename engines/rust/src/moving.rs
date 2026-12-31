//! Moving a function, a type or another item to another module, with its `impl` blocks. Paths and imports
//! follow in every file, and what was private to the old module becomes visible where it is still used.

use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use quote::ToTokens;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;
use syn::visit::Visit;

pub mod module;
mod opened;
pub mod up;

/// What has to be asked about the project.
pub trait Project {
    fn text(&self, file: &Path) -> Result<String, String>;
    /// Where the name at an offset is declared.
    fn definition(&self, file: &Path, at: usize) -> Option<(PathBuf, usize)>;
    /// Usages of the name at an offset, without the declaration.
    fn references(&self, file: &Path, at: usize) -> Result<Vec<(PathBuf, usize)>, String>;
    /// The root files of all targets in the package of a file, with the name each has in paths.
    fn targets(&self, file: &Path) -> Vec<(PathBuf, String)>;
    fn shown(&self, file: &Path) -> String;
    fn exists(&self, file: &Path) -> bool {
        file.is_file()
    }
}

/// A module that is a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    /// The root file of its crate.
    krate: PathBuf,
    /// The crate's name in paths of other crates.
    name: String,
    /// Below the crate, without `crate`.
    path: Vec<String>,
    /// How each module on the way is declared.
    steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    seen: Seen,
    /// Its `#[cfg(…)]` lines.
    cfg: Vec<String>,
    /// The file with the declaration, and where it says who can see it.
    written: Option<(PathBuf, Range2)>,
}

impl Module {
    fn is_public(&self) -> bool {
        self.steps.iter().all(|s| s.seen == Seen::Everywhere)
    }

    fn cfg(&self) -> BTreeSet<&String> {
        self.steps.iter().flat_map(|s| &s.cfg).collect()
    }
}

/// From where something can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Everywhere,
    /// In this module and below.
    Below(Vec<String>),
}

impl Seen {
    fn of(v: &syn::Visibility, module: &[String]) -> Seen {
        match v {
            syn::Visibility::Public(_) => Seen::Everywhere,
            syn::Visibility::Inherited => Seen::Below(module.to_vec()),
            syn::Visibility::Restricted(r) => {
                let path: Vec<String> = r.path.segments.iter().map(|s| s.ident.to_string()).collect();
                Seen::Below(absolute(&path, module).unwrap_or_default())
            }
        }
    }

    fn from(&self, module: &[String]) -> bool {
        match self {
            Seen::Everywhere => true,
            Seen::Below(m) => module.starts_with(m),
        }
    }
}

/// `crate::a::b` or `super::b` as a path below the crate. `None` for what begins otherwise.
fn absolute(path: &[String], module: &[String]) -> Option<Vec<String>> {
    let mut at: Vec<String> = match path.first()?.as_str() {
        "crate" => Vec::new(),
        "self" => module.to_vec(),
        "super" => module.split_last()?.1.to_vec(),
        _ => return None,
    };
    for p in &path[1..] {
        if p == "super" {
            at.pop()?;
        } else {
            at.push(p.clone());
        }
    }
    Some(at)
}

fn bytes(s: Span) -> Range<usize> {
    s.byte_range()
}

/// One name that a `use` brings in.
#[derive(Debug, Clone)]
struct Import {
    /// As written, with the name itself last; `*` for all.
    path: Vec<String>,
    /// Where the last name of the path stands.
    at: usize,
    /// The name in this module; `_` for `as _`.
    name: String,
    /// The piece to cut out, with its comma; for a `use` of one name all of it.
    cut: Range<usize>,
    /// `#[cfg(test)] pub`, what stands before `use`.
    before: String,
    /// The module inside of the file, such as `tests`.
    inner: Vec<String>,
    /// Inside of a function.
    local: bool,
    /// Of the whole `use`.
    line: Range<usize>,
    /// `cfg_net!`, when it stands in one.
    around: Option<String>,
}

/// A file taken apart.
struct Source {
    text: String,
    file: syn::File,
    tokens: TokenStream,
    imports: Vec<Import>,
    /// Modules written inside of the file, with their insides.
    inner: Vec<(Vec<String>, Range<usize>)>,
}

struct Uses<'a> {
    text: &'a str,
    module: Vec<String>,
    depth: usize,
    imports: Vec<Import>,
    inner: Vec<(Vec<String>, Range<usize>)>,
}

impl Uses<'_> {
    /// Whether the tree has just one name, which makes the whole line go with it.
    fn tree(&mut self, t: &syn::UseTree, path: &mut Vec<String>, cut: Range<usize>, base: &Import) {
        let mut add = |path: Vec<String>, at: usize, name: String| {
            self.imports.push(Import { path, at, name, cut: cut.clone(), ..base.clone() });
        };
        match t {
            syn::UseTree::Path(p) => {
                path.push(p.ident.to_string());
                self.tree(&p.tree, path, cut, base);
                path.pop();
            }
            syn::UseTree::Name(n) => {
                let mut all = path.clone();
                let name = n.ident.to_string();
                // `use a::b::{self}`.
                if name != "self" || all.is_empty() {
                    all.push(name);
                }
                let name = all.last().cloned().unwrap_or_default();
                add(all, bytes(n.ident.span()).start, name);
            }
            syn::UseTree::Rename(r) => {
                let mut all = path.clone();
                let name = r.ident.to_string();
                if name != "self" || all.is_empty() {
                    all.push(name);
                }
                add(all, bytes(r.ident.span()).start, r.rename.to_string());
            }
            syn::UseTree::Glob(g) => {
                let mut all = path.clone();
                all.push("*".into());
                add(all, bytes(g.span()).start, "*".into());
            }
            syn::UseTree::Group(g) => {
                let n = g.items.len();
                for pair in g.items.pairs() {
                    let t = pair.value();
                    let mut piece = bytes(t.span());
                    if n == 1 {
                        piece = cut.clone();
                    } else if let Some(c) = pair.punct() {
                        piece.end = bytes(c.span).end;
                        piece.end += self.text[piece.end..].len() - self.text[piece.end..].trim_start_matches([' ', '\n']).len();
                    } else {
                        // The last one takes the comma before it.
                        let before = self.text[..piece.start].trim_end();
                        piece.start = before.strip_suffix(',').unwrap_or(before).len();
                    }
                    self.tree(t, path, piece, base);
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Uses<'_> {
    fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
        let all = bytes(u.span());
        let word = bytes(u.use_token.span).start;
        let mut path = Vec::new();
        if u.leading_colon.is_some() {
            path.push(String::new());
        }
        let line = whole_line(self.text, &all);
        let base = Import {
            path: Vec::new(),
            at: 0,
            name: String::new(),
            cut: line.clone(),
            before: self.text[all.start..word].to_owned(),
            inner: self.module.clone(),
            local: self.depth > 0,
            line,
            around: None,
        };
        self.tree(&u.tree, &mut path, base.cut.clone(), &base);
    }
    fn visit_item_macro(&mut self, m: &'ast syn::ItemMacro) {
        let from = self.imports.len();
        if let Some((mac, items)) = wrapped(m) {
            // Spans in there are those of the file.
            items.iter().for_each(|i| self.visit_item(i));
            self.imports[from..].iter_mut().for_each(|i| i.around = Some(mac.clone()));
        }
    }
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        if let Some((b, _)) = &m.content {
            self.module.push(m.ident.to_string());
            self.inner.push((self.module.clone(), bytes(b.span.open()).end..bytes(b.span.close()).start));
            syn::visit::visit_item_mod(self, m);
            self.module.pop();
        }
    }
    fn visit_block(&mut self, b: &'ast syn::Block) {
        self.depth += 1;
        syn::visit::visit_block(self, b);
        self.depth -= 1;
    }
}

/// With the space before it and the end of its line, when nothing else is there.
fn whole_line(text: &str, r: &Range<usize>) -> Range<usize> {
    let start = text[..r.start].trim_end_matches([' ', '\t']).len();
    let rest = &text[r.end..];
    let end = r.end + rest.len() - rest.trim_start_matches([' ', '\t']).len();
    if (start == 0 || text[..start].ends_with('\n')) && text[end..].starts_with('\n') { start..end + 1 } else { r.clone() }
}

impl Source {
    fn read(text: String) -> Result<Source, String> {
        let tokens: TokenStream = text.parse().map_err(|e| format!("{e}"))?;
        let file: syn::File = syn::parse2(tokens.clone()).map_err(|e| format!("{e}"))?;
        let mut u = Uses { text: &text, module: Vec::new(), depth: 0, imports: Vec::new(), inner: Vec::new() };
        u.visit_file(&file);
        let (imports, inner) = (u.imports, u.inner);
        Ok(Source { text, file, tokens, imports, inner })
    }

    /// The module written inside of this file that a place is in.
    fn inner_at(&self, at: usize) -> Vec<String> {
        self.inner.iter().filter(|(_, r)| r.contains(&at)).map(|(m, _)| m.clone()).max_by_key(Vec::len).unwrap_or_default()
    }

    /// The `#[cfg(…)]` lines of a module written inside of the file.
    fn conditions(&self, module: &[String]) -> Vec<String> {
        let (mut items, mut out) = (&self.file.items[..], Vec::new());
        for n in module {
            let Some(x) = items.iter().find_map(|i| if let syn::Item::Mod(x) = i { (x.ident == n).then_some(x) } else { None }) else {
                break;
            };
            out.extend(conditions_in(&x.attrs));
            items = x.content.as_ref().map_or(&[], |c| &c.1);
        }
        out
    }

    /// The items of a module in this file.
    fn items(&self, module: &[String]) -> &[syn::Item] {
        let mut items = &self.file.items[..];
        for m in module {
            let next = items.iter().find_map(|i| match i {
                syn::Item::Mod(x) if x.ident == m => x.content.as_ref(),
                _ => None,
            });
            items = next.map_or(&[], |(_, i)| &i[..]);
        }
        items
    }

    /// Where a new `use` goes: after the last one, else before the first item.
    fn place_for_use(&self, module: &[String]) -> usize {
        let items = self.items(module);
        // A `use` further down belongs to what is around it.
        let head = items.iter().take_while(|i| {
            matches!(i, syn::Item::Use(_) | syn::Item::Mod(syn::ItemMod { content: None, .. }) | syn::Item::ExternCrate(_))
        });
        if let Some(u) =
            head.filter(|i| matches!(i, syn::Item::Use(_))).last().or_else(|| items.iter().find(|i| matches!(i, syn::Item::Use(_))))
        {
            return whole_line(&self.text, &bytes(u.span())).end;
        }
        let first = match items.first() {
            Some(i) => self.start_of(i),
            None => self.inner.iter().find(|(m, _)| m == module).map_or(self.text.len(), |(_, r)| r.end),
        };
        whole_line(&self.text, &(first..first)).start.min(first)
    }

    /// With the comments right before it.
    fn start_of(&self, i: &syn::Item) -> usize {
        self.before(bytes(i.span()).start)
    }

    fn before(&self, mut start: usize) -> usize {
        loop {
            let line = self.text[..start].trim_end_matches([' ', '\t']).len();
            let Some(before) = self.text[..line].strip_suffix('\n') else { return start };
            let from = before.rfind('\n').map_or(0, |n| n + 1);
            let l = before[from..].trim_start();
            if !l.starts_with("//") || l.starts_with("//!") {
                return start;
            }
            start = from + before[from..].len() - l.len();
        }
    }
}

/// Name, place of the name and visibility of an item. An `impl` has none.
fn head(i: &syn::Item) -> Option<(&syn::Ident, &syn::Visibility)> {
    Some(match i {
        syn::Item::Const(x) => (&x.ident, &x.vis),
        syn::Item::Enum(x) => (&x.ident, &x.vis),
        syn::Item::Fn(x) => (&x.sig.ident, &x.vis),
        syn::Item::Static(x) => (&x.ident, &x.vis),
        syn::Item::Struct(x) => (&x.ident, &x.vis),
        syn::Item::Trait(x) => (&x.ident, &x.vis),
        syn::Item::Type(x) => (&x.ident, &x.vis),
        syn::Item::Union(x) => (&x.ident, &x.vis),
        syn::Item::Mod(x) => (&x.ident, &x.vis),
        _ => return None,
    })
}

/// The items in `cfg_net! { mod tcp; }`, which hands on what is inside of it.
fn wrapped(x: &syn::ItemMacro) -> Option<(String, Vec<syn::Item>)> {
    let own = x.mac.path.segments.last().is_some_and(|s| s.ident == "thread_local");
    if own || x.ident.is_some() || !matches!(x.mac.delimiter, syn::MacroDelimiter::Brace(_)) {
        return None;
    }
    let inside: syn::File = syn::parse2(x.mac.tokens.clone()).ok()?;
    Some((format!("{}!", x.mac.path.to_token_stream()), inside.items))
}

/// The items in `cfg_net! { mod tcp; }`.
pub fn items_in(x: &syn::ItemMacro) -> Option<Vec<syn::Item>> {
    wrapped(x).map(|w| w.1)
}

/// The items with a name, also those in `cfg_net! { … }`: the name, its place and what they are compiled for.
fn named(items: &[syn::Item]) -> Vec<(String, usize, Vec<String>)> {
    let mut out = Vec::new();
    for i in items {
        if let Some((n, _)) = head(i) {
            out.push((n.to_string(), bytes(n.span()).start, cfg_of(i)));
        } else if let syn::Item::Macro(x) = i
            && let Some((mac, items)) = wrapped(x)
        {
            // Others, such as `pin_project!`, make something of a type and would not take a `use`.
            let around = if mac.contains("cfg") { vec![mac] } else { Vec::new() };
            out.extend(named(&items).into_iter().map(|(n, at, cfg)| (n, at, [around.clone(), cfg].concat())));
        }
    }
    out
}

/// The macros that a file makes with `macro_rules!`.
fn macros_of(items: &[syn::Item]) -> HashSet<String> {
    items.iter().filter_map(|i| if let syn::Item::Macro(x) = i { x.ident.as_ref().map(|i| i.to_string()) } else { None }).collect()
}

/// Where the visibility of an item is written, or would be.
fn place_of_visibility(v: &syn::Visibility, rest: usize) -> Range<usize> {
    match v {
        syn::Visibility::Inherited => rest..rest,
        v => bytes(v.span()),
    }
}

/// The first token of an item after its attributes and visibility.
fn keyword(tokens: TokenStream) -> usize {
    let all: Vec<TokenTree> = tokens.into_iter().collect();
    let mut i = 0;
    while matches!(all.get(i), Some(TokenTree::Punct(p)) if p.as_char() == '#') {
        i += 2;
    }
    if matches!(all.get(i), Some(TokenTree::Ident(w)) if w == "pub") {
        i += 1;
        if matches!(all.get(i), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis) {
            i += 1;
        }
    }
    all.get(i).map_or(0, |t| bytes(t.span()).start)
}

/// What only some modules can see: an item, a field, a method.
struct Member {
    name: String,
    at: usize,
    seen: Seen,
    /// Where `pub(crate)` goes.
    written: Range<usize>,
    /// For a field without a name: where its struct's name is, and its number.
    number: Option<(usize, usize)>,
    /// Names in its type or signature.
    mentions: Vec<String>,
}

fn members(item: &syn::Item, module: &[String]) -> Vec<Member> {
    let mut out = Vec::new();
    let mut add = |name: Option<&syn::Ident>, at: Span, v: &syn::Visibility, tokens: TokenStream, mentions: Vec<String>| {
        let name = name.map(|n| n.to_string()).unwrap_or_default();
        out.push(Member {
            number: None,
            mentions,
            name,
            at: bytes(at).start,
            seen: Seen::of(v, module),
            written: place_of_visibility(v, keyword(tokens)),
        });
    };
    let fields: Vec<&syn::Field> = match item {
        syn::Item::Struct(s) => s.fields.iter().collect(),
        syn::Item::Union(u) => u.fields.named.iter().collect(),
        _ => Vec::new(),
    };
    for f in fields {
        add(
            f.ident.as_ref(),
            f.ident.as_ref().map_or_else(|| f.ty.span(), |i| i.span()),
            &f.vis,
            f.to_token_stream(),
            names_in(&f.ty.to_token_stream()),
        );
    }
    if let syn::Item::Struct(s) = item {
        for (n, m) in out.iter_mut().enumerate().filter(|(_, m)| m.name.is_empty()) {
            m.name = s.ident.to_string();
            m.number = Some((bytes(s.ident.span()).start, n));
        }
    }
    let mut add = |name: Option<&syn::Ident>, at: Span, v: &syn::Visibility, tokens: TokenStream, mentions: Vec<String>| {
        let name = name.map(|n| n.to_string()).unwrap_or_default();
        out.push(Member {
            number: None,
            mentions,
            name,
            at: bytes(at).start,
            seen: Seen::of(v, module),
            written: place_of_visibility(v, keyword(tokens)),
        });
    };
    if let syn::Item::Impl(i) = item
        && i.trait_.is_none()
    {
        for m in &i.items {
            match m {
                syn::ImplItem::Fn(f) => {
                    add(Some(&f.sig.ident), f.sig.ident.span(), &f.vis, f.to_token_stream(), names_in(&f.sig.to_token_stream()))
                }
                syn::ImplItem::Const(c) => {
                    add(Some(&c.ident), c.ident.span(), &c.vis, c.to_token_stream(), names_in(&c.ty.to_token_stream()))
                }
                _ => {}
            }
        }
    }
    out
}

fn cfg_of(i: &syn::Item) -> Vec<String> {
    conditions_in(attributes(i))
}

pub fn attributes(i: &syn::Item) -> &[syn::Attribute] {
    match i {
        syn::Item::Const(x) => &x.attrs,
        syn::Item::Enum(x) => &x.attrs,
        syn::Item::Fn(x) => &x.attrs,
        syn::Item::Static(x) => &x.attrs,
        syn::Item::Struct(x) => &x.attrs,
        syn::Item::Trait(x) => &x.attrs,
        syn::Item::Type(x) => &x.attrs,
        syn::Item::Union(x) => &x.attrs,
        syn::Item::Mod(x) => &x.attrs,
        syn::Item::Impl(x) => &x.attrs,
        syn::Item::Use(x) => &x.attrs,
        _ => &[],
    }
}

fn conditions_in(attrs: &[syn::Attribute]) -> Vec<String> {
    attrs.iter().filter(|a| a.path().is_ident("cfg")).map(|a| a.to_token_stream().to_string().replace(' ', "")).collect()
}

/// The `#[cfg(…)]` lines that decide whether the code at a place is compiled, as far as this file tells.
fn conditions_at(items: &[syn::Item], at: usize) -> Vec<String> {
    let Some(i) = items.iter().find(|i| bytes(i.span()).contains(&at)) else { return Vec::new() };
    let mut all = cfg_of(i);
    match i {
        syn::Item::Mod(x) => all.extend(x.content.iter().flat_map(|(_, items)| conditions_at(items, at))),
        syn::Item::Impl(x) => all.extend(x.items.iter().filter(|i| bytes(i.span()).contains(&at)).flat_map(|i| match i {
            syn::ImplItem::Fn(x) => conditions_in(&x.attrs),
            syn::ImplItem::Const(x) => conditions_in(&x.attrs),
            _ => Vec::new(),
        })),
        syn::Item::Macro(x) => {
            if let Some((mac, items)) = wrapped(x) {
                all.push(mac);
                all.extend(conditions_at(&items, at));
            }
        }
        _ => {}
    }
    all
}

fn names_in(tokens: &TokenStream) -> Vec<String> {
    let mut all = Vec::new();
    words(tokens, false, &mut all);
    all.into_iter().map(|w| w.text).collect()
}

/// An item with its members, and those of a module written inside of the file.
fn all_members(i: &syn::Item, module: &[String], out: &mut Vec<Member>) {
    out.extend(members(i, module));
    if let Some((name, v)) = head(i) {
        out.push(Member {
            number: None,
            mentions: match i {
                syn::Item::Fn(f) => names_in(&f.sig.to_token_stream()),
                syn::Item::Trait(x) => {
                    let sigs =
                        x.items.iter().filter_map(|i| if let syn::TraitItem::Fn(f) = i { Some(f.sig.to_token_stream()) } else { None });
                    names_in(&sigs.collect())
                }
                syn::Item::Static(x) => names_in(&x.ty.to_token_stream()),
                syn::Item::Const(x) => names_in(&x.ty.to_token_stream()),
                _ => Vec::new(),
            },
            name: name.to_string(),
            at: bytes(name.span()).start,
            seen: Seen::of(v, module),
            written: place_of_visibility(v, keyword(quoted(i))),
        });
    }
    if let syn::Item::Macro(x) = i
        && let Some((_, items)) = wrapped(x)
    {
        items.iter().for_each(|i| all_members(i, module, out));
    } else if let syn::Item::Macro(x) = i
        && x.mac.path.segments.last().is_some_and(|s| s.ident.to_string().ends_with("thread_local"))
    {
        let all: Vec<TokenTree> = x.mac.tokens.clone().into_iter().collect();
        for (n, w) in all.windows(2).enumerate() {
            if let [TokenTree::Ident(k), TokenTree::Ident(name)] = w
                && k == "static"
                && (n == 0
                    || matches!(&all[n - 1], TokenTree::Punct(p) if p.as_char() == ';')
                    || matches!(&all[n - 1], TokenTree::Group(g) if g.delimiter() == Delimiter::Bracket))
            {
                let of_type = all[n + 2..].iter().take_while(|t| !matches!(t, TokenTree::Punct(p) if p.as_char() == '='));
                let mentions = names_in(&of_type.cloned().collect());
                let start = bytes(k.span()).start;
                out.push(Member {
                    number: None,
                    mentions,
                    name: name.to_string(),
                    at: bytes(name.span()).start,
                    seen: Seen::Below(module.to_vec()),
                    written: start..start,
                });
            }
        }
    }
    if let syn::Item::Mod(syn::ItemMod { ident, content: Some((_, items)), .. }) = i {
        let below = [module.to_vec(), vec![ident.to_string()]].concat();
        items.iter().for_each(|i| all_members(i, &below, out));
    }
}

/// The last name of the type an `impl` is for.
fn implements(i: &syn::ItemImpl) -> Option<String> {
    let mut t = &*i.self_ty;
    loop {
        t = match t {
            syn::Type::Reference(r) => &r.elem,
            syn::Type::Paren(p) => &p.elem,
            syn::Type::Path(p) if p.qself.is_none() => return (p.path.segments.len() == 1).then(|| p.path.segments[0].ident.to_string()),
            _ => return None,
        };
    }
}

/// An identifier with the path before it.
#[derive(Debug, Clone)]
struct Word {
    at: usize,
    text: String,
    /// The names before it, joined by `::`, and where the first begins. A path that begins with `<` has none.
    prefix: Vec<(String, usize)>,
    /// `::name`, or after something that is no name.
    odd: bool,
    after_dot: bool,
    /// More of the path follows.
    goes_on: bool,
    /// In `#[…]`, where names are those of macros.
    attribute: bool,
}

fn words(tokens: &TokenStream, attribute: bool, out: &mut Vec<Word>) {
    let all: Vec<TokenTree> = tokens.clone().into_iter().collect();
    let is = |i: usize, c: char| matches!(all.get(i), Some(TokenTree::Punct(p)) if p.as_char() == c);
    let mut prefix: Vec<(String, usize)> = Vec::new();
    for (i, t) in all.iter().enumerate() {
        match t {
            TokenTree::Group(g) => {
                words(&g.stream(), attribute || i > 0 && is(i - 1, '#') || i > 1 && is(i - 1, '!') && is(i - 2, '#'), out)
            }
            TokenTree::Ident(w) => {
                let joined = i >= 2 && is(i - 1, ':') && is(i - 2, ':');
                let named = joined && matches!(i.checked_sub(3).and_then(|n| all.get(n)), Some(TokenTree::Ident(_)));
                if !named {
                    prefix.clear();
                }
                let at = bytes(w.span()).start;
                // `'a` is a mark and a name.
                let lifetime = i > 0 && is(i - 1, '\'');
                let after_dot = i > 0 && is(i - 1, '.') && !(i > 1 && is(i - 2, '.'));
                if !lifetime {
                    out.push(Word {
                        at,
                        text: w.to_string(),
                        prefix: prefix.clone(),
                        odd: joined && !named || joined && prefix.is_empty(),
                        after_dot,
                        attribute,
                        goes_on: is(i + 1, ':') && is(i + 2, ':'),
                    });
                }
                prefix.push((w.to_string(), at));
            }
            _ => {}
        }
    }
}

/// Replaces a piece of a file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edit {
    pub at: Range2,
    pub text: String,
}

type Range2 = (usize, usize);

/// The new texts of the files that change, and the files that are new.
pub struct Moved {
    pub edits: BTreeMap<PathBuf, Vec<Edit>>,
    pub created: Vec<(PathBuf, String)>,
}

/// What can be moved at a place: the name and the kind of the item.
pub fn movable(text: &str, at: usize) -> Option<String> {
    let s = Source::read(text.to_owned()).ok()?;
    let item = s.file.items.iter().find(|i| head(i).is_some_and(|(n, _)| bytes(n.span()).start == at))?;
    (!matches!(item, syn::Item::Mod(_))).then(|| head(item).expect("found by it").0.to_string())
}

/// `cart_item` for `CartItem`.
pub fn snake(name: &str) -> String {
    let mut out = String::new();
    let all: Vec<char> = name.chars().collect();
    for (i, c) in all.iter().enumerate() {
        let starts = c.is_uppercase()
            && i > 0
            && (!all[i - 1].is_uppercase() || all.get(i + 1).is_some_and(|n| n.is_lowercase()))
            && all[i - 1] != '_';
        if starts {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

struct Mover<'a> {
    p: &'a dyn Project,
    sources: HashMap<PathBuf, Source>,
    modules: HashMap<PathBuf, Option<Module>>,
    edits: BTreeMap<PathBuf, BTreeSet<Edit>>,
}

impl Mover<'_> {
    /// Usages of a field, a method or an item. A field without a name is used where its struct is taken apart or
    /// made, and as `.0`.
    fn uses(&mut self, file: &Path, k: &Member) -> Vec<(PathBuf, usize)> {
        let Some((of, n)) = k.number else { return self.p.references(file, k.at).unwrap_or_default() };
        let mut out = Vec::new();
        let mut files = BTreeSet::from([file.to_owned()]);
        for (f, at) in self.p.references(file, of).unwrap_or_default() {
            let _ = self.load(&f);
            let called = self.sources.get(&f).is_some_and(|s| s.text[crate::text::name_end(&s.text, at)..].starts_with('('));
            files.insert(f.clone());
            if called {
                out.push((f, at));
            }
        }
        let dot = format!(".{n}");
        for f in files {
            let Some(s) = self.sources.get(&f) else { continue };
            for (at, _) in s.text.match_indices(&dot) {
                let before = s.text[..at].ends_with(|c: char| crate::text::is_name_char(c) && !c.is_ascii_digit() || c == ')');
                let whole = !s.text[at + dot.len()..].starts_with(|c: char| crate::text::is_name_char(c));
                if before
                    && whole
                    && self.p.definition(&f, at + 1).is_none_or(|(d, x)| d == file && x >= of && k.written.start <= x + 1 && x <= k.at)
                {
                    out.push((f.clone(), at));
                }
            }
        }
        out
    }

    fn load(&mut self, f: &Path) -> Result<(), String> {
        if !self.sources.contains_key(f) {
            let s = Source::read(self.p.text(f)?).map_err(|e| format!("{} can't be read: {e}", self.p.shown(f)))?;
            self.sources.insert(f.to_owned(), s);
        }
        Ok(())
    }

    fn line(&self, f: &Path, at: usize) -> String {
        let n = self.sources.get(f).map_or(0, |s| s.text[..at.min(s.text.len())].matches('\n').count());
        format!("{}:{}", self.p.shown(f), n + 1)
    }

    /// Which module a file is. Files are read along the way from the crate's root.
    fn module(&mut self, f: &Path) -> Option<Module> {
        if let Some(m) = self.modules.get(f) {
            return m.clone();
        }
        let mut targets = self.p.targets(f);
        // Nearest first: `src/lib.rs` before `tests/it.rs` for a file in `src`.
        let shared = |t: &Path| f.components().zip(t.components()).take_while(|(a, b)| a == b).count();
        targets.sort_by_key(|(t, _)| std::cmp::Reverse(shared(t)));
        let mut found = None;
        for (root, name) in targets {
            let mut queue = vec![(root.clone(), Module { krate: root, name, path: Vec::new(), steps: Vec::new() })];
            let mut seen = HashSet::new();
            while let Some((file, m)) = queue.pop() {
                if !seen.insert(file.clone()) {
                    continue;
                }
                if file == f {
                    found = Some(m);
                    break;
                }
                let children = self.children(&file, &m);
                // The way that looks right is tried first.
                let (near, far): (Vec<_>, Vec<_>) = children.into_iter().partition(|(c, _)| {
                    c == f || f.starts_with(c.with_extension("")) || c.ends_with("mod.rs") && c.parent().is_some_and(|d| f.starts_with(d))
                });
                queue.splice(0..0, far);
                queue.extend(near);
            }
            if found.is_some() {
                break;
            }
        }
        self.modules.insert(f.to_owned(), found.clone());
        found
    }

    fn children(&mut self, file: &Path, m: &Module) -> Vec<(PathBuf, Module)> {
        if self.load(file).is_err() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let base = folder(file, m.path.is_empty() || file.ends_with("mod.rs"));
        type Exists<'a> = &'a dyn Fn(&Path) -> bool;
        fn walk(items: &[syn::Item], file: &Path, base: &Path, given: &Path, m: &Module, exists: Exists, out: &mut Vec<(PathBuf, Module)>) {
            for i in items {
                if let syn::Item::Macro(x) = i
                    && let Some((mac, items)) = wrapped(x)
                {
                    let from = out.len();
                    walk(&items, file, base, given, m, exists, out);
                    for (_, c) in &mut out[from..] {
                        c.steps[m.steps.len()].cfg.insert(0, mac.clone());
                    }
                    continue;
                }
                let syn::Item::Mod(x) = i else { continue };
                let name = x.ident.to_string().trim_start_matches("r#").to_owned();
                let mut c = m.clone();
                let written = place_of_visibility(&x.vis, keyword(x.to_token_stream()));
                let cfg = conditions_in(&x.attrs);
                c.steps.push(Step { seen: Seen::of(&x.vis, &m.path), cfg, written: Some((file.to_owned(), (written.start, written.end))) });
                c.path.push(name.clone());
                match &x.content {
                    Some((_, items)) => walk(items, file, &base.join(&name), &base.join(&name), &c, exists, out),
                    None => {
                        let given_path = x.attrs.iter().find_map(|a| match &a.meta {
                            syn::Meta::NameValue(n) if n.path.is_ident("path") => match &n.value {
                                syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => Some(given.join(s.value())),
                                _ => None,
                            },
                            _ => None,
                        });
                        let all = match given_path {
                            Some(p) => vec![p],
                            None => vec![base.join(format!("{name}.rs")), base.join(&name).join("mod.rs")],
                        };
                        out.extend(all.into_iter().find(|p| exists(p)).map(|p| (crate::text::canonical(&p).unwrap_or(p), c)));
                    }
                }
            }
        }
        let s = &self.sources[file];
        walk(&s.file.items, file, &base, file.parent().unwrap_or(file), m, &|f| self.p.exists(f), &mut out);
        // `#![cfg(windows)]` at the head of a file.
        for (f, c) in &mut out {
            let of_file = |t: String| syn::parse_file(&t).map(|x| conditions_in(&x.attrs)).unwrap_or_default();
            let given = self.p.text(f).ok().filter(|t| t.contains("#![cfg(")).map(of_file).unwrap_or_default();
            c.steps.last_mut().expect("below the root").cfg.extend(given.into_iter().map(|g| g.replacen("#!", "#", 1)));
        }
        // One file declared twice, as `mod x;` and `pub mod x;` for different settings: what holds for both.
        let mut once: Vec<(PathBuf, Module)> = Vec::new();
        for (f, c) in out {
            let Some((_, before)) = once.iter_mut().find(|(g, b)| *g == f && b.path == c.path) else {
                once.push((f, c));
                continue;
            };
            for (b, c) in before.steps.iter_mut().zip(c.steps) {
                b.cfg.retain(|x| c.cfg.contains(x));
                if b.seen == Seen::Everywhere {
                    (b.seen, b.written) = (c.seen, c.written);
                }
            }
        }
        once
    }

    fn edit(&mut self, f: &Path, at: Range<usize>, text: impl Into<String>) {
        self.edits.entry(f.to_owned()).or_default().insert(Edit { at: (at.start, at.end), text: text.into() });
    }
}

/// Where the modules of a file are.
fn folder(file: &Path, root: bool) -> PathBuf {
    if root { file.parent().unwrap_or(file).to_owned() } else { file.with_extension("") }
}

fn joined(path: &[String]) -> String {
    let mut all = vec!["crate"];
    all.extend(path.iter().map(String::as_str));
    all.join("::")
}

/// Moves the item whose name is at `at` to the module `to`: a file, or a path such as `crate::a::b`.
pub fn plan(p: &dyn Project, file: &Path, at: usize, root: &Path, to: &str) -> Result<Moved, String> {
    let Some(o) = opened::Opened::needed(p, file, root, to, false)? else { return planned(p, file, at, root, to) };
    let m = planned(&o, file, at, root, to)?;
    let (edits, mut created) = o.back(m.edits);
    created.extend(m.created);
    Ok(Moved { edits, created })
}

fn planned(p: &dyn Project, file: &Path, at: usize, root: &Path, to: &str) -> Result<Moved, String> {
    let mut m = Mover { p, sources: HashMap::new(), modules: HashMap::new(), edits: BTreeMap::new() };
    m.load(file)?;
    let from = m.module(file).ok_or("no target of its package includes this file")?;
    let (target, target_module, parent) = destination(&mut m, file, &from, root, to)?;
    if target == file {
        return Err("it is there already".into());
    }
    let new = parent.is_some();
    if !new {
        m.load(&target)?;
    }

    // What goes along.
    let s = &m.sources[file];
    let item = s
        .file
        .items
        .iter()
        .position(|i| head(i).is_some_and(|(n, _)| bytes(n.span()).start == at))
        .ok_or("the code has changed since this was offered")?;
    let (name, visibility) = head(&s.file.items[item]).map(|(n, v)| (n.to_string(), Seen::of(v, &from.path))).expect("found by its name");
    let is_type = matches!(s.file.items[item], syn::Item::Struct(_) | syn::Item::Enum(_) | syn::Item::Union(_) | syn::Item::Type(_));
    let moving: Vec<usize> = (0..s.file.items.len())
        // One for each platform, say, under different `#[cfg(…)]`.
        .filter(|&n| {
            n == item
                || head(&s.file.items[n]).is_some_and(|(x, _)| *x == name && !matches!(s.file.items[n], syn::Item::Mod(_)))
                || is_type && matches!(&s.file.items[n], syn::Item::Impl(i) if implements(i).as_deref() == Some(&name))
        })
        .collect();
    let chunks: Vec<Range<usize>> = moving.iter().map(|&n| s.start_of(&s.file.items[n])..bytes(s.file.items[n].span()).end).collect();
    let mut heads = moving.iter().map(|&n| &s.file.items[n]).filter(|i| head(i).is_some()).map(cfg_of);
    let mut mine = heads.next().unwrap_or_default();
    for other in heads {
        mine.retain(|c| other.contains(c));
    }
    let is_moved = |at: usize| chunks.iter().any(|c| c.contains(&at));
    // A `use` for what stays can come right before what moves.
    let moves = |e: &Edit| {
        chunks.iter().any(|c| c.start <= e.at.0 && e.at.1 <= c.end) && is_moved(e.at.0) && !(e.at.0 == e.at.1 && e.text.ends_with('\n'))
    };
    if !new && let Some(i) = named(&m.sources[&target].file.items).into_iter().find(|i| i.0 == name) {
        return Err(format!("there is a `{name}` already at {}", m.line(&target, i.1)));
    }

    if !new {
        let t = &m.sources[&target];
        let taken = t.imports.iter().find(|i| {
            i.inner.is_empty()
                && !i.local
                && i.name == name
                && i.path.last() == Some(&name)
                && !leads_to(i, &from, &target_module.path, true)
        });
        let handed = |i: &Import| p.definition(&target, i.at).is_some_and(|d| d == (file.to_owned(), at));
        if let Some(i) = taken.filter(|i| !handed(i)) {
            return Err(format!("`{name}` means something else at {}", m.line(&target, i.at)));
        }
    }

    let written: Vec<Range<usize>> =
        moving.iter().map(|&n| &s.file.items[n]).filter_map(|i| head(i).map(|(_, v)| place_of_visibility(v, keyword(quoted(i))))).collect();
    let mut hidden: Vec<Member> = Vec::new();
    let mut kept: Vec<Member> = Vec::new();
    for (n, i) in s.file.items.iter().enumerate() {
        if moving.contains(&n) {
            hidden.extend(members(i, &from.path));
        } else {
            all_members(i, &from.path, &mut kept);
        }
    }
    // Conditions on what is compiled that count here, but not there.
    let mut missing: Vec<String> = Vec::new();
    if !new {
        let (here, there) = (from.cfg(), target_module.cfg());
        if let Some(c) = there.difference(&here).next() {
            return Err(format!("{} is compiled only with `{c}`", p.shown(&target)));
        }
        missing = here.difference(&there).map(|c| c.to_string()).collect();
        if let Some(c) = missing.iter().find(|c| !c.starts_with('#')) {
            return Err(format!("{} is compiled only with `{c}`", p.shown(file)));
        }
    }
    if let syn::Item::Fn(f) = &s.file.items[item] {
        let special = |a: &syn::Attribute| a.path().get_ident().is_some_and(|i| i.to_string().starts_with("proc_macro"));
        if from.path.is_empty() && (name == "main" || f.attrs.iter().any(special)) {
            return Err(format!("`{name}` has to be in the first file of its crate"));
        }
    }
    if new && is_type && target_module.path.last() == Some(&name) {
        return Err(format!("the module and the type can't both be called `{name}`"));
    }
    // Others may use it from where it is now.
    let hands_on = visibility == Seen::Everywhere && from.is_public() && !target_module.is_public() && from.krate.ends_with("lib.rs");
    // Modules that have to be seen from further away.
    let mut open: BTreeSet<usize> = BTreeSet::new();

    // `type Item = Event` of an `impl Iterator` is seen as far as the type is.
    for i in &s.file.items {
        if let syn::Item::Impl(i) = i
            && i.trait_.is_some()
            && let Some(of) = implements(i)
            && let Some(k) = kept.iter_mut().find(|k| k.name == of && k.number.is_none())
        {
            k.mentions.extend(i.items.iter().filter(|x| matches!(x, syn::ImplItem::Type(_))).flat_map(|x| names_in(&x.to_token_stream())));
        }
    }

    // Everywhere it is used.
    let places = p.references(file, at)?;
    let mut by_file: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (f, at) in places {
        by_file.entry(f).or_default().push(at);
    }
    // Paths through a `pub use old::*` elsewhere lead here only as long as the old module has the name.
    let mut handed: HashSet<Vec<String>> = HashSet::new();
    let mut through: HashSet<Vec<String>> = HashSet::new();
    for (f, places) in &by_file {
        m.load(f)?;
        let Some(module) = m.module(f).filter(|x| x.krate == from.krate) else { continue };
        let s = &m.sources[f];
        let mut all = Vec::new();
        words(&s.tokens, false, &mut all);
        for &at in places {
            let me = [module.path.clone(), s.inner_at(at)].concat();
            if let Some(i) = s.imports.iter().find(|i| i.at == at) {
                through.extend(absolute(&i.path[..i.path.len() - 1], &me));
                if !i.local && i.name == name {
                    handed.insert(me);
                }
            } else if let Some(w) = all.iter().find(|w| w.at == at && !w.after_dot && !w.odd && !w.prefix.is_empty()) {
                through.extend(absolute(&w.prefix.iter().map(|p| p.0.clone()).collect::<Vec<_>>(), &me));
            }
        }
    }
    let globbed = through.iter().any(|p| *p != from.path && !handed.contains(p));
    let mut widen = globbed;
    let here = joined(&target_module.path);
    for (f, places) in &by_file {
        m.load(f)?;
        let module = m.module(f);
        if hands_on && module.as_ref().is_some_and(|x| x.krate != from.krate) {
            continue;
        }
        // A module's name leads to its file, or to the `mod` line in the one above.
        let parent =
            from.path.last().zip(from.steps.last().and_then(|s| s.written.as_ref())).map(|(name, (file, _))| (name.clone(), file.clone()));
        let is_module = |d: &(PathBuf, usize), text: &dyn Fn(&Path) -> Option<String>| {
            d.0 == file && d.1 == 0
                || parent.as_ref().is_some_and(|(last, above)| {
                    *above == d.0
                        && text(&d.0).is_some_and(|t| crate::text::word_at(&t, d.1) == last && t[..d.1].trim_end().ends_with("mod"))
                })
        };
        let same_crate = module.as_ref().is_none_or(|x| x.krate == from.krate);
        let path = module.as_ref().map_or_else(Vec::new, |x| x.path.clone());
        let new_path = if same_crate { here.clone() } else { [vec![from.name.clone()], target_module.path.clone()].concat().join("::") };
        let s = &m.sources[f];
        let known: Vec<String> = module.as_ref().map_or_else(Vec::new, |x| x.cfg().into_iter().cloned().collect());
        let mut all = Vec::new();
        words(&s.tokens, false, &mut all);
        let by_place: HashMap<usize, &Word> = all.iter().map(|w| (w.at, w)).collect();
        let mut todo: Vec<(Range<usize>, String)> = Vec::new();
        // Modules that name it without a path.
        let mut bare: BTreeMap<Vec<String>, Vec<Vec<String>>> = BTreeMap::new();
        let mut imported: HashSet<Vec<String>> = HashSet::new();
        if (hands_on || globbed) && f == file {
            imported.insert(Vec::new());
        }
        let mut outside = false;
        for &at in places {
            let inner = s.inner_at(at);
            let me = [path.clone(), inner.clone()].concat();
            let moved = f == file && is_moved(at);
            if let Some(i) = s.imports.iter().find(|i| i.at == at) {
                let reexported = i.path.len() > 1 && !leads_to(i, &from, &me, same_crate);
                if i.local {
                    // Inside of a function there is just the path to change.
                } else {
                    imported.insert(inner.clone());
                }
                if reexported {
                    if !new && *f == target && inner.is_empty() && !i.local && i.name == name {
                        todo.push((i.cut.clone(), String::new()));
                    }
                    continue;
                }
                outside = true;
                let into_target = !new && *f == target && inner.is_empty();
                let alias = if i.name == name { String::new() } else { format!(" as {}", i.name) };
                todo.push((i.cut.clone(), String::new()));
                if !into_target || !alias.is_empty() {
                    let there = [known.clone(), conditions_at(&s.file.items, i.at)].concat();
                    let lacks: Vec<&String> = mine.iter().filter(|c| same_crate && !there.contains(c)).collect();
                    let line = within(&lacks, &format!("{}use {new_path}::{name}{alias};\n", i.before));
                    let indent =
                        &s.text[i.line.start..i.line.start + s.text[i.line.clone()].len() - s.text[i.line.clone()].trim_start().len()];
                    todo.push((i.line.start..i.line.start, format!("{indent}{line}")));
                }
                continue;
            }
            let Some(w) = by_place.get(&at) else { continue };
            if w.after_dot {
                continue;
            }
            if w.prefix.is_empty() && !w.odd {
                // Under another name it is that import which changes.
                if w.text != name {
                    continue;
                }
                // A function's own `use` gives the name to the whole function.
                let near = |i: &Import| s.file.items.iter().map(|x| bytes(x.span())).any(|r| r.contains(&at) && r.contains(&i.at));
                if !moved && !s.imports.iter().any(|i| i.local && i.name == name && i.inner == inner && near(i)) {
                    bare.entry(inner).or_default().push(conditions_at(&s.file.items, at));
                }
                continue;
            }
            if w.odd {
                continue;
            }
            let prefix: Vec<String> = w.prefix.iter().map(|p| p.0.clone()).collect();
            let last = w.prefix.last().expect("not empty");
            let resolved = same_crate.then(|| absolute(&prefix, &me)).flatten();
            let old = match &resolved {
                Some(r) => *r == from.path,
                None => {
                    p.definition(f, last.1).is_some_and(|d| is_module(&d, &|f| p.text(f).ok()))
                        || !same_crate && prefix[1..] == from.path[..]
                }
            };
            if old {
                outside |= !moved;
                todo.push((w.prefix[0].1..at, format!("{new_path}::")));
            }
        }
        // `use super::*` takes what is imported above.
        let globs = |i: &[String]| s.imports.iter().any(|x| x.inner == *i && x.name == "*" && x.path[0] == "super");
        for (inner, uses) in bare.clone() {
            if let Some((_, above)) = inner.split_last()
                && globs(&inner)
                && let Some(all) = bare.get_mut(above)
            {
                all.extend(uses);
            }
        }
        for (inner, uses) in bare {
            // A name from an import, which was changed above, or from `use super::*` of a module that has it.
            let up = (0..inner.len()).rev().map(|n| inner[..n].to_vec());
            let covered = imported.contains(&inner) || (globs(&inner) && up.clone().next().is_some_and(|u| imported.contains(&u)));
            if covered || f == &target && inner.is_empty() {
                continue;
            }
            outside = true;
            let at = s.place_for_use(&inner);
            let indent = "    ".repeat(inner.len());
            // Where all code that uses it is compiled only sometimes, so is the import.
            let mut only = uses[0].clone();
            only.retain(|c| uses.iter().all(|u| u.contains(c)));
            only.extend(mine.iter().filter(|_| same_crate).cloned());
            let around = [known.clone(), s.conditions(&inner)].concat();
            let mut seen = HashSet::new();
            only.retain(|c| c.starts_with('#') && !around.contains(c) && seen.insert(c.clone()));
            let line = within(&only, &format!("use {new_path}::{name};")).replace('\n', &format!("\n{indent}"));
            let gap = if s.items(&inner).iter().any(|i| matches!(i, syn::Item::Use(_))) { "" } else { "\n" };
            todo.push((at..at, format!("{indent}{line}\n{gap}")));
            imported.insert(inner);
        }
        if outside {
            if !same_crate {
                if let Some(n) = target_module.steps.iter().position(|s| s.seen != Seen::Everywhere) {
                    return Err(format!(
                        "{} uses it from another crate, and the module `{}` is private",
                        m.p.shown(f),
                        target_module.path[..=n].join("::")
                    ));
                }
            } else {
                widen |= !path.starts_with(&target_module.path);
                open.extend(target_module.steps.iter().enumerate().filter(|(_, s)| !s.seen.from(&path)).map(|(n, _)| n));
            }
        }
        for (r, t) in todo {
            m.edit(f, r, t);
        }
    }
    if let Seen::Below(b) = &visibility {
        // `pub(super)` means another module now, `pub(crate)` the same.
        for w in &written {
            let explicit = !w.is_empty();
            if explicit && !b.is_empty() || !explicit && widen {
                m.edit(file, w.clone(), if explicit { "pub(crate)" } else { "pub(crate) " });
            }
        }
    }
    let mut opened = false;
    for n in open {
        match &target_module.steps[n].written {
            Some((f, (a, b))) => m.edit(&f.clone(), *a..*b, if a == b { "pub(crate) " } else { "pub(crate)" }),
            None => opened = true,
        }
    }

    // Private parts of what moves that the old module still uses.
    for h in &hidden {
        let Seen::Below(b) = &h.seen else { continue };
        if b.is_empty() && !h.written.is_empty() {
            continue;
        }
        let uses = m.uses(file, h);
        let mut far = !h.written.is_empty();
        for (f, at) in uses {
            if f == file && is_moved(at) {
                continue;
            }
            let path = m.module(&f).map_or_else(Vec::new, |x| x.path);
            far |= !path.starts_with(&target_module.path);
        }
        if far {
            m.edit(file, h.written.clone(), if h.written.is_empty() { "pub(crate) " } else { "pub(crate)" });
        }
    }

    let needed = bring(&mut m, file, &from, &target, new, &target_module, &chunks, &kept, &name, Some(&(0..0)))?;

    // Out of the old file, into the new one.
    let own: Vec<Edit> = m.edits.remove(file).unwrap_or_default().into_iter().collect();
    let s = &m.sources[file];
    let mut pieces = Vec::new();
    let mut rest: BTreeSet<Edit> = BTreeSet::new();
    for e in &own {
        if !moves(e) {
            rest.insert(e.clone());
        }
    }
    for c in &chunks {
        let inside: Vec<Edit> = own
            .iter()
            .filter(|e| c.contains(&e.at.0) && moves(e))
            .map(|e| Edit { at: (e.at.0 - c.start, e.at.1 - c.start), text: e.text.clone() })
            .collect();
        pieces.push(within(&missing, &apply(&s.text[c.clone()], &inside)));
        let mut gone = whole_line(&s.text, c);
        // One of the empty lines around it.
        if s.text[..gone.start].ends_with("\n\n") || gone.start == 0 {
            gone.end += s.text[gone.end..].starts_with('\n') as usize;
        }
        rest.insert(Edit { at: (gone.start, gone.end), text: String::new() });
    }
    if hands_on || globbed {
        let seen = if hands_on || visibility == Seen::Everywhere && target_module.is_public() { "pub" } else { "pub(crate)" };
        let at = s.place_for_use(&[]);
        let gap = if s.file.items.iter().any(|i| matches!(i, syn::Item::Use(_))) { "" } else { "\n" };
        rest.insert(Edit { at: (at, at), text: within(&mine, &format!("{seen} use {here}::{name};\n{gap}")) });
    }
    let code = pieces.join("\n\n") + "\n";
    let mut created = Vec::new();
    if let Some(parent) = parent {
        let mut text = String::new();
        for l in &needed {
            text += l;
            text += "\n";
        }
        if !text.is_empty() {
            text += "\n";
        }
        created.push((target.clone(), text + &code));
        m.load(&parent)?;
        let (at, line) = declaration(&m.sources[&parent], target_module.path.last().expect("not the root"), &visibility, opened);
        let above = m.module(&parent);
        let cfg: Vec<&String> = from.cfg().difference(&above.as_ref().map(Module::cfg).unwrap_or_default()).copied().collect();
        let end = &line[line.trim_end().len()..];
        let line = within(&mine, &within(&cfg, line.trim_end())) + end;
        if parent == file {
            rest.insert(Edit { at: (at, at), text: line });
        } else {
            m.edit(&parent, at..at, line);
        }
    } else {
        let t = &m.sources[&target];
        let at = t.place_for_use(&[]);
        let gap = if t.file.items.iter().any(|i| matches!(i, syn::Item::Use(_))) || needed.is_empty() { "" } else { "\n" };
        let lacks: Vec<&String> = mine.iter().filter(|c| !target_module.cfg().contains(c)).collect();
        let lines: String = needed.iter().map(|l| within(&missing, &within(&lacks, l)) + "\n").collect();
        // Before the tests at the end.
        let tests =
            t.file.items.last().filter(|i| matches!(i, syn::Item::Mod(x) if x.content.is_some() && x.ident.to_string().contains("test")));
        let end = tests.map_or(t.text.len(), |i| whole_line(&t.text, &(t.start_of(i)..t.start_of(i))).start.min(t.start_of(i)));
        let (code, end) = if tests.is_some() {
            (format!("{code}\n"), end)
        } else {
            (format!("{}\n{code}", if t.text.ends_with('\n') || t.text.is_empty() { "" } else { "\n" }), end)
        };
        if !lines.is_empty() {
            m.edit(&target, at..at, lines + gap);
        }
        m.edit(&target, end..end, code);
    }
    m.edits.insert(file.to_owned(), rest);
    let edits = m.edits.into_iter().map(|(f, e)| (f, e.into_iter().collect())).filter(|(_, e): &(_, Vec<_>)| !e.is_empty()).collect();
    Ok(Moved { edits, created })
}

fn quoted(i: &syn::Item) -> TokenStream {
    i.to_token_stream()
}

/// A `use` line that stands at `start` of a file, without the names at some places of it. None if a comment is in it.
fn without(line: &str, start: usize, gone: &HashSet<usize>) -> Option<String> {
    fn keep(t: &syn::UseTree, start: usize, gone: &HashSet<usize>, indent: usize) -> Option<String> {
        let at = |i: Span| gone.contains(&(start + bytes(i).start));
        match t {
            syn::UseTree::Path(x) => keep(&x.tree, start, gone, indent).map(|t| format!("{}::{t}", x.ident)),
            syn::UseTree::Name(x) => (!at(x.ident.span())).then(|| x.ident.to_string()),
            syn::UseTree::Rename(x) => (!at(x.ident.span())).then(|| format!("{} as {}", x.ident, x.rename)),
            syn::UseTree::Glob(_) => Some("*".into()),
            syn::UseTree::Group(g) => {
                let all: Vec<String> = g.items.iter().filter_map(|t| keep(t, start, gone, indent + 4)).collect();
                let nested = all.iter().any(|t| t.contains('{'));
                match &all[..] {
                    [] => None,
                    [one] if one != "self" => Some(one.clone()),
                    all if all.iter().all(|t| !t.contains('\n')) && indent + all.iter().map(|t| t.len() + 2).sum::<usize>() < 80 => {
                        Some(format!("{{{}}}", all.join(", ")))
                    }
                    all => {
                        let mut out = String::from("{");
                        let mut width = usize::MAX;
                        for t in all {
                            if nested || width > 96 - t.len().min(96) {
                                out = format!("{}\n{}{t},", out.trim_end(), " ".repeat(indent + 4));
                                width = indent + 4 + t.len();
                            } else {
                                out += &format!(" {t},");
                                width += t.len() + 2;
                            }
                        }
                        Some(format!("{out}\n{}}}", " ".repeat(indent)))
                    }
                }
            }
        }
    }
    let u: syn::ItemUse = syn::parse_str(line).ok()?;
    let word = bytes(u.use_token.span).start;
    let end = bytes(u.semi_token.span).start;
    if line[word..].contains("//") || line[word..].contains("/*") || u.leading_colon.is_some() {
        return None;
    }
    let indent = line.len() - line.trim_start().len();
    // Places count from the start of the parsed text, which `parse_str` leaves as it is.
    keep(&u.tree, start, gone, indent).map(|t| format!("{}use {t}{}", &line[..word], &line[end..]))
}

/// The names in the files of the modules below one, which can use its private imports. None when that is unclear.
fn below(file: &Path, from: &Module, items: &[syn::Item]) -> Option<HashSet<String>> {
    fn add(file: &Path, out: &mut HashSet<String>) -> Option<()> {
        let t = std::fs::read_to_string(file).ok()?;
        out.extend(t.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).map(str::to_owned));
        Some(())
    }
    fn read(dir: &Path, out: &mut HashSet<String>) -> Option<()> {
        for e in std::fs::read_dir(dir).ok()? {
            let p = e.ok()?.path();
            if p.is_dir() {
                read(&p, out)?;
            } else if p.extension().is_some_and(|x| x == "rs") {
                add(&p, out)?;
            }
        }
        Some(())
    }
    fn walk(items: &[syn::Item], dir: &Path, out: &mut HashSet<String>) -> Option<()> {
        for i in items {
            match i {
                syn::Item::Macro(x) => walk(&wrapped(x).map(|w| w.1).unwrap_or_default(), dir, out)?,
                syn::Item::Mod(x) if x.content.is_none() => {
                    if x.attrs.iter().any(|a| a.path().is_ident("path")) {
                        return None;
                    }
                    let base = dir.join(x.ident.to_string().trim_start_matches("r#"));
                    if base.with_extension("rs").is_file() {
                        add(&base.with_extension("rs"), out)?;
                    }
                    if base.is_dir() {
                        read(&base, out)?;
                    }
                }
                _ => {}
            }
        }
        Some(())
    }
    let mut out = HashSet::new();
    walk(items, &folder(file, from.path.is_empty() || file.ends_with("mod.rs")), &mut out)?;
    Some(out)
}

/// Whether an import names the item where it was, and not some other module that hands it on.
fn leads_to(i: &Import, from: &Module, me: &[String], same_crate: bool) -> bool {
    let prefix = &i.path[..i.path.len() - 1];
    if same_crate && let Some(r) = absolute(prefix, me) {
        return r == from.path;
    }
    if !same_crate {
        return prefix[1..] == from.path[..];
    }
    // `use child::Name`: a module beside this one, or the crate's own name.
    let below = [me.to_vec(), prefix.to_vec()].concat();
    below == from.path || prefix[0] == from.name && prefix[1..] == from.path[..]
}

/// Texts for `use` lines that the moved code needs in its new module, and wider visibility for what it uses of
/// the old one.
#[allow(clippy::too_many_arguments)]
fn bring(
    m: &mut Mover,
    file: &Path,
    from: &Module,
    target: &Path,
    new: bool,
    to: &Module,
    chunks: &[Range<usize>],
    kept: &[Member],
    name: &str,
    // Code that goes away besides the moved one. `None` when nothing goes, and all imports stay.
    gone: Option<&Range<usize>>,
) -> Result<Vec<String>, String> {
    let p = m.p;
    let mut all = Vec::new();
    words(&m.sources[file].tokens, false, &mut all);
    let is_moved = |at: usize| chunks.iter().any(|c| c.contains(&at));
    let (inside, mut rest): (Vec<Word>, Vec<Word>) = all.into_iter().partition(|w| is_moved(w.at));
    rest.retain(|w| !gone.is_some_and(|g| g.contains(&w.at)));
    let called: HashSet<String> = rest.iter().filter(|w| w.after_dot).map(|w| w.text.clone()).collect();
    // `hir::x` for what `use hir::{self}` brings in, not a variable `hir`.
    let as_module: HashSet<String> = rest.iter().filter(|w| w.goes_on).map(|w| w.text.clone()).collect();
    let rest: HashSet<&str> = rest
        .iter()
        .filter(|w| w.prefix.is_empty() && !w.after_dot && !m.sources[file].imports.iter().any(|i| i.line.contains(&w.at)))
        .map(|w| w.text.as_str())
        .collect();
    let mut needed: BTreeMap<String, String> = BTreeMap::new();
    let mut widen: BTreeSet<(usize, usize, bool)> = BTreeSet::new();
    let mut todo: Vec<(Range<usize>, String)> = Vec::new();
    let mut traits: HashSet<String> = HashSet::new();
    // Methods whose trait is not told, such as those of an `impl` that a macro writes.
    let mut unknown: HashSet<String> = HashSet::new();
    let see = |at: usize, widen: &mut BTreeSet<(usize, usize, bool)>| {
        if let Some(k) = kept.iter().find(|k| k.at == at)
            && !k.seen.from(&to.path)
        {
            widen.insert((k.written.start, k.written.end, k.written.is_empty()));
        }
    };
    // References know fields in patterns and in short forms too.
    let used: HashSet<&str> = inside.iter().map(|w| w.text.as_str()).collect();
    for k in kept.iter().filter(|k| !k.seen.from(&to.path) && used.contains(k.name.as_str())) {
        if m.uses(file, k).iter().any(|(f, at)| f == file && is_moved(*at)) {
            see(k.at, &mut widen);
        }
    }
    let s = &m.sources[file];
    let items = named(&s.file.items);
    let declared: HashMap<String, usize> = items.iter().map(|(n, at, _)| (n.clone(), *at)).collect();
    let places: HashSet<usize> = items.iter().map(|i| i.1).collect();
    let own: HashSet<String> = declared.keys().cloned().collect();
    // An item that is there only sometimes is imported only then; one of several is always there.
    let mut conditions: HashMap<String, Vec<String>> = HashMap::new();
    let mut twice: HashSet<String> = HashSet::new();
    for (n, _, cfg) in items {
        if conditions.insert(n.clone(), cfg).is_some() {
            twice.insert(n);
        }
    }
    let local_line = |n: &str| {
        let cfg = conditions.get(n).filter(|_| !twice.contains(n)).map_or(&[][..], Vec::as_slice);
        within(cfg, &format!("use {}::{n};", joined(&from.path)))
    };
    let macros = macros_of(&s.file.items);
    let other_macros = if new { HashSet::new() } else { macros_of(&m.sources[target].file.items) };
    // Names in macros such as `thread_local!`, which may be items, and where these can be made visible.
    let mut made: HashMap<String, (String, usize, Option<usize>)> = HashMap::new();
    for i in &s.file.items {
        let syn::Item::Macro(x) = i else { continue };
        if x.ident.is_some() {
            continue;
        }
        let mac = x.mac.path.to_token_stream().to_string();
        let all: Vec<TokenTree> = x.mac.tokens.clone().into_iter().collect();
        for w in all.windows(2) {
            if let [TokenTree::Ident(k), TokenTree::Ident(n)] = w
                && ["static", "const", "fn", "struct", "enum", "type"].contains(&k.to_string().as_str())
            {
                let place = (mac.ends_with("thread_local") && k == "static").then(|| bytes(k.span()).start);
                made.insert(n.to_string(), (mac.clone(), bytes(n.span()).start, place));
            }
        }
    }
    let top: Vec<&Import> = s.imports.iter().filter(|i| i.inner.is_empty() && !i.local).collect();
    let mut asked: HashMap<String, Option<(PathBuf, usize)>> = HashMap::new();
    let mut texts: HashMap<PathBuf, Option<Source>> = HashMap::new();
    for w in &inside {
        if w.after_dot || !w.prefix.is_empty() && !matches!(w.prefix[0].0.as_str(), "super" | "self" | "crate") {
            // A method or field: its trait has to be imported, and it has to be visible.
            let Some((f, at)) = p.definition(file, w.at) else {
                if w.after_dot {
                    unknown.insert(w.text.clone());
                }
                continue;
            };
            if f == file {
                see(at, &mut widen);
            }
            if texts.len() < 200 || texts.contains_key(&f) {
                let t = texts.entry(f.clone()).or_insert_with(|| p.text(&f).ok().and_then(|t| Source::read(t).ok()));
                match t.as_ref().and_then(|t| trait_at(&t.file.items, at)) {
                    Some(t) => drop(traits.insert(t)),
                    None if w.after_dot && !t.as_ref().is_some_and(|t| is_plain(&t.file.items, at)) => drop(unknown.insert(w.text.clone())),
                    None => {}
                }
            }
            continue;
        }
        if let Some(first) = w.prefix.first() {
            // Relative paths begin somewhere else now. Only the last name before the item matters.
            let path: Vec<String> = w.prefix.iter().map(|x| x.0.clone()).collect();
            let handed = top.iter().find(|i| path == ["self"] && i.name == w.text);
            if let Some(i) = handed {
                let to = absolute(&i.path, &from.path).map_or_else(|| i.path.join("::"), |p| joined(&p));
                todo.push((first.1..w.at + w.text.len(), to));
            } else if path.iter().all(|x| x == "super" || x == "self") && !w.goes_on_from_keyword() {
                let abs = absolute(&path, &from.path).ok_or_else(|| format!("the path at {} leads nowhere", m.line(file, w.at)))?;
                if !(abs == from.path && w.text == name) {
                    todo.push((first.1..w.at, format!("{}::", joined(&abs))));
                }
            }
            if let Some((f, at)) = p.definition(file, w.at)
                && f == file
            {
                see(at, &mut widen);
            }
            continue;
        }
        if other_macros.contains(&w.text) && s.text[crate::text::name_end(&s.text, w.at)..].starts_with('!') {
            return Err(format!("the macro `{}` means something else in {}", w.text, p.shown(target)));
        }
        if matches!(w.text.as_str(), "write" | "writeln") && s.text[crate::text::name_end(&s.text, w.at)..].starts_with('!') {
            unknown.insert("write_fmt".into());
        }
        if w.odd || w.text == name || w.text == "self" || w.text == "super" || w.text == "crate" || w.text == "Self" {
            continue;
        }
        let import = top.iter().find(|i| i.name == w.text);
        if import.is_none() && macros.contains(&w.text) && s.text[crate::text::name_end(&s.text, w.at)..].starts_with('!') {
            return Err(format!("it uses the macro `{}`, which is only known in {}", w.text, p.shown(file)));
        }
        if import.is_none()
            && !declared.contains_key(&w.text)
            && let Some((mac, at, place)) = made.get(&w.text)
            && p.definition(file, w.at).is_some_and(|d| d == (file.to_owned(), *at))
        {
            if !to.path.starts_with(&from.path) {
                match place {
                    Some(place) => drop(widen.insert((*place, *place, true))),
                    None => return Err(format!("it uses `{}`, which the macro `{mac}!` makes at {}", w.text, m.line(file, *at))),
                }
            }
            needed.insert(w.text.clone(), format!("use {}::{};", joined(&from.path), w.text));
            continue;
        }
        let is_item = !w.attribute && declared.contains_key(&w.text);
        if import.is_none() && !is_item {
            if !macros.contains(&w.text) && syn::parse_str::<syn::Ident>(&w.text).is_ok() && top.iter().any(|i| i.name == "*") {
                asked.entry(w.text.clone()).or_insert_with(|| p.definition(file, w.at));
            }
            continue;
        }
        // Not a variable or a field with the same name.
        let d = p.definition(file, w.at);
        if let Some((f, at)) = &d {
            let same = f == file && (places.contains(at) || s.imports.iter().any(|i| i.at == *at));
            if f == file && !same {
                see(*at, &mut widen);
                continue;
            }
            if is_item && f == file {
                see(*at, &mut widen);
            }
        }
        match import {
            Some(i) => {
                needed.insert(w.text.clone(), import_line(i, from, &own));
            }
            None => {
                needed.insert(w.text.clone(), local_line(&w.text));
            }
        }
    }
    // Names that came with `use super::*`.
    for i in top.iter().filter(|i| i.name == "*") {
        if asked.values().any(|d| d.as_ref().is_some_and(|(f, _)| f != file)) {
            needed.insert(i.path.join("::"), import_line(i, from, &own));
        }
    }
    // Traits whose methods are called.
    for i in top.iter().filter(|i| !unknown.is_empty() && !needed.contains_key(&i.name) && i.name != "*") {
        let Some((f, at)) = p.definition(file, i.at) else { continue };
        let Ok(t) = p.text(&f) else { continue };
        if methods_at(&t, at).iter().any(|n| unknown.contains(n)) {
            traits.insert(i.path.last().expect("not empty").clone());
        }
    }
    for i in &top {
        let last = i.path.last().expect("not empty");
        if traits.contains(last) && !needed.contains_key(&i.name) || i.name == "_" && traits.contains(last) {
            let key = if i.name == "_" { format!("{last} as _") } else { i.name.clone() };
            needed.insert(key, import_line(i, from, &own));
        }
    }
    for t in &traits {
        if declared.contains_key(t) && t != name && !top.iter().any(|i| i.path.last() == Some(t)) {
            needed.insert(t.clone(), local_line(t));
            see(declared[t], &mut widen);
        }
    }
    for i in &top {
        if let Some(at) = declared.get(&i.path[0])
            && needed.values().any(|l| *l == import_line(i, from, &own))
        {
            see(*at, &mut widen);
        }
    }
    // Imports that only the moved code had use for.
    let below = below(file, from, &s.file.items);
    let mut cut: Vec<&Import> = Vec::new();
    for i in top.iter().filter(|_| gone.is_some()) {
        let used = inside.iter().any(|w| w.text == i.name);
        let still = if s.text[i.at..].starts_with("self") { as_module.contains(&i.name) } else { rest.contains(i.name.as_str()) };
        if used && i.name != "*" && below.as_ref().is_some_and(|b| !b.contains(&i.name)) && !still && !i.before.contains("pub") {
            // A trait stays for its methods.
            let methods = p.definition(file, i.at).and_then(|(f, at)| Some(methods_at(&p.text(&f).ok()?, at)));
            if methods.is_none_or(|m| !m.iter().any(|m| called.contains(m))) {
                cut.push(i);
            }
        }
    }
    // A `use` that loses all its names goes as a whole.
    let mut lines: BTreeMap<(usize, usize), (usize, usize)> = BTreeMap::new();
    for i in &s.imports {
        let e = lines.entry((i.line.start, i.line.end)).or_default();
        e.0 += 1;
        e.1 += cut.iter().any(|c| c.at == i.at) as usize;
    }
    let gone_at: HashSet<usize> = cut.iter().map(|i| i.at).collect();
    for i in cut {
        let (n, gone) = lines[&(i.line.start, i.line.end)];
        if n == gone {
            todo.push((i.line.clone(), String::new()));
        } else if let Some(shorter) = without(&s.text[i.line.clone()], i.line.start, &gone_at) {
            todo.push((i.line.clone(), shorter));
        } else if gone == 1 {
            todo.push((i.cut.clone(), String::new()));
        }
    }
    // What the new module has already.
    if !new {
        let t = &m.sources[target];
        let items = named(&t.file.items);
        let theirs: HashSet<String> = items.iter().map(|i| i.0.clone()).collect();
        let there: HashMap<String, usize> = t
            .imports
            .iter()
            .filter(|i| i.inner.is_empty() && !i.local && i.name != "*" && i.name != "_")
            .map(|i| (i.name.clone(), i.at))
            .chain(items.into_iter().map(|(n, at, _)| (n, at)))
            .collect();
        let mut clash = None;
        needed.retain(|n, line| {
            let Some(at) = there.get(n) else {
                return !t.imports.iter().any(|i| i.inner.is_empty() && !i.local && import_line(i, to, &theirs) == *line);
            };
            let own = [to.path.clone(), vec![n.clone()]].concat();
            let handed = top.iter().any(|i| i.name == *n && absolute(&i.path, &from.path).as_ref() == Some(&own));
            let same = handed || t.imports.iter().any(|i| i.at == *at && import_line(i, to, &theirs) == *line) || {
                let a = inside.iter().find(|w| w.text == *n && w.prefix.is_empty()).and_then(|w| p.definition(file, w.at));
                let b = p.definition(target, *at).or(Some((target.to_owned(), *at)));
                a.is_some() && a == b
            };
            if !same {
                clash = Some(format!("`{n}` means something else at {}", m.line(target, *at)));
            }
            false
        });
        if let Some(c) = clash {
            return Err(c);
        }
    }
    // A function that others can call needs types they can see.
    let mut queue: Vec<usize> = widen.iter().map(|w| w.0).collect();
    while let Some(at) = queue.pop() {
        let Some(k) = kept.iter().find(|k| k.written.start == at) else { continue };
        for t in kept
            .iter()
            .filter(|t| t.at != k.at && k.mentions.contains(&t.name) && declared.get(&t.name) == Some(&t.at) && !t.seen.from(&to.path))
        {
            if widen.insert((t.written.start, t.written.end, t.written.is_empty())) {
                queue.push(t.written.start);
            }
        }
    }
    for (a, b, bare) in widen {
        todo.push((a..b, if bare { "pub(crate) ".into() } else { "pub(crate)".into() }));
    }
    for (r, t) in todo {
        m.edit(file, r, t);
    }
    let lines: BTreeSet<String> = needed.into_values().collect();
    Ok(lines.into_iter().collect())
}

impl Word {
    /// `super` in `super::super::a` is a step on the way, not the name.
    fn goes_on_from_keyword(&self) -> bool {
        self.goes_on && matches!(self.text.as_str(), "super" | "self")
    }
}

/// Code under `#[cfg(…)]` lines or in `cfg_net! { … }`.
fn within<S: AsRef<str>>(cfg: &[S], code: &str) -> String {
    cfg.iter().rev().fold(code.to_owned(), |code, c| match c.as_ref() {
        c if c.starts_with('#') => format!("{c}\n{code}"),
        c => format!("{c} {{\n{}\n}}", code.trim_end().lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")),
    })
}

/// An import as it has to be written in another module.
fn import_line(i: &Import, from: &Module, own: &HashSet<String>) -> String {
    let path = match absolute(&i.path, &from.path) {
        Some(p) => joined(&p),
        // `use child::Name`.
        None if own.contains(&i.path[0]) => format!("{}::{}", joined(&from.path), i.path.join("::")),
        None => i.path.join("::"),
    };
    let alias = if i.path.last() == Some(&i.name) { String::new() } else { format!(" as {}", i.name) };
    // `pub use` hands on what the old module offers; the attributes count here as well.
    let before = i.before.split("pub").next().unwrap_or("").trim_end();
    let before = if before.is_empty() { String::new() } else { format!("{before}\n") };
    within(i.around.as_slice(), &format!("{before}use {path}{alias};"))
}

/// The methods of a trait whose name is at a place.
///
/// Read from the bare tokens: the standard library uses syntax that no parser for stable Rust knows.
fn methods_at(text: &str, at: usize) -> Vec<String> {
    fn find(tokens: TokenStream, at: usize) -> Option<Vec<String>> {
        let all: Vec<TokenTree> = tokens.into_iter().collect();
        for (n, t) in all.iter().enumerate() {
            match t {
                TokenTree::Ident(i) if bytes(i.span()).start == at => {
                    let is_trait = n > 0 && matches!(&all[n - 1], TokenTree::Ident(k) if k == "trait");
                    let body = all[n..].iter().find_map(|t| match t {
                        TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => Some(g.stream()),
                        _ => None,
                    });
                    let body: Vec<TokenTree> = body.filter(|_| is_trait)?.into_iter().collect();
                    let named = |w: &[TokenTree]| match w {
                        [TokenTree::Ident(k), TokenTree::Ident(n)] if k == "fn" => Some(n.to_string()),
                        _ => None,
                    };
                    return Some(body.windows(2).filter_map(named).collect());
                }
                TokenTree::Group(g) if bytes(g.span()).contains(&at) => return find(g.stream(), at),
                _ => {}
            }
        }
        None
    }
    text.parse().ok().and_then(|t| find(t, at)).unwrap_or_default()
}

/// Whether a place is in a type or in an `impl` without a trait: what stands there needs no import.
fn is_plain(items: &[syn::Item], at: usize) -> bool {
    items.iter().filter(|i| bytes(i.span()).contains(&at)).any(|i| match i {
        syn::Item::Impl(x) => x.trait_.is_none(),
        syn::Item::Struct(_) | syn::Item::Enum(_) | syn::Item::Union(_) => true,
        syn::Item::Mod(x) => x.content.as_ref().is_some_and(|(_, items)| is_plain(items, at)),
        syn::Item::Macro(x) => wrapped(x).is_some_and(|(_, items)| is_plain(&items, at)),
        _ => false,
    })
}

/// The trait that a method at a place belongs to.
fn trait_at(items: &[syn::Item], at: usize) -> Option<String> {
    items.iter().filter(|i| bytes(i.span()).contains(&at)).find_map(|i| match i {
        syn::Item::Trait(t) => Some(t.ident.to_string()),
        syn::Item::Impl(x) => x.trait_.as_ref().and_then(|(p, _)| p.segments.last()).map(|s| s.ident.to_string()),
        syn::Item::Mod(x) => trait_at(&x.content.as_ref()?.1, at),
        syn::Item::Macro(x) => trait_at(&wrapped(x)?.1, at),
        _ => None,
    })
}

fn apply(text: &str, edits: &[Edit]) -> String {
    let mut out = text.to_owned();
    for e in edits.iter().rev() {
        out.replace_range(e.at.0..e.at.1, &e.text);
    }
    out
}

/// `mod name;` and where it goes in its parent.
fn declaration(s: &Source, name: &str, visibility: &Seen, opened: bool) -> (usize, String) {
    let mods: Vec<&syn::ItemMod> =
        s.file.items.iter().filter_map(|i| if let syn::Item::Mod(x) = i { x.content.is_none().then_some(x) } else { None }).collect();
    // As the others are, when the item can be used from outside.
    let public = *visibility == Seen::Everywhere && !mods.is_empty() && mods.iter().all(|x| matches!(x.vis, syn::Visibility::Public(_)));
    let line = format!(
        "{}mod {name};\n",
        if public {
            "pub "
        } else if opened {
            "pub(crate) "
        } else {
            ""
        }
    );
    match mods.last() {
        Some(x) => (whole_line(&s.text, &bytes(x.span())).end, line),
        None => (s.place_for_use(&[]), format!("{line}\n")),
    }
}

/// The file that is meant: written as one, or as the path of a module.
fn target_file(m: &mut Mover, from: &Module, root: &Path, to: &str) -> Result<PathBuf, String> {
    let to = to.trim();
    if to.ends_with(".rs") {
        let target = root.join(to);
        return Ok(crate::text::canonical(&target).unwrap_or(target));
    }
    let path: Vec<String> = to.split("::").map(str::to_owned).collect();
    let good = path.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || c == '_'));
    let path = absolute(&path, &from.path)
        .filter(|_| good)
        .ok_or_else(|| format!("`{to}` is neither a file such as `src/cart.rs` nor a module such as `crate::cart`"))?;
    // Down from the crate's root, as far as there are modules.
    let mut at = (from.krate.clone(), Module { krate: from.krate.clone(), name: from.name.clone(), path: Vec::new(), steps: Vec::new() });
    for n in 0..path.len() {
        let next = m.children(&at.0.clone(), &at.1.clone()).into_iter().find(|(_, c)| c.path == path[..=n]);
        let Some(next) = next else {
            let mut new = folder(&at.0, at.1.path.is_empty() || at.0.ends_with("mod.rs"));
            new.extend(&path[n..]);
            return Ok(new.with_extension("rs"));
        };
        at = next;
    }
    Ok(at.0)
}

/// The module whose own modules have their files in a folder.
fn holder(m: &mut Mover, file: &Path, from: &Module, dir: &Path) -> Option<(PathBuf, Module)> {
    let candidates = [from.krate.clone(), dir.join("mod.rs"), dir.with_extension("rs"), file.to_owned()];
    candidates.into_iter().filter(|c| m.p.exists(c)).collect::<Vec<_>>().into_iter().find_map(|c| {
        let c = crate::text::canonical(&c).unwrap_or(c);
        let p = m.module(&c)?;
        (p.krate == from.krate && folder(&c, p.path.is_empty() || c.ends_with("mod.rs")) == dir).then_some((c, p))
    })
}

/// The file, its module, and for a new one the file that has to declare it.
fn destination(m: &mut Mover, file: &Path, from: &Module, root: &Path, to: &str) -> Result<(PathBuf, Module, Option<PathBuf>), String> {
    let target = target_file(m, from, root, to)?;
    if m.p.exists(&target) {
        let module = m.module(&target).ok_or_else(|| format!("no target of the package includes {}", m.p.shown(&target)))?;
        if module.krate != from.krate {
            return Err(format!("{} belongs to another crate", m.p.shown(&target)));
        }
        return Ok((target, module, None));
    }
    let name = target.file_stem().and_then(|n| n.to_str()).unwrap_or("").to_owned();
    if syn::parse_str::<syn::Ident>(&name).is_err() {
        return Err(format!("`{name}` can't be the name of a module"));
    }
    let dir = target.parent().unwrap_or(root).to_owned();
    let (c, p) = holder(m, file, from, &dir).ok_or_else(|| format!("no module has its files in {}", m.p.shown(&dir)))?;
    m.load(&c)?;
    // With a type of that name it gets along.
    let is_mod = |at: usize| m.sources[&c].text[..at].trim_end().ends_with("mod");
    if named(&m.sources[&c].file.items).into_iter().any(|(n, at, _)| n == name && is_mod(at)) {
        return Err(format!("there is a module `{name}` already in {}", m.p.shown(&c)));
    }
    let mut module = p.clone();
    module.steps.push(Step { seen: Seen::Below(p.path), cfg: Vec::new(), written: None });
    module.path.push(name);
    Ok((target, module, Some(c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn relative_paths_are_resolved() {
        let here = names(&["a", "b"]);
        assert_eq!(absolute(&names(&["super", "c"]), &here), Some(names(&["a", "c"])));
        assert_eq!(absolute(&names(&["super", "super", "c"]), &here), Some(names(&["c"])));
        assert_eq!(absolute(&names(&["self", "c"]), &here), Some(names(&["a", "b", "c"])));
        assert_eq!(absolute(&names(&["std", "fmt"]), &here), None);
        assert_eq!(absolute(&names(&["super"]), &[]), None);
    }

    #[test]
    fn a_file_gets_a_usual_name() {
        assert_eq!(["CartItem", "HTTPServer", "MAX_SIZE", "run"].map(snake), ["cart_item", "http_server", "max_size", "run"]);
    }

    #[test]
    fn imports_know_what_to_cut() {
        let text = "use a::{b, c::{D, E as F}, g};\n#[cfg(test)]\npub use super::x::*;\ncfg_net! {\n    use h::I;\n}\nmod t {\n    use super::*;\n}\n";
        let s = Source::read(text.into()).unwrap();
        let all: Vec<(String, &str, String)> =
            s.imports.iter().map(|i| (i.path.join("::"), &s.text[i.cut.clone()], i.name.clone())).collect();
        let as_text: Vec<(&str, &str, &str)> = all.iter().map(|(a, b, c)| (a.as_str(), *b, c.as_str())).collect();
        assert_eq!(
            as_text,
            [
                ("a::b", "b, ", "b"),
                ("a::c::D", "D, ", "D"),
                ("a::c::E", ", E as F", "F"),
                ("a::g", ", g", "g"),
                ("super::x::*", "#[cfg(test)]\npub use super::x::*;\n", "*"),
                ("h::I", "    use h::I;\n", "I"),
                ("super::*", "    use super::*;\n", "*"),
            ]
        );
        assert_eq!(s.imports[4].before, "#[cfg(test)]\npub ");
        assert_eq!(s.imports[5].around.as_deref(), Some("cfg_net!"));
        assert_eq!(s.imports[6].inner, ["t"]);
    }

    #[test]
    fn a_list_loses_names() {
        let line = "    use std::{fmt, io::{Read, Write}, sync::Arc};\n";
        let cut = |names: &[&str]| without(line, 100, &names.iter().map(|n| 100 + line.find(n).unwrap()).collect()).unwrap();
        assert_eq!(cut(&["fmt", "Read"]), "    use std::{io::Write, sync::Arc};\n");
        assert_eq!(cut(&["fmt", "Read", "Write"]), "    use std::sync::Arc;\n");
    }

    #[test]
    fn code_keeps_its_conditions() {
        assert_eq!(within(&["cfg_net!", "#[cfg(unix)]"], "use a::b;"), "cfg_net! {\n    #[cfg(unix)]\n    use a::b;\n}");
    }
}
