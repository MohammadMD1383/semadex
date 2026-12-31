//! Code with gaps, such as `$a.concat($$$rest)`, and where a file has code like it. The trees of both
//! are compared, so layout, comments, quotes, `;` and brackets that change nothing do not matter.

use super::{offset, scope};
use std::ops::Range;
use std::path::Path;
use tsrs_ast::{self as ast, Kind, Node, NodeFlags, SourceFile, SourceFileParseOptions};
use tsrs_core::arena::Region;
use tsrs_core::{P, ScriptKind};

pub fn kind_of(file: &Path) -> ScriptKind {
    match file.extension().and_then(|e| e.to_str()) {
        Some("tsx") => ScriptKind::TSX,
        Some("jsx" | "js" | "mjs" | "cjs") => ScriptKind::JSX,
        _ => ScriptKind::TS,
    }
}

/// A file that was only parsed. Its memory is given back with it.
pub struct Parsed {
    pub file: P<SourceFile>,
    _region: Region,
}

impl Parsed {
    pub fn of(name: &str, text: &str, kind: ScriptKind) -> Parsed {
        let region = Region::new(64 << 10);
        let scope = region.enter();
        let raw = name.replace('\\', "/");
        let file_name = if raw.starts_with('/') || crate::platform::has_drive_prefix(&raw) { raw } else { format!("/{raw}") };
        let options = SourceFileParseOptions { file_name, ..Default::default() };
        let file = tsrs_parser::parse_source_file_owned(options, text.to_owned(), kind);
        drop(scope);
        Parsed { file, _region: region }
    }
}

/// One way to read a pattern, for code of one kind.
struct Reading {
    parsed: Parsed,
    /// One node, or several statements in a row.
    roots: Vec<P<Node>>,
    /// Where the pattern begins in what was parsed.
    begin: usize,
}

pub struct Pattern {
    readings: Vec<Reading>,
    /// Words that stand in every file with such code.
    words: Vec<String>,
}

/// `a` for `$a`, and whether it is `$$$a`, which stands for any number of things.
pub fn placeholder(text: &str) -> Option<(&str, bool)> {
    let text = text.trim_end_matches(';').trim_end();
    let (name, many) = match text.strip_prefix("$$$") {
        Some(n) => (n, true),
        None => (text.strip_prefix('$')?, false),
    };
    let fine = !name.is_empty() && !name.contains('$') && name.chars().all(crate::text::is_name_char);
    fine.then_some((name, many))
}

pub fn start(text: &str, n: P<Node>) -> usize {
    if n.kind() == Kind::JsxText { offset(n.pos()) } else { tsrs_scanner::skip_trivia(text, offset(n.pos()) as u32) as usize }
}

