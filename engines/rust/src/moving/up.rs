//! Pulling a method up: from the `impl` of a type into a trait, or from an `impl Trait for Type` into the trait
//! itself, as what every implementor gets.

use super::*;

/// What can be pulled up at a place.
pub struct Offer {
    pub name: String,
    /// The traits of the type in this file, and where each is named. Empty when the method belongs to a trait already.
    pub traits: Vec<(String, usize)>,
    /// Where the trait is named that the method belongs to.
    pub of: Option<(String, usize)>,
}

/// An `impl` at the top of a file, with one of its methods.
struct Found {
    block: syn::ItemImpl,
    method: syn::ImplItemFn,
}

fn trait_of(i: &syn::ItemImpl) -> Option<(String, usize)> {
    let (path, _) = i.trait_.as_ref()?;
    let last = &path.segments.last()?.ident;
    Some((last.to_string(), bytes(last.span()).start))
}

fn method_at(s: &Source, at: usize) -> Option<Found> {
    s.file.items.iter().find_map(|i| {
        let syn::Item::Impl(block) = i else { return None };
        block.items.iter().find_map(|x| match x {
            syn::ImplItem::Fn(f) if bytes(f.sig.ident.span()).start == at => Some(Found { block: block.clone(), method: f.clone() }),
            _ => None,
        })
    })
}

fn same_type(a: &syn::ItemImpl, b: &syn::ItemImpl) -> bool {
    implements(a).is_some_and(|t| implements(b) == Some(t))
}

pub fn offer(text: &str, at: usize) -> Option<Offer> {
    let s = Source::read(text.to_owned()).ok()?;
    let f = method_at(&s, at)?;
    let of = trait_of(&f.block);
    if of.is_none() && f.block.trait_.is_some() {
        return None;
    }
    let mut traits = Vec::new();
    if of.is_none() {
        for i in &s.file.items {
            if let syn::Item::Impl(i) = i
                && same_type(i, &f.block)
            {
                traits.extend(trait_of(i));
            }
        }
        if traits.is_empty() {
            return None;
        }
    }
    Some(Offer { name: f.method.sig.ident.to_string(), traits, of })
}

/// All names in some code, those of lifetimes too.
fn idents(tokens: TokenStream, out: &mut Vec<(String, usize)>) {
    for t in tokens {
        match t {
            TokenTree::Ident(i) => out.push((i.to_string(), bytes(i.span()).start)),
            TokenTree::Group(g) => idents(g.stream(), out),
            _ => {}
        }
    }
}

/// What of a signature can't stand in a declaration without a body: `mut x` and `(a, b)`.
fn without_patterns(sig: &syn::Signature) -> Vec<Edit> {
    let mut out = Vec::new();
    for i in &sig.inputs {
        match i {
            syn::FnArg::Receiver(r) if matches!(r.kind, syn::ReceiverKind::Value) => {
                out.extend(r.mutability.map(|m| Edit { at: (bytes(m.span).start, bytes(r.self_token.span).start), text: String::new() }));
            }
            syn::FnArg::Receiver(_) => {}
            syn::FnArg::Typed(t) => match &*t.pat {
                syn::Pat::Ident(p) if p.by_ref.is_none() && p.subpat.is_none() => {
                    out.extend(p.mutability.map(|m| Edit { at: (bytes(m.span).start, bytes(p.ident.span()).start), text: String::new() }));
                }
                syn::Pat::Wild(_) => {}
                p => {
                    let r = bytes(p.span());
                    out.push(Edit { at: (r.start, r.end), text: "_".into() });
                }
            },
        }
    }
    out
}

/// A signature with nothing that an implementation may write in another way.
fn plain(sig: &syn::Signature) -> String {
    let mut sig = sig.clone();
    for i in &mut sig.inputs {
        match i {
            syn::FnArg::Receiver(r) if matches!(r.kind, syn::ReceiverKind::Value) => r.mutability = None,
            syn::FnArg::Receiver(_) => {}
            syn::FnArg::Typed(t) => *t.pat = syn::Pat::Wild(syn::PatWild { attrs: Vec::new(), underscore_token: Default::default() }),
        }
    }
    sig.inputs.pop_punct();
    let text = sig.to_token_stream().to_string();
    // A path may be shorter in one place, but since the code is valid its last name means the same.
    let mut words: Vec<&str> = Vec::new();
    for w in text.split(' ') {
        if words.last() == Some(&"::") && w.starts_with(|c: char| crate::text::is_name_char(c)) {
            words.pop();
            words.pop_if(|p| p.starts_with(|c: char| crate::text::is_name_char(c)));
        }
        words.push(w);
    }
    words.join(" ")
}

