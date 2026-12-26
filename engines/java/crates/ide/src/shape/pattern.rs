//! semadex: code with gaps, such as `$a.size() == 0` or `foo($$$rest)`, and where a file has code
//! like it. The trees of both are compared, so layout, comments and brackets that change nothing
//! don't matter.

use std::{cell::RefCell, cmp::Reverse, rc::Rc};

use syntax::{
    ast::{self, AstNode},
    NodeOrToken, SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize, T,
};

/// `a` for `$a`, and whether it is `$$$a`, which stands for any number of things.
pub fn placeholder(text: &str) -> Option<(&str, bool)> {
    let (name, many) = match text.strip_prefix("$$$") {
        Some(name) => (name, true),
        None => (text.strip_prefix('$')?, false),
    };
    (!name.is_empty() && !name.contains('$')).then_some((name, many))
}

/// One way to read a pattern.
pub struct Reading {
    /// One node, or several statements in a row.
    pub roots: Vec<SyntaxNode>,
    /// Where the pattern begins in what was parsed.
    begin: TextSize,
}

/// What a text can be: what stands before it and after it then.
const PLACES: [(&str, &str); 5] = [
    ("class S { Object o = ", "\n; }"),
    ("class S { { ", "\n} }"),
    ("class S { S<", "\n> o; }"),
    ("class S { ", "\n}"),
    ("", "\nclass S { }"),
];

impl Reading {
    fn of(text: &str, place: usize) -> Option<Reading> {
        let (before, after) = PLACES[place];
        let parse = ast::CompilationUnit::parse(&format!("{before}{text}{after}"));
        let root = parse.syntax_node();
        let begin = TextSize::of(before);
        let own = TextRange::at(begin, TextSize::of(text));
        // The parser goes on where a gap stands for more than a name.
        let is_after_gap = |at: TextSize| {
            let before = root
                .descendants_with_tokens()
                .filter_map(|e| e.into_token());
            let last = before
                .take_while(|token| token.text_range().start() < at)
                .filter(|token| !token.kind().is_trivia())
                .last();
            last.is_some_and(|token| placeholder(token.text()).is_some())
        };
        if !(parse.errors().iter()).all(|error| is_after_gap(error.range.start())) {
            return None;
        }
        let find = |kind| root.descendants().find(|node| node.kind() == kind);
        let roots: Vec<SyntaxNode> = match place {
            0 => {
                let field = find(SyntaxKind::VARIABLE_DECLARATOR)?;
                vec![field.children().nth(1)?]
            }
            1 => find(SyntaxKind::BLOCK)?.children().collect(),
            2 => {
                let list = find(SyntaxKind::TYPE_ARG_LIST)?;
                list.children().collect()
            }
            3 => {
                let body = find(SyntaxKind::CLASS_BODY)?;
                body.children().collect()
            }
            _ => vec![find(SyntaxKind::ANNOTATION)?],
        };
        let is_one = place == 1 || roots.len() == 1;
        let is_whole = trimmed(roots.first()?).start() == own.start()
            && trimmed(roots.last()?).end() == own.end();
        let roots = roots.into_iter().map(without_parentheses).collect();
        (is_one && is_whole).then_some(Reading { roots, begin })
    }

    /// What takes the place of `like` in this reading: the same sort of code?
    fn is_for(&self, like: &SyntaxNode) -> bool {
        sort_of(&self.roots[0]) == sort_of(like)
    }

    /// Where the pattern begins in what was parsed.
    pub fn begin(&self) -> TextSize {
        self.begin
    }