pub fn slice(text: &'static str, n: P<Node>) -> &'static str {
    let (a, b) = (start(text, n), offset(n.end()));
    &text[a.min(b)..b]
}

/// What a text can be read as: an expression, statements, a type or a member of a class.
fn readings(pattern: &str, jsx: bool) -> Vec<Reading> {
    let kind = if jsx { ScriptKind::TSX } else { ScriptKind::TS };
    let read = |before: &str, after: &str| {
        let parsed = Parsed::of(if jsx { "/pattern.tsx" } else { "/pattern.ts" }, &format!("{before}{pattern}{after}"), kind);
        parsed.file.diagnostics().is_empty().then_some(parsed)
    };
    let mut out: Vec<Reading> = Vec::new();
    let ends = pattern.trim_end().ends_with(';');
    if !ends && let Some(parsed) = read("(", "\n)") {
        let one = parsed.file.statements().nodes().first().copied().filter(|_| parsed.file.statements().nodes().len() == 1);
        if let Some(e) = one.filter(|s| s.kind() == Kind::ExpressionStatement).and_then(|s| s.expression()) {
            out.push(Reading { roots: vec![ast::skip_parentheses(e)], begin: 1, parsed });
        }
    }
    let is_both = |r: &Reading| matches!(r.roots[0].kind(), Kind::ClassExpression | Kind::FunctionExpression);
    if out.iter().all(is_both) && let Some(parsed) = read("", "") {
        let roots: Vec<_> = parsed.file.statements().nodes().to_vec();
        if !roots.is_empty() {
            out.push(Reading { roots, begin: 0, parsed });
        }
    }
    if !ends && let Some(parsed) = read("type T = ", "\n") {
        let t = parsed.file.statements().nodes().first().copied().filter(|s| s.kind() == Kind::TypeAliasDeclaration && parsed.file.statements().nodes().len() == 1);
        // `a` alone is a name in any case.
        if let Some(t) = t.and_then(|s| s.type_node()).filter(|t| t.kind() != Kind::TypeReference || !t.type_arguments().is_empty()) {
            out.push(Reading { roots: vec![t], begin: "type T = ".len(), parsed });
        }
    }
    if out.is_empty() && let Some(parsed) = read("class C {\n", "\n}") {
        let class = parsed.file.statements().nodes().first().copied().filter(|s| s.kind() == Kind::ClassDeclaration);
        if let Some(roots) = class.map(|c| c.members().to_vec()).filter(|m| m.len() == 1) {
            out.push(Reading { roots, begin: "class C {\n".len(), parsed });
        }
    }
    out
}

impl Pattern {
    pub fn read(pattern: &str) -> Result<Pattern, String> {
        let all = Pattern::read_any(pattern)?;
        let everything = |r: &Reading| r.roots.iter().all(|n| placeholder(slice(r.parsed.file.text(), *n)).is_some());
        if all.readings.iter().any(everything) { Err(format!("`{pattern}` would match everything")) } else { Ok(all) }
    }

    /// The same, where a placeholder alone is fine.
    pub fn read_any(pattern: &str) -> Result<Pattern, String> {
        let mut all = readings(pattern, true);
        if all.is_empty() {
            // `<T>a` is a tag in TSX.
            all = readings(pattern, false);
        }
        if all.is_empty() {
            let parsed = Parsed::of("/pattern.tsx", pattern, ScriptKind::TSX);
            let why = parsed.file.diagnostics().iter().next().map_or(String::new(), |d| format!(": {}", d.localize()));
            return Err(format!("`{pattern}` is no expression, statement, type or member of a class{why}"));
        }
        let mut words: Option<Vec<String>> = None;
        for r in &all {
            let mut own = Vec::new();
            for n in &r.roots {
                scope::walk(*n, &mut |n| {
                    if n.kind() == Kind::Identifier && placeholder(n.text()).is_none() {
                        own.push(n.text().to_owned());
                    }
                    true
                });
            }
            words = Some(match words {
                None => own,
                Some(w) => w.into_iter().filter(|x| own.contains(x)).collect(),
            });
        }
        Ok(Pattern { readings: all, words: words.unwrap_or_default() })
    }

    /// Whether a file can have such code at all.
    pub fn may_be_in(&self, text: &str) -> bool {
        self.words.iter().all(|w| text.contains(w.as_str()))
    }

    /// The names that are not placeholders, members or declared in the pattern.
    pub fn names(&self) -> Vec<&'static str> {
        let mut out: Vec<&str> = Vec::new();
        for r in &self.readings {
            let mut own = Vec::new();
            for n in &r.roots {
                scope::walk(*n, &mut |n| {
                    if n.kind() == Kind::Identifier && is_free(n) {
                        own.push(n.text());
                    }
                    true
                });
            }
            out.extend(own);
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The names of the placeholders.
    pub fn placeholders(&self) -> Vec<(&'static str, bool)> {
        let mut out = Vec::new();
        for r in &self.readings {
            for n in &r.roots {
                scope::walk(*n, &mut |n| {
                    out.extend(Some(n).filter(|n| n.kind() == Kind::Identifier).and_then(|n| placeholder(n.text())));
                    true
                });
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Every place with such code, in order; one can be inside another.
    pub fn find(&self, file: P<SourceFile>) -> Vec<Match> {
        let mut out: Vec<Match> = Vec::new();
        for r in &self.readings {
            let mut m = Matcher { pattern: r.parsed.file.text(), text: file.text(), found: Vec::new(), again: Vec::new(), names: Vec::new() };
            scope::walk(file.as_node(), &mut |n| {
                if r.roots.len() == 1 {
                    if n.kind() != Kind::ParenthesizedExpression && m.node(r.roots[0], n) {
                        out.push(m.taken(n, n));
                    } else if let Some(begin) = {
                        m.reset();
                        m.without_modifiers(r.roots[0], n)
                    } {
                        let mut found = m.taken(n, n);
                        found.range.start = begin;
                        out.push(found);
                    }
                    m.reset();
                }
                if r.roots.len() > 1 && (n.can_have_statements() || matches!(n.kind(), Kind::CaseClause | Kind::DefaultClause)) {
                    let all: Vec<Item> = n.statements().iter().map(|s| Item::Node(*s)).collect();
                    let wanted: Vec<Item> = r.roots.iter().map(|s| Item::Node(*s)).collect();
                    let mut from = 0;
                    while from < all.len() {
                        // The longest run, so that `$$$a` at an end takes what it can.
                        let end = (from + 1..=all.len()).rev().find(|&to| {
                            m.reset();
                            m.items(&wanted, &all[from..to], start(file.text(), n))
                        });
                        if let (Some(end), Item::Node(a)) = (end, &all[from])
                            && let Item::Node(b) = &all[end - 1]
                        {
                            out.push(m.taken(*a, *b));
                            from = end;
                        } else {
                            from += 1;
                        }
                        m.reset();
                    }
                }
                true
            });
        }
        out.sort_by_key(|m| (m.range.start, std::cmp::Reverse(m.range.end)));
        out.dedup_by_key(|m| m.range.clone());
        out
    }

    /// The placeholders where the pattern stands for a node like this one, with their places in the
    /// pattern, and what the pattern is there.
    pub fn at(&self, like: P<Node>) -> (Vec<Place>, P<Node>) {
        let is_type = |n: P<Node>| ast::is_type_node(n) && !ast::is_expression(n);
        let same = self.readings.iter().find(|r| r.roots[0].kind() == like.kind());
        let r = same.or_else(|| self.readings.iter().find(|r| is_type(r.roots[0]) == is_type(like))).unwrap_or(&self.readings[0]);
        let text = r.parsed.file.text();
        let mut out = Vec::new();
        for n in &r.roots {
            scope::walk(*n, &mut |n| {
                let Some((name, many)) = gap(text, n) else { return true };
                let end = start(text, n) + slice(text, n).trim_end_matches(';').trim_end().len();
                out.push(Place { name, many, range: start(text, n) - r.begin..end - r.begin, node: n });
                false
            });
        }
        (out, r.roots[0])
    }
}

/// A placeholder in a pattern.
pub struct Place {
    pub name: &'static str,
    pub many: bool,
    pub range: Range<usize>,
    pub node: P<Node>,
}

/// Whether a name in a pattern is one that code outside of it declares.
fn is_free(n: P<Node>) -> bool {
    let Some(p) = n.parent() else { return false };
    let member = match p.kind() {
        Kind::PropertyAccessExpression | Kind::PropertyAssignment | Kind::PropertySignature | Kind::MethodSignature | Kind::PropertyDeclaration | Kind::MethodDeclaration | Kind::GetAccessor | Kind::SetAccessor | Kind::EnumMember | Kind::JsxAttribute | Kind::MetaProperty => p.name() == Some(n),
        Kind::QualifiedName => p.as_qualified_name().right == n,
        Kind::VariableDeclaration | Kind::Parameter | Kind::FunctionDeclaration | Kind::FunctionExpression | Kind::ClassDeclaration | Kind::ClassExpression | Kind::InterfaceDeclaration | Kind::TypeAliasDeclaration | Kind::EnumDeclaration | Kind::TypeParameter | Kind::NamespaceImport | Kind::ImportClause => p.name() == Some(n),
        Kind::BindingElement | Kind::ImportSpecifier | Kind::ExportSpecifier | Kind::LabeledStatement | Kind::BreakStatement | Kind::ContinueStatement => true,
        Kind::JsxOpeningElement | Kind::JsxSelfClosingElement | Kind::JsxClosingElement => n.text().starts_with(char::is_lowercase),
        _ => false,
    };
    !member && placeholder(n.text()).is_none() && n.text() != "undefined" && !declared_above(n)
}

/// Whether the pattern itself declares a name.
fn declared_above(n: P<Node>) -> bool {
    let mut top = n;
    while let Some(p) = top.parent().filter(|p| p.kind() != Kind::SourceFile) {
        top = p;
    }
    let mut found = false;
    scope::walk(top.parent().unwrap_or(top), &mut |d| {
        let declares = matches!(d.kind(), Kind::VariableDeclaration | Kind::Parameter | Kind::BindingElement | Kind::FunctionDeclaration | Kind::ClassDeclaration | Kind::TypeParameter);
        found |= declares && d.name().is_some_and(|m| m.kind() == Kind::Identifier && m.text() == n.text());
        !found
    });
    found
}

/// Code like the pattern.
#[derive(Clone)]
pub struct Match {
    pub range: Range<usize>,
    /// What it is; the first statement of several.
    pub node: P<Node>,
    pub captures: Vec<Capture>,
    /// The names of the pattern where they stand in the code.
    pub names: Vec<P<Node>>,
}

#[derive(Clone)]
pub struct Capture {
    pub name: &'static str,
    pub nodes: Vec<P<Node>>,
    pub range: Range<usize>,
    /// Where the pattern has the same name again.
    pub again: Vec<Range<usize>>,
}

/// A part of a node: a node below it, or the symbols and words between two.
#[derive(Clone)]
enum Item {
    Node(P<Node>),
    /// With the place where they end.
    Words(String, usize),
}

struct Matcher {
    pattern: &'static str,
    text: &'static str,
    found: Vec<Capture>,
    again: Vec<(&'static str, Range<usize>)>,
    names: Vec<P<Node>>,
}

/// What stands between nodes, without what does not matter.
pub fn words(text: &str, arrow: bool) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if rest.starts_with("//") {
            rest = rest.find('\n').map_or("", |i| &rest[i..]);
            continue;
        }
        if rest.starts_with("/*") {
            rest = rest.find("*/").map_or("", |i| &rest[i + 2..]);
            continue;
        }
        // Nodes next to each other tell enough about `,` and `;`. `(a) => b` is `a => b`.
        if !(c.is_whitespace() || matches!(c, ',' | ';') || arrow && matches!(c, '(' | ')')) {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn items(text: &'static str, n: P<Node>) -> Vec<Item> {
    let mut out = Vec::new();
    let mut from = start(text, n);
    let arrow = n.kind() == Kind::ArrowFunction;
    let between = |out: &mut Vec<Item>, a: usize, b: usize| {
        let w = if a < b { words(&text[a..b], arrow) } else { String::new() };
        if !w.is_empty() {
            out.push(Item::Words(w, a + text[a..b].trim_end().len()));
        }
    };
    for c in n.iter_children() {
        if c.flags().intersects(NodeFlags::Reparsed) || c.kind() == Kind::EmptyStatement {
            continue;
        }
        if c.kind() == Kind::JsxText && text[offset(c.pos())..offset(c.end())].trim().is_empty() {
            from = offset(c.end());
            continue;
        }
        between(&mut out, from, start(text, c));
        // `async` is no parameter.
        out.push(if ast::is_modifier(c) { Item::Words(slice(text, c).to_owned(), offset(c.end())) } else { Item::Node(c) });
        from = offset(c.end());
    }
    between(&mut out, from, offset(n.end()));
    out
}

/// What a node of a pattern stands for, when it is nothing but a placeholder.
fn gap(pattern: &'static str, p: P<Node>) -> Option<(&'static str, bool)> {
    let text = slice(pattern, p);
    // `{$$$a}` between tags.
    if p.kind() == Kind::JsxExpression {
        return placeholder(text.strip_prefix('{')?.strip_suffix('}')?.trim()).filter(|g| g.1);
    }
    placeholder(text)
}

impl Matcher {
    fn reset(&mut self) {
        self.found.clear();
        self.again.clear();
        self.names.clear();
    }

    fn taken(&mut self, first: P<Node>, last: P<Node>) -> Match {
        let range = start(self.text, first)..offset(last.end());
        let mut captures = std::mem::take(&mut self.found);
        for (name, r) in self.again.drain(..) {
            captures.iter_mut().filter(|c| c.name == name).for_each(|c| c.again.push(r.clone()));
        }
        Match { range, node: first, captures, names: std::mem::take(&mut self.names) }
    }

    fn capture(&mut self, name: &'static str, nodes: &[P<Node>], at: usize) -> bool {
        let range = match (nodes.first(), nodes.last()) {
            // Attributes that a tag does not have end before they start.
            (Some(a), Some(b)) => start(self.text, *a).min(offset(b.end()))..offset(b.end()),
            _ => at..at,
        };
        if let Some(known) = self.found.iter().position(|c| c.name == name) {
            // The same name stands for the same code.
            let old = &self.found[known].nodes;
            let same = old.len() == nodes.len() && old.iter().zip(nodes).all(|(a, b)| self.same(*a, *b));
            self.again.extend(same.then_some((name, range)));
            return same;
        }
        self.found.push(Capture { name, nodes: nodes.to_vec(), range, again: Vec::new() });
        true
    }

    fn same(&self, a: P<Node>, b: P<Node>) -> bool {
        // As a pattern without placeholders; names with `$` are names here.
        let (a, b) = (ast::skip_parentheses(a), ast::skip_parentheses(b));
        if let Some(same) = leaf(self.text, a, self.text, b) {
            return same;
        }
        let (x, y) = (items(self.text, a), items(self.text, b));
        a.kind() == b.kind()
            && x.len() == y.len()
            && x.iter().zip(&y).all(|p| match p {
                (Item::Node(a), Item::Node(b)) => self.same(*a, *b),
                (Item::Words(a, _), Item::Words(b, _)) => a == b,
                _ => false,
            })
    }

    fn node(&mut self, p: P<Node>, n: P<Node>) -> bool {
        if let Some((name, many)) = gap(self.pattern, p) {
            return !many && n.kind() != Kind::SpreadElement && self.capture(name, &[n], 0);
        }
        let (p, n) = (ast::skip_parentheses(p), ast::skip_parentheses(n));
        if let Some(same) = leaf(self.pattern, p, self.text, n) {
            if same && p.kind() == Kind::Identifier && is_free(p) {
                self.names.push(n);
            }
            return same;
        }
        if p.kind() != n.kind() {
            return false;
        }
        let (wanted, there) = (items(self.pattern, p), items(self.text, n));
        self.items(&wanted, &there, start(self.text, n))
    }

    /// `class A {}` also stands for `export class A {}`. Gives the place behind such words.
    fn without_modifiers(&mut self, p: P<Node>, n: P<Node>) -> Option<usize> {
        if p.kind() != n.kind() || p.modifiers().is_some() || !(ast::is_statement(n) || ast::is_class_element(n)) {
            return None;
        }
        let modifiers = n.modifiers()?.nodes();
        let apart = |m: &P<Node>| !matches!(m.kind(), Kind::AsyncKeyword | Kind::ConstKeyword | Kind::AbstractKeyword | Kind::Decorator);
        if !modifiers.iter().all(apart) {
            return None;
        }
        let there: Vec<Item> = items(self.text, n).into_iter().skip(modifiers.len()).collect();
        let begin = tsrs_scanner::skip_trivia(self.text, offset(modifiers.last()?.end()) as u32) as usize;
        self.items(&items(self.pattern, p), &there, begin).then_some(begin)
    }

    /// `at` is the end of what was looked at before.
    fn items(&mut self, wanted: &[Item], there: &[Item], at: usize) -> bool {
        let Some((first, rest)) = wanted.split_first() else { return there.is_empty() };
        let kept = (self.found.len(), self.names.len(), self.again.len());
        if let Item::Node(p) = first
            && let Some((name, true)) = gap(self.pattern, *p)
        {
            let most = there.iter().take_while(|i| matches!(i, Item::Node(_))).count();
            for n in (0..=most).rev() {
                let nodes: Vec<P<Node>> = there[..n].iter().filter_map(|i| if let Item::Node(n) = i { Some(*n) } else { None }).collect();
                let end = nodes.last().map_or(at, |n| offset(n.end()));
                if self.capture(name, &nodes, at) && self.items(rest, &there[n..], end) {
                    return true;
                }
                self.found.truncate(kept.0);
                self.names.truncate(kept.1);
                self.again.truncate(kept.2);
            }
            return false;
        }
        let Some((n, others)) = there.split_first() else { return false };
        let same = match (first, n) {
            (Item::Node(p), Item::Node(n)) => self.node(*p, *n),
            // `(` and `)` around nothing are one item: `f()`, where the pattern has `f($$$a)`.
            (Item::Words(a, _), Item::Words(b, end)) if a != b && b.starts_with(a.as_str()) => {
                let after = end - (b.len() - a.len());
                let there: Vec<Item> = [Item::Words(b[a.len()..].to_owned(), *end)].into_iter().chain(others.iter().cloned()).collect();
                let only_many = matches!(rest.first(), Some(Item::Node(p)) if gap(self.pattern, *p).is_some_and(|g| g.1));
                return only_many && self.items(rest, &there, after);
            }
            (Item::Words(a, _), Item::Words(b, _)) => a == b,
            _ => false,
        };
        let end = match n {
            Item::Node(n) => offset(n.end()),
            Item::Words(_, end) => *end,
        };
        if same && self.items(rest, others, end) {
            return true;
        }
        self.found.truncate(kept.0);
        self.names.truncate(kept.1);
        self.again.truncate(kept.2);
        false
    }
}

/// Whether two nodes that have nothing below them are the same; `None` when one has.
fn leaf(p_text: &'static str, p: P<Node>, text: &'static str, n: P<Node>) -> Option<bool> {
    let is_text = |n: P<Node>| matches!(n.kind(), Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral);
    if is_text(p) || is_text(n) {
        return Some(is_text(p) && is_text(n) && p.text() == n.text());
    }
    if p.kind() == Kind::Identifier || n.kind() == Kind::Identifier {
        return Some(p.kind() == n.kind() && p.text() == n.text());
    }
    if p.kind() != n.kind() {
        return Some(false);
    }
    match p.kind() {
        Kind::NumericLiteral | Kind::BigIntLiteral => Some(p.text() == n.text()),
        Kind::JsxText => Some(slice(p_text, p).split_whitespace().eq(slice(text, n).split_whitespace())),
        _ if p.iter_children().is_empty() && n.iter_children().is_empty() => Some(words(slice(p_text, p), false) == words(slice(text, n), false) || slice(p_text, p) == slice(text, n)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(pattern: &str, code: &str) -> Vec<String> {
        let parsed = Parsed::of("/a.tsx", code, ScriptKind::TSX);
        let found = Pattern::read(pattern).unwrap().find(parsed.file);
        let out = found.iter().map(|m| {
            let captures: Vec<String> = m.captures.iter().map(|c| format!("{}={}", c.name, &code[c.range.clone()])).collect();
            format!("{} [{}]", &code[m.range.clone()], captures.join("; "))
        });
        out.collect()
    }

    #[test]
    fn code_is_found_by_its_shape() {
        assert_eq!(find("$a.b($c)", "x.y.b(1); b(2); q.b(1, 2); q.b(...r)"), ["x.y.b(1) [a=x.y; c=1]"]);
        assert_eq!(find("f($$$a)", "f(); f(1, /* c */ 2); f(\n  ...x,\n)"), ["f() [a=]", "f(1, /* c */ 2) [a=1, /* c */ 2]", "f(\n  ...x,\n) [a=...x]"]);
        assert_eq!(find("f($a, $$$b)", "f(); f(1); f(1, 2, 3)"), ["f(1) [a=1; b=]", "f(1, 2, 3) [a=1; b=2, 3]"]);
        assert_eq!(find("$a == $a", "x.y == x . y; x == y"), ["x.y == x . y [a=x.y]"]);
        assert_eq!(find("!$a", "-b; !b; !(b || c)"), ["!b [a=b]", "!(b || c) [a=(b || c)]"]);
        assert_eq!(find("f('a')", "f(\"a\"); f(`a`); f('b')"), ["f(\"a\") []", "f(`a`) []"]);
        assert_eq!(find("x => $b", "((x) => 1); (x => { y })"), ["(x) => 1 [b=1]", "x => { y } [b={ y }]"]);
        assert_eq!(find("$f(null)", "a(null); a(undefined)"), ["a(null) [f=a]"]);
        assert_eq!(find("a - $b", "a - 1 - 2; a + 1"), ["a - 1 [b=1]"]);
    }

    #[test]
    fn statements_types_and_members_are_found() {
        assert_eq!(find("const $a = require($b);", "const x = require('y')\nlet z = require('y'); const { q } = require('r');"), ["const x = require('y') [a=x; b='y']", "const { q } = require('r'); [a={ q }; b='r']"]);
        assert_eq!(find("if ($a) { $$$b }", "if (x) { y; z } if (x) {} if (x) y; if (x) { y } else {}"), ["if (x) { y; z } [a=x; b=y; z]", "if (x) {} [a=x; b=]"]);
        assert_eq!(find("$a.lock(); $$$b; $a.free();", "x.lock();\ny();\nz();\nx.free();\nx.lock(); q.free();"), ["x.lock();\ny();\nz();\nx.free(); [a=x; b=y();\nz();]"]);
        assert_eq!(find("Array<$t>", "let a: Array<string>; let b: string[]; new Array<number>()"), ["Array<string> [t=string]"]);
        assert_eq!(find("$t | null", "let a: string | null; a = b | null;"), ["string | null [t=string]", "b | null [t=b]"]);
        assert_eq!(find("get $a() { $$$b }", "class A { get x() { return 1 } y() {} }"), ["get x() { return 1 } [a=x; b=return 1]"]);
        assert_eq!(find("{ a: $x }", "f({ a: 1, }); f({ a: 1, b: 2 })"), ["{ a: 1, } [x=1]"]);
        assert_eq!(find("<A x={$x}>{$$$c}</A>", "<A x={1}>\n  <b />\n  text\n</A>"), ["<A x={1}>\n  <b />\n  text\n</A> [x=1; c=<b />\n  text\n]"]);
        assert_eq!(find("class $a {}", "export default class B {} class C {}"), ["class B {} [a=B]", "class C {} [a=C]"]);
        assert_eq!(find("`${$a}`", "`${x}`; `a${x}`; `x`"), ["`${x}` [a=x]"]);
        assert!(Pattern::read("$a").is_err_and(|e| e.contains("everything")));
        assert!(Pattern::read("a +").is_err_and(|e| e.contains("no expression")));
        assert_eq!(Pattern::read("isEmpty($a.b, x => x + y)").unwrap().names(), ["isEmpty", "y"]);
    }
}
