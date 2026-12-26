//! Finds and replaces code by its shape: `$a == None` is a comparison of any expression with None, however it is
//! laid out. Names in a pattern mean what they mean in Python: `json.loads($a)` also finds `loads(x)` after
//! `from json import loads`, and not the `json` of another package.

use crate::imports::{self, Edits, ProjectFiles, Source, in_each};
use crate::names::{self, Found, Names, Scopes};
use crate::moving::Change;
use crate::{cycles, extract, graph, moving, text};
use ruff_db::files::File;
use ruff_db::source::{SourceText, source_text};
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::comparable::ComparableStmt;
use ruff_python_ast::token::{TokenKind, Tokens};
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body, walk_expr};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, ModModule, NodeKind, Stmt};
use ruff_python_parser::Parsed;
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use ty_project::ProjectDatabase;
use ty_python_semantic::types::certainty;

/// So many places are printed; the data has all.
const PRINTED: usize = 100;
/// `$a` and `$$$a` in a form that Python can read.
const ONE: &str = "__m_";
const MANY: &str = "__mm_";
const OTHER: &str = "; `--at FILE` reads names as another file does";

/// What stands on the command line.
#[derive(Debug, Default, PartialEq)]
struct Asked {
    pattern: String,
    replacement: Option<String>,
    paths: Vec<SystemPathBuf>,
    /// The file in which the names of the pattern are read.
    at: Option<SystemPathBuf>,
    /// Placeholders with the classes that they have to be of.
    types: Vec<(String, String)>,
    apply: bool,
}

impl Asked {
    fn read(args: &[&str], replaces: bool, cwd: &SystemPath) -> Result<Asked, String> {
        let mut asked = Asked::default();
        let mut plain = Vec::new();
        let mut all = args.iter();
        while let Some(a) = all.next() {
            match *a {
                "--at" => asked.at = Some(SystemPath::absolute(all.next().ok_or("`--at` needs a file")?, cwd)),
                "--where" => {
                    let (name, class) = all.next().and_then(|w| w.split_once('=')).ok_or("`--where` needs a placeholder and a class, such as `a=str`")?;
                    asked.types.push((name.trim_start_matches('$').to_string(), class.to_string()));
                }
                "--apply" if replaces => asked.apply = true,
                "--json" | "--yaml" => return Err(format!("`{a}` goes before the task: `semadex {a} run ..`")),
                a if a.starts_with("--") => return Err(format!("no option `{a}`")),
                a => plain.push(a),
            }
        }
        let mut plain = plain.into_iter();
        asked.pattern = plain.next().ok_or("write a pattern, such as '$a == None'")?.to_string();
        if replaces {
            asked.replacement = Some(plain.next().ok_or("write what replaces it, such as '$a is None'")?.to_string());
        }
        for p in plain {
            let path = SystemPath::absolute(p, cwd);
            if !path.as_std_path().exists() {
                return Err(format!("{p} is not there; put a pattern in single quotes"));
            }
            asked.paths.push(path);
        }
        Ok(asked)
    }
}

/// Turns `$a` and `$$$a` into names.
fn readable(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut rest = pattern;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let (mark, name) = match rest[at..].strip_prefix("$$$") {
            Some(name) => (MANY, name),
            None => (ONE, &rest[at + 1..]),
        };
        if name.starts_with(|c: char| c == '_' || c.is_alphabetic()) {
            out.push_str(mark);
            rest = name;
        } else {
            out.push('$');
            rest = &rest[at + 1..];
        }
    }
    out + rest
}

fn as_asked(text: &str) -> String {
    text.replace(MANY, "$$$").replace(ONE, "$")
}

/// The name of a placeholder, and whether it stands for any number.
fn placeholder(name: &str) -> Option<(&str, bool)> {
    name.strip_prefix(MANY).map(|n| (n, true)).or_else(|| name.strip_prefix(ONE).map(|n| (n, false)))
}

/// Code of a pattern or a file, with its tokens.
#[derive(Clone, Copy)]
struct Code<'a> {
    text: &'a str,
    tokens: &'a Tokens,
}

#[derive(Clone, Copy, Debug)]
enum Item<'a> {
    Node(AnyNodeRef<'a>),
    Token(TextRange),
}

impl Item<'_> {
    fn range(&self) -> TextRange {
        match self {
            Item::Node(n) => n.range(),
            Item::Token(r) => *r,
        }
    }
}

/// Layout, and what may be there or not without a difference.
fn is_layout(k: TokenKind) -> bool {
    use TokenKind::*;
    k.is_trivia() || matches!(k, Newline | Indent | Dedent | Comma | Lpar | Rpar | Semi | FStringStart | FStringEnd | TStringStart | TStringEnd)
}

struct Children<'a> {
    of: AnyNodeRef<'a>,
    all: Vec<AnyNodeRef<'a>>,
}

impl<'a> SourceOrderVisitor<'a> for Children<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        if node.ptr_eq(self.of) && node.kind() == self.of.kind() {
            return TraversalSignal::Traverse;
        }
        self.all.push(node);
        TraversalSignal::Skip
    }
}

fn children(of: AnyNodeRef<'_>) -> Vec<AnyNodeRef<'_>> {
    let mut c = Children { of, all: vec![] };
    of.visit_source_order(&mut c);
    c.all
}

impl<'a> Code<'a> {
    fn str(&self, r: TextRange) -> &'a str {
        &self.text[r]
    }

    /// The parts of a node in order: other nodes, and words and signs between them.
    fn items(&self, node: AnyNodeRef<'a>) -> Vec<Item<'a>> {
        let mut out = Vec::new();
        let mut at = node.start();
        let between = |from: TextSize, to: TextSize, out: &mut Vec<Item<'a>>| {
            if from < to {
                let all = self.tokens.in_range(TextRange::new(from, to)).iter();
                out.extend(all.filter(|t| !is_layout(t.kind())).map(|t| Item::Token(t.range())));
            }
        };
        for c in children(node) {
            between(at, c.start(), &mut out);
            out.push(Item::Node(c));
            at = c.end().max(at);
        }
        between(at, node.end(), &mut out);
        out
    }

    fn is_same(&self, a: TextRange, b: TextRange) -> bool {
        let words = |r| self.tokens.in_range(r).iter().filter(|t| !is_layout(t.kind())).map(|t| self.str(t.range()));
        words(a).eq(words(b))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Expression,
    Statements,
    /// Arguments, parameters, names and the like.
    Parts,
}

/// What a placeholder stands for: one piece, or several where arguments stand in another order.
#[derive(Debug, Clone)]
struct Taken<'p> {
    name: &'p str,
    pieces: Vec<TextRange>,
    kind: Kind,
}

/// What a name or a dotted name in the pattern stands for.
#[derive(Debug, Clone)]
enum Root {
    /// The full name of `a.b.c`, or several where the project has several.
    Known(Vec<String>),
    /// Whatever has this name.
    Word,
}

struct Pattern<'p> {
    code: Code<'p>,
    /// One expression, or statements that follow each other.
    body: &'p [Stmt],
    /// Of names and dotted names, by place.
    roots: FxHashMap<TextRange, Root>,
}

fn one_expression(body: &[Stmt]) -> Option<&Expr> {
    match body {
        [Stmt::Expr(e)] => Some(&e.value),
        _ => None,
    }
}