/// Why `dyn Trait` can't have such a method.
fn not_for_dyn(sig: &syn::Signature) -> Option<&'static str> {
    let mut names = Vec::new();
    for i in &sig.inputs {
        if let syn::FnArg::Typed(t) = i {
            idents(t.ty.to_token_stream(), &mut names);
        }
    }
    idents(sig.output.to_token_stream(), &mut names);
    if sig.generics.type_params().next().is_some() || names.iter().any(|n| n.0 == "impl") {
        return Some("is generic");
    }
    if sig.asyncness.is_some() {
        return Some("is async");
    }
    if sig.receiver().is_none() {
        return Some("has no `self`");
    }
    names.iter().any(|n| n.0 == "Self").then_some("names `Self` in its signature")
}

/// The trait, as declared.
struct Trait {
    file: PathBuf,
    at: usize,
    item: syn::ItemTrait,
    module: Module,
}

fn find_trait(m: &mut Mover, file: &Path, name: &str, at: usize) -> Result<Trait, String> {
    let (f, at) = m.p.definition(file, at).ok_or_else(|| format!("`{name}` was not found"))?;
    m.load(&f).map_err(|_| format!("`{name}` is not part of this project"))?;
    let item = m.sources[&f].file.items.iter().find_map(|i| match i {
        syn::Item::Trait(t) if bytes(t.ident.span()).start == at => Some(t.clone()),
        _ => None,
    });
    let item = item.ok_or_else(|| format!("`{name}` is declared at {}, inside of something else", m.line(&f, at)))?;
    let module = m.module(&f).ok_or_else(|| format!("`{name}` is not part of this project"))?;
    Ok(Trait { file: f, at, item, module })
}

fn names_of(t: &syn::ItemTrait) -> HashSet<String> {
    let name = |i: &syn::TraitItem| match i {
        syn::TraitItem::Fn(f) => Some(f.sig.ident.to_string()),
        syn::TraitItem::Const(c) => Some(c.ident.to_string()),
        syn::TraitItem::Type(t) => Some(t.ident.to_string()),
        _ => None,
    };
    t.items.iter().filter_map(name).collect()
}

/// Whether a body means the same for every implementor. If not, where it doesn't and why.
fn is_general(m: &Mover, file: &Path, f: &Found, t: &Trait) -> Result<(), String> {
    let s = &m.sources[file];
    let known = names_of(&t.item);
    let above: HashSet<String> = t
        .item
        .supertraits
        .iter()
        .filter_map(|b| if let syn::TypeParamBound::Trait(b) = b { Some(b.path.segments.last()?.ident.to_string()) } else { None })
        .collect();
    let refused =
        |at: usize, what: &str| Err(format!("{} uses {what}, which not every implementor of `{}` has", m.line(file, at), t.item.ident));
    let body = f.method.block.to_token_stream();
    let params = generics(&f.block);
    let mut names = Vec::new();
    idents(body.clone(), &mut names);
    if let Some((n, at)) = names.iter().find(|n| params.contains(&n.0)) {
        return refused(*at, &format!("`{n}` of its `impl`"));
    }
    let range = bytes(f.method.block.span());
    if let Some(i) = s.text[range.clone()].find("{self") {
        return refused(range.start + i, "`self` in a text");
    }
    let mut all = Vec::new();
    words(&body, false, &mut all);
    for (i, w) in all.iter().enumerate() {
        if w.text != "self" && w.text != "Self" || w.attribute {
            continue;
        }
        let rest = s.text[w.at + 4..].trim_start();
        let next = all
            .get(i + 1)
            .filter(|_| if w.text == "self" { rest.starts_with('.') && !rest.starts_with("..") } else { rest.starts_with("::") });
        let Some(n) = next else { return refused(w.at, &format!("`{}` as a whole", w.text)) };
        if known.contains(&n.text) {
            continue;
        }
        let of = m.p.definition(file, n.at).and_then(|(f, at)| {
            let file = Source::read(m.p.text(&f).ok()?).ok()?.file;
            trait_at(&file.items, at)
        });
        if !of.is_some_and(|o| above.contains(&o)) {
            return refused(n.at, &format!("`{}`", n.text));
        }
    }
    Ok(())
}