    /// Where a node is in the text of the pattern.
    pub fn place(&self, range: TextRange) -> TextRange {
        range - self.begin
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Sort {
    Expression,
    Statement,
    Type,
    Member,
    Annotation,
}

pub fn sort_of(node: &SyntaxNode) -> Sort {
    if node.kind() == SyntaxKind::ANNOTATION {
        Sort::Annotation
    } else if ast::Expr::can_cast(node.kind()) {
        Sort::Expression
    } else if ast::Type::can_cast(node.kind()) {
        Sort::Type
    } else if node
        .parent()
        .is_some_and(|parent| parent.kind() == SyntaxKind::CLASS_BODY)
    {
        Sort::Member
    } else {
        Sort::Statement
    }
}

pub fn without_parentheses(mut node: SyntaxNode) -> SyntaxNode {
    while node.kind() == SyntaxKind::PAREN_EXPR {
        let Some(inner) = node.children().next() else {
            break;
        };
        node = inner;
    }
    node
}

pub struct Pattern {
    pub readings: Vec<Reading>,
    /// Words that stand in every file with such code.
    words: Vec<String>,
}

impl Pattern {
    pub fn read(text: &str) -> Result<Pattern, String> {
        let pattern = Pattern::read_any(text)?;
        let is_gap = |reading: &Reading| reading.roots.iter().all(|root| gap(root).is_some());
        if pattern.readings.iter().any(is_gap) {
            return Err(format!("`{text}` would match everything"));
        }
        Ok(pattern)
    }

    /// The last patterns that this thread read, for the next file: a tree can't be shared.
    pub fn known(text: &str) -> Result<Rc<Pattern>, String> {
        thread_local! {
            static KNOWN: RefCell<Vec<(String, Rc<Pattern>)>> = const { RefCell::new(Vec::new()) };
        }
        KNOWN.with_borrow_mut(|known| {
            if let Some((_, pattern)) = known.iter().find(|(own, _)| own == text) {
                return Ok(pattern.clone());
            }
            let pattern = Rc::new(Pattern::read_any(text)?);
            known.truncate(1);
            known.insert(0, (text.to_owned(), pattern.clone()));
            Ok(pattern)
        })
    }

    /// The same, where a placeholder alone is fine.
    pub fn read_any(text: &str) -> Result<Pattern, String> {
        let text = text.trim();
        let mut readings: Vec<Reading> = Vec::new();
        for place in 0..PLACES.len() {
            // What is an expression, statement or type is nothing else, but for a declaration,
            // which can stand in a method or in a class.
            let is_declaration = |reading: &Reading| match &reading.roots[..] {
                [root] => {
                    root.kind() == SyntaxKind::LOCAL_VAR_DECL
                        || ast::TypeDecl::can_cast(root.kind())
                }
                _ => false,
            };
            if place > 2 && !readings.iter().all(is_declaration) {
                break;
            }
            // An expression alone is read as one.
            let is_other = match place {
                0 | 2 => text.ends_with(';'),
                1 => !readings.is_empty() && !text.ends_with([';', '}']),
                _ => false,
            };
            if is_other {
                continue;
            }
            readings.extend(Reading::of(text, place));
        }
        if readings.is_empty() {
            return Err(format!(
                "`{text}` is no expression, statement, type, annotation or member of a class"
            ));
        }
        let words = readings.iter().map(|reading| {
            let idents = reading.roots.iter().flat_map(idents);
            let mut own: Vec<String> = Vec::new();
            for ident in idents {
                if placeholder(ident.text()).is_none() && !is_package(&ident) {
                    own.push(ident.text().to_owned());
                }
            }
            own
        });
        let words = words
            .reduce(|all, own| all.into_iter().filter(|word| own.contains(word)).collect())
            .unwrap_or_default();
        Ok(Pattern { readings, words })
    }

    /// Whether a file can have such code at all.
    pub fn may_be_in(&self, text: &str) -> bool {
        self.words.iter().all(|word| text.contains(word.as_str()))
    }

    /// The placeholders.
    pub fn placeholders(&self) -> Vec<(String, bool)> {
        let idents = self.readings.iter().flat_map(|reading| &reading.roots);
        let mut found: Vec<(String, bool)> = idents
            .flat_map(idents_of)
            .filter_map(|ident| {
                let (name, many) = placeholder(ident.text())?;
                Some((name.to_owned(), many))
            })
            .collect();
        found.sort();
        found.dedup();
        found
    }

    /// Every place with such code, in order; one can be inside another.
    pub fn find(&self, root: &SyntaxNode) -> Vec<Match> {
        let mut found: Vec<Match> = Vec::new();
        for reading in &self.readings {
            for node in root.descendants() {
                if let [wanted] = &reading.roots[..] {
                    if node.kind() != SyntaxKind::PAREN_EXPR && sort_of(wanted) == sort_of(&node) {
                        found.extend(Matcher::one(wanted, &node));
                    }
                } else if matches!(node.kind(), SyntaxKind::BLOCK | SyntaxKind::SWITCH_CASE) {
                    found.extend(Matcher::runs(&reading.roots, &node));
                }
            }
        }
        found.sort_by_key(|found| (found.range.start(), Reverse(found.range.end())));
        found.dedup_by_key(|found| found.range);
        found
    }

    /// The reading that takes the place of `like`.
    pub fn reading_for(&self, like: &SyntaxNode) -> Option<&Reading> {
        self.readings.iter().find(|reading| reading.is_for(like))
    }
}

/// A gap in a pattern, as it stands in the text.
pub struct Place {
    pub name: String,
    pub range: TextRange,
    pub node: SyntaxNode,
}

impl Reading {
    /// The gaps in order.
    pub fn gaps(&self) -> Vec<Place> {
        fn walk(reading: &Reading, node: &SyntaxNode, found: &mut Vec<Place>) {
            if let Some((name, _)) = gap(node) {
                found.push(Place {
                    name,
                    range: reading.place(trimmed(node)),
                    node: node.clone(),
                });
                return;
            }
            for child in node.children() {
                walk(reading, &child, found);
            }
        }
        let mut found = Vec::new();
        for root in &self.roots {
            walk(self, root, &mut found);
        }
        found
    }
}

/// The node's tokens but for space and comments.
pub fn tokens(node: &SyntaxNode) -> impl Iterator<Item = SyntaxToken> {
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| !token.kind().is_trivia())
}

fn idents_of(node: &SyntaxNode) -> Vec<SyntaxToken> {
    idents(node).collect()
}

fn idents(node: &SyntaxNode) -> impl Iterator<Item = SyntaxToken> {
    tokens(node).filter(|token| token.kind() == SyntaxKind::IDENT)
}

/// The range of the node without what the parser leaves at its ends.
pub fn trimmed(node: &SyntaxNode) -> TextRange {
    let mut all = tokens(node);
    let Some(first) = all.next() else {
        return node.text_range();
    };
    let last = all.last().unwrap_or_else(|| first.clone());
    TextRange::new(first.text_range().start(), last.text_range().end())
}

/// The placeholder that a node of a pattern is: `$a`, `$a;`.
pub fn gap(node: &SyntaxNode) -> Option<(String, bool)> {
    let mut all = tokens(node);
    let first = all.next()?;
    let (name, many) = placeholder(first.text())?;
    all.all(|token| token.kind() == T![;])
        .then(|| (name.to_owned(), many))
}

/// A class that is written with or without its package.
struct Mention {
    class: SyntaxToken,
    package: Option<String>,
    /// `<String>`
    arguments: Option<SyntaxNode>,
}

fn class_mention(node: &SyntaxNode) -> Option<Mention> {
    let arguments = node
        .last_child()
        .filter(|last| last.kind() == SyntaxKind::TYPE_ARG_LIST);
    let end = arguments.as_ref().map(|list| list.text_range().start());
    let own = tokens(node).filter(|token| end.is_none_or(|end| token.text_range().end() <= end));
    let is_mention = matches!(
        node.kind(),
        SyntaxKind::NAME_EXPR
            | SyntaxKind::QUALIFIED_NAME
            | SyntaxKind::FIELD_ACCESS
            | SyntaxKind::CLASS_TYPE
    );
    if !is_mention {
        return None;
    }
    let mut names = Vec::new();
    for token in own {
        match token.kind() {
            SyntaxKind::IDENT => names.push(token),
            T![.] => {}
            _ => return None,
        }
    }
    let class: SyntaxToken = names.pop()?;
    let is_upper = |token: &SyntaxToken| token.text().starts_with(|c: char| c.is_uppercase());
    if !is_upper(&class) || names.iter().any(is_upper) {
        return None;
    }
    let package: Vec<&str> = names.iter().map(|token| token.text()).collect();
    let package = (!names.is_empty()).then(|| package.join("."));
    Some(Mention {
        class,
        package,
        arguments,
    })
}

/// The classes that a pattern names and doesn't declare, with their packages where it has them.
pub fn classes(root: &SyntaxNode) -> Vec<(String, Option<String>)> {
    let mut found = Vec::new();
    for ident in idents(root) {
        let is_class = ident.text().starts_with(|c: char| c.is_uppercase());
        if is_class && (is_free(&ident) || is_after_package(&ident)) {
            let above = ident
                .parent_ancestors()
                .find_map(|node| class_mention(&node));
            let package = above.and_then(|mention| mention.package);
            found.push((ident.text().to_owned(), package));
        }
    }
    found
}

/// Whether a name follows a package: `Objects` of `java.util.Objects`.
fn is_after_package(ident: &SyntaxToken) -> bool {
    let above = ident.parent_ancestors().skip(1).take(1);
    above
        .filter_map(|node| class_mention(&node))
        .any(|mention| mention.package.is_some() && mention.class == *ident)
}

/// Whether a name of a pattern is part of a package.
fn is_package(ident: &SyntaxToken) -> bool {
    let above = ident.parent_ancestors();
    above
        .take_while(|node| node.kind() != SyntaxKind::ARG_LIST)
        .filter_map(|node| class_mention(&node))
        .any(|mention| {
            let is_argument = mention
                .arguments
                .is_some_and(|list| list.text_range().contains_range(ident.text_range()));
            mention.package.is_some() && mention.class != *ident && !is_argument
        })
}

/// Whether a name of a pattern means something that is declared outside of it.
fn is_free(ident: &SyntaxToken) -> bool {
    let Some(name) = ident.parent().and_then(ast::NameRef::cast) else {
        return false;
    };
    let Some(parent) = name.syntax().parent() else {
        return false;
    };
    let is_first = parent.first_child().as_ref() == Some(name.syntax());
    let may_be = match parent.kind() {
        SyntaxKind::NAME_EXPR | SyntaxKind::CLASS_TYPE | SyntaxKind::QUALIFIED_NAME => is_first,
        SyntaxKind::METHOD_CALL => is_first,
        _ => false,
    };
    if !may_be || ident.text() == "var" {
        return false;
    }
    let top = name.syntax().ancestors().last();
    let is_declared = |top: SyntaxNode| {
        let mut names = top.descendants().filter_map(ast::Name::cast);
        names.any(|declared| tokens(declared.syntax()).any(|token| token.text() == ident.text()))
    };
    !top.is_some_and(is_declared)
}

/// Code like the pattern.
#[derive(Clone)]
pub struct Match {
    pub range: TextRange,
    /// What it is; the first statement of several.
    pub node: SyntaxNode,
    pub captures: Vec<Capture>,
    pub names: Vec<Named>,
}

/// A name of the pattern that means something declared elsewhere.
#[derive(Clone)]
pub struct Named {
    pub name: String,
    /// The package that the pattern gives the class.
    pub package: Option<String>,
    /// Set for a method that is written without its class, which the pattern names.
    pub is_member: bool,
    /// Where it stands in the code.
    pub at: SyntaxToken,
}

#[derive(Clone)]
pub struct Capture {
    pub name: String,
    pub nodes: Vec<SyntaxNode>,
    pub range: TextRange,
    /// Where the pattern has the same name again.
    pub again: Vec<TextRange>,
}

#[derive(Default)]
struct Matcher {
    captures: Vec<Capture>,
    names: Vec<Named>,
}

type Items = Vec<SyntaxElement>;

/// The parts of a node that count.
fn items(node: &SyntaxNode) -> Items {
    let is_loop = node.kind() == SyntaxKind::FOR_STMT;
    node.children_with_tokens()
        .filter(|item| {
            let kind = item.kind();
            !(kind.is_trivia() || kind == T![,] || kind == T![;] && !is_loop)
        })
        // What the parser makes up where a gap stands for more than a name.
        .filter(|item| !item.text_range().is_empty())
        .collect()
}

impl Matcher {
    fn one(wanted: &SyntaxNode, node: &SyntaxNode) -> Option<Match> {
        let mut matcher = Matcher::default();
        if matcher.node(wanted, node) {
            return Some(matcher.taken(node, trimmed(node)));
        }
        // `private` and `@Override` may be left out.
        let all = items(node);
        let has_modifiers = |items: &Items| {
            let first = items.first().map(SyntaxElement::kind);
            first == Some(SyntaxKind::MODIFIER_LIST)
        };
        let wanted_items = items(wanted);
        if wanted.kind() != node.kind() || !has_modifiers(&all) || has_modifiers(&wanted_items) {
            return None;
        }
        let mut matcher = Matcher::default();
        let start = all.get(1)?.text_range().start();
        let is_same = matcher.items(&wanted_items, &all[1..], start, trimmed(node).end());
        is_same.then(|| matcher.taken(node, TextRange::new(start, trimmed(node).end())))
    }

