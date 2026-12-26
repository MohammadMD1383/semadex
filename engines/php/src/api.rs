//! What a package offers to others: its classes, functions and constants, read from its files.

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_names::ResolvedNames;
use mago_names::resolver::NameResolver;
use mago_span::{HasSpan, Span};
use mago_syntax::comments::docblock::get_docblock_before_position;
use mago_syntax::cst::*;
use mago_syntax::parser::parse_file;
use mago_syntax::walker::{MutWalker, walk_function_mut};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Where a name is declared.
pub type Place = (PathBuf, usize);

#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    pub name: String,
    pub hint: Option<Type>,
    pub by_ref: bool,
    pub variadic: bool,
    pub default: Option<String>,
}

impl Param {
    pub fn needed(&self) -> bool {
        self.default.is_none() && !self.variadic
    }
}

/// A type as its parts: `?A|int` is `a`, `int` and `null`. An intersection is one part.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Type {
    pub shown: String,
    pub parts: BTreeSet<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Signature {
    pub params: Vec<Param>,
    pub returns: Option<Type>,
}

#[derive(Clone, Debug)]
pub struct Member {
    /// `method`, `property`, `constant` or `case`.
    pub what: &'static str,
    /// As it is written after the class: `::$name`, `::name()`.
    pub shown: String,
    pub protected: bool,
    /// Who may write a property, where that is fewer than may read it.
    pub closed: bool,
    pub is_static: bool,
    pub is_final: bool,
    pub is_abstract: bool,
    pub readonly: bool,
    pub signature: Option<Signature>,
    pub hint: Option<Type>,
    pub value: Option<String>,
    pub notes: Notes,
    pub place: Place,
}

/// What a comment says about whom something is for.
#[derive(Clone, Debug, Default)]
pub struct Notes {
    pub internal: bool,
    pub deprecated: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Class {
    pub what: &'static str,
    pub shown: String,
    pub is_final: bool,
    pub is_abstract: bool,
    pub readonly: bool,
    /// Parent, interfaces and traits, in lower case.
    pub parents: Vec<String>,
    pub members: BTreeMap<String, Member>,
    pub notes: Notes,
    pub place: Place,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub shown: String,
    pub signature: Signature,
    pub notes: Notes,
    pub place: Place,
}

#[derive(Default)]
pub struct Api {
    pub classes: BTreeMap<String, Class>,
    pub functions: BTreeMap<String, Function>,
    /// Name, value and place of constants outside classes.
    pub constants: BTreeMap<String, (String, Place)>,
    /// `class_alias`: the other name, and the class.
    pub aliases: BTreeMap<String, String>,
    pub files: usize,
    /// Files with syntax errors, whose names may be missing.
    pub broken: Vec<PathBuf>,
}

impl Api {
    /// Reads the folder of a package.
    pub fn read(dir: &Path) -> Api {
        let mut files = BTreeSet::new();
        let mut roots = crate::coverage::own_code(dir, "autoload");
        if roots.is_empty() {
            roots.push(dir.to_path_buf());
        }
        roots.iter().for_each(|r| php_files(r, &mut files));
        let files: Vec<PathBuf> = files.into_iter().collect();
        let all = Mutex::new(Vec::new());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).min(4);
        std::thread::scope(|s| {
            for _ in 0..workers {
                let work = || {
                    while let Some(f) = files.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                        let mut api = Api::default();
                        if let Ok(text) = std::fs::read(f) {
                            read_file(f, text, &mut api);
                        }
                        all.lock().unwrap().push((f, api));
                    }
                };
                // The parser recurses.
                std::thread::Builder::new().stack_size(phpantom_lsp::PARSE_WORKER_STACK_SIZE).spawn_scoped(s, work).expect("threads can be started");
            }
        });
        let mut all = all.into_inner().unwrap();
        all.sort_by_key(|(f, _)| *f);
        let mut api = Api { files: files.len(), ..Api::default() };
        for (_, a) in all {
            // The first of several declarations, as for versions of PHP, is as good as another.
            for (k, v) in a.classes {
                api.classes.entry(k).or_insert(v);
            }
            for (k, v) in a.functions {
                api.functions.entry(k).or_insert(v);
            }
            for (k, v) in a.constants {
                api.constants.entry(k).or_insert(v);
            }
            api.aliases.extend(a.aliases);
            api.broken.extend(a.broken);
        }
        api
    }

    pub fn class(&self, name: &str) -> Option<&Class> {
        self.classes.get(name).or_else(|| self.classes.get(self.aliases.get(name)?))
    }

    /// The names of all a class extends, implements or uses, itself included. Those that are not in the
    /// package end the search there.
    pub fn above(&self, name: &str) -> Vec<String> {
        let mut found = vec![name.to_string()];
        let mut at = 0;
        while let Some(name) = found.get(at) {
            for p in self.class(name).map(|c| c.parents.clone()).unwrap_or_default() {
                if !found.contains(&p) {
                    found.push(p);
                }
            }
            at += 1;
        }
        found
    }

    /// A member of a class or of what is above it.
    pub fn member(&self, class: &str, key: &str) -> Option<&Member> {
        let mut all = self.above(class).into_iter().filter_map(|c| self.class(&c)?.members.get(key)).peekable();
        let first = *all.peek()?;
        // An interface asks for what a parent or trait has.
        let own = self.class(class).is_some_and(|c| c.members.contains_key(key));
        if own { Some(first) } else { all.find(|m| !m.is_abstract).or(Some(first)) }
    }
}