fn generics(i: &syn::ItemImpl) -> HashSet<String> {
    i.generics
        .params
        .iter()
        .map(|p| match p {
            syn::GenericParam::Type(t) => t.ident.to_string(),
            syn::GenericParam::Lifetime(l) => l.lifetime.ident.to_string(),
            syn::GenericParam::Const(c) => c.ident.to_string(),
        })
        .collect()
}

/// The end of a list of members, and what to write there before and after a new one.
fn end_of(text: &str, brace: &syn::token::Brace, last: Option<Range<usize>>) -> (Range<usize>, &'static str) {
    let (open, close) = (bytes(brace.span.open()).end, bytes(brace.span.close()).start);
    let from = last.as_ref().map_or(open, |l| l.end);
    if !text[from..close].trim().is_empty() {
        // A comment at the end stays there.
        let at = text[..close].trim_end().len();
        return (at..close, "\n\n");
    }
    (from..close, if last.is_some() { "\n\n" } else { "\n" })
}

fn insert(m: &mut Mover, file: &Path, brace: &syn::token::Brace, last: Option<Range<usize>>, code: &str) {
    let (at, before) = end_of(&m.sources[file].text, brace, last);
    m.edit(file, at, format!("{before}    {code}\n"));
}

fn removed(text: &str, r: Range<usize>) -> Range<usize> {
    let mut r = whole_line(text, &r);
    if text[..r.start].ends_with("\n\n") {
        r.start -= 1;
    } else if text[..r.start].ends_with("{\n") && text[r.end..].starts_with('\n') {
        r.end += 1;
    }
    r
}

/// Pulls the method whose name is at `at` up. `to` names the trait when the method belongs to none.
pub fn plan(p: &dyn Project, file: &Path, at: usize, to: &str) -> Result<Moved, String> {
    let mut m = Mover { p, sources: HashMap::new(), modules: HashMap::new(), edits: BTreeMap::new() };
    m.load(file)?;
    let from = m.module(file).ok_or("no target of its package includes this file")?;
    let f = method_at(&m.sources[file], at).ok_or("the code has changed since this was offered")?;
    let name = f.method.sig.ident.to_string();
    match trait_of(&f.block) {
        Some((of, named)) => {
            let t = find_trait(&mut m, file, &of, named)?;
            to_default(&mut m, file, &from, &f, &t)?;
        }
        None => {
            let to = to.trim().rsplit("::").next().unwrap_or("");
            let blocks: Vec<syn::ItemImpl> = m.sources[file]
                .file
                .items
                .iter()
                .filter_map(|i| if let syn::Item::Impl(i) = i { Some(i) } else { None })
                .filter(|i| same_type(i, &f.block) && trait_of(i).is_some_and(|t| t.0 == to))
                .cloned()
                .collect();
            let [block] = &blocks[..] else {
                return Err(match blocks.len() {
                    0 => format!("there is no `impl {to} for {}` in this file", implements(&f.block).unwrap_or_default()),
                    _ => format!("the type implements `{to}` more than once"),
                });
            };
            let (of, named) = trait_of(block).expect("found by it");
            let t = find_trait(&mut m, file, &of, named)?;
            if names_of(&t.item).contains(&name) {
                return Err(format!("`{of}` has a `{name}` already"));
            }
            into_trait(&mut m, file, &from, &f, block, &t)?;
        }
    }
    let edits = m.edits.into_iter().map(|(f, e)| (f, e.into_iter().collect())).collect();
    Ok(Moved { edits, created: Vec::new() })
}

/// Where a trait is implemented, and one line with `dyn Trait`.
type Implementors = (Vec<(PathBuf, usize)>, Option<String>);

/// `impl Trait for`, by its text, since a macro may write it; and where `dyn Trait` is.
fn implementors(m: &mut Mover, t: &Trait) -> Result<Implementors, String> {
    let (mut all, mut as_dyn) = (Vec::new(), None);
    for (f, at) in m.p.references(&t.file, t.at)? {
        let Ok(text) = m.p.text(&f) else { continue };
        let mut rest = &text[crate::text::name_end(&text, at)..];
        if rest.starts_with('<') {
            let mut deep = 0;
            let end = rest.char_indices().find(|(i, c)| {
                deep += match c {
                    '<' => 1,
                    '>' if !rest[..*i].ends_with('-') => -1,
                    _ => 0,
                };
                deep == 0
            });
            rest = end.map_or("", |(i, _)| &rest[i + 1..]);
        }
        if rest.trim_start().starts_with("for ") {
            all.push((f, at));
            continue;
        }
        let start = text[..at].trim_end_matches(|c: char| crate::text::is_name_char(c) || c == ':');
        if start.trim_end().ends_with("dyn") && as_dyn.is_none() {
            let _ = m.load(&f);
            as_dyn = Some(m.line(&f, at));
        }
    }
    Ok((all, as_dyn))
}

