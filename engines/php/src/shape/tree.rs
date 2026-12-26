//! PHP code as a tree that only holds what matters when two pieces are compared: no layout, no
//! comments, no difference between `array()` and `[]`, and names with what they mean.

use crate::bugs::text_of;
use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_names::ResolvedNames;
use mago_names::resolver::NameResolver;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::parser::parse_file;
use std::borrow::Cow;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    Class,
    Function,
    Constant,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Leaf {
    /// Not a leaf, or one that its text tells in full.
    None,
    Variable(String),
    /// A name with a meaning: as it is written, and in full.
    Name { role: Role, written: String, full: String, imported: bool },
    /// The name of a member.
    Member(String),
    Text(Vec<u8>),
}

/// Something of a pattern that stands for other code.
#[derive(Debug, Clone, PartialEq)]
pub struct Hole {
    pub name: String,
    /// `...$rest`
    pub many: bool,
}

#[derive(Debug)]
pub struct Tree {
    pub kind: NodeKind,
    pub from: usize,
    pub to: usize,
    pub kids: Vec<Tree>,
    /// What stands between the kids: operators, keywords.
    pub glue: String,
    pub leaf: Leaf,
    pub hole: Option<Hole>,
    /// It has a value.
    pub is_expression: bool,
    pub is_statement: bool,
    /// It names a member after `->` or `::`.
    pub selects: bool,
}

/// How a hole for any number of statements is written for the parser.
pub const MANY: &str = "__semadex_many_";

pub struct Parsed {
    pub root: Tree,
    pub comments: Vec<(usize, usize)>,
    pub error: Option<String>,
}

pub fn range(s: Span) -> (usize, usize) {
    (s.start.offset as usize, s.end.offset as usize)
}

/// `$this` and what PHP itself fills are never holes.
pub fn is_hole(name: &str) -> bool {
    name != "$this" && name != "$GLOBALS" && !(name.starts_with("$_") && name[2..].chars().all(|c| c.is_ascii_uppercase())) || name.starts_with(&format!("${MANY}"))
}

impl Parsed {
    /// With `holes`, variables stand for any code.
    pub fn of(text: &str, holes: bool) -> Parsed {
        let arena = LocalArena::new();
        let file = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(text.as_bytes().to_vec()));
        let program = parse_file(&arena, &file);
        let names = NameResolver::new(&arena).resolve(program);
        let comments = program.trivia.iter().filter(|t| t.kind.is_comment()).map(|t| range(t.span)).collect();
        let mut b = Builder { text, names: &names, comments, holes, taken_apart: HashSet::new() };
        let mut top = Vec::new();
        for s in &program.statements {
            b.build(Node::Statement(s), None, &mut top);
        }
        let mut root = Tree::new(NodeKind::Program, 0, text.len());
        root.kids = top;
        let error = program.has_errors().then(|| program.errors.first().map(ToString::to_string).unwrap_or_default());
        Parsed { root, comments: std::mem::take(&mut b.comments), error }
    }
}

struct Builder<'x, 'arena> {
    text: &'x str,
    names: &'x ResolvedNames<'arena>,
    comments: Vec<(usize, usize)>,
    holes: bool,
    /// Arrays that values are taken out of, as in `[$a, $b] = $c`.
    taken_apart: HashSet<Span>,
}

impl Tree {
    fn new(kind: NodeKind, from: usize, to: usize) -> Tree {
        Tree { kind, from, to, kids: Vec::new(), glue: String::new(), leaf: Leaf::None, hole: None, is_expression: false, is_statement: false, selects: false }
    }

    pub fn walk<'t>(&'t self, each: &mut dyn FnMut(&'t Tree)) {
        each(self);
        self.kids.iter().for_each(|k| k.walk(each));
    }

    /// These variables are what they are, and stand for nothing.
    pub fn fill(&mut self, names: &HashSet<String>) {
        if self.hole.as_ref().is_some_and(|h| names.contains(&h.name)) {
            self.hole = None;
        }
        self.kids.iter_mut().for_each(|k| k.fill(names));
    }

    /// Children that PHP only takes in parentheses, which are not there: `$a == $b == $c`.
    pub fn refused(&self, text: &str) -> Vec<(usize, usize)> {
        fn rank(t: &Tree) -> u8 {
            match (t.kind, t.kids.get(1).map(|o| o.glue.as_str())) {
                (NodeKind::Conditional, _) => 1,
                (NodeKind::Binary, Some("==" | "!=" | "===" | "!==" | "<>" | "<=>")) => 2,
                (NodeKind::Binary, Some("<" | ">" | "<=" | ">=")) => 3,
                _ => 0,
            }
        }
        let is_bare = |t: &Tree| !(text[..t.from].trim_end().ends_with('(') && text[t.to..].trim_start().starts_with(')'));
        // `new A()->b` is for PHP 8.4 and newer.
        let is_member = matches!(
            self.kind,
            NodeKind::PropertyAccess
                | NodeKind::NullSafePropertyAccess
                | NodeKind::StaticPropertyAccess
                | NodeKind::ClassConstantAccess
                | NodeKind::MethodCall
                | NodeKind::NullSafeMethodCall
                | NodeKind::StaticMethodCall
                | NodeKind::ArrayAccess
        );
        if let Some(t) = self.kids.first().filter(|t| is_member && t.kind == NodeKind::Instantiation && is_bare(t)) {
            return vec![(t.from, t.to)];
        }
        let own = rank(self);
        let sides = [self.kids.first(), self.kids.last().filter(|_| own > 1)];
        sides.into_iter().flatten().filter(|t| own != 0 && rank(t) == own && is_bare(t)).map(|t| (t.from, t.to)).collect()
    }