/// A node that is nothing but a placeholder.
fn bare(node: AnyNodeRef<'_>) -> Option<(&str, bool)> {
    match node {
        AnyNodeRef::ExprName(n) => placeholder(&n.id),
        AnyNodeRef::Identifier(i) => placeholder(i.as_str()),
        AnyNodeRef::StmtExpr(e) => match &*e.value {
            Expr::Name(n) => placeholder(&n.id),
            _ => None,
        },
        AnyNodeRef::ParameterWithDefault(p) if p.default.is_none() => bare(AnyNodeRef::Parameter(&p.parameter)),
        AnyNodeRef::Parameter(p) if p.annotation.is_none() => placeholder(p.name.as_str()),
        AnyNodeRef::PatternMatchAs(p) if p.pattern.is_none() => p.name.as_ref().and_then(|n| placeholder(n.as_str())),
        AnyNodeRef::WithItem(w) if w.optional_vars.is_none() => bare(AnyNodeRef::from(&w.context_expr)).filter(|(_, many)| *many),
        AnyNodeRef::Alias(a) if a.asname.is_none() => placeholder(a.name.as_str()).filter(|(_, many)| *many),
        _ => None,
    }
}

type Taking<'p> = Vec<Taken<'p>>;

struct Matcher<'m, 'p, 'a> {
    p: &'m Pattern<'p>,
    code: Code<'a>,
    scopes: &'m Scopes<'a>,
}

impl<'p, 'a> Matcher<'_, 'p, 'a> {
    fn take(&self, taken: &mut Taking<'p>, name: &'p str, pieces: Vec<TextRange>, kind: Kind) -> bool {
        if name == "_" {
            return true;
        }
        if let Some(t) = taken.iter().find(|t| t.name == name) {
            return t.pieces.len() == pieces.len() && t.pieces.iter().zip(&pieces).all(|(a, b)| self.code.is_same(*a, *b));
        }
        taken.push(Taken { name, pieces, kind });
        true
    }

    fn node(&self, p: AnyNodeRef<'p>, t: AnyNodeRef<'a>, taken: &mut Taking<'p>) -> bool {
        if let Some((name, false)) = bare(p) {
            let fits = match p {
                AnyNodeRef::ExprName(_) => t.is_expression() && t.kind() != NodeKind::ExprStarred,
                AnyNodeRef::StmtExpr(_) => t.is_statement(),
                AnyNodeRef::PatternMatchAs(_) => t.is_pattern(),
                AnyNodeRef::ParameterWithDefault(_) | AnyNodeRef::Identifier(_) => p.kind() == t.kind(),
                _ => false,
            };
            let kind = match t {
                t if t.is_statement() => Kind::Statements,
                t if t.is_expression() => Kind::Expression,
                _ => Kind::Parts,
            };
            return fits && self.take(taken, name, vec![t.range()], kind);
        }
        match self.p.roots.get(&p.range()) {
            Some(Root::Known(all)) if matches!(p, AnyNodeRef::ExprName(_) | AnyNodeRef::ExprAttribute(_)) => return all.iter().any(|full| self.stands_for(t, full)),
            _ => {}
        }
        if p.kind() != t.kind() {
            return false;
        }
        match (p, t) {
            (AnyNodeRef::ExprStringLiteral(a), AnyNodeRef::ExprStringLiteral(b)) => return as_asked(a.value.to_str()) == b.value.to_str(),
            (AnyNodeRef::ExprBytesLiteral(a), AnyNodeRef::ExprBytesLiteral(b)) => return a.value == b.value,
            (AnyNodeRef::Arguments(a), AnyNodeRef::Arguments(b)) => return self.arguments(a, b, taken),
            _ => {}
        }
        let (mut a, mut b) = (self.p.code.items(p), self.code.items(t));
        if a.iter().all(|i| matches!(i, Item::Token(_))) {
            return a.len() == b.len() && a.iter().zip(&b).all(|(a, b)| self.is_word(a.range(), b));
        }
        // What a pattern leaves out of the head of a function may be there.
        if let AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::StmtClassDef(_) = p {
            let is_decorator = |i: &Item| matches!(i, Item::Node(AnyNodeRef::Decorator(_)));
            if !a.iter().any(is_decorator) {
                b.retain(|i| !is_decorator(i));
            }
        }
        if let (AnyNodeRef::StmtFunctionDef(f), AnyNodeRef::StmtFunctionDef(g)) = (p, t)
            && let (None, Some(returns)) = (&f.returns, &g.returns)
            && let Some(at) = b.iter().position(|i| i.range() == returns.range())
        {
            b.drain(at - 1..=at);
        }
        // `**$$$rest` in a dictionary.
        for i in (1..a.len()).rev() {
            if let (Item::Token(r), Item::Node(n)) = (a[i - 1], a[i])
                && self.p.code.str(r) == "**"
                && bare(n).is_some_and(|(_, many)| many)
            {
                a.remove(i - 1);
            }
        }
        self.list(&a, &b, true, taken).is_some()
    }

    fn is_word(&self, p: TextRange, t: &Item) -> bool {
        matches!(t, Item::Token(r) if as_asked(self.p.code.str(p)) == self.code.str(*r))
    }

    fn stands_for(&self, t: AnyNodeRef<'a>, full: &str) -> bool {
        let Some((root, path)) = names::chain(t) else { return false };
        // Looking up takes longer than comparing words.
        let last = path.last().copied().unwrap_or(root.id.as_str());
        let can = full.rsplit('.').next() == Some(last) || path.is_empty() && self.scopes.known.imports.iter().any(|i| i.name == last);
        can && self.scopes.meaning(t).is(full)
    }

    /// How many of `t` the parts of a pattern take; all of them if `whole`.
    fn list(&self, p: &[Item<'p>], t: &[Item<'a>], whole: bool, taken: &mut Taking<'p>) -> Option<usize> {
        let Some(first) = p.first() else { return (!whole || t.is_empty()).then_some(0) };
        let known = taken.len();
        if let Item::Node(n) = first
            && let Some((name, true)) = bare(*n)
        {
            let is_statement = n.is_statement();
            let fits = |i: &Item| match i {
                Item::Node(n) => n.is_statement() == is_statement,
                Item::Token(_) => !is_statement,
            };
            let most = t.iter().take_while(|i| fits(i)).count();
            for count in (0..=most).rev() {
                let pieces = match &t[..count] {
                    [] => vec![],
                    all => vec![TextRange::new(all[0].range().start(), all[count - 1].range().end())],
                };
                if self.take(taken, name, pieces, if is_statement { Kind::Statements } else { Kind::Parts })
                    && let Some(rest) = self.list(&p[1..], &t[count..], whole, taken)
                {
                    return Some(count + rest);
                }
                taken.truncate(known);
            }
            return None;
        }
        // `class A:` fits `class $a($$$b)`.
        if let Item::Node(AnyNodeRef::Arguments(a)) = first
            && !matches!(t.first(), Some(Item::Node(AnyNodeRef::Arguments(_))))
            && let ([Expr::Name(n)], []) = (&*a.args, &*a.keywords)
            && let Some((name, true)) = placeholder(&n.id)
        {
            return if self.take(taken, name, vec![], Kind::Parts) { self.list(&p[1..], t, whole, taken) } else { None };
        }
        let fits = match (first, t.first()?) {
            (Item::Node(a), Item::Node(b)) => self.node(*a, *b, taken),
            (Item::Token(r), b) => self.is_word(*r, b),
            _ => false,
        };
        let rest = if fits { self.list(&p[1..], &t[1..], whole, taken) } else { None };
        if rest.is_none() {
            taken.truncate(known);
        }
        Some(rest? + 1)
    }

    /// Arguments with a name may stand in any order.
    fn arguments(&self, p: &'p ast::Arguments, t: &'a ast::Arguments, taken: &mut Taking<'p>) -> bool {
        let known = taken.len();
        let mut left: Vec<ast::ArgOrKeyword<'a>> = t.iter_source_order().collect();
        let mut any: Vec<ast::ArgOrKeyword<'p>> = Vec::new();
        for a in p.iter_source_order() {
            let ast::ArgOrKeyword::Keyword(k) = a else {
                any.push(a);
                continue;
            };
            let is_many = k.arg.is_none() && bare(AnyNodeRef::from(&k.value)).is_some_and(|(_, many)| many);
            if is_many || k.arg.as_ref().is_some_and(|n| placeholder(n.as_str()).is_some()) {
                any.push(a);
                continue;
            }
            let is_it = |b: &ast::ArgOrKeyword| matches!(b, ast::ArgOrKeyword::Keyword(o) if o.arg.as_ref().map(|n| n.as_str()) == k.arg.as_ref().map(|n| n.as_str()));
            let found = left.iter().position(is_it).map(|at| left.remove(at));
            let fits = matches!(found, Some(ast::ArgOrKeyword::Keyword(o)) if self.node(AnyNodeRef::from(&k.value), AnyNodeRef::from(&o.value), taken));
            if !fits {
                taken.truncate(known);
                return false;
            }
        }
        let fits = self.rest(&any, &left, taken);
        if !fits {
            taken.truncate(known);
        }
        fits
    }

    fn rest(&self, p: &[ast::ArgOrKeyword<'p>], t: &[ast::ArgOrKeyword<'a>], taken: &mut Taking<'p>) -> bool {
        use ast::ArgOrKeyword::{Arg, Keyword};
        let Some(first) = p.first() else { return t.is_empty() };
        let known = taken.len();
        // `$$$a` takes all, `*$$$a` those without a name, `**$$$a` those with one.
        let many = match first {
            Arg(Expr::Starred(s)) => bare(AnyNodeRef::from(&*s.value)).filter(|(_, many)| *many).map(|(n, _)| (n, Some(false))),
            Arg(e) => bare(AnyNodeRef::from(*e)).filter(|(_, many)| *many).map(|(n, _)| (n, None)),
            Keyword(k) if k.arg.is_none() => bare(AnyNodeRef::from(&k.value)).filter(|(_, many)| *many).map(|(n, _)| (n, Some(true))),
            Keyword(_) => None,
        };
        if let Some((name, named)) = many {
            let most = t.iter().take_while(|a| named.is_none_or(|n| n == matches!(a, Keyword(_)))).count();
            for count in (0..=most).rev() {
                let pieces = t[..count].iter().map(|a| a.range()).collect();
                if self.take(taken, name, pieces, Kind::Parts) && self.rest(&p[1..], &t[count..], taken) {
                    return true;
                }
                taken.truncate(known);
            }
            return false;
        }
        let fits = match (first, t.first()) {
            (Arg(a), Some(Arg(b))) => self.node(AnyNodeRef::from(*a), AnyNodeRef::from(*b), taken),
            (Keyword(a), Some(Keyword(b))) => self.node(AnyNodeRef::from(*a), AnyNodeRef::from(*b), taken),
            _ => false,
        };
        if fits && self.rest(&p[1..], &t[1..], taken) {
            return true;
        }
        taken.truncate(known);
        false
    }
}

