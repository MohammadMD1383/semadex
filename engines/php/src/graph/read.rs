//! What one file declares, and the strings and computed names in it that may mean something declared.

use crate::bugs::{bare, text_of};
use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_names::ResolvedNames;
use mago_names::resolver::NameResolver;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::parser::parse_file;
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum What {
    /// What a file does outside of everything it declares.
    File,
    Class,
    Interface,
    Trait,
    Enum,
    Function,
    Constant,
    Method,
    Property,
    ClassConstant,
    Case,
    /// `it('adds', …)` of Pest.
    PestTest,
}

impl What {
    pub fn is_class(self) -> bool {
        matches!(self, What::Class | What::Interface | What::Trait | What::Enum)
    }

    pub fn word(self) -> &'static str {
        match self {
            What::File => "file",
            What::Class => "class",
            What::Interface => "interface",
            What::Trait => "trait",
            What::Enum => "enum",
            What::Function => "function",
            What::Constant => "constant",
            What::Method => "method",
            What::Property => "property",
            What::ClassConstant => "class constant",
            What::Case => "case",
            What::PestTest => "test",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Public,
    Protected,
    Private,
}

#[derive(Debug)]
pub struct Decl {
    pub what: What,
    /// The full name of a class, function or constant; the bare one of a member.
    pub name: String,
    /// With its attributes and the comment before it.
    pub from: usize,
    pub to: usize,
    pub at: usize,
    /// The class it is in.
    pub parent: Option<usize>,
    pub seen: Seen,
    pub is_final: bool,
    pub is_abstract: bool,
    /// Something that reads attributes or comments may use it: `#[Route]`, `@Route(…)`.
    pub marked: bool,
    /// The author knows that nothing uses it.
    pub allowed: bool,
    pub internal: bool,
    /// Has `#[Test]` or `@test`.
    pub test: bool,
    pub extends: Vec<String>,
    pub implements: Vec<String>,
    pub traits: Vec<String>,
    /// `use T { a as b; }` as `(b, a)`.
    pub aliases: Vec<(String, String)>,
}

/// A name that is known only when the program runs: `$this->{'visit' . $kind}()`.
#[derive(Debug)]
pub struct Computed {
    pub at: usize,
    pub of_this: bool,
    pub of: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Method,
    Property,
    Constant,
}

#[derive(Default, Debug)]
pub struct Source {
    pub decls: Vec<Decl>,
    /// Strings that could be a name.
    pub strings: Vec<(usize, String)>,
    /// What a string starts or ends with whose rest is computed.
    pub starts: Vec<(usize, String)>,
    pub ends: Vec<(usize, String)>,
    pub computed: Vec<Computed>,
    /// The fixed ends of the paths that are included.
    pub included: Vec<(usize, String)>,
    /// `use` statements and comments: what they name is not used by that.
    imports: Vec<(usize, usize)>,
    comments: Vec<(usize, usize)>,
    /// The file does something besides declaring.
    pub runs: bool,
}

fn within(ranges: &[(usize, usize)], at: usize) -> bool {
    let i = ranges.partition_point(|r| r.0 <= at);
    i > 0 && at < ranges[i - 1].1
}

impl Source {
    pub fn in_import(&self, at: usize) -> bool {
        within(&self.imports, at)
    }

    pub fn in_comment(&self, at: usize) -> bool {
        within(&self.comments, at)
    }

    pub fn of(text: &str) -> Source {
        let arena = LocalArena::new();
        let file = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(text.as_bytes().to_vec()));
        let program = parse_file(&arena, &file);
        let names = NameResolver::new(&arena).resolve(program);
        let mut r = Reader { text, names: &names, out: Source::default() };
        r.out.comments = program.trivia.iter().filter(|t| t.kind.is_comment()).map(|t| range(t.span)).collect();
        r.out.runs = program.statements.iter().any(does_something);
        for s in &program.statements {
            r.visit(Node::Statement(s), None);
        }
        r.out.imports.sort_unstable();
        r.words_of_comments();
        r.out
    }
}

fn range(s: Span) -> (usize, usize) {
    (s.start.offset as usize, s.end.offset as usize)
}