/// Without tests, and without the packages that a package itself needs.
pub fn php_files(at: &Path, found: &mut BTreeSet<PathBuf>) {
    if at.is_file() {
        found.insert(at.to_path_buf());
        return;
    }
    for e in std::fs::read_dir(at).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // A link may lead back up.
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() && !name.starts_with('.') && !matches!(name.as_str(), "vendor" | "node_modules" | "tests" | "Tests" | "test") {
            php_files(&e.path(), found);
        } else if kind.is_file() && name.ends_with(".php") {
            found.insert(e.path());
        }
    }
}

fn read_file(path: &Path, text: Vec<u8>, api: &mut Api) {
    let arena = LocalArena::new();
    let file = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(text));
    let program = parse_file(&arena, &file);
    if program.has_errors() {
        api.broken.push(path.to_path_buf());
    }
    let names = NameResolver::new(&arena).resolve(program);
    Reader { path, program, names: &names, api }.walk_program(program, &mut ());
}

struct Reader<'a, 'arena> {
    path: &'a Path,
    program: &'arena Program<'arena>,
    names: &'a ResolvedNames<'arena>,
    api: &'a mut Api,
}

fn text_of(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}


#[derive(Default)]
struct Modifiers {
    protected: bool,
    private: bool,
    closed: bool,
    is_static: bool,
    is_final: bool,
    is_abstract: bool,
    readonly: bool,
}

fn modifiers(list: &Sequence<Modifier>) -> Modifiers {
    let mut m = Modifiers::default();
    for one in list.iter() {
        match one {
            Modifier::Static(_) => m.is_static = true,
            Modifier::Final(_) => m.is_final = true,
            Modifier::Abstract(_) => m.is_abstract = true,
            Modifier::Readonly(_) => m.readonly = true,
            Modifier::Protected(_) => m.protected = true,
            Modifier::Private(_) => m.private = true,
            Modifier::ProtectedSet(_) | Modifier::PrivateSet(_) => m.closed = true,
            Modifier::Public(_) | Modifier::PublicSet(_) => {}
        }
    }
    m
}

