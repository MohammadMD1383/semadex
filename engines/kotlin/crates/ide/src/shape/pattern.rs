//! semadex: code with gaps, such as `$a.size == 0` or `foo($$$rest)`, and
//! where a file has code like it. The trees of both are compared, so
//! layout, comments and parentheses that change nothing don't matter.

use std::cmp::Reverse;
use std::sync::Arc;

use syntax::{Language, Parse, SyntaxNode, TextRange};

/// `$a` and `$$$a` as Kotlin can parse them.
const ONE: &str = "__one_";
const MANY: &str = "__many_";
/// Fills a parameter, entry or member that is a gap as a whole.
const FILLER: &str = "__filler";

/// What a gap may have to look like where a name alone can't stand: a
/// parameter, a `when` entry, a member of a class.
const FORMS: [(&str, &str); 4] = [
    ("", ""),
    ("", ": __filler"),
    ("", " -> __filler"),
    ("val ", ": __filler"),
];

/// So many gaps are tried in all their forms.
const TRIED_GAPS: usize = 4;

fn placeholder(text: &str) -> Option<(&str, bool)> {
    let one = text.strip_prefix(ONE).map(|name| (name, false));
    one.or_else(|| text.strip_prefix(MANY).map(|name| (name, true)))
}

/// A pattern cut at its gaps.
struct Pieces {
    /// The text before each gap.
    before: Vec<String>,
    gaps: Vec<(String, bool)>,
    after: String,
}

impl Pieces {
    /// In a string `$a` stays what it is in Kotlin; `${$a}` has a gap.
    fn of(text: &str) -> Pieces {
        #[derive(PartialEq)]
        enum In {
            Code,
            Text,
            Raw,
        }
        let mut pieces = Pieces {
            before: Vec::new(),
            gaps: Vec::new(),
            after: String::new(),
        };
        let mut open = vec![In::Code];
        let mut current = String::new();
        let mut at = 0;
        while let Some(char) = text[at..].chars().next() {
            let rest = &text[at..];
            let place = open.last().unwrap_or(&In::Code);
            let mut length = char.len_utf8();
            if *place == In::Code {
                let (name, many) = match rest.strip_prefix("$$$") {
                    Some(name) => (name, true),
                    None => (rest.strip_prefix('$').unwrap_or_default(), false),
                };
                let end = name
                    .find(|char: char| !char.is_alphanumeric() && char != '_')
                    .unwrap_or(name.len());
                if end > 0 {
                    pieces.before.push(std::mem::take(&mut current));
                    pieces.gaps.push((name[..end].to_owned(), many));
                    at += rest.len() - name.len() + end;
                    continue;
                }
                match char {
                    '"' if rest.starts_with("\"\"\"") => {
                        open.push(In::Raw);
                        length = 3;
                    }
                    '"' => open.push(In::Text),
                    '{' => open.push(In::Code),
                    '}' if open.len() > 1 => _ = open.pop(),
                    '\'' => {
                        // `'$'` and `'"'` are characters.
                        let end = rest[1..].find('\'').map_or(1, |end| end + 2);
                        let is_escape = rest.starts_with("'\\'");
                        length = if is_escape { rest.len().min(4) } else { end };
                    }
                    _ => {}
                }
            } else if rest.starts_with("${") {
                open.push(In::Code);
                length = 2;
            } else if *place == In::Raw && rest.starts_with("\"\"\"") {
                open.pop();
                length = 3;
            } else if *place == In::Text && char == '\\' {
                length += rest[1..].chars().next().map_or(0, char::len_utf8);
            } else if *place == In::Text && char == '"' {
                open.pop();
            }
            current.push_str(&rest[..length]);
            at += length;
        }
        pieces.after = current;
        pieces
    }

    /// The text with the gaps in the given forms.
    fn with(&self, forms: &[usize]) -> String {
        let mut text = String::new();
        for ((before, (name, many)), form) in self.before.iter().zip(&self.gaps).zip(forms) {
            let (start, end) = FORMS[*form];
            let kind = if *many { MANY } else { ONE };
            text += &format!("{before}{start}{kind}{name}{end}");
        }
        text + &self.after
    }