    /// The runs of statements below `node`, each as long as it can be.
    fn runs(wanted: &[SyntaxNode], node: &SyntaxNode) -> Vec<Match> {
        let all: Vec<SyntaxNode> = node
            .children()
            .filter(|child| child.kind() != SyntaxKind::SWITCH_LABEL)
            .collect();
        let as_items = |nodes: &[SyntaxNode]| -> Items {
            nodes.iter().cloned().map(NodeOrToken::Node).collect()
        };
        let wanted = as_items(wanted);
        let mut found = Vec::new();
        let mut from = 0;
        while from < all.len() {
            let start = trimmed(&all[from]).start();
            let run = (from + 1..=all.len()).rev().find_map(|to| {
                let end = trimmed(&all[to - 1]).end();
                let mut matcher = Matcher::default();
                matcher
                    .items(&wanted, &as_items(&all[from..to]), start, end)
                    .then(|| (to, matcher.taken(&all[from], TextRange::new(start, end))))
            });
            match run {
                Some((to, run)) => {
                    found.push(run);
                    from = to;
                }
                None => from += 1,
            }
        }
        found
    }

    fn taken(self, node: &SyntaxNode, range: TextRange) -> Match {
        Match {
            range,
            node: node.clone(),
            captures: self.captures,
            names: self.names,
        }
    }