fn does_something(s: &Statement<'_>) -> bool {
    match s {
        Statement::Namespace(n) => n.statements().iter().any(does_something),
        Statement::OpeningTag(_)
        | Statement::ClosingTag(_)
        | Statement::Use(_)
        | Statement::Class(_)
        | Statement::Interface(_)
        | Statement::Trait(_)
        | Statement::Enum(_)
        | Statement::Function(_)
        | Statement::Constant(_)
        | Statement::Declare(_)
        | Statement::Noop(_) => false,
        // The usual guards around a declaration.
        Statement::Inline(i) => !text_of(i.value).trim().is_empty(),
        _ => true,
    }
}

/// Whether all of it could be a name in PHP.
fn is_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_alphabetic() || c == '_') && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn name_at_end(s: &str) -> &str {
    let from = s.rfind(|c: char| !(c.is_alphanumeric() || c == '_')).map_or(0, |i| i + s[i..].chars().next().map_or(1, char::len_utf8));
    &s[from..]
}

fn name_at_start(s: &str) -> &str {
    &s[..s.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(s.len())]
}

fn literal<'a>(e: &Expression<'a>) -> Option<Cow<'a, str>> {
    match bare(e) {
        Expression::Literal(Literal::String(s)) => s.value.map(text_of),
        _ => None,
    }
}

/// Attributes that PHP itself, or only a tool that reads the source, knows.
const PLAIN: &[&str] = &[
    "attribute", "override", "returntypewillchange", "allowdynamicproperties", "sensitiveparameter", "deprecated", "nodiscard", "pure", "arrayshape",
    "language", "expectedvalues", "noreturn", "immutable", "test", "dataprovider", "testwith", "depends", "covers", "coversclass", "usesclass",
    "group", "small", "medium", "large", "testdox",
];

struct Reader<'a, 'arena> {
    text: &'a str,
    names: &'a ResolvedNames<'arena>,
    out: Source,
}

type Attributes<'x, 'arena> = &'x Sequence<'arena, AttributeList<'arena>>;
type Modifiers<'x, 'arena> = &'x Sequence<'arena, Modifier<'arena>>;