    /// Every choice of forms, those that change least first.
    fn choices(&self) -> Vec<Vec<usize>> {
        let mut choices: Vec<Vec<usize>> = vec![Vec::new()];
        for at in 0..self.gaps.len() {
            let forms = if at < TRIED_GAPS { FORMS.len() } else { 1 };
            let with_one_more = |choice: &Vec<usize>| {
                let choice = choice.clone();
                (0..forms).map(move |form| [choice.clone(), vec![form]].concat())
            };
            choices = choices.iter().flat_map(with_one_more).collect();
        }
        choices.sort_by_key(|choice| choice.iter().filter(|form| **form > 0).count());
        choices
    }
}

/// One way to read a pattern.
pub(super) struct Reading {
    /// The pattern as it was parsed.
    pub(super) text: String,
    parse: Parse,
    place: usize,
}

/// What a text can be: what stands before it and after it then. The second
/// is only for what can't start a statement.
const PLACES: [(&str, &str); 5] = [
    ("fun s() {\n", "\n}"),
    ("val s = ", "\n"),
    ("val s: ", "\n"),
    ("class S {\n", "\n}"),
    ("", "\nclass S"),
];

impl Reading {
    fn of(pieces: &Pieces, place: usize) -> Option<Reading> {
        let (before, after) = PLACES[place];
        pieces.choices().iter().find_map(|forms| {
            let text = pieces.with(forms);
            let whole: Arc<str> = format!("{before}{text}{after}").into();
            let reading = Reading {
                parse: syntax::parse(whole, Language::Kotlin),
                text,
                place,
            };
            let roots = reading.roots();
            let is_whole = reading
                .place(trimmed(reading.source(), *roots.first()?))
                .start
                == 0
                && reading.place(trimmed(reading.source(), *roots.last()?)).end as usize
                    == reading.text.len();
            let is_one = place == 0 || roots.len() == 1;
            let is_right = is_whole && is_one && reading.parse.errors().is_empty();
            is_right.then_some(reading)
        })
    }

    /// One node, or several statements in a row.
    pub(super) fn roots(&self) -> Vec<SyntaxNode<'_>> {
        let find =
            |kind: &str| syntax::descendants(self.parse.root()).find(|node| node.kind() == kind);
        fn below(node: Option<SyntaxNode<'_>>) -> Vec<SyntaxNode<'_>> {
            node.map(|node| syntax::named_children(node).collect())
                .unwrap_or_default()
        }
        let roots = match self.place {
            0 => below(find("statements")),
            1 => below(find("property_declaration"))
                .into_iter()
                .skip_while(|node| node.kind() != "variable_declaration")
                .skip(1)
                .collect(),
            2 => below(find("variable_declaration"))
                .into_iter()
                .skip(1)
                .collect(),
            3 => below(find("class_body")),
            _ => below(find("modifiers")),
        };
        roots.into_iter().map(without_parentheses).collect()
    }

    /// The text that was parsed.
    pub(super) fn source(&self) -> &str {
        self.parse.text()
    }

    /// Where something is in the text of the pattern.
    pub(super) fn place(&self, range: TextRange) -> TextRange {
        let begin = PLACES[self.place].0.len();
        TextRange::new(
            (range.start as usize).saturating_sub(begin),
            (range.end as usize).saturating_sub(begin),
        )
    }

    /// The gaps in order.
    pub(super) fn gaps(&self) -> Vec<Gap<'_>> {
        fn walk<'r>(reading: &'r Reading, node: SyntaxNode<'r>, found: &mut Vec<Gap<'r>>) {
            if let Some((name, _)) = gap(reading.source(), node) {
                found.push(Gap {
                    name,
                    range: reading.place(trimmed(reading.source(), node)),
                    node,
                });
                return;
            }
            for child in syntax::named_children(node) {
                walk(reading, child, found);
            }
        }
        let mut found = Vec::new();
        for root in self.roots() {
            walk(self, root, &mut found);
        }
        found
    }
}

/// A gap in a pattern, as it stands in the text.
pub(super) struct Gap<'r> {
    pub(super) name: String,
    pub(super) range: TextRange,
    pub(super) node: SyntaxNode<'r>,
}

/// What code is, as far as something else can stand there.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub(super) enum Sort {
    /// Expressions, statements and declarations.
    Code,
    Type,
    Annotation,
}

pub(super) fn sort_of(node: SyntaxNode<'_>) -> Sort {
    if is_type(node) {
        Sort::Type
    } else if node.kind() == "annotation" {
        Sort::Annotation
    } else {
        Sort::Code
    }
}