impl<'arena> Reader<'_, 'arena> {
    fn source(&self, s: Span) -> String {
        let text = &self.program.source_text[s.start.offset as usize..s.end.offset as usize];
        text_of(text).split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn place(&self, s: &impl HasSpan) -> Place {
        (self.path.to_path_buf(), s.span().start.offset as usize)
    }

    fn name(&self, i: &impl HasSpan) -> String {
        self.names.resolve(&i.span().start).map(text_of).unwrap_or_default().trim_start_matches('\\').to_string()
    }

    fn parts(&self, h: &Hint<'arena>, into: &mut BTreeSet<String>) {
        let one = match h {
            Hint::Identifier(i) => self.name(i).to_ascii_lowercase(),
            Hint::Parenthesized(p) => return self.parts(p.hint, into),
            Hint::Nullable(n) => {
                into.insert("null".into());
                return self.parts(n.hint, into);
            }
            Hint::Union(u) => {
                self.parts(u.left, into);
                return self.parts(u.right, into);
            }
            Hint::Intersection(i) => {
                let mut all = BTreeSet::new();
                self.parts(i.left, &mut all);
                self.parts(i.right, &mut all);
                all.iter().flat_map(|p| p.split('&')).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join("&")
            }
            Hint::Bool(_) => {
                into.insert("true".into());
                "false".into()
            }
            Hint::Iterable(_) => {
                into.insert("array".into());
                "traversable".into()
            }
            other => self.source(other.span()).to_ascii_lowercase(),
        };
        into.insert(one);
    }

    fn hint(&self, h: &Hint<'arena>) -> Type {
        let mut parts = BTreeSet::new();
        self.parts(h, &mut parts);
        Type { shown: self.source(h.span()), parts }
    }

    fn signature(&self, list: &FunctionLikeParameterList<'arena>, returns: Option<&FunctionLikeReturnTypeHint<'arena>>) -> Signature {
        let params = list
            .parameters
            .iter()
            .map(|p| {
                let default = p.default_value.as_ref().map(|d| self.source(d.value.span()));
                let mut hint = p.hint.as_ref().map(|h| self.hint(h));
                // `int $a = null` allows null too.
                if let Some(h) = hint.as_mut().filter(|_| default.as_ref().is_some_and(|d| d.eq_ignore_ascii_case("null"))) {
                    h.parts.insert("null".into());
                }
                Param { name: text_of(p.variable.name), hint, by_ref: p.ampersand.is_some(), variadic: p.ellipsis.is_some(), default }
            })
            .collect();
        Signature { params, returns: returns.map(|r| self.hint(&r.hint)) }
    }

    fn notes(&self, at: Span, attributes: &Sequence<AttributeList<'arena>>) -> Notes {
        let doc = get_docblock_before_position(self.program.trivia.as_slice(), at.start.offset).map(|t| text_of(t.value)).unwrap_or_default();
        let tag = |name: &str| {
            doc.lines().find_map(|l| {
                let l = l.trim_start_matches(['/', '*', ' ', '\t']).strip_prefix(name)?;
                l.is_empty().then_some("").or_else(|| l.strip_prefix([' ', '\t', '*'])).map(|l| l.trim_end_matches("*/").trim().to_string())
            })
        };
        let marked = attributes.iter().flat_map(|l| l.attributes.iter()).any(|a| self.name(&a.name).eq_ignore_ascii_case("deprecated"));
        Notes { internal: tag("@internal").is_some(), deprecated: tag("@deprecated").or(marked.then(String::new)) }
    }

    fn blank(&self, what: &'static str, shown: String, m: &Modifiers, notes: Notes, at: &impl HasSpan) -> Member {
        Member {
            what,
            shown,
            protected: m.protected,
            closed: m.closed || m.readonly,
            is_static: m.is_static,
            is_final: m.is_final,
            is_abstract: m.is_abstract,
            readonly: m.readonly,
            signature: None,
            hint: None,
            value: None,
            notes,
            place: self.place(at),
        }
    }

    fn members(&self, all: &Sequence<'arena, ClassLikeMember<'arena>>, class: &mut Class) {
        for member in all.iter() {
            match member {
                // Its methods win over those of the parent.
                ClassLikeMember::TraitUse(t) => drop(class.parents.splice(0..0, t.trait_names.iter().map(|n| self.name(n).to_ascii_lowercase()))),
                ClassLikeMember::Constant(c) => {
                    let m = modifiers(&c.modifiers);
                    for i in c.items.iter().filter(|_| !m.private) {
                        let name = text_of(i.name.value);
                        let mut one = self.blank("constant", format!("::{name}"), &m, self.notes(c.span(), &c.attribute_lists), &i.name);
                        (one.hint, one.value) = (c.hint.as_ref().map(|h| self.hint(h)), Some(self.source(i.value.span())));
                        class.members.insert(name, one);
                    }
                }
                ClassLikeMember::EnumCase(c) => {
                    let (name, value) = match &c.item {
                        EnumCaseItem::Unit(u) => (&u.name, None),
                        EnumCaseItem::Backed(b) => (&b.name, Some(self.source(b.value.span()))),
                    };
                    let mut one = self.blank("case", format!("::{}", text_of(name.value)), &Modifiers::default(), self.notes(c.span(), &c.attribute_lists), name);
                    one.value = value;
                    class.members.insert(text_of(name.value), one);
                }
                ClassLikeMember::Property(p) => {
                    let (list, hint, items, attributes): (_, _, Vec<_>, _) = match p {
                        Property::Plain(p) => (&p.modifiers, &p.hint, p.items.iter().collect(), &p.attribute_lists),
                        Property::Hooked(p) => (&p.modifiers, &p.hint, vec![&p.item], &p.attribute_lists),
                    };
                    let mut m = modifiers(list);
                    m.readonly |= class.readonly;
                    for i in items.into_iter().filter(|_| !m.private) {
                        let v = match i {
                            PropertyItem::Abstract(i) => &i.variable,
                            PropertyItem::Concrete(i) => &i.variable,
                        };
                        let name = text_of(v.name);
                        let mut one = self.blank("property", format!("::{name}"), &m, self.notes(p.span(), attributes), v);
                        one.hint = hint.as_ref().map(|h| self.hint(h));
                        class.members.insert(name, one);
                    }
                }
                ClassLikeMember::Method(f) => {
                    let mut m = modifiers(&f.modifiers);
                    m.is_abstract |= class.what == "interface";
                    let name = text_of(f.name.value);
                    if name.eq_ignore_ascii_case("__construct") {
                        for p in f.parameter_list.parameters.iter().filter(|p| p.modifiers.iter().next().is_some()) {
                            let mut m = modifiers(&p.modifiers);
                            m.readonly |= class.readonly;
                            if !m.private {
                                let name = text_of(p.variable.name);
                                let mut one = self.blank("property", format!("::{name}"), &m, Notes::default(), &p.variable);
                                one.hint = p.hint.as_ref().map(|h| self.hint(h));
                                class.members.insert(name, one);
                            }
                        }
                    }
                    if !m.private {
                        let mut one = self.blank("method", format!("::{name}()"), &m, self.notes(f.span(), &f.attribute_lists), &f.name);
                        one.signature = Some(self.signature(&f.parameter_list, f.return_type_hint.as_ref()));
                        class.members.insert(format!("{}()", name.to_ascii_lowercase()), one);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn class(
        &mut self,
        what: &'static str,
        name: &LocalIdentifier<'arena>,
        m: Modifiers,
        above: [Option<&TokenSeparatedSequence<'arena, Identifier<'arena>>>; 2],
        members: &Sequence<'arena, ClassLikeMember<'arena>>,
        at: Span,
        attributes: &Sequence<AttributeList<'arena>>,
    ) {
        let shown = self.name(name);
        let parents = above.into_iter().flatten().flat_map(|l| l.iter()).map(|n| self.name(n).to_ascii_lowercase()).collect();
        let mut class = Class {
            what,
            shown: shown.clone(),
            is_final: m.is_final || what == "enum",
            is_abstract: m.is_abstract,
            readonly: m.readonly,
            parents,
            members: BTreeMap::new(),
            notes: self.notes(at, attributes),
            place: self.place(name),
        };
        self.members(members, &mut class);
        self.api.classes.entry(shown.to_ascii_lowercase()).or_insert(class);
    }

    /// A class name given as `A::class` or `'A'`.
    fn literal(&self, e: &Expression<'arena>) -> Option<String> {
        match e {
            Expression::Literal(literal::Literal::String(s)) => Some(text_of(s.value?).replace("\\\\", "\\").trim_start_matches('\\').to_string()),
            Expression::Access(Access::ClassConstant(c)) => match c.class {
                Expression::Identifier(i) if self.source(c.constant.span()).eq_ignore_ascii_case("class") => Some(self.name(i)),
                _ => None,
            },
            _ => None,
        }
    }
}

impl<'arena> MutWalker<'arena, 'arena, ()> for Reader<'_, 'arena> {
    fn walk_class(&mut self, c: &'arena class_like::Class<'arena>, _: &mut ()) {
        let above = [c.extends.as_ref().map(|e| &e.types), c.implements.as_ref().map(|i| &i.types)];
        self.class("class", &c.name, modifiers(&c.modifiers), above, &c.members, c.span(), &c.attribute_lists);
    }

    fn walk_interface(&mut self, c: &'arena Interface<'arena>, _: &mut ()) {
        self.class("interface", &c.name, Modifiers::default(), [c.extends.as_ref().map(|e| &e.types), None], &c.members, c.span(), &c.attribute_lists);
    }

    fn walk_trait(&mut self, c: &'arena Trait<'arena>, _: &mut ()) {
        self.class("trait", &c.name, Modifiers::default(), [None, None], &c.members, c.span(), &c.attribute_lists);
    }

    fn walk_enum(&mut self, c: &'arena Enum<'arena>, _: &mut ()) {
        self.class("enum", &c.name, Modifiers::default(), [c.implements.as_ref().map(|i| &i.types), None], &c.members, c.span(), &c.attribute_lists);
    }

    fn walk_function(&mut self, f: &'arena function_like::function::Function<'arena>, c: &mut ()) {
        let shown = self.name(&f.name);
        let one = Function {
            signature: self.signature(&f.parameter_list, f.return_type_hint.as_ref()),
            notes: self.notes(f.span(), &f.attribute_lists),
            place: self.place(&f.name),
            shown: shown.clone(),
        };
        self.api.functions.entry(shown.to_ascii_lowercase()).or_insert(one);
        walk_function_mut(self, f, c);
    }

    fn walk_constant(&mut self, c: &'arena Constant<'arena>, _: &mut ()) {
        for i in c.items.iter() {
            let one = (self.source(i.value.span()), self.place(&i.name));
            self.api.constants.entry(self.name(&i.name)).or_insert(one);
        }
    }

    fn walk_function_call(&mut self, c: &'arena FunctionCall<'arena>, _: &mut ()) {
        let args: Vec<_> = c.argument_list.arguments.iter().map(|a| a.value()).collect();
        let (Expression::Identifier(i), [first, second, ..]) = (c.function, &args[..]) else { return };
        let called = text_of(i.last_segment()).to_ascii_lowercase();
        let Some(name) = self.literal(first) else { return };
        if called == "define" {
            let one = (self.source(second.span()), self.place(*first));
            self.api.constants.entry(name).or_insert(one);
        } else if called == "class_alias"
            && let Some(alias) = self.literal(second)
        {
            self.api.aliases.insert(alias.to_ascii_lowercase(), name.to_ascii_lowercase());
        }
    }
}

/// A type that has no name of PHP's own.
pub fn is_class(part: &str) -> bool {
    let own = ["null", "true", "false", "array", "callable", "static", "self", "parent", "void", "never", "float", "int", "string", "object", "mixed"];
    !own.contains(&part)
}

#[cfg(test)]
pub fn of(text: &str) -> Api {
    let mut api = Api::default();
    read_file(Path::new("a.php"), text.as_bytes().to_vec(), &mut api);
    api
}