impl<'arena> Reader<'_, 'arena> {
    fn full(&self, id: &Identifier<'arena>) -> String {
        self.at_or(id.span(), &text_of(id.value()))
    }

    fn at_or(&self, at: Span, written: &str) -> String {
        self.names.resolve(&at.start).map_or_else(|| written.to_owned(), |n| text_of(n).into_owned()).trim_start_matches('\\').to_owned()
    }

    /// Adds a declaration, and gives its number.
    fn add(&mut self, what: What, name: String, (all, at): (Span, Span), parent: Option<usize>, attributes: Option<Attributes<'_, 'arena>>, modifiers: Option<Modifiers<'_, 'arena>>) -> usize {
        let (mut from, to) = range(all);
        if let Some(a) = attributes.and_then(|a| a.first()) {
            from = from.min(range(a.span()).0);
        }
        let mut doc = "";
        let before = self.text[..from].trim_end();
        if let Some(start) = before.ends_with("*/").then(|| before.rfind("/*")).flatten() {
            doc = &before[start..];
            from = start;
        }
        let has = |f: fn(&Modifier<'arena>) -> bool| modifiers.is_some_and(|m| m.iter().any(f));
        let foreign = |a: &Attribute<'arena>| {
            let name = text_of(a.name.value()).rsplit('\\').next().unwrap_or("").to_ascii_lowercase();
            (!PLAIN.contains(&name.as_str()), name == "test")
        };
        let attributes: Vec<(bool, bool)> = attributes.into_iter().flatten().flat_map(|l| l.attributes.iter()).map(foreign).collect();
        let mut d = Decl {
            what,
            name,
            from,
            to,
            at: range(at).0,
            parent,
            seen: if has(|m| matches!(m, Modifier::Private(_))) {
                Seen::Private
            } else if has(|m| matches!(m, Modifier::Protected(_))) {
                Seen::Protected
            } else {
                Seen::Public
            },
            is_final: has(|m| matches!(m, Modifier::Final(_))),
            is_abstract: has(|m| matches!(m, Modifier::Abstract(_))),
            marked: attributes.iter().any(|a| a.0),
            allowed: false,
            internal: false,
            test: attributes.iter().any(|a| a.1),
            extends: Vec::new(),
            implements: Vec::new(),
            traits: Vec::new(),
            aliases: Vec::new(),
        };
        for (i, _) in doc.match_indices('@') {
            let tag = doc[i + 1..].split(|c: char| !(c.is_alphanumeric() || matches!(c, '\\' | '-' | '_'))).next().unwrap_or("");
            match tag {
                "internal" => d.internal = true,
                "test" => d.test = true,
                "api" | "used-by" | "usedby" => d.allowed = true,
                "before" | "after" | "beforeClass" | "afterClass" | "required" => d.marked = true,
                "noinspection" => d.allowed |= doc[i..].starts_with("@noinspection PhpUnused"),
                // `@Route("/")`, `@ORM\Column`: an annotation that a library reads.
                t => d.marked |= t.starts_with(char::is_uppercase) && before_is_space(doc, i),
            }
        }
        self.out.decls.push(d);
        self.out.decls.len() - 1
    }

    /// Names in tags that lead to a method: a data provider runs with its test.
    fn words_of_comments(&mut self) {
        for &(from, to) in &self.out.comments {
            let c = &self.text[from..to];
            for tag in ["@dataProvider", "@depends"] {
                for (i, _) in c.match_indices(tag) {
                    let word = c[i + tag.len()..].split_whitespace().next().unwrap_or("");
                    let name = name_at_end(word.trim_end_matches("()"));
                    if is_name(name) {
                        self.out.strings.push((to, name.to_owned()));
                    }
                }
            }
        }
    }

    fn below(&mut self, node: Node<'_, 'arena>, class: Option<usize>) {
        node.visit_children(|c| self.visit(c, class));
    }

    fn visit(&mut self, node: Node<'_, 'arena>, class: Option<usize>) {
        match node {
            Node::Use(u) => {
                self.out.imports.push(range(u.span()));
                return;
            }
            Node::Class(c) => {
                let n = self.add(What::Class, self.at_or(c.name.span, &text_of(c.name.value)), (c.span(), c.name.span), None, Some(&c.attribute_lists), Some(&c.modifiers));
                self.out.decls[n].extends = c.extends.iter().flat_map(|e| e.types.iter()).map(|t| self.full(t)).collect();
                self.out.decls[n].implements = c.implements.iter().flat_map(|e| e.types.iter()).map(|t| self.full(t)).collect();
                return self.below(node, Some(n));
            }
            Node::Interface(c) => {
                let n = self.add(What::Interface, self.at_or(c.name.span, &text_of(c.name.value)), (c.span(), c.name.span), None, Some(&c.attribute_lists), None);
                self.out.decls[n].extends = c.extends.iter().flat_map(|e| e.types.iter()).map(|t| self.full(t)).collect();
                return self.below(node, Some(n));
            }
            Node::Trait(c) => {
                let n = self.add(What::Trait, self.at_or(c.name.span, &text_of(c.name.value)), (c.span(), c.name.span), None, Some(&c.attribute_lists), None);
                return self.below(node, Some(n));
            }
            Node::Enum(c) => {
                let n = self.add(What::Enum, self.at_or(c.name.span, &text_of(c.name.value)), (c.span(), c.name.span), None, Some(&c.attribute_lists), None);
                self.out.decls[n].implements = c.implements.iter().flat_map(|e| e.types.iter()).map(|t| self.full(t)).collect();
                return self.below(node, Some(n));
            }
            // Its members are part of what makes it.
            Node::AnonymousClass(_) => return self.below(node, None),
            Node::Function(f) => {
                self.add(What::Function, self.at_or(f.name.span, &text_of(f.name.value)), (f.span(), f.name.span), None, Some(&f.attribute_lists), None);
                return self.below(node, None);
            }
            Node::Constant(c) => {
                for i in c.items.iter() {
                    self.add(What::Constant, self.at_or(i.name.span, &text_of(i.name.value)), (i.span(), i.name.span), None, None, None);
                }
            }
            Node::TraitUse(u) if class.is_some() => {
                let traits: Vec<String> = u.trait_names.iter().map(|t| self.full(t)).collect();
                let d = &mut self.out.decls[class.unwrap_or(0)];
                d.traits.extend(traits);
                if let TraitUseSpecification::Concrete(s) = &u.specification {
                    for a in s.adaptations.iter() {
                        if let TraitUseAdaptation::Alias(a) = a
                            && let Some(alias) = &a.alias
                        {
                            let method = match &a.method_reference {
                                TraitUseMethodReference::Identifier(i) => i.value,
                                TraitUseMethodReference::Absolute(r) => r.method_name.value,
                            };
                            d.aliases.push((text_of(alias.value).to_ascii_lowercase(), text_of(method).to_ascii_lowercase()));
                        }
                    }
                }
            }
            Node::Method(m) if class.is_some() => {
                self.add(What::Method, text_of(m.name.value).into_owned(), (m.span(), m.name.span), class, Some(&m.attribute_lists), Some(&m.modifiers));
                for p in m.parameter_list.parameters.iter().filter(|p| p.is_promoted_property()) {
                    self.property(&p.variable, p.span(), class, &p.attribute_lists, &p.modifiers);
                }
                return self.below(node, None);
            }
            Node::Property(p) if class.is_some() => match p {
                Property::Plain(p) => {
                    let one = p.items.iter().count() == 1;
                    for i in p.items.iter() {
                        self.property(i.variable(), if one { p.span() } else { i.span() }, class, &p.attribute_lists, &p.modifiers);
                    }
                }
                Property::Hooked(p) => self.property(p.item.variable(), p.span(), class, &p.attribute_lists, &p.modifiers),
            },
            Node::ClassLikeConstant(c) if class.is_some() => {
                let one = c.items.iter().count() == 1;
                for i in c.items.iter() {
                    self.add(What::ClassConstant, text_of(i.name.value).into_owned(), (if one { c.span() } else { i.span() }, i.name.span), class, Some(&c.attribute_lists), Some(&c.modifiers));
                }
            }
            Node::EnumCase(c) if class.is_some() => {
                let name = c.item.name();
                self.add(What::Case, text_of(name.value).into_owned(), (c.span(), name.span), class, Some(&c.attribute_lists), None);
            }
            Node::ExpressionStatement(s) => {
                if let Some((name, at)) = pest_test(s.expression) {
                    self.add(What::PestTest, name, (s.span(), at), None, None, None);
                }
            }
            Node::FunctionCall(c) => {
                let name = match c.function {
                    Expression::Identifier(i) => text_of(i.value()).trim_start_matches('\\').to_ascii_lowercase(),
                    _ => String::new(),
                };
                let first = c.argument_list.arguments.first().map(|a| a.value());
                if name == "define"
                    && let Some(s) = first.and_then(literal)
                {
                    self.add(What::Constant, s.trim_start_matches('\\').to_owned(), (c.span(), c.span()), None, None, None);
                }
                if name == "constant" && first.is_some_and(|f| literal(f).is_none()) {
                    self.computed(c.span(), false, Kind::Constant);
                }
                // `call_user_func([$this, $name])`, `method_exists($this, $name)`
                if matches!(name.as_str(), "call_user_func" | "call_user_func_array" | "method_exists" | "is_callable" | "property_exists") {
                    let mut of = first.map(bare);
                    if let Some(Expression::Array(a)) = of {
                        of = a.elements.first().and_then(|e| if let ArrayElement::Value(v) = e { Some(bare(v.value)) } else { None });
                    }
                    let given = c.argument_list.arguments.iter().nth(1).map(|a| a.value());
                    if !(name.ends_with("_exists") && given.is_some_and(|g| literal(g).is_some())) {
                        self.computed(c.span(), of.is_some_and(is_this), if name == "property_exists" { Kind::Property } else { Kind::Method });
                    }
                }
            }
            Node::MethodCall(c) => self.selector(&c.method, c.object, Kind::Method),
            Node::NullSafeMethodCall(c) => self.selector(&c.method, c.object, Kind::Method),
            Node::StaticMethodCall(c) => self.selector(&c.method, c.class, Kind::Method),
            Node::PropertyAccess(c) => self.selector(&c.property, c.object, Kind::Property),
            Node::NullSafePropertyAccess(c) => self.selector(&c.property, c.object, Kind::Property),
            // `foreach ($this as $name => $value)`
            Node::Foreach(f) if is_this(bare(f.expression)) => self.computed(f.expression.span(), true, Kind::Property),
            Node::Array(a) if a.elements.iter().count() == 2 => {
                // `[$this, $name]`, which is called later.
                let mut e = a.elements.iter().filter_map(|e| if let ArrayElement::Value(v) = e { Some(bare(v.value)) } else { None });
                if let (Some(of), Some(name)) = (e.next(), e.next())
                    && is_this(of)
                    && literal(name).is_none()
                {
                    self.computed(a.span(), true, Kind::Method);
                }
            }
            Node::Binary(b) if b.operator.is_concatenation() => {
                if let Some(s) = last_text(b.lhs) {
                    self.out.starts.push((range(b.span()).0, name_at_end(&s).to_owned()));
                }
                if let Some(s) = literal(b.rhs) {
                    self.out.ends.push((range(b.span()).0, name_at_start(&s).to_owned()));
                }
            }
            Node::InterpolatedString(s) => {
                let parts: Vec<_> = s.parts.iter().collect();
                for l in parts.iter().filter_map(|p| if let StringPart::Literal(l) = p { Some(l) } else { None }) {
                    self.code_in(range(l.span).0, &text_of(l.raw));
                }
                for w in parts.windows(2) {
                    match w {
                        [StringPart::Literal(l), _] => self.out.starts.push((range(l.span).0, name_at_end(&text_of(l.raw)).to_owned())),
                        [_, StringPart::Literal(l)] => self.out.ends.push((range(l.span).0, name_at_start(&text_of(l.raw)).to_owned())),
                        _ => {}
                    }
                }
            }
            Node::LiteralString(s) => {
                if let Some(v) = s.value.map(text_of) {
                    // `App\Mail::send` too; the class is found by its name.
                    self.code_in(range(s.span).0, &v);
                    let last = v.rsplit("::").next().unwrap_or("");
                    if is_name(last) {
                        self.out.strings.push((range(s.span).0, last.to_owned()));
                    }
                }
            }
            Node::IncludeConstruct(i) => self.include(i.value),
            Node::IncludeOnceConstruct(i) => self.include(i.value),
            Node::RequireConstruct(i) => self.include(i.value),
            Node::RequireOnceConstruct(i) => self.include(i.value),
            _ => {}
        }
        self.below(node, class);
    }

    /// Members in a text that will be PHP: `"CoreExtension::trim($name)"`.
    fn code_in(&mut self, at: usize, text: &str) {
        for arrow in ["::", "->"] {
            for (i, _) in text.match_indices(arrow) {
                let name = name_at_start(&text[i + 2..]);
                if is_name(name) {
                    self.out.strings.push((at, name.to_owned()));
                }
            }
        }
    }

    fn property(&mut self, v: &DirectVariable<'arena>, all: Span, class: Option<usize>, a: Attributes<'_, 'arena>, m: Modifiers<'_, 'arena>) {
        self.add(What::Property, text_of(v.name).trim_start_matches('$').to_owned(), (all, v.span), class, Some(a), Some(m));
    }

    fn computed(&mut self, at: Span, of_this: bool, of: Kind) {
        self.out.computed.push(Computed { at: range(at).0, of_this, of });
    }

    fn selector(&mut self, s: &ClassLikeMemberSelector<'arena>, of: &Expression<'arena>, kind: Kind) {
        if !matches!(s, ClassLikeMemberSelector::Identifier(_)) {
            self.computed(s.span(), is_this(bare(of)), kind);
        }
    }

    fn include(&mut self, e: &Expression<'arena>) {
        if let Some(s) = last_text(e) {
            let path = s.trim_start_matches("./").trim_start_matches('/');
            if path.contains('.') {
                self.out.included.push((range(e.span()).0, path.to_owned()));
            }
        }
    }
}