fn is_type(node: SyntaxNode<'_>) -> bool {
    matches!(
        node.kind(),
        "user_type"
            | "nullable_type"
            | "function_type"
            | "not_nullable_type"
            | "parenthesized_type"
    )
}

pub(super) fn is_expression(node: SyntaxNode<'_>) -> bool {
    let kind = node.kind();
    matches!(
        kind,
        "simple_identifier" | "callable_reference" | "object_literal" | "anonymous_function"
    ) || kind.ends_with("_literal")
        || kind.ends_with("_expression")
            && !matches!(
                kind,
                "directly_assignable_expression" | "interpolated_expression"
            )
}

/// Whether a statement can stand in the place of the node.
pub(super) fn is_statement(node: SyntaxNode<'_>) -> bool {
    let parent = node.parent().map(|parent| parent.kind());
    matches!(
        parent,
        Some("statements" | "source_file" | "control_structure_body" | "class_body")
    )
}

pub(super) fn without_parentheses(mut node: SyntaxNode<'_>) -> SyntaxNode<'_> {
    while node.kind() == "parenthesized_expression" {
        let Some(inner) = syntax::named_children(node).next() else {
            break;
        };
        node = inner;
    }
    node
}

pub(crate) struct Pattern {
    pub(super) readings: Vec<Reading>,
    /// Words that stand in every file with such code.
    words: Vec<String>,
    placeholders: Vec<(String, bool)>,
}

impl Pattern {
    pub(super) fn read(text: &str) -> Result<Pattern, String> {
        let pattern = Pattern::read_any(text)?;
        let is_gap = |reading: &Reading| {
            let mut roots = reading.roots().into_iter();
            roots.all(|root| gap(reading.source(), root).is_some())
        };
        if pattern.readings.iter().any(is_gap) {
            return Err(format!("`{text}` would match everything"));
        }
        Ok(pattern)
    }

    /// The same, where a gap alone is fine.
    pub(super) fn read_any(text: &str) -> Result<Pattern, String> {
        let pieces = Pieces::of(text.trim());
        let mut readings: Vec<Reading> = Vec::new();
        for place in 0..PLACES.len() {
            // What is code or a type is nothing else.
            if place != 2 && !readings.is_empty() {
                continue;
            }
            readings.extend(Reading::of(&pieces, place));
        }
        if readings.is_empty() {
            return Err(format!(
                "`{text}` is no expression, statement, type, annotation or member of a class"
            ));
        }
        let words = readings.iter().map(|reading| {
            let source = reading.source();
            let roots = reading.roots().into_iter();
            let words = roots
                .flat_map(syntax::descendants)
                .filter(|node| is_identifier(*node))
                .map(|node| (node, name_text(source, node)))
                .filter(|(_, word)| placeholder(word).is_none() && *word != FILLER)
                .filter(|(node, _)| !is_qualifier(source, *node));
            words.map(|(_, word)| word.to_owned()).collect()
        });
        let both = |all: Vec<String>, own: Vec<String>| {
            all.into_iter().filter(|word| own.contains(word)).collect()
        };
        let words = words.reduce(both).unwrap_or_default();
        let mut placeholders = pieces.gaps;
        placeholders.sort();
        placeholders.dedup();
        Ok(Pattern {
            readings,
            words,
            placeholders,
        })
    }

    /// Whether a file can have such code at all.
    pub(super) fn may_be_in(&self, text: &str) -> bool {
        self.words.iter().all(|word| text.contains(word.as_str()))
    }

    pub(super) fn placeholders(&self) -> &[(String, bool)] {
        &self.placeholders
    }

    /// Every place with such code, in order; one can be inside another.
    pub(super) fn find<'t>(&self, text: &'t str, root: SyntaxNode<'t>) -> Vec<Match<'t>> {
        let mut found: Vec<Match<'t>> = Vec::new();
        for reading in &self.readings {
            let roots = reading.roots();
            let new = || Matcher {
                pattern: reading.source(),
                text,
                captures: Vec::new(),
                names: Vec::new(),
            };
            for node in syntax::descendants(root) {
                if node.has_error() || !node.is_named() || node.is_extra() {
                    continue;
                }
                if let [wanted] = roots[..] {
                    let is_part = is_identifier(node)
                        && (node.kind() == "type_identifier" || !stands_alone(text, node));
                    let is_other = is_part
                        || node.kind() == "parenthesized_expression"
                        || sort_of(wanted) != sort_of(node);
                    if !is_other {
                        found.extend(new().one(wanted, node));
                    }
                } else if matches!(node.kind(), "statements" | "source_file") {
                    found.extend(Matcher::runs(new, &roots, node));
                }
            }
        }
        found.sort_by_key(|found| (found.range.start, Reverse(found.range.end)));
        found.dedup_by_key(|found| found.range);
        found
    }

    /// The reading that takes the place of `like`.
    pub(super) fn reading_for(&self, like: SyntaxNode<'_>) -> Option<&Reading> {
        let is_for = |reading: &&Reading| {
            let root = reading.roots().first().copied();
            root.is_some_and(|root| sort_of(root) == sort_of(like))
        };
        self.readings.iter().find(is_for)
    }
}

/// The smallest parts of the node but for comments.
pub(super) fn leaves(node: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    syntax::descendants_pruned(node, |node| node.is_extra())
        .filter(|node| node.child_count() == 0 && !node.is_extra() && !node.byte_range().is_empty())
}

pub(super) fn is_identifier(node: SyntaxNode<'_>) -> bool {
    matches!(
        node.kind(),
        "simple_identifier" | "type_identifier" | "interpolated_identifier"
    )
}

/// A name without its backticks.
pub(super) fn name_text<'t>(text: &'t str, node: SyntaxNode<'_>) -> &'t str {
    text[node.byte_range()].trim_matches('`')
}

/// The range of the node without space at its ends.
pub(super) fn trimmed(text: &str, node: SyntaxNode<'_>) -> TextRange {
    let own = &text[node.byte_range()];
    let start = node.start_byte() + own.len() - own.trim_start().len();
    TextRange::new(start, start + own.trim().len())
}

/// The placeholder that a node of a pattern is.
pub(super) fn gap(source: &str, node: SyntaxNode<'_>) -> Option<(String, bool)> {
    let mut found = None;
    let mut count = 0;
    let mut is_filled = false;
    for leaf in leaves(node) {
        count += 1;
        let text = &source[leaf.byte_range()];
        match placeholder(text) {
            Some(own) if found.is_none() => found = Some(own),
            Some(_) => return None,
            None if text == FILLER => is_filled = true,
            None if matches!(text, ":" | "->" | "val") => {}
            None => return None,
        }
    }
    let (name, many) = found?;
    let is_whole = match count {
        1 => {
            many || node.child_count() == 0
                || matches!(node.kind(), "user_type" | "directly_assignable_expression")
        }
        _ => is_filled,
    };
    is_whole.then(|| (name.to_owned(), many))
}

/// A class that is written with or without its package.
struct Mention<'t> {
    class: SyntaxNode<'t>,
    package: Option<String>,
    /// `<String>`
    arguments: Option<SyntaxNode<'t>>,
}