/// A place that has the shape.
#[derive(Debug, Clone)]
struct Match<'p> {
    range: TextRange,
    taken: Taking<'p>,
    kind: Kind,
    /// What the shape doesn't say and a replacement would lose.
    loses: Option<String>,
}

/// Arguments that stand next to each other are one piece, with their layout and comments. Statements take the comments
/// above them along, and the one behind them.
fn joined<'p>(code: Code, whole: TextRange, mut taken: Taking<'p>) -> Taking<'p> {
    for t in &mut taken {
        if t.kind == Kind::Statements {
            for p in &mut t.pieces {
                let before = code.tokens.in_range(TextRange::new(whole.start(), p.start())).iter().rev();
                let is_own_line = |c: TextRange| code.text[..c.start().to_usize()].trim_end_matches([' ', '\t']).ends_with('\n');
                let above = before.take_while(|t| t.kind() != TokenKind::Comment && is_layout(t.kind()) && t.kind() != TokenKind::Newline || t.kind() == TokenKind::Comment && is_own_line(t.range()));
                let start = above.filter(|t| t.kind() == TokenKind::Comment).last().map_or(p.start(), |c| c.start());
                let behind = code.tokens.in_range(TextRange::new(p.end(), whole.end())).first();
                let end = behind.filter(|t| t.kind() == TokenKind::Comment).map_or(p.end(), |c| c.end());
                *p = TextRange::new(start, end);
            }
            continue;
        }
        let mut pieces: Vec<TextRange> = Vec::new();
        for p in t.pieces.drain(..) {
            match pieces.last_mut() {
                Some(last) if code.tokens.in_range(TextRange::new(last.end(), p.start())).iter().all(|t| is_layout(t.kind())) => *last = last.cover(p),
                _ => pieces.push(p),
            }
        }
        t.pieces = pieces;
    }
    taken
}

struct Searcher<'m, 'p, 'a> {
    m: Matcher<'m, 'p, 'a>,
    found: Vec<Match<'p>>,
}

fn bodies(node: AnyNodeRef<'_>) -> Vec<&[Stmt]> {
    match node {
        AnyNodeRef::StmtFunctionDef(n) => vec![&n.body],
        AnyNodeRef::StmtClassDef(n) => vec![&n.body],
        AnyNodeRef::StmtIf(n) => vec![&n.body],
        AnyNodeRef::ElifElseClause(n) => vec![&n.body],
        AnyNodeRef::StmtFor(n) => vec![&n.body, &n.orelse],
        AnyNodeRef::StmtWhile(n) => vec![&n.body, &n.orelse],
        AnyNodeRef::StmtWith(n) => vec![&n.body],
        AnyNodeRef::StmtTry(n) => vec![&n.body, &n.orelse, &n.finalbody],
        AnyNodeRef::ExceptHandlerExceptHandler(n) => vec![&n.body],
        AnyNodeRef::MatchCase(n) => vec![&n.body],
        _ => vec![],
    }
}

/// Where the statement itself starts, below its decorators.
fn below_decorators(code: Code, s: &Stmt) -> TextSize {
    let last = match s {
        Stmt::FunctionDef(f) => f.decorator_list.last(),
        Stmt::ClassDef(c) => c.decorator_list.last(),
        _ => None,
    };
    let Some(d) = last else { return s.start() };
    let mut after = code.tokens.in_range(TextRange::new(d.end(), s.end())).iter().filter(|t| !is_layout(t.kind()));
    after.next().map_or(s.start(), Ranged::start)
}

impl<'a> Searcher<'_, '_, 'a> {
    fn statements(&mut self, body: &'a [Stmt]) {
        let shape: Vec<Item> = self.m.p.body.iter().map(|s| Item::Node(s.into())).collect();
        let all: Vec<Item> = body.iter().map(|s| Item::Node(s.into())).collect();
        let mut at = 0;
        while at < all.len() {
            let mut taken = Vec::new();
            let Some(count) = self.m.list(&shape, &all[at..], false, &mut taken).filter(|n| *n > 0) else {
                at += 1;
                continue;
            };
            let has_decorators = matches!(&self.m.p.body[0], Stmt::FunctionDef(f) if !f.decorator_list.is_empty()) || matches!(&self.m.p.body[0], Stmt::ClassDef(c) if !c.decorator_list.is_empty());
            let start = if has_decorators { body[at].start() } else { below_decorators(self.m.code, &body[at]) };
            let loses = self.m.p.body.iter().zip(&body[at..at + count]).find_map(|(p, t)| match (p, t) {
                (Stmt::FunctionDef(p), Stmt::FunctionDef(t)) if p.returns.is_none() => t.returns.as_ref().map(|r| format!("its return type `{}`", self.m.code.str(r.range()))),
                _ => None,
            });
            let range = TextRange::new(start, body[at + count - 1].end());
            self.found.push(Match { range, taken: joined(self.m.code, range, taken), kind: Kind::Statements, loses });
            at += count;
        }
    }
}