    /// Whether running it does more than give a value.
    pub fn acts(&self) -> bool {
        let own = match self.kind {
            NodeKind::FunctionCall
            | NodeKind::MethodCall
            | NodeKind::NullSafeMethodCall
            | NodeKind::StaticMethodCall
            | NodeKind::Instantiation
            | NodeKind::Assignment
            | NodeKind::UnaryPostfix
            | NodeKind::Yield
            | NodeKind::Throw
            | NodeKind::Pipe
            | NodeKind::Construct => true,
            NodeKind::UnaryPrefix => self.kids.first().is_some_and(|o| o.glue == "++" || o.glue == "--"),
            // What stands in it runs later.
            NodeKind::Closure | NodeKind::ArrowFunction => return false,
            _ => false,
        };
        own || self.kids.iter().any(Tree::acts)
    }
}

/// The nodes that only choose between others.
fn chooses(n: &Node<'_, '_>) -> bool {
    matches!(
        n,
        Node::Statement(_)
            | Node::Expression(_)
            | Node::Access(_)
            | Node::Argument(_)
            | Node::PartialArgument(_)
            | Node::ArrayElement(_)
            | Node::ValueArrayElement(_)
            | Node::Call(_)
            | Node::PartialApplication(_)
            | Node::ClassLikeConstantSelector(_)
            | Node::ClassLikeMemberSelector(_)
            | Node::Construct(_)
            | Node::Parenthesized(_)
            | Node::Variable(_)
            | Node::Literal(_)
            | Node::CompositeString(_)
            | Node::StringPart(_)
            | Node::IfBody(_)
            | Node::ForBody(_)
            | Node::WhileBody(_)
            | Node::ForeachBody(_)
            | Node::ForeachTarget(_)
            | Node::SwitchBody(_)
            | Node::SwitchCase(_)
            | Node::MatchArm(_)
            | Node::StaticItem(_)
    )
}

impl<'x, 'arena> Builder<'x, 'arena> {
    /// Adds what a node stands for to `out`.
    fn build(&mut self, n: Node<'_, 'arena>, above: Option<&Node<'_, 'arena>>, out: &mut Vec<Tree>) {
        if matches!(n, Node::Terminator(_) | Node::MissingTerminator(_) | Node::ClosingTag(_) | Node::OpeningTag(_) | Node::FullOpeningTag(_) | Node::ShortOpeningTag(_)) {
            return;
        }
        let first = out.len();
        let spreads = matches!(n, Node::PositionalArgument(a) if a.ellipsis.is_some());
        if chooses(&n) || matches!(n, Node::PositionalArgument(_)) && !spreads {
            // A keyword such as `self`, or a part of a text, has nothing below it.
            let passes = matches!(n, Node::Variable(_) | Node::Expression(_) | Node::Statement(_) | Node::Argument(_) | Node::PartialArgument(_) | Node::ArrayElement(_));
            let names = if passes { above } else { Some(&n) };
            let mut below = Vec::new();
            n.visit_children(|c| self.build(c, names, &mut below));
            if below.is_empty() && !matches!(n, Node::Statement(_)) {
                below.push(self.leaf(&n));
            }
            out.append(&mut below);
        } else {
            let t = self.tree(&n, above);
            out.push(t);
        }
        for t in &mut out[first..] {
            match n {
                // `&$a` is no value.
                Node::Expression(_) => t.is_expression = !(t.kind == NodeKind::UnaryPrefix && t.kids.first().is_some_and(|o| o.glue == "&")),
                Node::Statement(_) => t.is_statement = true,
                Node::ClassLikeMemberSelector(_) | Node::ClassLikeConstantSelector(_) => {
                    t.selects = true;
                    t.is_expression = false;
                }
                _ => {}
            }
        }
    }

    fn takes_apart(&mut self, e: &Expression<'_>) {
        let elements = match e {
            Expression::Array(a) => &a.elements,
            Expression::LegacyArray(a) => &a.elements,
            Expression::List(a) => &a.elements,
            Expression::UnaryPrefix(u) => return self.takes_apart(u.operand),
            _ => return,
        };
        self.taken_apart.insert(e.span());
        for e in elements.iter() {
            match e {
                ArrayElement::KeyValue(e) => self.takes_apart(e.value),
                ArrayElement::Value(e) => self.takes_apart(e.value),
                _ => {}
            }
        }
    }