    fn node(&mut self, wanted: &SyntaxNode, node: &SyntaxNode) -> bool {
        if let Some((name, _)) = gap(wanted) {
            // `$a.b` isn't an expression where it is a type.
            let fits = sort_of(wanted) == sort_of(node)
                || !matches!(sort_of(wanted), Sort::Expression | Sort::Type);
            return fits && self.capture(&name, vec![node.clone()], trimmed(node));
        }
        let (wanted, node) = (
            without_parentheses(wanted.clone()),
            without_parentheses(node.clone()),
        );
        if let (Some(mention), Some(found)) = (class_mention(&wanted), class_mention(&node)) {
            let is_same = mention.class.text() == found.class.text()
                && sort_of(&wanted) == sort_of(&node)
                && match (&mention.arguments, &found.arguments) {
                    (Some(wanted), Some(list)) => self.node(wanted, list),
                    (wanted, list) => wanted.is_none() && list.is_none(),
                };
            if is_same {
                self.name(&mention.class, mention.package, false, found.class);
            }
            return is_same;
        }
        if wanted.kind() != node.kind() {
            return false;
        }
        let (own, all) = (items(&wanted), items(&node));
        let range = trimmed(&node);
        let before = (self.captures.clone(), self.names.clone());
        if self.items(&own, &all, range.start(), range.end()) {
            return true;
        }
        (self.captures, self.names) = before;
        self.static_call(&wanted, &own, &all, range)
    }