impl<'a> SourceOrderVisitor<'a> for Searcher<'_, '_, 'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        if let Some(shape) = one_expression(self.m.p.body) {
            if node.is_expression() {
                let mut taken = Vec::new();
                if self.m.node(shape.into(), node, &mut taken) {
                    let range = node.range();
                    self.found.push(Match { range, taken: joined(self.m.code, range, taken), kind: Kind::Expression, loses: None });
                }
            }
        } else {
            bodies(node).into_iter().for_each(|b| self.statements(b));
        }
        TraversalSignal::Traverse
    }
}

fn parsed(text: &str) -> Parsed<ModModule> {
    ruff_python_parser::parse_unchecked_source(text, ast::PySourceType::Python)
}

/// The same for the text of a file, which may be a notebook with commands such as `%time`.
fn parsed_as(source: &SourceText, text: &str) -> Parsed<ModModule> {
    ruff_python_parser::parse_unchecked_source(text, if source.is_notebook() { ast::PySourceType::Ipynb } else { ast::PySourceType::Python })
}

fn syntax_error(p: &Parsed<ModModule>) -> Option<String> {
    p.errors().first().map(|e| e.error.to_string())
}

/// Names and dotted names of a pattern, the longest only, without placeholders.
fn chains(body: &[Stmt]) -> Vec<(TextRange, String, String)> {
    struct Finder(Vec<(TextRange, String, String)>);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let Some((root, path)) = names::chain(node)
                && placeholder(&root.id).is_none()
                && !path.iter().any(|p| placeholder(p).is_some())
            {
                self.0.push((node.range(), root.id.to_string(), path.join(".")));
                return TraversalSignal::Skip;
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(vec![]);
    walk_body(&mut f, body);
    f.0
}

/// Words that a file has to have for the pattern to be in it.
fn words(p: &Pattern) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut inside: Vec<TextRange> = Vec::new();
    for (range, root) in &p.roots {
        if let Root::Known(all) = root {
            let mut last = all.iter().filter_map(|full| full.rsplit('.').next());
            let word = last.next();
            // Several things of one name can have others where they are defined.
            out.extend(word.filter(|w| last.all(|l| l == *w)).map(str::to_string));
            inside.push(*range);
        }
    }
    let all: TextRange = TextRange::up_to(TextSize::of(p.code.text));
    for t in p.code.tokens.in_range(all).iter().filter(|t| t.kind() == TokenKind::Identifier) {
        let word = p.code.str(t.range());
        if placeholder(word).is_none() && !inside.iter().any(|r| r.contains_range(t.range())) {
            out.insert(word.to_string());
        }
    }
    out.into_iter().collect()
}

/// What the name that something starts with stands for, by what the project makes of it.
struct Meant {
    /// None if whatever has the name is meant.
    full: Option<String>,
    /// Other things of this name.
    also: Vec<String>,
    /// How a file gets the name.
    import: Option<String>,
    /// Said to the reader, if it isn't plain.
    note: Option<String>,
}

fn meant(db: &ProjectDatabase, names: &Names, name: &str, at: Option<(&SystemPath, &Scopes)>, cwd: &SystemPath, takes_all: bool) -> Result<Meant, String> {
    let word = Meant { full: None, import: None, also: vec![], note: None };
    if matches!(name, "self" | "cls") {
        return Ok(word);
    }
    if let Some((path, scopes)) = at {
        let import = scopes.known.imports.iter().find(|i| i.name == name);
        let found = match import {
            Some(i) => Some(names.origin(db, &i.module, i.item.as_deref().unwrap_or(""))),
            None => match scopes.look_up(name, TextSize::of(source_text(db, scopes.file).as_str())) {
                Found::Is(all) => all.into_iter().next(),
                _ => return Err(format!("`{name}` is not defined at the top of {}", graph::shown(path, cwd))),
            },
        };
        let own = format!("{}.{name}", scopes.known.module);
        let written = import.map(names::Import::written).or_else(|| (found.as_ref() == Some(&own)).then(|| format!("from {} import {name}", scopes.known.module)));
        return Ok(Meant { full: found, import: written, also: vec![], note: None });
    }
    if names.is_module(db, name) && names.is_used_module(db, name) {
        return Ok(Meant { full: Some(name.to_string()), import: Some(format!("import {name}")), also: vec![], note: None });
    }
    if names.is_builtin(db, name) {
        return Ok(Meant { full: Some(format!("builtins.{name}")), import: None, also: vec![], note: None });
    }
    let (mut all, is_variable) = names.meanings(db, name);
    let place = |f: File| text::disk_path(db, f).map_or_else(String::new, |p| graph::shown(p, cwd));
    match all.len() {
        0 if is_variable => Ok(word),
        // The package isn't installed, or nothing uses it yet.
        0 if names.is_used_module(db, name) || names.is_module(db, name) => Ok(Meant { full: Some(name.to_string()), import: Some(format!("import {name}")), also: vec![], note: None }),
        0 => Ok(word),
        1 => {
            let m = all.remove(0);
            let note = (m.full != name).then(|| format!("`{name}` is {}", m.full));
            Ok(Meant { full: Some(m.full), import: Some(m.import), also: vec![], note })
        }
        _ => {
            let lines: Vec<String> = all.iter().take(8).map(|m| format!("--at {}: {}, in {} file{}", place(m.file), m.full, m.times, if m.times == 1 { "" } else { "s" })).collect();
            if !takes_all {
                return Err(format!("`{name}` can mean several things here; choose one, or write its full name\n{}", lines.join("\n")));
            }
            let mut full = all.into_iter().map(|m| m.full);
            Ok(Meant { full: full.next(), import: None, also: full.collect(), note: Some(format!("`{name}` means several things here:\n{}", lines.join("\n"))) })
        }
    }
}

/// The class of a condition: its file and name.
fn class(db: &ProjectDatabase, names: &Names, written: &str, at: Option<(&SystemPath, &Scopes)>, cwd: &SystemPath) -> Result<Vec<(File, String)>, String> {
    let mut out = Vec::new();
    for one in written.split('|') {
        let one = one.split('[').next().unwrap_or(one).trim();
        let full = match one.split_once('.') {
            _ if one == "None" => "types.NoneType".to_string(),
            Some((root, path)) => match meant(db, names, root, at, cwd, false)?.full {
                Some(full) => names.member(db, &full, path),
                None => one.to_string(),
            },
            None => meant(db, names, one, at, cwd, false)?.full.unwrap_or_else(|| one.to_string()),
        };
        let (module, name) = (imports::parent(&full), imports::last(&full));
        let file = names.module(db, module).filter(|k| k.has(name)).and_then(|_| names.file(db, module));
        out.push((file.ok_or_else(|| format!("`{one}` is not a class that is known here"))?, name.to_string()));
    }
    Ok(out)
}