    fn leaf(&self, n: &Node<'_, 'arena>) -> Tree {
        let (from, to) = range(n.span());
        let mut t = Tree::new(n.kind(), from, to);
        t.glue = self.plain(from, to, false);
        t
    }

    /// Code without layout and comments, in lower case.
    fn plain(&self, from: usize, to: usize, semicolons: bool) -> String {
        let mut out = String::new();
        let mut at = from;
        let i = self.comments.partition_point(|c| c.1 <= from);
        for c in self.comments[i..].iter().take_while(|c| c.0 < to).chain([&(to, to)]) {
            if c.0 > at {
                let code = &self.text[at..c.0];
                out.extend(code.chars().filter(|c| !c.is_whitespace() && *c != ',' && (semicolons || *c != ';')).flat_map(char::to_lowercase));
            }
            at = at.max(c.1);
        }
        out
    }

    fn tree(&mut self, n: &Node<'_, 'arena>, above: Option<&Node<'_, 'arena>>) -> Tree {
        let (from, to) = range(n.span());
        let mut t = Tree::new(n.kind(), from, to);
        match n {
            Node::Assignment(a) if matches!(a.operator, AssignmentOperator::Assign(_)) => self.takes_apart(a.lhs),
            Node::ForeachValueTarget(v) => self.takes_apart(v.value),
            Node::ForeachKeyValueTarget(v) => self.takes_apart(v.value),
            _ => {}
        }
        match n {
            Node::Array(_) | Node::LegacyArray(_) => t.kind = if self.taken_apart.contains(&n.span()) { NodeKind::List } else { NodeKind::Array },
            Node::DirectVariable(v) => {
                let name = text_of(v.name).into_owned();
                // `A::$b` names a property.
                let names_property = matches!(above, Some(Node::StaticPropertyAccess(_))) && self.text[..from].trim_end().ends_with("::");
                if self.holes && !names_property && is_hole(&name) {
                    let bare = name.trim_start_matches('$');
                    let many = bare.strip_prefix(MANY);
                    t.hole = Some(Hole { name: many.unwrap_or(bare).to_owned(), many: many.is_some() });
                }
                t.leaf = Leaf::Variable(name);
                return t;
            }
            Node::Identifier(i) => {
                let role = match above {
                    Some(Node::FunctionCall(_) | Node::FunctionPartialApplication(_)) => Role::Function,
                    Some(Node::ConstantAccess(_)) => Role::Constant,
                    _ => Role::Class,
                };
                let written = text_of(i.value()).into_owned();
                let full = self.names.resolve(&i.span().start).map_or_else(|| written.clone(), |n| text_of(n).into_owned());
                t.leaf = Leaf::Name { role, full: full.trim_start_matches('\\').to_owned(), written, imported: self.names.is_imported(&i.span().start) };
                return t;
            }
            Node::LocalIdentifier(i) => {
                t.leaf = Leaf::Member(text_of(i.value).into_owned());
                return t;
            }
            Node::LiteralString(s) => {
                t.leaf = Leaf::Text(s.value.map_or_else(|| s.raw.to_vec(), <[u8]>::to_vec));
                return t;
            }
            Node::LiteralStringPart(_) | Node::Inline(_) => {
                t.leaf = Leaf::Text(self.text.as_bytes()[from..to].to_vec());
                return t;
            }
            _ => {}
        }
        let mut kids = Vec::new();
        let mut spans = Vec::new();
        n.visit_children(|c| {
            spans.push(range(c.span()));
            let first = kids.len();
            self.build(c, Some(n), &mut kids);
            // `if ($a) return;` is `if ($a) { return; }`
            let is_body = matches!(
                n,
                Node::IfStatementBody(_) | Node::IfStatementBodyElseClause(_) | Node::IfStatementBodyElseIfClause(_) | Node::For(_) | Node::While(_) | Node::Foreach(_) | Node::DoWhile(_)
            );
            if is_body && kids.len() == first + 1 && kids[first].is_statement && kids[first].kind != NodeKind::Block {
                let only = kids.pop().expect("just counted");
                let mut block = Tree::new(NodeKind::Block, only.from, only.to);
                block.is_statement = true;
                block.glue = "{}".into();
                block.kids.push(only);
                kids.push(block);
            }
        });
        let semicolons = matches!(n, Node::For(_));
        let mut at = from;
        for (start, end) in spans {
            if start > at {
                t.glue += &self.plain(at, start, semicolons);
            }
            at = at.max(end);
        }
        t.glue += &self.plain(at.min(to), to, semicolons);
        match n {
            Node::Array(_) | Node::LegacyArray(_) | Node::List(_) => t.glue.clear(),
            // `...$rest`
            Node::PositionalArgument(_) | Node::VariadicArrayElement(_) => {
                if let Some(h) = kids.first().and_then(|k| k.hole.clone()) {
                    t.hole = Some(Hole { many: true, ..h });
                }
            }
            // `$a;` is any statement.
            Node::ExpressionStatement(_) => t.hole = kids.first().and_then(|k| k.hole.clone()),
            _ => {}
        }
        t.kids = kids;
        t
    }
}