/// What the code of a file needs in the file of the trait.
fn bring_along(
    m: &mut Mover,
    file: &Path,
    from: &Module,
    t: &Trait,
    code: Range<usize>,
    gone: Option<&Range<usize>>,
) -> Result<(), String> {
    if t.file == file {
        return Ok(());
    }
    let mut kept = Vec::new();
    for i in &m.sources[file].file.items {
        all_members(i, &from.path, &mut kept);
    }
    if from.krate != t.module.krate {
        return Err(format!("`{}` is in another crate, which can't use what is in this one", t.item.ident));
    }
    if let Some(c) = from.cfg().difference(&t.module.cfg()).next() {
        return Err(format!("{} is compiled only with `{c}`", m.p.shown(file)));
    }
    let lines = bring(m, file, from, &t.file, false, &t.module, &[code], &kept, &t.item.ident.to_string(), gone)?;
    if !lines.is_empty() {
        let s = &m.sources[&t.file];
        let at = s.place_for_use(&[]);
        let gap = if s.file.items.iter().any(|i| matches!(i, syn::Item::Use(_))) { "" } else { "\n" };
        m.edit(&t.file, at..at, lines.join("\n") + "\n" + gap);
    }
    Ok(())
}

fn has_cfg(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
}

/// The body of a method becomes the one that each implementor has without writing its own.
fn to_default(m: &mut Mover, file: &Path, from: &Module, f: &Found, t: &Trait) -> Result<(), String> {
    let name = &f.method.sig.ident;
    let declared = t.item.items.iter().find_map(|i| if let syn::TraitItem::Fn(d) = i { (d.sig.ident == *name).then_some(d) } else { None });
    let declared = declared.ok_or_else(|| format!("`{}` does not declare `{name}` by itself", t.item.ident))?;
    if declared.default.is_some() {
        return Err(format!("`{name}` has a body in `{}` already", t.item.ident));
    }
    if has_cfg(&f.method.attrs) {
        return Err(format!("`{name}` is compiled only under conditions"));
    }
    if plain(&declared.sig) != plain(&f.method.sig) {
        return Err(format!("`{}` declares it in other words: `{}`", t.item.ident, plain(&declared.sig)));
    }
    is_general(m, file, f, t)?;
    by_value(&f.method.sig, t)?;
    let body = bytes(f.method.block.span());
    let whole = bytes(f.method.span());
    bring_along(m, file, from, t, body.clone(), Some(&whole))?;
    let s = &m.sources[file];
    // Its names for the parameters are those of the body.
    let mut code = String::new();
    for a in f.method.attrs.iter().filter(|a| !a.path().is_ident("doc")) {
        code += &format!("{}\n    ", &s.text[bytes(a.span())]);
    }
    let old = bytes(declared.sig.span()).start..bytes(declared.semi_token.span()).end;
    let there = &m.sources[&t.file].text;
    let mut renamed: Vec<Edit> = Vec::new();
    for (theirs, mine) in declared.sig.inputs.iter().zip(&f.method.sig.inputs) {
        let part = |i: &syn::FnArg| match i {
            // `mut self` can only be written with a body.
            syn::FnArg::Receiver(r) => bytes(r.mutability.map_or(r.self_token.span, |m| m.span)).start..bytes(r.self_token.span).end,
            syn::FnArg::Typed(t) => bytes(t.pat.span()),
        };
        let at = part(theirs);
        renamed.push(Edit { at: (at.start - old.start, at.end - old.start), text: s.text[part(mine)].to_owned() });
    }
    code += &apply(&there[old.start..old.end - 1], &renamed);
    code = format!("{} {}", code.trim_end(), &s.text[body.clone()]);
    // Others in this file that say the same.
    let text = |x: &syn::ImplItemFn| (x.sig.to_token_stream().to_string(), x.block.to_token_stream().to_string());
    let mine = text(&f.method);
    let mut gone = Vec::new();
    for i in &s.file.items {
        let syn::Item::Impl(i) = i else { continue };
        let Some((_, at)) = trait_of(i).filter(|n| t.item.ident == n.0) else { continue };
        if m.p.definition(file, at) != Some((t.file.clone(), t.at)) {
            continue;
        }
        for x in &i.items {
            if let syn::ImplItem::Fn(x) = x
                && text(x) == mine
                && !has_cfg(&x.attrs)
            {
                gone.push(removed(&s.text, s.before(bytes(x.span()).start)..bytes(x.span()).end));
            }
        }
    }
    for r in gone {
        m.edit(file, r, "");
    }
    m.edit(&t.file, old, code);
    Ok(())
}