/// What replaces the matches.
struct Replacement {
    /// With names for its placeholders.
    text: String,
    /// Names it needs: the name, what follows it, and what it stands for.
    needs: Vec<(String, String, Meant)>,
}

/// Lines at another depth, but for those inside of strings.
fn reindent(text: &str, from: &str, to: &str) -> String {
    if from == to || !text.contains('\n') {
        return text.to_string();
    }
    let head = if from.is_empty() { String::new() } else { format!("if 1:\n{from}") };
    let whole = format!("{head}{text}");
    let p = parsed(&whole);
    let is_string = |k| matches!(k, TokenKind::String | TokenKind::FStringMiddle | TokenKind::TStringMiddle);
    let strings: Vec<TextRange> = p.tokens().iter().filter(|t| is_string(t.kind())).map(|t| t.range()).collect();
    let mut at = head.len();
    let mut out = String::new();
    for (n, line) in text.split_inclusive('\n').enumerate() {
        let start = text::size(at);
        if n == 0 || line.trim().is_empty() || strings.iter().any(|s| s.start() < start && start < s.end()) {
            out.push_str(line);
        } else {
            out.push_str(to);
            out.push_str(line.strip_prefix(from).unwrap_or(line.trim_start_matches([' ', '\t'])));
        }
        at += line.len();
    }
    out
}

/// Whether two texts are the same code, but for parentheses that don't matter.
fn is_same_code(a: &str, b: &str) -> bool {
    let (a, b) = (parsed(a), parsed(b));
    let (x, y) = (&a.syntax().body, &b.syntax().body);
    a.errors().is_empty() && b.errors().is_empty() && x.len() == y.len()
        && x.iter().zip(y).all(|(a, b)| ComparableStmt::from(a) == ComparableStmt::from(b))
}

/// `text`, with parentheses if it would be read in another way without them at this place.
pub fn fitted(around: &str, place: std::ops::Range<usize>, text: &str) -> String {
    let with = |t: &str| format!("{}{t}{}", &around[..place.start], &around[place.end..]);
    let safe = format!("({text})");
    if is_same_code(&with(text), &with(&safe)) || !parsed(&with(&safe)).errors().is_empty() { text.to_string() } else { safe }
}

/// Takes out a place in a list, with its comma.
fn without(text: &str, place: std::ops::Range<usize>) -> String {
    let (before, after) = (&text[..place.start], &text[place.end..]);
    match after.trim_start().strip_prefix(',') {
        Some(rest) => format!("{before}{}", rest.trim_start_matches(' ')),
        None => format!("{}{after}", before.trim_end().strip_suffix(',').unwrap_or(before)),
    }
}

fn next_placeholder(text: &str, from: usize) -> Option<(std::ops::Range<usize>, &str, bool)> {
    let mut at = from;
    while let Some(n) = text[at..].find("__m") {
        let start = at + n;
        let end = text[start..].find(|c: char| c != '_' && !c.is_alphanumeric()).map_or(text.len(), |n| start + n);
        if let Some((name, many)) = placeholder(&text[start..end]) {
            return Some((start..end, name, many));
        }
        at = end;
    }
    None
}

struct Rewriter<'r, 'p, 'a> {
    code: Code<'a>,
    body: &'a [Stmt],
    r: &'r Replacement,
    /// All matches in the file by where they start, those around others first.
    all: &'r [Match<'p>],
    /// Those that stay as they are, and why.
    left: &'r FxHashMap<TextRange, String>,
}

impl<'r, 'p> Rewriter<'r, 'p, '_> {
    /// The matches in a range that are replaced and are in no other.
    fn outermost(&self, range: TextRange) -> Vec<&'r Match<'p>> {
        let mut at = range.start();
        self.all.iter().filter(|m| range.contains_range(m.range) && !self.left.contains_key(&m.range)).filter(|m| {
            let is_next = m.range.start() >= at;
            at = if is_next { m.range.end() } else { at };
            is_next
        }).collect()
    }

    /// The code of a range, with what is replaced in it.
    fn text(&self, range: TextRange) -> String {
        let (mut out, mut at) = (String::new(), range.start());
        for m in self.outermost(range) {
            out.push_str(self.code.str(TextRange::new(at, m.range.start())));
            out.push_str(&self.replaced(m));
            at = m.range.end();
        }
        out + self.code.str(TextRange::new(at, range.end()))
    }

    fn indent(&self, at: TextSize) -> &str {
        let before = &self.code.text[..at.to_usize()];
        let line = &before[before.rfind('\n').map_or(0, |n| n + 1)..];
        &line[..line.len() - line.trim_start().len()]
    }

    /// What comes in place of a match. It is put together at the left edge, and gets its depth last.
    fn replaced(&self, m: &Match) -> String {
        let base = self.indent(m.range.start());
        let taken = |name: &str| m.taken.iter().find(|t| t.name == name);
        let mut lines: Vec<String> = Vec::new();
        for line in self.r.text.lines() {
            let depth = &line[..line.len() - line.trim_start().len()];
            let alone = next_placeholder(line, 0).filter(|(place, ..)| line.trim() == &line[place.clone()]).and_then(|(_, name, _)| taken(name));
            match alone.filter(|t| t.kind == Kind::Statements) {
                Some(t) => lines.extend(t.pieces.iter().map(|p| format!("{depth}{}", reindent(&self.text(*p), self.indent(p.start()), depth)))),
                None => lines.push(line.to_string()),
            }
        }
        let mut out = lines.join("\n");
        let mut at = 0;
        while let Some((mut place, name, is_many)) = next_placeholder(&out, at) {
            let Some(t) = taken(name) else {
                at = place.end;
                continue;
            };
            if is_many {
                place.start = out[..place.start].trim_end_matches('*').len();
            }
            if t.pieces.is_empty() {
                at = place.start.saturating_sub(2);
                while !out.is_char_boundary(at) {
                    at -= 1;
                }
                out = without(&out, place);
                continue;
            }
            // Its other lines get their depth back at the end.
            let pieces: Vec<String> = t.pieces.iter().map(|p| reindent(&self.text(*p), base, "")).collect();
            let new = if t.kind == Kind::Expression { fitted(&out, place.clone(), &pieces[0]) } else { pieces.join(", ") };
            at = place.start + new.len();
            out.replace_range(place, &new);
        }
        let out = reindent(&out, "", base);
        if m.kind == Kind::Expression { self.in_place(m.range, out) } else { out }
    }

    /// An expression with parentheses, if the code around it asks for them.
    fn in_place(&self, range: TextRange, new: String) -> String {
        let p = parsed(&new);
        let is_closed = |e: &Expr| matches!(e, Expr::Name(_) | Expr::Call(_) | Expr::Attribute(_) | Expr::Subscript(_) | Expr::List(_) | Expr::Dict(_));
        if p.errors().is_empty() && one_expression(&p.syntax().body).is_some_and(is_closed) {
            return new;
        }
        let Some(s) = extract::innermost(self.body, range) else { return new };
        let head = format!("if 1:\n{}", self.indent(s.start()));
        let head = if self.indent(s.start()).is_empty() { String::new() } else { head };
        let place = |at: TextSize| head.len() + (at - s.start()).to_usize();
        fitted(&format!("{head}{}", self.code.str(s.range())), place(range.start())..place(range.end()), &new)
    }

    fn edits(&self) -> Edits {
        let whole = TextRange::up_to(TextSize::of(self.code.text));
        self.outermost(whole).into_iter().map(|m| (m.range, self.replaced(m))).collect()
    }
}