/// `a.b.C` as its names.
fn dotted<'t>(text: &str, node: SyntaxNode<'t>) -> Option<Vec<SyntaxNode<'t>>> {
    let is_path = matches!(
        node.kind(),
        "simple_identifier" | "type_identifier" | "navigation_expression" | "user_type"
    );
    if !is_path {
        return None;
    }
    let arguments = last_child(node).filter(|last| last.kind() == "type_arguments");
    let end = arguments.map_or(node.end_byte(), |list| list.start_byte());
    let mut names = Vec::new();
    for leaf in leaves(node).filter(|leaf| leaf.end_byte() <= end) {
        match leaf.kind() {
            "simple_identifier" | "type_identifier" => names.push(leaf),
            _ if &text[leaf.byte_range()] == "." => {}
            _ => return None,
        }
    }
    Some(names)
}

fn last_child(node: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    syntax::named_children(node).last()
}

fn is_class_name(name: &str) -> bool {
    name.starts_with(char::is_uppercase)
}

fn joined(text: &str, names: &[SyntaxNode<'_>]) -> Option<String> {
    let names: Vec<&str> = names.iter().map(|name| name_text(text, *name)).collect();
    (!names.is_empty()).then(|| names.join("."))
}

fn class_mention<'t>(text: &str, node: SyntaxNode<'t>) -> Option<Mention<'t>> {
    let mut names = dotted(text, node)?;
    let class = names.pop()?;
    let is_upper = |name: &SyntaxNode<'_>| is_class_name(name_text(text, *name));
    if !is_upper(&class) || names.iter().any(is_upper) {
        return None;
    }
    Some(Mention {
        class,
        package: joined(text, &names),
        arguments: last_child(node).filter(|last| last.kind() == "type_arguments"),
    })
}

