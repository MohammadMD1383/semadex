//! What uses what in a project, for questions about all of it: code that nothing uses, and tests that a change
//! can affect. The items come from the files, and what a name means from ridx's index.

mod modules;

use crate::{Engine, LIMIT, cargo, child::Answer, coverage, early, failure, moving, text};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use syn::spanned::Spanned;

/// So many lines are printed; the data has all.
const PRINTED: usize = 100;
/// A command names its tests if they are no more than this.
const NAMED: usize = 12;
/// Of what failed tests wrote, so much is told.
const LINES: usize = 120;
const RUN_LIMIT: Duration = Duration::from_secs(580);
/// A name that so many items share says nothing where the index doesn't know it.
const SHARED: usize = 8;

/// Line and column, counted from 1 and in characters.
type Place = (u32, u32);
type Reach = HashMap<String, [HashSet<String>; 2]>;

/// What a question is about: a file or folder, or some lines of a file.
struct Asked {
    path: PathBuf,
    lines: Option<(u32, u32)>,
}

impl Asked {
    /// `FILE`, `FILE:LINE` or `FILE:LINE-LINE`.
    fn of(cwd: &Path, written: &str) -> Result<Asked, Value> {
        let whole = cwd.join(written);
        if let Ok(path) = crate::text::canonical(&whole) {
            return Ok(Asked { path, lines: None });
        }
        if let Some((file, lines)) = written.rsplit_once(':') {
            let (a, b) = lines.split_once('-').unwrap_or((lines, lines));
            if let (Ok(a), Ok(b), Ok(path)) = (a.parse(), b.parse(), crate::text::canonical(&cwd.join(file))) {
                return Ok(Asked { path, lines: Some((a, b)) });
            }
        }
        Err(failure(format!("no file `{written}`; write FILE, FILE:LINE or FILE:LINE-LINE")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Item,
    Trait,
    /// An `impl` block; what is in it are items of their own.
    Impl,
    /// A macro call among the items: it may make anything.
    Call,
    Macro,
}

#[derive(Debug)]
struct Node {
    file: usize,
    /// Such as `Cart::add`, below its module.
    name: String,
    what: &'static str,
    kind: Kind,
    from: Place,
    to: Place,
    /// Of the name.
    at: Place,
    /// The `impl`, `trait` or module-level item it is in.
    parent: Option<usize>,
    public: bool,
    /// A test, or something only tests are built with.
    test: bool,
    for_tests: bool,
    /// Used from outside, whatever the project does.
    root: bool,
    /// The author knows that it is unused.
    allowed: bool,
    /// Launches a program of its package.
    launches: bool,
    /// Built with the features and on the platform that the index is of.
    built: bool,
}

struct Word {
    at: Place,
    text: String,
    /// In a macro's definition or call, where a name may be unknown to the index.
    in_macro: bool,
    /// Written so that it is hardly a variable.
    item_like: bool,
    /// `name!`
    bang: bool,
}

#[derive(Default)]
struct Source {
    words: Vec<Word>,
    /// Fields and variants, and what `use a as b` calls something here.
    names: Vec<String>,
    /// Files of modules that only tests are built with, by the module's path.
    test_modules: Vec<String>,
    /// The modules declared here, and whether each is `pub`.
    modules: Vec<(String, bool)>,
    /// What `pub use` passes on by its name, and the modules of which it passes on everything.
    passed_on: Vec<String>,
    wholly: Vec<String>,
    /// Where an `impl` names its trait. The conditions before it name traits as well.
    implemented: HashMap<usize, Place>,
}

pub struct Graph {
    files: Vec<PathBuf>,
    nodes: Vec<Node>,
    /// From an item to those it uses.
    uses: Vec<BTreeSet<usize>>,
    /// The same by name only, where the index has no answer.
    perhaps: Vec<BTreeSet<usize>>,
    /// How often an item names another as the index knows it, and the first line.
    words: BTreeMap<(usize, usize), (usize, u32)>,
    targets: Vec<cargo::Target>,
    unread: Vec<PathBuf>,
    /// Macro calls whose tests are items of their own here.
    split: HashSet<usize>,
    /// Items of private modules that no `pub use` passes on.
    hidden: HashSet<usize>,
}

fn place(p: proc_macro2::LineColumn) -> Place {
    (p.line as u32, p.column as u32 + 1)
}

fn attributes(i: &syn::Item) -> &[syn::Attribute] {
    match i {
        syn::Item::Const(x) => &x.attrs,
        syn::Item::Enum(x) => &x.attrs,
        syn::Item::Fn(x) => &x.attrs,
        syn::Item::Impl(x) => &x.attrs,
        syn::Item::Macro(x) => &x.attrs,
        syn::Item::Mod(x) => &x.attrs,
        syn::Item::Static(x) => &x.attrs,
        syn::Item::Struct(x) => &x.attrs,
        syn::Item::Trait(x) => &x.attrs,
        syn::Item::Type(x) => &x.attrs,
        syn::Item::Union(x) => &x.attrs,
        syn::Item::Use(x) => &x.attrs,
        _ => &[],
    }
}

/// What attributes say about an item.
#[derive(Default, Clone, Copy)]
struct Marks {
    test: bool,
    for_tests: bool,
    root: bool,
    allowed: bool,
}

fn marks(attrs: &[syn::Attribute]) -> Marks {
    let mut m = Marks::default();
    for a in attrs {
        let text = a.to_token_stream().to_string().replace(' ', "");
        let name = a.path().segments.last().map(|s| s.ident.to_string()).unwrap_or_default();
        m.test |= matches!(name.as_str(), "test" | "rstest" | "test_case" | "quickcheck" | "wasm_bindgen_test" | "bench");
        m.for_tests |= name == "cfg" && text.contains("(test)") || text.contains("cfg(all(test,");
        m.root |= name.starts_with("proc_macro")
            || [
                "no_mangle",
                "export_name",
                "panic_handler",
                "global_allocator",
                "link_section",
                "used",
                "wasm_bindgen",
                "pyfunction",
                "pyclass",
            ]
            .iter()
            .any(|r| name == *r || text.contains(&format!("({r}")));
        m.allowed |= matches!(name.as_str(), "allow" | "expect") && (text.contains("dead_code") || text.contains("unused"));
    }
    m
}

struct Reader<'a> {
    file: usize,
    nodes: &'a mut Vec<Node>,
    source: Source,
}

impl Reader<'_> {
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        i: &impl Spanned,
        name: String,
        at: proc_macro2::Span,
        what: &'static str,
        kind: Kind,
        public: bool,
        m: Marks,
        parent: Option<usize>,
    ) -> usize {
        self.nodes.push(Node {
            file: self.file,
            name,
            what,
            kind,
            from: place(i.span().start()),
            to: place(i.span().end()),
            at: place(at.start()),
            parent,
            public,
            test: m.test,
            for_tests: m.for_tests || m.test,
            root: m.root,
            allowed: m.allowed,
            launches: false,
            built: true,
        });
        self.nodes.len() - 1
    }

    fn fields(&mut self, f: &syn::Fields) {
        self.source.names.extend(f.iter().filter_map(|f| f.ident.as_ref().map(ToString::to_string)));
    }