/// `if $a: $$$b` on one line, with what `$$$b` stands for on lines of its own.
fn on_lines(text: &str, unit: &str) -> String {
    struct Heads<'t>(&'t str, Vec<(usize, String)>);
    impl<'a> SourceOrderVisitor<'a> for Heads<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            for body in bodies(node) {
                if let Some(first) = body.first()
                    && body.iter().any(|b| bare(b.into()).is_some())
                {
                    let before = &self.0[..first.start().to_usize()];
                    let line = &before[before.rfind('\n').map_or(0, |n| n + 1)..];
                    if !line.trim().is_empty() {
                        self.1.push((first.start().to_usize(), line[..line.len() - line.trim_start().len()].to_string()));
                    }
                }
            }
            TraversalSignal::Traverse
        }
    }
    let p = parsed(text);
    let mut h = Heads(text, vec![]);
    walk_body(&mut h, &p.syntax().body);
    let mut out = text.to_string();
    for (at, indent) in h.1.into_iter().rev() {
        out = format!("{}\n{indent}{unit}{}", out[..at].trim_end(), &out[at..]);
    }
    out
}

/// Names that code reads, and all text in strings.
fn used(p: &Parsed<ModModule>, text: &str) -> (FxHashSet<String>, String) {
    struct Used(FxHashSet<String>);
    impl<'a> SourceOrderVisitor<'a> for Used {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::ExprName(n) = node {
                self.0.insert(n.id.to_string());
            }
            TraversalSignal::Traverse
        }
    }
    let mut u = Used(FxHashSet::default());
    walk_body(&mut u, &p.syntax().body);
    let strings = p.tokens().iter().filter(|t| t.kind() == TokenKind::String).map(|t| &text[t.range()]).collect::<Vec<_>>().join(" ");
    (u.0, strings)
}

/// Whether another file takes this name from the module.
fn is_taken_elsewhere(names: &Names, s: &Source, module: &str, name: &str) -> bool {
    let through = format!("{}.{name}", imports::last(module));
    s.db.project_files().filter(|f| *f != s.file).any(|f| {
        let text = source_text(s.db, f);
        text::has_word(text.as_str(), name) && {
            let k = names.of(s.db, f);
            text::has_word(text.as_str(), &through) || k.stars.iter().any(|(m, _)| m == module) || k.imports.iter().any(|i| i.module == module && i.item.as_deref() == Some(name))
        }
    })
}

/// Imports that the replaced code used and nothing else does.
fn left_over(all: &Names, s: &Source, known: &names::Known, after: &str) -> Edits {
    if text::disk_path(s.db, s.file).is_none_or(moving::is_init) {
        return Edits::new();
    }
    let (before, _) = used(&parsed_as(&s.text, s.text.as_str()), s.text.as_str());
    let (now, strings) = used(&parsed_as(&s.text, after), after);
    let mut out = Edits::new();
    for b in s.body() {
        let (Stmt::Import(ast::StmtImport { names, .. }) | Stmt::ImportFrom(ast::StmtImportFrom { names, .. })) = b else { continue };
        let is_gone = |a: &ast::Alias| {
            let name = known.imports.iter().find(|i| i.range == a.range()).map(|i| i.name.as_str());
            let is_handed_on = a.asname.as_ref().is_some_and(|n| n.as_str() == a.name.as_str());
            name.is_some_and(|n| before.contains(n) && !now.contains(n) && !is_handed_on && !text::has_word(&strings, n) && !is_taken_elsewhere(all, s, &known.module, n))
        };
        let gone: Vec<usize> = (0..names.len()).filter(|n| is_gone(&names[*n])).collect();
        if gone.len() == names.len() {
            out.push(imports::without_statement(s, b.range()));
        } else {
            out.extend(imports::without_names(names, &gone));
        }
    }
    out
}

/// One place for the answer.
struct Place {
    file: File,
    path: String,
    line: usize,
    column: usize,
    old: String,
    new: Option<String>,
    left: Option<String>,
}

#[derive(Default)]
struct Done {
    places: Vec<Place>,
    edits: Edits,
    /// Has a placeholder whose type isn't known.
    unknown: usize,
}

struct Search<'s> {
    names: &'s Names,
    pattern: Pattern<'s>,
    replacement: Option<Replacement>,
    types: Vec<(String, Vec<(File, String)>)>,
    cwd: &'s SystemPath,
}