/// Whether a name of a pattern is part of a package or stands before `.` in
/// what code may import: `Shop` of `Shop.open()`.
fn is_qualifier(source: &str, name: SyntaxNode<'_>) -> bool {
    let above = std::iter::successors(name.parent(), |node| node.parent());
    let paths = above
        .take_while(|node| {
            matches!(
                node.kind(),
                "navigation_expression" | "navigation_suffix" | "user_type"
            )
        })
        .filter_map(|node| dotted(source, node));
    paths
        .filter(|names| names.iter().any(|part| part.id() == name.id()))
        .any(|names| names.last().is_some_and(|last| last.id() != name.id()))
}

/// A name of new code that something has to declare.
pub(super) struct Needed {
    pub(super) name: String,
    pub(super) is_type: bool,
}

/// The names that a pattern uses and doesn't declare. A class with its
/// package needs nothing.
pub(super) fn needed(source: &str, root: SyntaxNode<'_>) -> Vec<Needed> {
    let mut found = Vec::new();
    for node in syntax::descendants(root) {
        if !is_identifier(node) || !is_free(source, node) {
            continue;
        }
        let name = name_text(source, node);
        // `java` of `java.util.List`.
        let is_package = is_qualifier(source, node) && !is_class_name(name);
        if placeholder(name).is_none() && !is_package {
            found.push(Needed {
                name: name.to_owned(),
                is_type: node.kind() == "type_identifier",
            });
        }
    }
    found
}

/// Whether a name of a pattern means something that is declared outside of
/// it, and isn't a member of what stands before it.
fn is_free(source: &str, name: SyntaxNode<'_>) -> bool {
    stands_alone(source, name) && !is_declared(source, name)
}

/// Whether a name declares nothing and isn't a member of what stands before
/// it.
fn stands_alone(source: &str, name: SyntaxNode<'_>) -> bool {
    let Some(parent) = name.parent() else {
        return false;
    };
    let first = syntax::named_children(parent).next();
    let is_first = first.is_some_and(|first| first.id() == name.id());
    let may_be = match parent.kind() {
        "navigation_suffix"
        | "variable_declaration"
        | "parameter"
        | "class_parameter"
        | "function_declaration"
        | "class_declaration"
        | "object_declaration"
        | "type_alias"
        | "type_parameter"
        | "enum_entry"
        | "label"
        | "import_header"
        | "identifier"
        | "parameter_with_optional_type"
        | "companion_object" => false,
        "value_argument" => !(is_first && syntax::has_token(parent, "=")),
        "infix_expression" => {
            is_first || last_child(parent).is_some_and(|last| last.id() == name.id())
        }
        "user_type" | "callable_reference" | "navigation_expression" => is_first,
        _ => true,
    };
    may_be && !matches!(name_text(source, name), "it" | "field" | FILLER)
}

/// Whether the pattern itself declares the name.
fn is_declared(source: &str, name: SyntaxNode<'_>) -> bool {
    let text = name_text(source, name);
    let top = std::iter::successors(Some(name), |node| node.parent()).last();
    let declares = |node: SyntaxNode<'_>| {
        let is_declared = matches!(
            node.parent().map(|parent| parent.kind()),
            Some(
                "variable_declaration"
                    | "parameter"
                    | "class_parameter"
                    | "function_declaration"
                    | "class_declaration"
                    | "object_declaration"
                    | "type_parameter"
            )
        );
        is_identifier(node)
            && is_declared
            && node.prev_named_sibling().is_none_or(|before| {
                matches!(
                    before.kind(),
                    "modifiers" | "type_parameters" | "binding_pattern_kind"
                )
            })
            && name_text(source, node) == text
    };
    top.is_some_and(|top| syntax::descendants(top).any(declares))
}

/// Code like the pattern.
#[derive(Clone)]
pub(super) struct Match<'t> {
    pub(super) range: TextRange,
    /// What it is; the first statement of several.
    pub(super) node: SyntaxNode<'t>,
    pub(super) captures: Vec<Capture<'t>>,
    pub(super) names: Vec<Named<'t>>,
}