    /// `Objects.hash($a)`, where the code imports `hash`.
    fn static_call(
        &mut self,
        wanted: &SyntaxNode,
        own: &Items,
        all: &Items,
        range: TextRange,
    ) -> bool {
        let is_call = wanted.kind() == SyntaxKind::METHOD_CALL;
        let [class, dot, name, ..] = &own[..] else {
            return false;
        };
        let is_member = |item: &SyntaxElement| item.kind() == SyntaxKind::NAME_REF;
        if !is_call
            || dot.kind() != T![.]
            || !is_member(name)
            || !all.first().is_some_and(is_member)
        {
            return false;
        }
        let class = class.as_node().and_then(class_mention);
        let at = all[0].as_node().and_then(|name| name.first_token());
        let (Some(mention), Some(at)) = (class, at) else {
            return false;
        };
        self.name(&mention.class, mention.package, true, at);
        self.items(&own[2..], all, range.start(), range.end())
    }

    fn name(
        &mut self,
        name: &SyntaxToken,
        package: Option<String>,
        is_member: bool,
        at: SyntaxToken,
    ) {
        self.names.push(Named {
            name: name.text().to_owned(),
            package,
            is_member,
            at,
        });
    }

    /// Compares the parts of two nodes; those of the code are between `start` and `end`.
    fn items(
        &mut self,
        wanted: &[SyntaxElement],
        items: &[SyntaxElement],
        start: TextSize,
        end: TextSize,
    ) -> bool {
        let Some((first, rest)) = wanted.split_first() else {
            return items.is_empty();
        };
        let many = first
            .as_node()
            .and_then(gap)
            .filter(|(_, many)| *many)
            .map(|(name, _)| name);
        if let Some(name) = many {
            // As many as there can be.
            return (0..=items.len()).rev().any(|count| {
                let nodes: Option<Vec<SyntaxNode>> = items[..count]
                    .iter()
                    .map(|item| item.as_node().cloned())
                    .collect();
                let Some(nodes) = nodes else {
                    return false;
                };
                let before = (self.captures.clone(), self.names.clone());
                let until = items
                    .get(count)
                    .map_or(end, |next| next.text_range().start());
                let range = match (nodes.first(), nodes.last()) {
                    (Some(first), Some(last)) => around(first, last, start, until),
                    _ => TextRange::empty(until),
                };
                let from = if nodes.is_empty() { start } else { range.end() };
                let fits = self.capture(&name, nodes, range)
                    && self.items(rest, &items[count..], from, end);
                if !fits {
                    (self.captures, self.names) = before;
                }
                fits
            });
        }
        let Some((item, others)) = items.split_first() else {
            return false;
        };
        let is_same = match (first, item) {
            (NodeOrToken::Node(wanted), NodeOrToken::Node(node)) => self.node(wanted, node),
            (NodeOrToken::Token(wanted), NodeOrToken::Token(token)) => {
                let is_same = wanted.kind() == token.kind() && wanted.text() == token.text();
                if is_same && is_free(wanted) {
                    self.name(wanted, None, false, token.clone());
                }
                is_same || self.gap_token(wanted, token)
            }
            _ => false,
        };
        is_same && self.items(rest, others, item.text_range().end(), end)
    }