impl Search<'_> {
    fn in_file(&self, db: &ProjectDatabase, file: File) -> Done {
        let mut done = Done::default();
        let source = source_text(db, file);
        let text = source.as_str();
        let p = parsed_as(&source, text);
        if !p.errors().is_empty() {
            return done;
        }
        let body = &p.syntax().body;
        let scopes = Scopes::new(self.names, db, file, body);
        let code = Code { text, tokens: p.tokens() };
        let mut s = Searcher { m: Matcher { p: &self.pattern, code, scopes: &scopes }, found: vec![] };
        if one_expression(self.pattern.body).is_none() {
            s.statements(body);
        }
        walk_body(&mut s, body);
        let mut found = s.found;
        if found.is_empty() {
            return done;
        }
        if !self.types.is_empty() {
            let s = Source::new(db, file);
            found.retain(|m| {
                let mut is_known = true;
                let fits = self.types.iter().all(|(name, classes)| {
                    let Some(range) = m.taken.iter().find(|t| t.name == name).filter(|t| t.kind == Kind::Expression).map(|t| t.pieces[0]) else { return false };
                    let of = expression_at(s.body(), range).and_then(|e| salsa::attach(db, || certainty::classes(&s.model, e)));
                    is_known &= of.is_some();
                    let is_one = |all: &Vec<(File, &ast::name::Name)>| all.iter().any(|(f, n)| classes.iter().any(|(g, c)| f == g && n.as_str() == c));
                    of.is_some_and(|all| !all.is_empty() && all.iter().all(is_one))
                });
                done.unknown += usize::from(!is_known);
                fits
            });
        }
        found.sort_by_key(|m| (m.range.start(), std::cmp::Reverse(m.range.end())));
        found.dedup_by_key(|m| m.range);
        let mut left: FxHashMap<TextRange, String> = FxHashMap::default();
        let mut new: FxHashMap<TextRange, String> = FxHashMap::default();
        if let Some(r) = &self.replacement {
            let s = Source::new(db, file);
            let mut imports: BTreeSet<String> = BTreeSet::new();
            for m in &found {
                match lost(code, m).map_or_else(|| self.needed(db, &scopes, r, m.range.start()), Err) {
                    Ok(all) => imports.extend(all),
                    Err(why) => _ = left.insert(m.range, why),
                }
            }
            let unit = extract::unit(&s);
            let r = Replacement { text: on_lines(&r.text, &unit), needs: vec![] };
            let rewriter = |left: &FxHashMap<TextRange, String>| Rewriter { code, body, r: &r, all: &found, left }.edits();
            let mut edits = self.without_nothing(&s, rewriter(&left));
            let is_broken = |edits: &Edits| {
                let now = parsed_as(&source, &cycles::apply(text, edits));
                syntax_error(&now)
            };
            if is_broken(&edits).is_some() {
                // Whatever breaks the file on its own stays.
                for m in &found {
                    let mut alone: FxHashMap<TextRange, String> = found.iter().filter(|o| o.range != m.range).map(|o| (o.range, String::new())).collect();
                    alone.extend(left.iter().map(|(r, w)| (*r, w.clone())));
                    if let Some(why) = is_broken(&self.without_nothing(&s, rewriter(&alone))) {
                        left.insert(m.range, format!("Python can't read what would be there: {why}"));
                    }
                }
                edits = self.without_nothing(&s, rewriter(&left));
            }
            new.extend(edits.iter().cloned());
            if is_broken(&edits).is_some() {
                found.iter().for_each(|m| _ = left.entry(m.range).or_insert_with(|| "Python can't read the file after it".into()));
                edits.clear();
            }
            if !edits.is_empty() {
                let after = cycles::apply(text, &edits);
                let mut gone = left_over(self.names, &s, &scopes.known, &after);
                if !imports.is_empty() {
                    let (at, lines) = imports::add_imports(&s, &imports.into_iter().collect::<Vec<_>>());
                    match gone.iter_mut().find(|(r, _)| r.contains_inclusive(at.start()) && !r.is_empty()) {
                        // In place of the import below which it would come.
                        Some((_, new)) => *new = format!("{}\n", lines.trim_start_matches('\n')) + new,
                        None => gone.push((at, lines)),
                    }
                }
                edits.extend(gone);
                edits.sort_by_key(|(r, _)| (r.start(), r.end()));
            }
            done.edits = edits;
        }
        let path = text::disk_path(db, file).map_or_else(String::new, |p| graph::shown(p, self.cwd));
        for m in &found {
            let (line, column) = text::line_and_column(db, file, m.range.start());
            // One in another that is replaced shows with that.
            let left = left.get(&m.range).cloned();
            if self.replacement.is_some() && left.is_none() && !new.contains_key(&m.range) {
                continue;
            }
            done.places.push(Place {
                file,
                path: path.clone(),
                line,
                column,
                old: text[m.range].to_string(),
                new: new.get(&m.range).cloned().filter(|_| left.is_none()),
                left,
            });
        }
        done
    }

    /// A statement that goes away takes its line with it, and leaves `pass` where it was the only one.
    fn without_nothing(&self, s: &Source, edits: Edits) -> Edits {
        let away = |(range, new): (TextRange, String)| {
            if !new.trim().is_empty() || !self.replacement.as_ref().is_some_and(|r| r.text.trim().is_empty()) {
                return (range, new);
            }
            let list = extract::innermost(s.body(), TextRange::empty(range.start())).and_then(|i| extract::list_of(s, i));
            if list.is_some_and(|l| l.iter().all(|b| range.contains_range(b.range()) || range.contains_inclusive(b.end()))) {
                return (range, "pass".to_string());
            }
            let line = TextRange::new(s.line_start(range.start()), s.line_end(range.end()));
            let is_alone = s.str(TextRange::new(line.start(), range.start())).trim().is_empty() && s.str(TextRange::new(range.end(), line.end())).trim().is_empty();
            if is_alone { (line, String::new()) } else { (range, "pass".to_string()) }
        };
        edits.into_iter().map(away).collect()
    }

    /// Imports that the new code needs in this file, or why it can't be there.
    fn needed(&self, db: &ProjectDatabase, scopes: &Scopes, r: &Replacement, at: TextSize) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for (name, path, meant) in &r.needs {
            let found = scopes.look_up(name, at);
            let is_it = meant.full.as_ref().is_none_or(|full| found.is(full));
            match (&found, &meant.import) {
                (Found::Missing, Some(i)) => out.push(i.clone()),
                (Found::Missing, None) => return Err(format!("`{name}` is not defined there")),
                _ if !is_it => return Err(format!("`{name}` is something else there")),
                _ => {}
            }
            // `import a.b` for `a.b.c()`, where `a` alone doesn't have it.
            if meant.import.as_ref().is_some_and(|i| *i == format!("import {name}")) && !path.is_empty() {
                let parts: Vec<&str> = path.split('.').collect();
                let deepest = (1..=parts.len()).rev().map(|n| format!("{name}.{}", parts[..n].join("."))).find(|m| self.names.is_module(db, m));
                let gives = self.names.module(db, name).is_some_and(|k| k.has(parts[0]));
                let is_there = |m: &String| found != Found::Missing && scopes.known.imports.iter().any(|i| i.from.starts_with(m.as_str()));
                match deepest {
                    Some(m) if m == scopes.known.module => return Err(format!("this is `{m}` itself; name what it has without the module")),
                    Some(m) if !gives && !is_there(&m) => {
                        out.retain(|i| *i != format!("import {name}"));
                        out.push(format!("import {m}"));
                    }
                    _ => {}
                }
            }
        }
        Ok(out)
    }
}

/// What a replacement of this place would lose.
fn lost(code: Code, m: &Match) -> Option<String> {
    if let Some(what) = &m.loses {
        return Some(format!("{what} would be lost; write it in the pattern"));
    }
    let kept: Vec<TextRange> = m.taken.iter().flat_map(|t| &t.pieces).copied().collect();
    let comments = code.tokens.in_range(m.range).iter().filter(|t| t.kind() == TokenKind::Comment);
    let mut gone = comments.filter(|c| !kept.iter().any(|k| k.contains_range(c.range())));
    gone.next().map(|c| format!("the comment `{}` would be lost", code.str(c.range())))
}

fn expression_at(body: &[Stmt], range: TextRange) -> Option<&Expr> {
    struct Finder<'a>(TextRange, Option<&'a Expr>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if node.range().contains_range(self.0) && self.1.is_none() { TraversalSignal::Traverse } else { TraversalSignal::Skip }
        }
        fn visit_expr(&mut self, e: &'a Expr) {
            if e.range() == self.0 {
                self.1.get_or_insert(e);
            } else {
                walk_expr(self, e);
            }
        }
    }
    let mut f = Finder(range, None);
    walk_body(&mut f, body);
    f.1
}

fn placeholders(text: &str) -> Vec<(String, bool)> {
    let (mut out, mut at) = (Vec::new(), 0);
    while let Some((place, name, many)) = next_placeholder(text, at) {
        out.push((name.to_string(), many));
        at = place.end;
    }
    out
}