fn before_is_space(doc: &str, at: usize) -> bool {
    doc[..at].ends_with([' ', '\t', '*'])
}

fn is_this(e: &Expression<'_>) -> bool {
    match e {
        Expression::Variable(Variable::Direct(v)) => v.name == b"$this",
        Expression::Self_(_) | Expression::Static(_) => true,
        _ => false,
    }
}

/// The literal that a text ends with.
fn last_text<'a>(e: &Expression<'a>) -> Option<Cow<'a, str>> {
    match bare(e) {
        Expression::Binary(b) if b.operator.is_concatenation() => last_text(b.rhs),
        e => literal(e),
    }
}

/// The name of the test when a statement is `it('…', …)`, also with `->with(…)` behind it.
fn pest_test(e: &Expression<'_>) -> Option<(String, Span)> {
    match bare(e) {
        Expression::Call(Call::Method(c)) => pest_test(c.object),
        Expression::Access(Access::Property(a)) => pest_test(a.object),
        Expression::Call(Call::Function(c)) => {
            let Expression::Identifier(f) = c.function else { return None };
            let word = text_of(f.value());
            if !matches!(word.as_ref(), "it" | "test") {
                return None;
            }
            let name = c.argument_list.arguments.first().and_then(|a| literal(a.value()))?;
            Some((if word == "it" { format!("it {name}") } else { name.into_owned() }, c.span()))
        }
        _ => None,
    }
}