fn by_value(sig: &syn::Signature, t: &Trait) -> Result<(), String> {
    let sized = t.item.supertraits.iter().any(|b| b.to_token_stream().to_string().ends_with("Sized"));
    match sig.receiver() {
        Some(r) if matches!(r.kind, syn::ReceiverKind::Value) && !sized => {
            Err(format!("a body in `{}` can't take `self` by value unless the trait is `: Sized`", t.item.ident))
        }
        _ => Ok(()),
    }
}

/// A method that belongs to no trait goes into one.
fn into_trait(m: &mut Mover, file: &Path, from: &Module, f: &Found, block: &syn::ItemImpl, t: &Trait) -> Result<(), String> {
    let (sig, name, of) = (&f.method.sig, f.method.sig.ident.to_string(), t.item.ident.to_string());
    if sig.constness.is_some() {
        return Err(format!("`{name}` is a `const fn`, which a trait can't have"));
    }
    let head = |i: &syn::ItemImpl| {
        let mut g = i.generics.clone();
        let w = g.where_clause.take();
        (g.to_token_stream().to_string(), i.self_ty.to_token_stream().to_string(), w.to_token_stream().to_string())
    };
    if head(&f.block) != head(block) {
        return Err(format!(
            "`impl {}` and the `impl {of}` for it have different conditions or parameters",
            implements(&f.block).unwrap_or_default()
        ));
    }
    let on = |i: &syn::ItemImpl| conditions_in(&i.attrs);
    if on(&f.block) != on(block) {
        return Err("the two `impl` blocks are compiled under different conditions".into());
    }
    let mut names = Vec::new();
    idents(sig.to_token_stream(), &mut names);
    if let Some((n, _)) = names.iter().find(|n| generics(block).contains(&n.0)) {
        return Err(format!("its signature uses `{n}` of the `impl`, which `{of}` doesn't know"));
    }
    let (all, as_dyn) = implementors(m, t)?;
    if let (Some(line), Some(why)) = (&as_dyn, not_for_dyn(sig)) {
        return Err(format!("`{name}` {why}, and {line} uses `dyn {of}`"));
    }
    let mine = trait_of(block).expect("found by it").1;
    let other = all.into_iter().find(|(g, at)| g != file || *at != mine);
    let as_default = other.is_some();
    if let Some((g, at)) = other {
        let _ = m.load(&g);
        let line = m.line(&g, at);
        is_general(m, file, f, t).and_then(|()| by_value(sig, t)).map_err(|e| format!("`{of}` is implemented at {line} too, and {e}"))?;
    }
    in_scope(m, file, f, t)?;
    let (whole, body) = (bytes(f.method.span()), bytes(f.method.block.span()));
    let start = bytes(sig.span()).start;
    bring_along(m, file, from, t, start..if as_default { body.end } else { bytes(sig.span()).end }, as_default.then_some(&whole))?;

    let s = &m.sources[file];
    let first = s.before(whole.start);
    let vis = bytes(f.method.vis.span());
    let mut own = String::new();
    let declaration;
    if as_default {
        // As it is, without `pub`.
        let lead = if matches!(f.method.vis, syn::Visibility::Inherited) { start } else { vis.start };
        declaration = s.text[first..lead].to_owned() + &s.text[start..body.end];
    } else {
        let mut lead = String::new();
        // Plain comments speak of the code.
        for l in s.text[first..whole.start].lines().map(str::trim).filter(|l| !l.is_empty()) {
            own += &format!("{l}\n    ");
        }
        for a in &f.method.attrs {
            let text = format!("{}\n    ", s.text[bytes(a.span())].trim_end());
            let is = |n: &str| a.path().is_ident(n);
            if is("doc") || is("deprecated") || is("must_use") {
                lead += &text;
            } else if is("cfg") {
                lead += &text;
                own += &text;
            } else {
                own += &text;
            }
        }
        let shorter: Vec<Edit> =
            without_patterns(sig).into_iter().map(|e| Edit { at: (e.at.0 - start, e.at.1 - start), text: e.text }).collect();
        declaration = lead + apply(&s.text[start..bytes(sig.span()).end], &shorter).trim_end() + ";";
        own += &s.text[start..body.end];
    }
    let gone = if f.block.items.len() == 1 && s.text[bytes(f.block.brace_token.span.open()).end..first].trim().is_empty() {
        let i = s.before(bytes(f.block.span()).start)..bytes(f.block.span()).end;
        removed(&s.text, i)
    } else {
        removed(&s.text, first..whole.end)
    };
    m.edit(file, gone, "");
    if !as_default {
        insert(m, file, &block.brace_token, block.items.last().map(|i| bytes(i.span())), &own);
    }
    insert(m, &t.file, &t.item.brace_token, t.item.items.last().map(|i| bytes(i.span())), &declaration);
    Ok(())
}