fn first_line(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("").to_string();
    if lines.next().is_some() { format!("{first} …") } else { first }
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// `semadex run find` and `replace`. Gives the change to write too, if that is asked for.
pub fn run(db: &ProjectDatabase, task: &str, args: &[&str], cwd: &SystemPath) -> Result<(bool, String, Value, Option<Change>), String> {
    let asked = Asked::read(args, task == "replace", cwd)?;
    let text = readable(&asked.pattern);
    let p = parsed(&text);
    if let Some(why) = syntax_error(&p) {
        return Err(format!("the pattern is not Python: {why}"));
    }
    let body = &p.syntax().body;
    match body.first().map(|b| bare(b.into())) {
        None => return Err("the pattern is empty".into()),
        Some(Some((_, many))) if many || body.len() == 1 => return Err("this pattern fits everything; write more of the code".into()),
        _ => {}
    }
    let known = placeholders(&text);
    if let Some((name, _)) = asked.types.iter().find(|(n, _)| !known.iter().any(|(k, _)| k == n)) {
        return Err(format!("the pattern has no `${name}`"));
    }
    let names = Names::new(db);
    let at_file = match &asked.at {
        Some(path) => {
            let file = ruff_db::files::system_path_to_file(db, path).map_err(|_| format!("{path} can't be read"))?;
            Some((path, file, parsed(source_text(db, file).as_str())))
        }
        None => None,
    };
    let scopes = at_file.as_ref().map(|(path, file, p)| (path.as_path(), Scopes::new(&names, db, *file, &p.syntax().body)));
    let at = scopes.as_ref().map(|(p, s)| (*p, s));

    let mut notes: Vec<String> = Vec::new();
    let mut roots = FxHashMap::default();
    let mut meanings: FxHashMap<String, Meant> = FxHashMap::default();
    for (range, root, path) in chains(body) {
        if !meanings.contains_key(&root) {
            let m = meant(db, &names, &root, at, cwd, asked.replacement.is_none())?;
            notes.extend(m.note.iter().map(|n| if m.also.is_empty() { format!("{n}{OTHER}") } else { n.clone() }));
            meanings.insert(root.clone(), m);
        }
        let m = &meanings[&root];
        let all: Vec<String> = m.full.iter().chain(&m.also).map(|f| names.member(db, f, &path)).collect();
        roots.insert(range, if all.is_empty() { Root::Word } else { Root::Known(all) });
    }
    let pattern = Pattern { code: Code { text: &text, tokens: p.tokens() }, body, roots };

    let replacement = match &asked.replacement {
        None => None,
        Some(r) => {
            let r = readable(r);
            let q = parsed(&r);
            if let Some(why) = syntax_error(&q) {
                return Err(format!("the replacement is not Python: {why}"));
            }
            if one_expression(body).is_some() && one_expression(&q.syntax().body).is_none() {
                return Err("an expression can only be replaced by an expression; write a statement as the pattern".into());
            }
            for (name, many) in placeholders(&r) {
                let mark = if many { "$$$" } else { "$" };
                if name == "_" || !known.contains(&(name.clone(), many)) {
                    return Err(format!("the pattern has no `{mark}{name}`"));
                }
            }
            let mut needs: Vec<(String, String, Meant)> = Vec::new();
            for (_, root, path) in chains(&q.syntax().body) {
                // What the replacement itself sets needs nothing.
                if !crate::scopes::bound(&q.syntax().body).iter().any(|(n, _)| *n == root) && !needs.iter().any(|(n, p, _)| *n == root && *p == path) {
                    let m = match meanings.get(&root) {
                        Some(m) => Meant { full: m.full.clone(), import: m.import.clone(), also: vec![], note: None },
                        None => meant(db, &names, &root, at, cwd, false)?,
                    };
                    let is_unknown = m.full.is_none() && !path.is_empty() && !matches!(root.as_str(), "self" | "cls") && !names.is_known(db, &root);
                    let m = if is_unknown {
                        notes.push(format!("`{root}` is not installed, and imported as a module"));
                        Meant { full: Some(root.clone()), import: Some(format!("import {root}")), also: vec![], note: None }
                    } else {
                        m
                    };
                    notes.extend(m.note.iter().map(|n| format!("{n}{OTHER}")));
                    needs.push((root, path, m));
                }
            }
            Some(Replacement { text: r.trim_end().to_string(), needs })
        }
    };
    let mut types = Vec::new();
    for (name, written) in &asked.types {
        types.push((name.clone(), class(db, &names, written, at, cwd)?));
    }

    let words = words(&pattern);
    let is_asked = |f: &File| text::disk_path(db, *f).is_some_and(|p| (moving::is_python(p) || text::is_code(p)) && (asked.paths.is_empty() || asked.paths.iter().any(|a| p.starts_with(a))));
    let has_words = |f: &File| {
        let t = source_text(db, *f);
        words.iter().all(|w| t.as_str().contains(w.as_str()))
    };
    let mut files: Vec<File> = db.project_files().filter(is_asked).filter(has_words).collect();
    files.sort_by_key(|f| text::disk_path(db, *f).map(SystemPath::to_path_buf));
    let search = Search { names: &names, pattern, replacement, types, cwd };
    let found = in_each(db, files.clone(), |db, file| search.in_file(db, file));

    let mut change = Change::default();
    let mut places: Vec<Place> = Vec::new();
    let mut unknown = 0;
    for (file, done) in files.into_iter().zip(found) {
        change.add(db, file, done.edits);
        places.extend(done.places);
        unknown += done.unknown;
    }
    let replaces = search.replacement.is_some();
    if replaces && !change.edits.is_empty() {
        let name = |path: &SystemPath| moving::module_at(&names.roots, path);
        if let Some(why) = cycles::new_failure(db, &change, &name, &name) {
            return Err(format!("{why}. Name the files to change, or import it inside of functions first"));
        }
    }
    let (kept, done): (Vec<&Place>, Vec<&Place>) = places.iter().partition(|p| p.left.is_some());
    let mut lines: Vec<String> = Vec::new();
    for p in done.iter().take(PRINTED) {
        let at = format!("{}:{}:{}", p.path, p.line, p.column);
        lines.push(match &p.new {
            Some(new) => format!("{at}\n- {}\n+ {}", p.old.replace('\n', "\n- "), new.replace('\n', "\n+ ")),
            None => format!("{at}  {}", first_line(&p.old)),
        });
    }
    if done.len() > PRINTED {
        lines.push(format!("… and {} more; name a file or folder, or take --json", done.len() - PRINTED));
    }
    if !kept.is_empty() {
        lines.push(format!("Left as {}:", if kept.len() == 1 { "it is" } else { "they are" }));
        lines.extend(kept.iter().take(PRINTED).map(|p| format!("{}:{}:{}  {}  ({})", p.path, p.line, p.column, first_line(&p.old), p.left.as_deref().unwrap_or(""))));
    }
    let in_files = done.iter().map(|p| p.file).collect::<FxHashSet<_>>().len();
    if places.is_empty() {
        lines.push(format!("no code like `{}`", asked.pattern));
    } else {
        let all = format!("{} in {}", count(done.len(), "place"), count(in_files, "file"));
        lines.push(match (replaces, asked.apply) {
            (true, true) => format!("replaced {all}"),
            (true, false) if !done.is_empty() => format!("{all}; `--apply` writes the changes"),
            _ => all,
        });
    }
    if unknown > 0 {
        lines.push(format!("{} left out, because the type there is not known", count(unknown, "place")));
    }
    notes.dedup();
    lines.extend(notes);
    let of = |p: &Place| {
        let mut v = json!({"file": p.path, "line": p.line, "column": p.column, "text": p.old});
        p.new.iter().for_each(|n| v["new"] = json!(n));
        p.left.iter().for_each(|n| v["left"] = json!(n));
        v
    };
    let mut data = json!({"count": done.len(), "files": in_files, "matches": done.iter().map(|p| of(p)).collect::<Vec<_>>()});
    if !kept.is_empty() {
        data["left"] = kept.iter().map(|p| of(p)).collect();
    }
    if unknown > 0 {
        data["unknown_types"] = json!(unknown);
    }
    let change = (asked.apply && !change.edits.is_empty()).then_some(change);
    Ok((!done.is_empty(), lines.join("\n"), data, change))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_placeholders_and_options() {
        assert_eq!(readable("f($a, $$$rest, '$5')"), "f(__m_a, __mm_rest, '$5')");
        let a = Asked::read(&["$a.b()", "$a.c()", "--apply", "--where", "$a=str"], true, SystemPath::new("/")).unwrap();
        assert!(a.apply && a.types == [("a".to_string(), "str".to_string())]);
        assert!(Asked::read(&["$a.b()", "--apply"], false, SystemPath::new("/")).is_err());
        assert_eq!(on_lines("if a: __mm_b\nelse: pass", "    "), "if a:\n    __mm_b\nelse: pass");
        assert_eq!((without("f(a, b)", 2..3), without("f(a, b)", 5..6), without("f(a)", 2..3)), ("f(b)".into(), "f(a)".into(), "f()".into()));
        assert_eq!(fitted("x * y", 0..1, "a + b"), "(a + b)");
        assert_eq!(fitted("f(x)", 2..3, "a + b"), "a + b");
    }
}