impl<'t> Match<'t> {
    pub(super) fn capture(&self, name: &str) -> Option<&Capture<'t>> {
        self.captures.iter().find(|capture| capture.name == name)
    }
}

/// A name of the pattern that means something declared elsewhere.
#[derive(Clone)]
pub(super) struct Named<'t> {
    pub(super) name: String,
    /// The package that the pattern gives it.
    pub(super) package: Option<String>,
    /// Set where the code has only a member of the class that the pattern
    /// names.
    pub(super) is_member: bool,
    /// Where it stands in the code.
    pub(super) at: SyntaxNode<'t>,
}

#[derive(Clone)]
pub(super) struct Capture<'t> {
    pub(super) name: String,
    pub(super) nodes: Vec<SyntaxNode<'t>>,
    pub(super) range: TextRange,
    /// The lambda after the parentheses, which is one more argument.
    pub(super) lambda: Option<SyntaxNode<'t>>,
    /// Where the pattern has the same name again.
    pub(super) again: Vec<TextRange>,
}

struct Matcher<'p, 't> {
    pattern: &'p str,
    text: &'t str,
    captures: Vec<Capture<'t>>,
    names: Vec<Named<'t>>,
}

/// The parts of a node that count.
fn items(node: SyntaxNode<'_>) -> Vec<SyntaxNode<'_>> {
    let mut found = Vec::new();
    for child in syntax::children(node) {
        if child.is_extra() || matches!(child.kind(), "," | ";") || child.byte_range().is_empty() {
            continue;
        }
        // An empty body has none.
        if child.kind() == "statements" {
            found.extend(items(child));
        } else {
            found.push(child);
        }
    }
    found
}

impl<'p, 't> Matcher<'p, 't> {
    fn one(mut self, wanted: SyntaxNode<'p>, node: SyntaxNode<'t>) -> Option<Match<'t>> {
        let whole = trimmed(self.text, node);
        if self.node(wanted, node) {
            return Some(self.taken(node, whole));
        }
        // `private` and `@Test` may be left out.
        let (own, all) = (items(wanted), items(node));
        let has_modifiers = |items: &[SyntaxNode<'_>]| {
            items
                .first()
                .is_some_and(|first| first.kind() == "modifiers")
        };
        if wanted.kind() != node.kind() || !has_modifiers(&all) || has_modifiers(&own) {
            return None;
        }
        self.captures.clear();
        self.names.clear();
        let range = TextRange::new(all.get(1)?.start_byte(), whole.end as usize);
        let is_same = self.items(&own, &all[1..], range);
        is_same.then(|| self.taken(node, range))
    }

    /// The runs of statements below `node`, each as long as it can be.
    fn runs(
        new: impl Fn() -> Matcher<'p, 't>,
        wanted: &[SyntaxNode<'p>],
        node: SyntaxNode<'t>,
    ) -> Vec<Match<'t>> {
        let all: Vec<SyntaxNode<'t>> = syntax::named_children(node).collect();
        let mut found = Vec::new();
        let mut from = 0;
        while from < all.len() {
            let run = (from + 1..=all.len()).rev().find_map(|to| {
                let mut matcher = new();
                let start = trimmed(matcher.text, all[from]).start;
                let end = trimmed(matcher.text, all[to - 1]).end;
                let range = TextRange { start, end };
                let is_same = matcher.items(wanted, &all[from..to], range);
                is_same.then(|| (to, matcher.taken(all[from], range)))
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

    fn taken(self, node: SyntaxNode<'t>, range: TextRange) -> Match<'t> {
        Match {
            range,
            node,
            captures: self.captures,
            names: self.names,
        }
    }

    fn node(&mut self, wanted: SyntaxNode<'p>, node: SyntaxNode<'t>) -> bool {
        if let Some((name, many)) = gap(self.pattern, wanted) {
            let fits = many || self.fits(wanted, node);
            let range = trimmed(self.text, node);
            return fits && self.capture(&name, vec![node], range);
        }
        let (wanted, node) = (without_parentheses(wanted), without_parentheses(node));
        let mentions = (
            class_mention(self.pattern, wanted),
            class_mention(self.text, node),
        );
        if let (Some(mention), Some(found)) = mentions {
            let name = name_text(self.pattern, mention.class);
            let is_same = name == name_text(self.text, found.class)
                && is_type(wanted) == is_type(node)
                && match (mention.arguments, found.arguments) {
                    (Some(wanted), Some(list)) => self.node(wanted, list),
                    (wanted, list) => wanted.is_none() && list.is_none(),
                };
            if is_same && is_free(self.pattern, first_name(wanted)) {
                self.name(name, mention.package, false, found.class);
            }
            return is_same;
        }
        if wanted.kind() == "navigation_expression" && node.kind() == "simple_identifier" {
            return self.imported(wanted, node);
        }
        // `foo { }` has the lambda as its argument.
        if wanted.kind() == "value_argument" && node.kind() == "annotated_lambda" {
            let own = items(wanted);
            let [only] = own[..] else {
                return false;
            };
            return last_child(node).is_some_and(|lambda| self.node(only, lambda));
        }
        if wanted.kind() != node.kind() {
            return false;
        }
        let (own, all) = (items(wanted), items(node));
        if own.is_empty() && all.is_empty() {
            let is_same = self.pattern[wanted.byte_range()] == self.text[node.byte_range()];
            if is_same && is_identifier(wanted) && is_free(self.pattern, wanted) {
                self.name(name_text(self.pattern, wanted), None, false, node);
            }
            return is_same;
        }
        let range = trimmed(self.text, node);
        if wanted.kind() == "call_suffix"
            && let Some(is_same) = self.lambda_as_argument(&own, &all, range)
        {
            return is_same;
        }
        self.items(&own, &all, range)
    }

    /// Whether a gap for one thing can be `node`.
    fn fits(&self, wanted: SyntaxNode<'p>, node: SyntaxNode<'t>) -> bool {
        if !node.is_named() {
            return false;
        }
        if is_type(wanted) {
            return is_type(node);
        }
        match wanted.kind() {
            "simple_identifier" | "type_identifier" | "interpolated_identifier" => {
                is_expression(node)
                    || is_identifier(node)
                    || is_statement(wanted) && node.kind() != "statements"
            }
            "directly_assignable_expression" => node.kind() == wanted.kind(),
            _ => true,
        }
    }

    /// `foo($a, $f)` is also `foo(1) { }`.
    fn lambda_as_argument(
        &mut self,
        own: &[SyntaxNode<'p>],
        all: &[SyntaxNode<'t>],
        range: TextRange,
    ) -> Option<bool> {
        let is_list = |node: &SyntaxNode<'_>| node.kind() == "value_arguments";
        let (own_list, own_before) = own.split_last().filter(|(last, _)| is_list(last))?;
        let (lambda, before) = all.split_last()?;
        if lambda.kind() != "annotated_lambda" {
            return None;
        }
        let (list, before) = match before.split_last().filter(|(last, _)| is_list(last)) {
            Some((list, before)) => (Some(*list), before),
            None => (None, before),
        };
        fn inner(list: SyntaxNode<'_>) -> Vec<SyntaxNode<'_>> {
            let is_bracket = |node: &SyntaxNode<'_>| matches!(node.kind(), "(" | ")");
            items(list)
                .into_iter()
                .filter(|node| !is_bracket(node))
                .collect()
        }
        let mut arguments = list.map(inner).unwrap_or_default();
        arguments.push(*lambda);
        let start = list.map_or(lambda.start_byte(), |list| list.start_byte() + 1);
        let of_arguments = TextRange::new(start, lambda.end_byte());
        Some(
            self.items(own_before, before, range)
                && self.items(&inner(*own_list), &arguments, of_arguments),
        )
    }

    /// `Shop.open` or `kotlin.math.max`, where the code imports the last.
    fn imported(&mut self, wanted: SyntaxNode<'p>, node: SyntaxNode<'t>) -> bool {
        let Some(mut names) = dotted(self.pattern, wanted) else {
            return false;
        };
        let is_same =
            |last: &SyntaxNode<'_>| name_text(self.pattern, *last) == name_text(self.text, node);
        let Some(last) = names.pop().filter(is_same) else {
            return false;
        };
        let text = |node| name_text(self.pattern, node);
        match names.pop() {
            Some(class) if is_class_name(text(class)) => {
                let package = joined(self.pattern, &names);
                self.name(text(class), package, true, node);
            }
            Some(package) => {
                names.push(package);
                let package = joined(self.pattern, &names);
                self.name(text(last), package, false, node);
            }
            None => return false,
        }
        true
    }

    fn name(&mut self, name: &str, package: Option<String>, is_member: bool, at: SyntaxNode<'t>) {
        self.names.push(Named {
            name: name.to_owned(),
            package,
            is_member,
            at,
        });
    }

    /// Compares the parts of two nodes; those of the code are in `range`.
    fn items(
        &mut self,
        wanted: &[SyntaxNode<'p>],
        items: &[SyntaxNode<'t>],
        range: TextRange,
    ) -> bool {
        let Some((first, rest)) = wanted.split_first() else {
            return items.is_empty();
        };
        let many = gap(self.pattern, *first).filter(|(_, many)| *many);
        if let Some((name, _)) = many {
            // As many as there can be.
            return (0..=items.len()).rev().any(|count| {
                let nodes = items[..count].to_vec();
                if !nodes.iter().all(SyntaxNode::is_named) {
                    return false;
                }
                let before = (self.captures.clone(), self.names.clone());
                let until = items
                    .get(count)
                    .map_or(range.end, |next| next.start_byte() as u32);
                let own = match (nodes.first(), nodes.last()) {
                    (Some(first), Some(last)) => {
                        around(self.text, *first, *last, range.start, until)
                    }
                    _ => TextRange {
                        start: until,
                        end: until,
                    },
                };
                let left = TextRange {
                    start: if nodes.is_empty() {
                        range.start
                    } else {
                        own.end
                    },
                    end: range.end,
                };
                let fits =
                    self.capture(&name, nodes, own) && self.items(rest, &items[count..], left);
                if !fits {
                    (self.captures, self.names) = before;
                }
                fits
            });
        }
        let Some((item, others)) = items.split_first() else {
            return false;
        };
        let left = TextRange::new(item.end_byte(), range.end as usize);
        self.node(*first, *item) && self.items(rest, others, left)
    }

    /// The same name again has to be the same code again.
    fn capture(&mut self, name: &str, nodes: Vec<SyntaxNode<'t>>, range: TextRange) -> bool {
        let text = self.text;
        let known = self.captures.iter_mut().find(|known| known.name == name);
        let Some(known) = known.filter(|_| name != "_") else {
            let mut capture = Capture {
                name: name.to_owned(),
                lambda: None,
                nodes,
                range,
                again: Vec::new(),
            };
            let is_after = |node: &SyntaxNode<'_>| node.kind() == "annotated_lambda";
            if capture.nodes.last().is_some_and(is_after) {
                capture.lambda = capture.nodes.pop();
                let start = range.start;
                capture.range = match (capture.nodes.first(), capture.nodes.last()) {
                    (Some(first), Some(last)) => {
                        around(text, *first, *last, start, last.end_byte() as u32)
                    }
                    _ => TextRange { start, end: start },
                };
            }
            self.captures.push(capture);
            return true;
        };
        let words = |nodes: &[SyntaxNode<'t>]| -> Vec<&'t str> {
            let nodes = nodes.iter().map(|node| without_parentheses(*node));
            nodes
                .flat_map(leaves)
                .map(|leaf| &text[leaf.byte_range()])
                .collect()
        };
        known.again.push(range);
        known.lambda.is_none() && words(&known.nodes) == words(&nodes)
    }
}

/// The first name in a path: `java` of `java.util.List`.
fn first_name(node: SyntaxNode<'_>) -> SyntaxNode<'_> {
    leaves(node).next().unwrap_or(node)
}

/// From `first` to `last`, with the comments around them, between `start`
/// and `end`.
fn around(
    text: &str,
    first: SyntaxNode<'_>,
    last: SyntaxNode<'_>,
    start: u32,
    end: u32,
) -> TextRange {
    let mut range = TextRange {
        start: trimmed(text, first).start,
        end: trimmed(text, last).end,
    };
    // The first and last statements of a body have comments beside it.
    let parent = first.parent();
    let list = parent.filter(|parent| parent.kind() == "statements");
    let above = [parent, list.and_then(|list| list.parent())];
    for parent in above.into_iter().flatten() {
        for comment in syntax::children(parent).filter(|child| child.is_extra()) {
            let own = trimmed(text, comment);
            if own.start >= start && own.end <= end {
                range.start = range.start.min(own.start);
                range.end = range.end.max(own.end);
            }
        }
    }
    range
}