    fn items(&mut self, items: &[syn::Item], path: &str, outer: Marks) {
        for i in items {
            let mut m = marks(attributes(i));
            m.for_tests |= outer.for_tests;
            m.allowed |= outer.allowed;
            let first = self.nodes.len();
            let is_public = |v: &syn::Visibility| matches!(v, syn::Visibility::Public(_));
            let full = |n: &syn::Ident| format!("{path}{n}");
            match i {
                syn::Item::Mod(x) => {
                    self.source.modules.push((full(&x.ident), is_public(&x.vis)));
                    if let Some((_, items)) = &x.content {
                        self.items(items, &format!("{path}{}::", x.ident), m);
                    } else if m.for_tests {
                        let given = x.attrs.iter().find_map(|a| match &a.meta {
                            syn::Meta::NameValue(v) if v.path.is_ident("path") => {
                                Some(v.value.to_token_stream().to_string().trim_matches('"').to_owned())
                            }
                            _ => None,
                        });
                        self.source.test_modules.push(given.unwrap_or_else(|| format!("{}{}", path.replace("::", "/"), x.ident)));
                    }
                    continue;
                }
                syn::Item::Use(x) => {
                    self.other_names(&x.tree);
                    if is_public(&x.vis) {
                        self.passed_on(&x.tree, "");
                    }
                    continue;
                }
                syn::Item::ExternCrate(_) => continue,
                syn::Item::Fn(x) => drop(self.add(i, full(&x.sig.ident), x.sig.ident.span(), "fn", Kind::Item, is_public(&x.vis), m, None)),
                syn::Item::Const(x) => {
                    // `const _: () = …` checks something while the code is compiled.
                    m.root |= x.ident == "_";
                    self.add(i, full(&x.ident), x.ident.span(), "const", Kind::Item, is_public(&x.vis), m, None);
                }
                syn::Item::Static(x) => drop(self.add(i, full(&x.ident), x.ident.span(), "static", Kind::Item, is_public(&x.vis), m, None)),
                syn::Item::Type(x) => drop(self.add(i, full(&x.ident), x.ident.span(), "type", Kind::Item, is_public(&x.vis), m, None)),
                syn::Item::Struct(x) => {
                    self.add(i, full(&x.ident), x.ident.span(), "struct", Kind::Item, is_public(&x.vis), m, None);
                    self.fields(&x.fields);
                }
                syn::Item::Union(x) => {
                    self.add(i, full(&x.ident), x.ident.span(), "union", Kind::Item, is_public(&x.vis), m, None);
                    self.source.names.extend(x.fields.named.iter().filter_map(|f| f.ident.as_ref().map(ToString::to_string)));
                }
                syn::Item::Enum(x) => {
                    self.add(i, full(&x.ident), x.ident.span(), "enum", Kind::Item, is_public(&x.vis), m, None);
                    for v in &x.variants {
                        self.source.names.push(v.ident.to_string());
                        self.fields(&v.fields);
                    }
                }
                syn::Item::Trait(x) => {
                    let public = is_public(&x.vis);
                    let t = self.add(i, full(&x.ident), x.ident.span(), "trait", Kind::Trait, public, m, None);
                    for f in &x.items {
                        if let syn::TraitItem::Fn(f) = f {
                            let mut m2 = marks(&f.attrs);
                            m2.for_tests |= m.for_tests;
                            m2.allowed |= m.allowed;
                            self.add(
                                f,
                                format!("{path}{}::{}", x.ident, f.sig.ident),
                                f.sig.ident.span(),
                                "method",
                                Kind::Item,
                                public,
                                m2,
                                Some(t),
                            );
                        }
                    }
                }
                syn::Item::Impl(x) => {
                    let of = x.self_ty.to_token_stream().to_string().replace(' ', "");
                    let short = of.split('<').next().unwrap_or("").trim_start_matches('&').to_owned();
                    let what = if x.trait_.is_some() { "impl of a trait" } else { "impl" };
                    let n = self.add(i, format!("{path}{short}"), x.impl_token.span, what, Kind::Impl, false, m, None);
                    if let Some(of) = x.trait_.as_ref().and_then(|(path, _)| path.segments.last()) {
                        self.source.implemented.insert(n, place(of.ident.span().start()));
                    }
                    for f in &x.items {
                        let (attrs, vis, ident, what) = match f {
                            syn::ImplItem::Fn(f) => (&f.attrs, &f.vis, &f.sig.ident, "method"),
                            syn::ImplItem::Const(c) => (&c.attrs, &c.vis, &c.ident, "const"),
                            _ => continue,
                        };
                        let mut m2 = marks(attrs);
                        m2.for_tests |= m.for_tests;
                        m2.allowed |= m.allowed;
                        self.add(f, format!("{path}{short}::{ident}"), ident.span(), what, Kind::Item, is_public(vis), m2, Some(n));
                    }
                }
                syn::Item::Macro(x) => {
                    if let Some(items) = moving::items_in(x) {
                        self.items(&items, path, m);
                        continue;
                    }
                    let tokens = x.mac.tokens.to_string();
                    let all = || tokens.split(|c| !text::is_name_char(c)).filter(|w| !w.is_empty());
                    if all().any(|w| w == "pub") {
                        // It may pass on or declare anything that it names.
                        self.source.passed_on.extend(all().map(str::to_owned));
                        self.source.wholly.extend(all().filter(|w| !matches!(*w, "self" | "super" | "crate")).map(str::to_owned));
                    }
                    if let Some(n) = &x.ident {
                        let exported = x.attrs.iter().any(|a| a.path().is_ident("macro_export"));
                        self.add(i, full(n), n.span(), "macro", Kind::Macro, exported, m, None);
                    } else {
                        // `rgtest!(name, |dir| …)` makes a test of that name, and so does `check! { name: some_name, … }`.
                        let mut tokens = x.mac.tokens.clone().into_iter();
                        let name = match (tokens.next(), tokens.next(), tokens.next()) {
                            (Some(TokenTree::Ident(n)), Some(TokenTree::Punct(p)), Some(TokenTree::Ident(own)))
                                if p.as_char() == ':' && (n == "name" || n == "test") =>
                            {
                                own.to_string()
                            }
                            (Some(TokenTree::Ident(n)), None | Some(TokenTree::Punct(_)), _) => n.to_string(),
                            _ => format!("{}!", x.mac.path.to_token_stream().to_string().replace(' ', "")),
                        };
                        self.add(i, format!("{path}{name}"), x.mac.path.span(), "macro call", Kind::Call, false, m, None);
                    }
                }
                _ => continue,
            }
            let text = i.to_token_stream().to_string();
            if ["CARGO_BIN_EXE", "cargo_bin"].iter().any(|n| text.contains(n)) {
                self.nodes[first..].iter_mut().for_each(|n| n.launches = true);
            }
        }
    }

    fn other_names(&mut self, t: &syn::UseTree) {
        match t {
            syn::UseTree::Path(p) => self.other_names(&p.tree),
            syn::UseTree::Group(g) => g.items.iter().for_each(|t| self.other_names(t)),
            syn::UseTree::Rename(r) => self.source.names.push(r.rename.to_string()),
            _ => {}
        }
    }

    fn passed_on(&mut self, t: &syn::UseTree, of: &str) {
        match t {
            syn::UseTree::Path(p) => self.passed_on(&p.tree, &p.ident.to_string()),
            syn::UseTree::Group(g) => g.items.iter().for_each(|t| self.passed_on(t, of)),
            syn::UseTree::Name(n) if n.ident == "self" => self.source.passed_on.push(of.to_owned()),
            syn::UseTree::Name(n) => self.source.passed_on.push(n.ident.to_string()),
            syn::UseTree::Rename(r) => self.source.passed_on.push(r.ident.to_string()),
            syn::UseTree::Glob(_) => self.source.wholly.push(of.to_owned()),
        }
    }