    /// A name that is a gap, below a node that has more: `$a::$b`.
    fn gap_token(&mut self, wanted: &SyntaxToken, token: &SyntaxToken) -> bool {
        let Some((name, false)) = placeholder(wanted.text()) else {
            return false;
        };
        let node = token.parent().filter(|_| token.kind() == SyntaxKind::IDENT);
        node.is_some_and(|node| self.capture(name, vec![node], token.text_range()))
    }

    /// The same name again has to be the same code again.
    fn capture(&mut self, name: &str, nodes: Vec<SyntaxNode>, range: TextRange) -> bool {
        let known = self.captures.iter_mut().find(|known| known.name == name);
        let Some(known) = known.filter(|_| name != "_") else {
            self.captures.push(Capture {
                name: name.to_owned(),
                nodes,
                range,
                again: Vec::new(),
            });
            return true;
        };
        let words = |nodes: &[SyntaxNode]| -> Vec<String> {
            let nodes = nodes.iter().cloned().map(without_parentheses);
            nodes
                .flat_map(|node| tokens(&node).collect::<Vec<_>>())
                .map(|token| token.text().to_owned())
                .collect()
        };
        let is_same = words(&known.nodes) == words(&nodes);
        known.again.push(range);
        is_same
    }
}

/// From `first` to `last`, with the comments around them, between `start` and `end`.
fn around(first: &SyntaxNode, last: &SyntaxNode, start: TextSize, end: TextSize) -> TextRange {
    let comment = |element: &SyntaxElement| element.kind().is_comment();
    let mut range = TextRange::new(trimmed(first).start(), trimmed(last).end());
    let Some(parent) = first.parent() else {
        return range;
    };
    for element in parent.children_with_tokens().filter(comment) {
        let own = element.text_range();
        if own.start() >= start && own.end() <= end {
            range = range.cover(own);
        }
    }
    range
}