/// Imports the trait where the method is called.
fn in_scope(m: &mut Mover, file: &Path, f: &Found, t: &Trait) -> Result<(), String> {
    let of = t.item.ident.to_string();
    let uses = m.p.references(file, bytes(f.method.sig.ident.span()).start)?;
    let mut places: BTreeMap<PathBuf, BTreeSet<Vec<String>>> = BTreeMap::new();
    for (g, at) in uses {
        m.load(&g)?;
        places.entry(g.clone()).or_default().insert(m.sources[&g].inner_at(at));
    }
    let seen = Seen::of(&t.item.vis, &t.module.path);
    let mut wider = false;
    for (g, inner) in places {
        let module = m.module(&g).ok_or_else(|| format!("{} calls it and is part of no target", m.p.shown(&g)))?;
        let same_crate = module.krate == t.module.krate;
        let s = &m.sources[&g];
        // Whether the name is there, and whether it is the trait.
        let there = |inner: &[String]| -> (bool, bool) {
            let declared = named(s.items(inner)).iter().any(|i| i.0 == of);
            if g == t.file && inner.is_empty() {
                return (true, true);
            }
            let mut taken = declared;
            for i in s.imports.iter().filter(|i| i.inner == inner && !i.local) {
                if i.path.last() == Some(&of) && m.p.definition(&g, i.at).is_none_or(|d| d == (t.file.clone(), t.at)) {
                    return (true, true);
                }
                taken |= i.name == of;
            }
            (taken, false)
        };
        let mut todo = Vec::new();
        for inner in &inner {
            let mut up = &inner[..];
            let (taken, mut known) = there(up);
            while !known && !up.is_empty() && s.imports.iter().any(|i| i.inner == up && i.name == "*" && i.path == ["super", "*"]) {
                up = &up[..up.len() - 1];
                known = there(up).1 || places_done(&todo, up);
            }
            if known {
                continue;
            }
            let me = [module.path.clone(), inner.clone()].concat();
            let path = if same_crate {
                wider |= !seen.from(&me);
                if let Some(n) = t.module.steps.iter().position(|x| !x.seen.from(&me)) {
                    return Err(format!(
                        "{} calls it and can't see `{of}`: the module `{}` is private",
                        m.p.shown(&g),
                        t.module.path[..=n].join("::")
                    ));
                }
                joined(&t.module.path)
            } else {
                if !t.module.is_public() || seen != Seen::Everywhere {
                    return Err(format!("{} is in another crate, calls it and can't see `{of}`", m.p.shown(&g)));
                }
                [vec![t.module.name.clone()], t.module.path.clone()].concat().join("::")
            };
            let at = s.place_for_use(inner);
            let indent = "    ".repeat(inner.len());
            let gap = if s.items(inner).iter().any(|i| matches!(i, syn::Item::Use(_))) { "" } else { "\n" };
            let alias = if taken { " as _" } else { "" };
            todo.push((inner.clone(), at, format!("{indent}use {path}::{of}{alias};\n{gap}")));
        }
        for (_, at, line) in todo {
            m.edit(&g, at..at, line);
        }
    }
    if wider {
        let r = place_of_visibility(&t.item.vis, keyword(quoted(&syn::Item::Trait(t.item.clone()))));
        let bare = r.is_empty();
        m.edit(&t.file, r, if bare { "pub(crate) " } else { "pub(crate)" });
    }
    Ok(())
}

fn places_done(todo: &[(Vec<String>, usize, String)], inner: &[String]) -> bool {
    todo.iter().any(|t| t.0 == inner)
}