    fn words(&mut self, tokens: TokenStream, in_macro: bool) {
        let all: Vec<TokenTree> = tokens.into_iter().collect();
        let is = |i: usize, c: char| matches!(all.get(i), Some(TokenTree::Punct(p)) if p.as_char() == c);
        for (i, t) in all.iter().enumerate() {
            match t {
                // `#[cfg(feature = "net")]` names nothing.
                TokenTree::Group(g) if i > 0 && is(i - 1, '#') && of_compiler(g) => {}
                TokenTree::Group(g) if i > 0 && is(i - 1, '#') => {
                    self.words(g.stream(), in_macro);
                    self.named_in_attribute(g.stream());
                }
                TokenTree::Group(g) => {
                    let named = i > 1 && is(i - 2, '!') || i > 0 && is(i - 1, '!');
                    self.words(g.stream(), in_macro || named);
                }
                TokenTree::Ident(w) => {
                    let text = w.to_string();
                    let called =
                        matches!(all.get(i + 1), Some(TokenTree::Group(g)) if g.delimiter() == proc_macro2::Delimiter::Parenthesis);
                    let bang = is(i + 1, '!') && !is(i + 2, '=');
                    let item_like = called
                        || is(i + 1, ':') && is(i + 2, ':')
                        || bang
                        || text.starts_with(char::is_uppercase)
                        || i > 1 && is(i - 1, ':') && is(i - 2, ':');
                    self.source.words.push(Word {
                        at: place(w.span().start()),
                        text: text.trim_start_matches("r#").to_owned(),
                        in_macro,
                        item_like,
                        bang,
                    });
                }
                // `"{LIMIT}"`. A variable, which is far more common there, is no item.
                TokenTree::Literal(l) if in_macro => {
                    let text = l.to_string();
                    for part in text.split('{').skip(1) {
                        let end = part.find(|c| !text::is_name_char(c)).unwrap_or(part.len());
                        if part[..end].starts_with(char::is_uppercase) && part[end..].starts_with(['}', ':']) {
                            self.word_in_text(&part[..end], l);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// `#[serde(serialize_with = "keyed::serialize", with = "timestamps")]`: what the code that a derive makes calls.
    fn named_in_attribute(&mut self, tokens: TokenStream) {
        let all: Vec<TokenTree> = tokens.into_iter().collect();
        for (i, t) in all.iter().enumerate() {
            match t {
                TokenTree::Group(g) => self.named_in_attribute(g.stream()),
                TokenTree::Literal(l) if i > 1 => {
                    let key = all[i - 2].to_string();
                    let is_given = matches!(&all[i - 1], TokenTree::Punct(p) if p.as_char() == '=');
                    let text = l.to_string();
                    let path = text.trim_matches('"');
                    let is_path = !path.is_empty() && path.chars().all(|c| text::is_name_char(c) || c == ':');
                    if !is_given || !is_path || ["rename", "rename_all", "alias", "tag", "content", "name", "about"].contains(&key.as_str())
                    {
                        continue;
                    }
                    path.split("::").for_each(|w| self.word_in_text(w, l));
                    if key == "with" {
                        ["serialize", "deserialize"].iter().for_each(|w| self.word_in_text(w, l));
                    }
                }
                _ => {}
            }
        }
    }

    fn word_in_text(&mut self, w: &str, l: &proc_macro2::Literal) {
        let at = place(l.span().start());
        self.source.words.push(Word { at, text: w.to_owned(), in_macro: true, item_like: true, bang: false });
    }
}

impl Graph {
    pub fn of(e: &Engine, root: &Path) -> Result<Graph, Value> {
        let mut files: Vec<PathBuf> = text::files_below(root)
            .filter(|f| f.extension().is_some_and(|e| e == "rs") && e.workspace(f).is_some_and(|o| o.root == root))
            .collect();
        files.sort();
        let (mut nodes, mut sources, mut unread) = (Vec::new(), Vec::new(), Vec::new());
        for (n, f) in files.iter().enumerate() {
            let content = e.content(f)?;
            let mut r = Reader { file: n, nodes: &mut nodes, source: Source::default() };
            match syn::parse_file(&content) {
                Ok(parsed) => {
                    let whole = marks(&parsed.attrs);
                    r.items(&parsed.items, "", whole);
                    // Without the `use` lines: a name that only comes in is not used yet.
                    parsed.items.iter().for_each(|i| r.words(without_uses(i), matches!(i, syn::Item::Macro(_))));
                }
                Err(_) => unread.push(f.clone()),
            }
            sources.push(r.source);
        }
        // `#[cfg(test)] mod testutil;`: all that is in the file, and in the folder.
        let mut for_tests: Vec<PathBuf> = Vec::new();
        for (f, s) in files.iter().zip(&sources) {
            let dir = f.parent().unwrap_or(root);
            let own = matches!(f.file_stem().and_then(|s| s.to_str()), Some("lib" | "main" | "mod"))
                .then(|| dir.to_owned())
                .unwrap_or_else(|| f.with_extension(""));
            for m in &s.test_modules {
                for_tests.extend([own.join(m), own.join(format!("{m}.rs")), dir.join(m)]);
            }
        }
        if !for_tests.is_empty() {
            let of: Vec<bool> = files.iter().map(|f| for_tests.iter().any(|t| f.starts_with(t))).collect();
            nodes.iter_mut().filter(|n| of[n.file]).for_each(|n| n.for_tests = true);
        }
        let mut g = Graph {
            uses: vec![BTreeSet::new(); nodes.len()],
            perhaps: vec![BTreeSet::new(); nodes.len()],
            words: BTreeMap::new(),
            files,
            nodes,
            targets: cargo::targets(root),
            unread,
            split: HashSet::new(),
            hidden: HashSet::new(),
        };
        g.link(e, &sources)?;
        g.written_tests(e, &sources)?;
        g.hidden = g.hidden(&sources);
        g.keep_to_packages(&cargo::within_reach(root));
        Ok(g)
    }

    /// The innermost item at a place.
    fn at(&self, by_file: &[Vec<usize>], file: usize, p: Place) -> Option<usize> {
        // Items are listed before those inside of them.
        by_file[file].iter().rev().copied().find(|&n| self.nodes[n].from <= p && p < self.nodes[n].to)
    }

    fn link(&mut self, e: &Engine, sources: &[Source]) -> Result<(), Value> {
        let ridx = e.ridx()?;
        let mut by_file: Vec<Vec<usize>> = vec![Vec::new(); self.files.len()];
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (n, x) in self.nodes.iter().enumerate() {
            by_file[x.file].push(n);
            if !matches!(x.kind, Kind::Impl | Kind::Call) {
                by_name.entry(x.name.rsplit("::").next().unwrap_or("").trim_start_matches("r#").to_owned()).or_default().push(n);
            }
        }
        // `format!` is not the function `format`; a macro of a crate for macros is a function there.
        let fits: Vec<bool> = self.nodes.iter().map(|n| n.kind == Kind::Macro || n.root).collect();
        let named =
            |w: &Word| -> Vec<usize> { by_name.get(&w.text).into_iter().flatten().copied().filter(|&n| !w.bang || fits[n]).collect() };
        let parts: HashSet<&str> = sources.iter().flat_map(|s| s.names.iter().map(String::as_str)).collect();
        let numbers: HashMap<PathBuf, usize> = self.files.iter().enumerate().map(|(i, f)| (f.clone(), i)).collect();
        // The traits of this project that an `impl` is of.
        let mut known_trait: HashMap<usize, usize> = HashMap::new();
        let mut unknown: Vec<(usize, &Word)> = Vec::new();
        for (file, s) in sources.iter().enumerate() {
            let words: Vec<&Word> = s.words.iter().filter(|w| by_name.contains_key(&w.text) || parts.contains(w.text.as_str())).collect();
            if words.is_empty() {
                continue;
            }
            let places: Vec<Value> = words.iter().map(|w| json!([w.at.0, w.at.1])).collect();
            let ask = json!({"textDocument": {"uri": text::uri(&self.files[file])}, "places": places});
            let a = ridx.request("ridx/definitions", ask, LIMIT)?;
            let there: Vec<Option<usize>> =
                a["files"].as_array().into_iter().flatten().map(|f| numbers.get(Path::new(f.as_str()?)).copied()).collect();
            for (w, d) in words.iter().zip(a["definitions"].as_array().into_iter().flatten()) {
                let from = self.at(&by_file, file, w.at);
                let number = |i: usize| d[i].as_u64().unwrap_or(0) as u32;
                if let (false, true, Some(from)) = (d.is_array(), w.in_macro, from)
                    && w.at == self.nodes[from].at
                    && self.nodes[from].kind != Kind::Call
                {
                    self.nodes[from].built = false;
                    continue;
                }
                if let (true, Some(from)) = (w.in_macro && w.item_like, from) {
                    // One macro can use several of one name.
                    self.perhaps[from].extend(named(w));
                }
                let to: Vec<usize> = if d.is_array() {
                    there[number(0) as usize].and_then(|f| self.at(&by_file, f, (number(1), number(2)))).into_iter().collect()
                } else if w.in_macro && w.item_like {
                    // What the index doesn't know may be any item of that name.
                    Some(named(w)).filter(|all| all.len() <= SHARED).unwrap_or_default()
                } else {
                    let Some(from) = from else { continue };
                    if w.at == self.nodes[from].at {
                        self.nodes[from].built = false;
                    } else {
                        unknown.push((from, w));
                        if w.item_like {
                            self.perhaps[from].extend(named(w));
                        }
                    }
                    Vec::new()
                };
                let Some(from) = from else {
                    // `cfg_net! { .. }` around items, or an attribute of a module.
                    to.into_iter().for_each(|to| self.nodes[to].root = true);
                    continue;
                };
                for to in to.into_iter().filter(|to| *to != from) {
                    self.uses[from].insert(to);
                    if d.is_array() {
                        let seen = self.words.entry((from, to)).or_insert((0, w.at.0));
                        *seen = (seen.0 + 1, seen.1.min(w.at.0));
                    }
                    if self.nodes[from].kind == Kind::Impl && self.nodes[to].kind != Kind::Impl {
                        // Named in the head of an `impl`: that belongs to the type and to the trait.
                        self.uses[to].insert(from);
                        if self.nodes[to].kind == Kind::Trait && s.implemented.get(&from) == Some(&w.at) {
                            known_trait.entry(from).or_insert(to);
                        }
                    }
                }
            }
        }
        // An `impl` for another platform has no name of its own to tell it by.
        for p in 0..self.nodes.len() {
            if self.nodes[p].kind != Kind::Impl {
                continue;
            }
            let mut own = (p + 1..self.nodes.len()).take_while(|n| self.nodes[*n].parent == Some(p)).peekable();
            self.nodes[p].built = own.peek().is_none() || own.any(|n| self.nodes[n].built);
        }
        // Code that isn't built uses whatever has the name.
        for (from, w) in unknown.into_iter().filter(|u| !self.nodes[u.0].built) {
            self.uses[from].extend(Some(named(w)).filter(|all| all.len() <= SHARED).into_iter().flatten().filter(|to| *to != from));
        }
        for n in 0..self.nodes.len() {
            // Only conditions allow two of one name.
            if self.nodes[n].kind == Kind::Impl || self.nodes[n].parent.is_some_and(|p| self.nodes[p].what == "impl of a trait") {
                continue;
            }
            let last = self.nodes[n].name.rsplit("::").next().unwrap_or("").to_owned();
            for &m in by_name.get(&last).into_iter().flatten().filter(|m| **m != n) {
                if self.nodes[m].file == self.nodes[n].file && self.nodes[m].name == self.nodes[n].name {
                    self.uses[n].insert(m);
                    self.uses[m].insert(n);
                }
            }
        }
        for n in 0..self.nodes.len() {
            let Some(p) = self.nodes[n].parent else { continue };
            self.uses[n].insert(p);
            if self.nodes[p].what != "impl of a trait" {
                continue;
            }
            let last = self.nodes[n].name.rsplit("::").next().unwrap_or("").to_owned();
            let declared = known_trait.get(&p).and_then(|t| {
                (0..self.nodes.len())
                    .skip(*t)
                    .take_while(|m| *m == *t || self.nodes[*m].parent == Some(*t))
                    .find(|m| self.nodes[*m].name.ends_with(&format!("::{last}")))
            });
            // Who calls this one calls what the trait declares.
            self.uses[n].extend(declared);
            // Who calls the trait's method may call this one. A trait of a library is called from there.
            self.uses[declared.unwrap_or(p)].insert(n);
        }
        // A test that starts a program of its package runs all of that.
        let mains: Vec<usize> = (0..self.nodes.len()).filter(|n| self.is_main(*n)).collect();
        for n in 0..self.nodes.len() {
            if self.nodes[n].launches {
                let package = self.package(self.nodes[n].file).map(|t| t.package.clone());
                let own: Vec<usize> =
                    mains.iter().filter(|m| self.package(self.nodes[**m].file).map(|t| &t.package) == package.as_ref()).copied().collect();
                self.uses[n].extend(own);
            }
        }
        Ok(())
    }

    /// The items that nobody outside of their package can name.
    fn hidden(&self, sources: &[Source]) -> HashSet<usize> {
        let module = |f: usize| {
            let package = self.package(f).map_or("", |t| t.package_name.as_str());
            let path = early::module_of(&self.files[f], &self.targets);
            (package.to_owned(), path.split("::").skip(1).map(|m| format!("{m}::")).collect::<String>())
        };
        let mut private: HashMap<(String, String), bool> = HashMap::new();
        for (f, s) in sources.iter().enumerate() {
            let (package, path) = module(f);
            for (name, public) in &s.modules {
                *private.entry((package.clone(), format!("{path}{name}"))).or_insert(true) &= !public;
            }
        }
        let named: HashSet<&str> = sources.iter().flat_map(|s| s.passed_on.iter().map(String::as_str)).collect();
        let wholly: HashSet<&str> = sources.iter().flat_map(|s| s.wholly.iter().map(String::as_str)).collect();
        if ["", "self", "super", "crate"].iter().any(|n| wholly.contains(n)) {
            return HashSet::new();
        }
        let modules: Vec<(String, String)> = (0..self.files.len()).map(module).collect();
        let is_hidden = |n: &usize| {
            // `#[macro_export]` puts a macro at the root of its crate.
            if self.nodes[*n].kind == Kind::Macro {
                return false;
            }
            let (package, path) = &modules[self.nodes[*n].file];
            let whole = format!("{path}{}", self.nodes[*n].name);
            let parts: Vec<&str> = whole.split("::").collect();
            let mut behind = false;
            for (i, part) in parts.iter().enumerate() {
                let is_private = private.get(&(package.clone(), parts[..=i].join("::"))) == Some(&true);
                behind |= is_private;
                // What is passed on is no longer behind the doors before it.
                if named.contains(part) || wholly.contains(part) {
                    behind = false;
                }
            }
            behind
        };
        (0..self.nodes.len()).filter(is_hidden).collect()
    }

    /// The tests that macro calls write, each as an item of its own. The index declares them where the call names them.
    fn written_tests(&mut self, e: &Engine, sources: &[Source]) -> Result<(), Value> {
        let ridx = e.ridx()?;
        for call in (0..self.nodes.len()).filter(|&n| self.nodes[n].kind == Kind::Call && self.is_test(n)).collect::<Vec<_>>() {
            let (file, from, to) = (self.nodes[call].file, self.nodes[call].from, self.nodes[call].to);
            let words: Vec<&Word> = sources[file].words.iter().filter(|w| from <= w.at && w.at < to && !w.bang).collect();
            let uri = text::uri(&self.files[file]);
            let places: Vec<Value> = words.iter().map(|w| json!([w.at.0, w.at.1])).collect();
            let a = ridx.request("ridx/definitions", json!({"textDocument": {"uri": uri}, "places": places}), LIMIT)?;
            let here = |d: &Value| {
                let known = d[0].as_u64().and_then(|f| a["files"][f as usize].as_str());
                known.is_some_and(|f| Path::new(f) == self.files[file])
            };
            let mut made: Vec<(String, Place)> = Vec::new();
            for (w, d) in words.iter().zip(a["definitions"].as_array().into_iter().flatten()) {
                let itself = here(d) && d[1].as_u64() == Some(w.at.0.into()) && d[2].as_u64() == Some(w.at.1.into());
                if !itself || made.iter().any(|(n, _)| *n == w.text) {
                    continue;
                }
                let ask = json!({"query": format!("{}#*", w.text)});
                let known = ridx.request("workspace/symbol", ask, LIMIT)?;
                let is_made = |s: &Value| {
                    let start = &s["location"]["range"]["start"];
                    s["name"] == json!(w.text)
                        && s["kind"] == json!(12)
                        && s["location"]["uri"] == json!(uri)
                        && start["line"] == json!(w.at.0 - 1)
                };
                if known.as_array().into_iter().flatten().any(is_made) {
                    made.push((w.text.clone(), w.at));
                }
            }
            let module = self.nodes[call].name.rsplit_once("::").map(|(m, _)| format!("{m}::")).unwrap_or_default();
            if !made.is_empty() {
                self.split.insert(call);
                if let Some(w) = sources[file].words.iter().find(|w| from <= w.at && w.at < to && w.bang) {
                    self.nodes[call].name = format!("{module}{}!", w.text);
                }
            }
            for (i, (name, at)) in made.iter().enumerate() {
                let end = match made.get(i + 1) {
                    Some((_, next)) if next.0 > at.0 => (next.0 - 1, u32::MAX),
                    Some((_, next)) => *next,
                    None => to,
                };
                let own = Node {
                    file,
                    name: format!("{module}{name}"),
                    what: "function",
                    kind: Kind::Item,
                    from: *at,
                    to: end,
                    at: *at,
                    parent: Some(call),
                    public: false,
                    test: true,
                    for_tests: true,
                    root: false,
                    allowed: false,
                    launches: false,
                    built: true,
                };
                self.nodes.push(own);
                self.uses.push(BTreeSet::from([call]));
                self.perhaps.push(BTreeSet::new());
            }
        }
        Ok(())
    }

    /// Drops what was found by name alone where the other can't use it.
    fn keep_to_packages(&mut self, reach: &Reach) {
        let packages: Vec<String> =
            (0..self.files.len()).map(|f| self.package(f).map_or(String::new(), |t| t.package_name.clone())).collect();
        let of_tests: Vec<bool> = (0..self.files.len()).map(|f| self.of_tests(f)).collect();
        let can = |a: usize, b: usize| {
            // Only the files of `tests/` use what is there.
            if of_tests[self.nodes[b].file] && !of_tests[self.nodes[a].file] {
                return false;
            }
            let (a, b) = (&packages[self.nodes[a].file], &packages[self.nodes[b].file]);
            a == b || reach.get(a).is_none_or(|r| r[1].contains(b))
        };
        // An `impl` is a use the other way round, by its trait or its type.
        let kept = |from: usize, all: &BTreeSet<usize>| all.iter().copied().filter(|&to| can(from, to) || can(to, from)).collect();
        self.uses = self.uses.iter().enumerate().map(|(n, all)| kept(n, all)).collect();
    }

    /// Some target of the package that a file is in.
    fn package(&self, file: usize) -> Option<&cargo::Target> {
        let f = &self.files[file];
        self.targets.iter().filter(|t| f.starts_with(&t.package)).max_by_key(|t| t.package.as_os_str().len())
    }

    /// The target whose first file is this one.
    fn target(&self, file: usize) -> Option<&cargo::Target> {
        self.targets.iter().find(|t| t.root == self.files[file])
    }

    fn is_main(&self, n: usize) -> bool {
        let x = &self.nodes[n];
        x.name == "main" && self.target(x.file).is_some_and(|t| t.kind != "lib")
    }

    /// Whether a file is only built for tests or benchmarks.
    fn of_tests(&self, file: usize) -> bool {
        let below = self.package(file).and_then(|t| self.files[file].strip_prefix(&t.package).ok());
        below.is_some_and(|p| p.starts_with("tests") || p.starts_with("benches"))
            || self.target(file).is_some_and(|t| t.kind == "test" || t.kind == "bench")
    }

    fn is_test(&self, n: usize) -> bool {
        let x = &self.nodes[n];
        x.test || x.kind == Kind::Call && (x.for_tests || self.of_tests(x.file)) && !self.split.contains(&n)
    }

    /// All that some items use, directly or not. `along` can be the uses, or the users.
    fn reach(along: &[BTreeSet<usize>], from: impl IntoIterator<Item = usize>) -> HashSet<usize> {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut open: Vec<usize> = from.into_iter().collect();
        while let Some(n) = open.pop() {
            if seen.insert(n) {
                open.extend(along[n].iter().filter(|m| !seen.contains(m)));
            }
        }
        seen
    }

    fn users(&self) -> Vec<BTreeSet<usize>> {
        let mut out = vec![BTreeSet::new(); self.uses.len()];
        for (from, all) in self.uses.iter().enumerate() {
            for to in all {
                out[*to].insert(from);
            }
        }
        out
    }
}

fn of_compiler(attribute: &proc_macro2::Group) -> bool {
    matches!(attribute.stream().into_iter().next(), Some(TokenTree::Ident(i)) if ["doc", "cfg", "cfg_attr", "allow", "inline", "must_use", "repr"].iter().any(|n| i == n))
}

/// An item without the `use` lines in it.
fn without_uses(i: &syn::Item) -> TokenStream {
    match i {
        syn::Item::Use(_) | syn::Item::ExternCrate(_) => TokenStream::new(),
        syn::Item::Mod(m) => m.content.iter().flat_map(|(_, items)| items).map(without_uses).collect(),
        i => i.to_token_stream(),
    }
}

pub fn run(e: &Engine, p: &Value) -> Answer {
    let args: Vec<&str> = p["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let cwd = Path::new(p["cwd"].as_str().unwrap_or("/"));
    let unused = p["task"] == "unused";
    let (mut asked, mut since, mut public, mut cycles, mut start) = (Vec::new(), None, false, false, None);
    let mut all = args.iter();
    while let Some(a) = all.next() {
        match *a {
            "--public" if unused => public = true,
            "--cycles" if p["task"] == "dependencies" => cycles = true,
            "--run" if p["task"] == "affected-tests" => start = Some(Vec::new()),
            // What follows is for `cargo test`.
            "--" if start.is_some() => {
                start = Some(all.by_ref().map(|a| a.to_string()).collect());
            }
            "--since" if p["task"] == "affected-tests" => {
                since = Some(all.next().ok_or_else(|| failure("`--since` needs a commit, such as HEAD"))?.to_string())
            }
            "--json" | "--yaml" => return Err(failure(format!("`{a}` goes before the task: `semadex {a} run ..`"))),
            a if a.starts_with("--") => return Err(failure(format!("no option `{a}`"))),
            a => asked.push(Asked::of(cwd, a)?),
        }
    }
    if p["task"] != "affected-tests" && asked.iter().any(|a| a.lines.is_some()) {
        return Err(failure("name whole files or folders, without a line"));
    }
    let paths: Vec<PathBuf> = asked.iter().map(|a| a.path.clone()).collect();
    let near = paths.first().map_or(cwd, PathBuf::as_path);
    let near = if near.is_dir() { near.join("Cargo.toml") } else { near.to_owned() };
    let w = e
        .workspace(&near)
        .or_else(|| e.workspace(&e.root().join("Cargo.toml")))
        .ok_or_else(|| failure("there is no Cargo project here"))?;
    let some_file = json!({"textDocument": {"uri": text::uri(&w.root.join("Cargo.toml"))}});
    e.prepare(e.ridx()?, "ridx/structuralReplace", &some_file)?;
    let g = Graph::of(e, &w.root)?;
    for f in &g.unread {
        e.left_out(&format!("{} could not be read", shown(e, f)));
    }
    if p["task"] == "dependencies" {
        return Ok(g.dependencies(e, &w.root, &paths, cycles));
    }
    if unused {
        return Ok(g.unused(e, &w.root, &paths, public));
    }
    let found = g.affected(e, &w.root, &asked, since.as_deref())?;
    Ok(match start {
        Some(more) => g.started(&w, found, &more)?,
        None => g.told(e, found),
    })
}

/// A command of Cargo as it works in the project's folder.
fn as_typed(args: &[String]) -> String {
    let (first, rest) = args.split_first().map_or(("", args), |(f, r)| (f.as_str(), r));
    let more = crate::away::get().map(|a| a.option());
    ["cargo", first].into_iter().chain(more.as_deref()).chain(rest.iter().map(String::as_str)).collect::<Vec<_>>().join(" ")
}

/// The names of the tests which can notice what changed since a commit. None if that is most of them, or if one has
/// no name that is known, so that all have to run.
pub fn tests_since(e: &Engine, root: &Path, since: &str) -> Result<Option<Vec<String>>, Value> {
    let some_file = json!({"textDocument": {"uri": text::uri(&root.join("Cargo.toml"))}});
    e.prepare(e.ridx()?, "ridx/structuralReplace", &some_file)?;
    let g = Graph::of(e, root)?;
    let found = g.affected(e, root, &[], Some(since))?;
    let count: usize = found.groups.iter().map(|(_, t)| t.len()).sum();
    if count * 2 > found.total || !found.elsewhere.is_empty() {
        return Ok(None);
    }
    let names = |(c, all): &(Vec<String>, Vec<usize>)| -> Option<Vec<String>> {
        let whole = g.arguments(c, all);
        (whole.len() > c.len()).then(|| whole[c.len() + 1..].to_vec())
    };
    Ok(found.groups.iter().map(names).collect::<Option<Vec<_>>>().map(|n| n.concat()))
}

/// Tests that can notice a change.
struct Affected {
    /// By the arguments for `cargo` that run their target, those next to the change first.
    groups: Vec<(Vec<String>, Vec<usize>)>,
    /// The next step from each item to the change.
    reached: HashMap<usize, usize>,
    changed: BTreeSet<usize>,
    /// How many tests there are.
    total: usize,
    /// Changed files that no target has.
    elsewhere: Vec<String>,
}

fn shown(e: &Engine, f: &Path) -> String {
    f.strip_prefix(e.root()).unwrap_or(f).display().to_string()
}

impl Graph {
    /// What others can reach of the libraries: what is offered, what that uses, and the public methods of all these types,
    /// also of those that only the signature of a function gives away.
    fn api(&self, offered: &dyn Fn(usize) -> bool) -> HashSet<usize> {
        let mut api = Graph::reach(&self.uses, (0..self.nodes.len()).filter(|&n| offered(n)));
        loop {
            let given = |n: &usize| {
                let x = &self.nodes[*n];
                x.public
                    && !api.contains(n)
                    && self.hidden.contains(n)
                    && x.parent.is_some_and(|p| self.uses[p].iter().any(|t| api.contains(t) && self.uses[*t].contains(&p)))
            };
            let more: Vec<usize> = (0..self.nodes.len()).filter(given).collect();
            if more.is_empty() {
                return api;
            }
            api.extend(Graph::reach(&self.uses, more));
        }
    }

    fn unused(&self, e: &Engine, root: &Path, paths: &[PathBuf], public: bool) -> Value {
        let all = 0..self.nodes.len();
        let private: HashSet<PathBuf> = self.targets.iter().filter(|t| !t.published).map(|t| t.package.clone()).collect();
        // Others may use what a published library offers.
        let offered = |n: usize| {
            let x = &self.nodes[n];
            let has_lib = |package: &Path| self.targets.iter().any(|t| t.package == package && t.kind == "lib");
            x.public
                && !self.of_tests(x.file)
                && !self.hidden.contains(&n)
                && self.package(x.file).is_some_and(|t| !private.contains(&t.package) && has_lib(&t.package))
        };
        let is_root = |n: usize| {
            let x = &self.nodes[n];
            x.root
                || self.is_main(n)
                || x.allowed
                || x.name.rsplit("::").next().is_some_and(|l| l.starts_with('_'))
                || x.kind == Kind::Call && !self.is_test(n)
        };
        let of_program = |n: &usize| !self.nodes[*n].for_tests && !self.of_tests(self.nodes[*n].file) && is_root(*n);
        let run = Graph::reach(&self.uses, all.clone().filter(of_program));
        let mut every = self.uses.clone();
        every.iter_mut().zip(&self.perhaps).for_each(|(a, b)| a.extend(b));
        let api = self.api(&offered);
        // Nobody is told that something is unused while a line with its name could not be followed.
        let maybe = Graph::reach(&every, all.clone().filter(|n| of_program(n) || api.contains(n) || !self.nodes[*n].built));
        let tested = Graph::reach(&self.uses, all.clone().filter(|&n| self.is_test(n) || is_root(n) && !run.contains(&n)));
        let is_asked = |n: usize| paths.is_empty() || paths.iter().any(|p| self.files[self.nodes[n].file].starts_with(p));
        let candidate = |n: usize| {
            let x = &self.nodes[n];
            let of_trait = x.parent.is_some_and(|p| self.nodes[p].what == "impl of a trait");
            !run.contains(&n)
                && !matches!(x.kind, Kind::Impl | Kind::Call)
                && !of_trait
                && !x.for_tests
                && !self.of_tests(x.file)
                && is_asked(n)
        };
        // With its type or trait unused, a method goes without saying.
        let goes_along = |n: usize| {
            let Some(p) = self.nodes[n].parent else { return false };
            let owners: Vec<usize> = if self.nodes[p].kind == Kind::Impl {
                self.uses[p].iter().copied().filter(|t| self.uses[*t].contains(&p)).collect()
            } else {
                vec![p]
            };
            !owners.is_empty() && owners.iter().all(|o| !run.contains(o) && !api.contains(o) && tested.contains(o) == tested.contains(&n))
        };
        let (mut nothing, mut tests, mut open, mut other, mut unsure) = (Vec::new(), Vec::new(), 0, 0, 0);
        for n in all.filter(|&n| candidate(n)) {
            if api.contains(&n) && !(public && offered(n)) {
                open += offered(n) as usize;
            } else if !self.nodes[n].built {
                other += 1;
            } else if !api.contains(&n) && maybe.contains(&n) {
                unsure += 1;
            } else if !goes_along(n) {
                if tested.contains(&n) { &mut tests } else { &mut nothing }.push(n);
            }
        }
        let line = |n: &usize| {
            let x = &self.nodes[*n];
            format!("{}:{}  {} {}", shown(e, &self.files[x.file]), x.at.0, x.what, x.name)
        };
        let mut text = Vec::new();
        for (title, list) in [("Nothing uses:", &nothing), ("Only tests use:", &tests)] {
            if !list.is_empty() {
                text.push(title.to_owned());
                text.extend(list.iter().take(PRINTED).map(line));
                if list.len() > PRINTED {
                    text.push(format!("… and {} more; name a file or folder, or take --json", list.len() - PRINTED));
                }
                text.push(String::new());
            }
        }
        let mut idle = cargo::unnamed_dependencies(root);
        idle.retain(|d| !d.only_tests);
        idle.retain(|d| paths.is_empty() || paths.iter().any(|p| d.manifest.starts_with(p)));
        if !idle.is_empty() {
            text.push("No code of their package names these dependencies:".into());
            text.extend(idle.iter().map(|d| {
                let why = if d.features { "  (it may be there for the features it turns on)" } else { "" };
                format!("{}:{}  {}{why}", shown(e, &d.manifest), d.line, d.name)
            }));
            text.push(String::new());
        }
        if text.is_empty() {
            text.push("no unused code".into());
        }
        if open > 0 {
            text.push(format!("{open} public items of libraries are not used by the programs here, but others may use them: `--public` lists them. `publish = false` in Cargo.toml says that nobody does"));
        }
        if other > 0 {
            e.left_out(&format!("{other} items are for features or platforms that are off here, so nothing is said about them"));
        }
        let off = e.never_built(true);
        if !off.is_empty() {
            e.left_out(&format!("what {} use is not known, because features they need are off.{}", off.join(", "), crate::builds::COVER));
        }
        let broken = e.never_built(false);
        if !broken.is_empty() {
            e.left_out(&format!(
                "what {} use is not known, because they never compiled; `check --all` tells the errors",
                broken.join(", ")
            ));
        }
        if unsure > 0 {
            e.left_out(&format!("{unsure} more may be unused, but lines that could not be followed have the same names"));
        }
        let data = |l: &[usize]| -> Vec<Value> {
            l.iter().map(|&n| json!({"file": shown(e, &self.files[self.nodes[n].file]), "line": self.nodes[n].at.0, "kind": self.nodes[n].what, "name": self.nodes[n].name})).collect()
        };
        let idle: Vec<Value> = idle
            .iter()
            .map(|d| json!({"file": shown(e, &d.manifest), "line": d.line, "name": d.name, "for_features": d.features}))
            .collect();
        json!({"ok": true, "text": text.join("\n").trim_end(), "data": {"unused": data(&nothing), "only_tests": data(&tests), "dependencies": idle, "public_not_listed": open, "not_built": other, "unsure": unsure}})
    }

    fn affected(&self, e: &Engine, root: &Path, asked: &[Asked], since: Option<&str>) -> Result<Affected, Value> {
        let mut by_file: Vec<Vec<usize>> = vec![Vec::new(); self.files.len()];
        self.nodes.iter().enumerate().for_each(|(n, x)| by_file[x.file].push(n));
        let mut changed: BTreeSet<usize> = BTreeSet::new();
        let mut elsewhere: Vec<String> = Vec::new();
        // The innermost item, or all that stand on the line.
        let on_line = |i: usize, l: u32| -> Vec<usize> {
            let on: Vec<usize> = by_file[i].iter().copied().filter(|&n| self.nodes[n].from.0 <= l && l <= self.nodes[n].to.0).collect();
            on.iter().copied().filter(|n| !on.iter().any(|m| self.nodes[*m].parent == Some(*n))).collect()
        };
        for a in asked {
            let mut any = false;
            for (i, _) in self.files.iter().enumerate().filter(|(_, f)| f.starts_with(&a.path)) {
                any = true;
                let Some((first, last)) = a.lines else {
                    changed.extend(&by_file[i]);
                    continue;
                };
                let before = changed.len();
                changed.extend((first..=last).flat_map(|l| on_line(i, l)));
                if changed.len() == before {
                    return Err(failure(format!("{}: there is no item on line {first}", shown(e, &a.path))));
                }
            }
            if !any {
                elsewhere.push(shown(e, &a.path));
            }
        }
        if asked.is_empty() {
            for (f, lines) in coverage::changed(root, since.unwrap_or("HEAD"), true)? {
                let Some(i) = self.files.iter().position(|x| *x == f) else {
                    elsewhere.push(shown(e, &f));
                    continue;
                };
                match lines {
                    None => changed.extend(&by_file[i]),
                    Some(lines) => {
                        for l in lines {
                            changed.extend(on_line(i, l));
                        }
                    }
                }
            }
        }
        if changed.is_empty() && elsewhere.is_empty() {
            let since = since.unwrap_or("HEAD");
            return Err(failure(format!("no Rust item changed since {since}; name files, or a commit with --since")));
        }
        let users = self.users();
        let reached = self.noticed(&users, &changed, &cargo::within_reach(root));
        let steps = |mut n: usize| {
            let mut steps = 0;
            while let Some(&m) = reached.get(&n).filter(|m| **m != n) {
                (n, steps) = (m, steps + 1);
            }
            steps
        };
        let mut groups: BTreeMap<Vec<String>, Vec<usize>> = BTreeMap::new();
        let mut total = 0;
        for n in (0..self.nodes.len()).filter(|&n| self.is_test(n)) {
            total += 1;
            if reached.contains_key(&n) {
                groups.entry(self.command(n)).or_default().push(n);
            }
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.iter_mut().for_each(|(_, all)| all.sort_by_cached_key(|n| steps(*n)));
        groups.sort_by_cached_key(|(_, all)| steps(all[0]));
        Ok(Affected { groups, reached, changed, total, elsewhere })
    }

    fn told(&self, e: &Engine, found: Affected) -> Value {
        let Affected { groups, reached, changed, total, elsewhere } = found;
        let count: usize = groups.iter().map(|(_, all)| all.len()).sum();
        let mut text = Vec::new();
        let mut left = PRINTED;
        for (command, tests) in &groups {
            let whole = self.arguments(command, tests);
            let shown_command = if tests.len() <= NAMED { &whole } else { command };
            text.push(format!("{}  ({})", as_typed(shown_command), tests.len()));
            for &n in tests.iter().take(left) {
                let by = self.way(&reached, n).map(|w| format!("  by {w}")).unwrap_or_default();
                text.push(format!("  {}:{}  {}{by}", shown(e, &self.files[self.nodes[n].file]), self.nodes[n].at.0, self.nodes[n].name));
            }
            if tests.len() > left {
                text.push(format!("  … and {} more", tests.len() - left));
            }
            left = left.saturating_sub(tests.len()).max(3);
        }
        let of =
            format!("{count} of {total} tests can notice a change in {} item{}", changed.len(), if changed.len() == 1 { "" } else { "s" });
        text.push(if count == 0 { format!("no test uses what changed ({} items)", changed.len()) } else { format!("\n{of}") });
        if !elsewhere.is_empty() {
            text.push(format!("changed, but in no target: {}", elsewhere.join(", ")));
        }
        e.left_out("changes in Cargo.toml, in build scripts and in files that are read when the program runs are not followed, nor are examples in documentation");
        let groups: Vec<Value> = groups
            .iter()
            .map(|(c, all)| json!({"command": as_typed(c), "arguments": self.arguments(c, all), "tests": all.iter().map(|&n| json!({"file": shown(e, &self.files[self.nodes[n].file]), "line": self.nodes[n].at.0, "name": self.nodes[n].name, "by": self.way(&reached, n)})).collect::<Vec<_>>()}))
            .collect();
        let items: Vec<&str> = changed.iter().map(|&n| self.nodes[n].name.as_str()).collect();
        json!({"ok": true, "text": text.join("\n").trim(), "data": {"count": count, "tests": total, "changed": items, "groups": groups}})
    }

    /// The arguments for `cargo` that run only these tests of a target.
    fn arguments(&self, command: &[String], tests: &[usize]) -> Vec<String> {
        let mut names: BTreeSet<String> = BTreeSet::new();
        for &n in tests {
            let x = &self.nodes[n];
            // What a macro calls its test is known only if that is written there.
            if x.name.ends_with('!') {
                return command.to_vec();
            }
            let module = early::module_of(&self.files[x.file], &self.targets);
            names.insert(match module.split_once("::") {
                _ if x.kind == Kind::Call => x.name.rsplit("::").next().unwrap_or("").to_owned(),
                Some((_, below)) => format!("{below}::{}", x.name),
                None => x.name.clone(),
            });
        }
        command.iter().cloned().chain(["--".to_owned()]).chain(names).collect()
    }

    /// Runs the tests, and tells what failed.
    fn started(&self, w: &cargo::Workspace, found: Affected, more: &[String]) -> Answer {
        let end = Instant::now() + RUN_LIMIT;
        let (mut passed, mut failed, mut text, mut data) = (0, 0, Vec::new(), Vec::new());
        for (command, tests) in &found.groups {
            let mut all = self.arguments(command, tests);
            let at = all.iter().position(|a| a == "--").unwrap_or(all.len());
            all.splice(at..at, w.settings().flags().into_iter().chain(["--no-fail-fast".to_owned()]).chain(more.iter().cloned()));
            let mut c = cargo::command("cargo");
            c.args(&all).current_dir(&w.root);
            let (ok, out, errors) = coverage::finish(c, end)?;
            let count = |what: &str| -> usize {
                let results = out.lines().filter(|l| l.starts_with("test result:"));
                results.filter_map(|l| l.split(what).next()?.rsplit([' ', ';', '.']).find(|w| !w.is_empty())?.parse::<usize>().ok()).sum()
            };
            let (good, bad) = (count(" passed"), count(" failed"));
            (passed, failed) = (passed + good, failed + bad);
            if !ok {
                text.push(format!("{}:", as_typed(command)));
                // What each failed test wrote, or why nothing was built.
                let parts: Vec<&str> = out.split("\nfailures:\n").skip(1).step_by(2).map(str::trim).collect();
                let told = if parts.is_empty() { errors.trim().to_owned() } else { parts.join("\n\n") };
                text.push(told.lines().take(LINES).collect::<Vec<_>>().join("\n"));
                if told.lines().count() > LINES {
                    text.push(format!("… {} more lines", told.lines().count() - LINES));
                }
                text.push(String::new());
                failed += usize::from(bad == 0);
            }
            let names: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("test ")?.strip_suffix(" ... FAILED")).collect();
            data.push(json!({"command": as_typed(command), "ok": ok, "passed": good, "failed": names}));
        }
        text.push(match (found.groups.is_empty(), failed) {
            (true, _) => format!("no test uses what changed ({} items)", found.changed.len()),
            (_, 0) => format!("{passed} tests passed, all that can notice the change, of {}", found.total),
            _ => format!("{passed} tests passed, {failed} failed"),
        });
        Ok(json!({"ok": failed == 0, "text": text.join("\n"), "data": {"passed": passed, "failed": failed, "groups": data}}))
    }

    /// What uses the changed items, each with the next step towards one of them.
    fn noticed(&self, users: &[BTreeSet<usize>], changed: &BTreeSet<usize>, reach: &Reach) -> HashMap<usize, usize> {
        let name = |n: usize| self.package(self.nodes[n].file).map_or("", |t| t.package_name.as_str());
        let mut by_package: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        changed.iter().for_each(|&n| by_package.entry(name(n)).or_default().push(n));
        let mut out = HashMap::new();
        for (package, first) in by_package {
            let mut seen: HashMap<usize, usize> = first.iter().map(|&n| (n, n)).collect();
            let mut open: VecDeque<usize> = first.into();
            while let Some(n) = open.pop_front() {
                for &m in &users[n] {
                    if let Entry::Vacant(v) = seen.entry(m) {
                        v.insert(n);
                        open.push_back(m);
                    }
                }
            }
            // A trait can lead to packages that know nothing of the changed one.
            seen.retain(|&n, _| name(n) == package || reach.get(name(n)).is_none_or(|r| r[1].contains(package)));
            seen.into_iter().for_each(|(n, next)| {
                out.entry(n).or_insert(next);
            });
        }
        out
    }

    /// What is between a test and the changed item, by name.
    fn way(&self, next: &HashMap<usize, usize>, test: usize) -> Option<String> {
        let mut names: Vec<&str> = Vec::new();
        let mut n = test;
        while let Some(&m) = next.get(&n).filter(|m| **m != n) {
            let name = self.nodes[m].name.as_str();
            if !name.is_empty() && names.last() != Some(&name) {
                names.push(name);
            }
            n = m;
        }
        let shown = match names.len() {
            0 => return None,
            1..=4 => names.join(", "),
            more => format!("{}, {}, .. {} more .., {}", names[0], names[1], more - 3, names[more - 1]),
        };
        Some(shown)
    }

    /// What runs the target that a test is in.
    fn command(&self, n: usize) -> Vec<String> {
        let file = self.nodes[n].file;
        let words = |all: &[&str]| all.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let Some(t) = self.package(file) else { return words(&["test"]) };
        let of = |t: &cargo::Target| words(&["test", "-p", &t.package_name, &format!("--{}", t.kind), &t.written]);
        if !self.of_tests(file) {
            return words(&["test", "-p", &t.package_name]);
        }
        let mut tests = self.targets.iter().filter(|x| x.package == t.package && matches!(x.kind.as_str(), "test" | "bench"));
        // A file of a test's own folder, else of the only test there is.
        let own = self.target(file).or_else(|| {
            let dir = self.files[file].parent()?;
            let mut near = tests.clone().filter(|x| x.root.parent().is_some_and(|d| dir.starts_with(d)));
            near.next().filter(|_| near.next().is_none())
        });
        own.or_else(|| tests.next().filter(|_| tests.next().is_none()))
            .map_or_else(|| words(&["test", "-p", &t.package_name, "--tests"]), of)
    }
}
