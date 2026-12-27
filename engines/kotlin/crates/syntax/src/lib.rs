//! Syntax trees for Kotlin and Java on top of tree-sitter, and a typed view
//! of them ([`ast`]): `ast::kotlin::ClassDeclaration::name()` instead of
//! matching node kind strings. Pure functions of source text — no index, no
//! other files.

pub mod ast;
pub mod names;
mod pointer;
mod range;

use std::path::Path;
use std::sync::Arc;

pub use pointer::SyntaxNodePtr;
pub use range::TextRange;
pub use tree_sitter::Node as SyntaxNode;

/// The languages a source file can be in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Language {
    Kotlin,
    Java,
}

impl Language {
    /// The language of a file by its extension; `None` for anything else.
    pub fn of_path(path: &Path) -> Option<Language> {
        match path.extension()?.to_str()? {
            "kt" | "kts" => Some(Language::Kotlin),
            "java" => Some(Language::Java),
            _ => None,
        }
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Language::Kotlin => tree_sitter_kotlin::LANGUAGE.into(),
            Language::Java => tree_sitter_java::LANGUAGE.into(),
        }
    }
}

/// A parsed file: its text and syntax tree.
#[derive(Clone)]
pub struct Parse {
    text: Arc<str>,
    tree: tree_sitter::Tree,
    language: Language,
}

impl std::fmt::Debug for Parse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Parse")
            .field("language", &self.language)
            .field("length", &self.text.len())
            .finish()
    }
}

/// Two parses of the same text are the same parse.
impl PartialEq for Parse {
    fn eq(&self, other: &Parse) -> bool {
        self.language == other.language && self.text == other.text
    }
}

impl Eq for Parse {}

/// Parses `text`. Tree-sitter always produces a tree; what it couldn't
/// parse shows up as error nodes (see [`Parse::errors`]).
pub fn parse(text: Arc<str>, language: Language) -> Parse {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&language.grammar())
        .expect("the bundled grammar matches the tree-sitter version");
    let parsed_text = match language {
        Language::Kotlin => {
            let text = without_supertype_annotations(without_leading_parentheses(
                with_infix_accessors(soft_keywords_as_names(&text)),
            ));
            with_separated_declarations(with_joined_constructors(with_joined_loops(
                with_joined_arrows(with_separated_blocks(with_guarded_else(text))),
            )))
        }
        Language::Java => std::borrow::Cow::Borrowed(&*text),
    };
    let tree = parser
        .parse(parsed_text.as_bytes(), None)
        .expect("parsing without a timeout or cancellation flag always yields a tree");
    Parse {
        text,
        tree,
        language,
    }
}

/// `text` as the grammar is given it: `where` — a soft keyword, which
/// Kotlin code may name a value (`val where = WhereBuilder()`), but the
/// grammar always reads as the keyword — spelled differently where it can
/// only be a name: followed by `.`, `?`, `!`, `)`, `,`, `[`, `]`, `=`, `:`
/// or `;` (a type constraint, `where T : Bound`, is followed by a name).
/// The replacement has the same length, so every node keeps its range, and
/// the [`Parse`] keeps the original text.
fn soft_keywords_as_names(text: &str) -> std::borrow::Cow<'_, str> {
    const KEYWORD: &str = "where";
    const AS_NAME: &str = "wherE";
    let is_name_char = |char: char| char.is_alphanumeric() || char == '_' || char == '`';
    let mut replaced: Option<String> = None;
    for (start, _) in text.match_indices(KEYWORD) {
        let end = start + KEYWORD.len();
        let starts_word = !text[..start].chars().next_back().is_some_and(is_name_char);
        let ends_word = !text[end..].chars().next().is_some_and(is_name_char);
        let next = text[end..].chars().find(|char| !char.is_whitespace());
        let used_as_name = next.is_some_and(|next| ".?!),[]=:;".contains(next));
        if starts_word && ends_word && used_as_name {
            replaced
                .get_or_insert_with(|| text.to_owned())
                .replace_range(start..end, AS_NAME);
        }
    }
    match replaced {
        Some(text) => std::borrow::Cow::Owned(text),
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// semadex: `text` with a `;` for the space between a `}` and a declaration
/// after it on the same line (`constructor(a: Int) { } constructor(b: Long)`),
/// which Kotlin doesn't need and the grammar does.
fn with_separated_declarations(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    const DECLARATIONS: &[&str] = &[
        "constructor",
        "fun",
        "val",
        "var",
        "class",
        "init",
        "object",
        "interface",
    ];
    const MODIFIERS: &[&str] = &[
        "override",
        "private",
        "protected",
        "internal",
        "public",
        "open",
        "abstract",
        "final",
        "suspend",
        "inline",
        "operator",
        "infix",
        "tailrec",
        "lateinit",
        "const",
        "data",
        "inner",
        "enum",
        "sealed",
        "companion",
    ];
    let is_declaration = |after: &str| {
        let mut after = after;
        while let Some(rest) = MODIFIERS
            .iter()
            .find_map(|modifier| after.strip_prefix(modifier)?.strip_prefix(' '))
        {
            after = rest.trim_start_matches(' ');
        }
        DECLARATIONS.iter().any(|keyword| {
            after
                .strip_prefix(keyword)
                .and_then(|rest| rest.chars().next())
                .is_some_and(|next| matches!(next, ' ' | '(' | '{'))
        })
    };
    let found: Vec<usize> = text
        .match_indices("} ")
        .filter(|(at, _)| is_declaration(text[at + 1..].trim_start_matches(' ')))
        .map(|(at, _)| at + 1)
        .collect();
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for at in found {
        replaced.replace_range(at..at + 1, ";");
    }
    std::borrow::Cow::Owned(replaced)
}

/// semadex: `text` with another name for the `get` and `set` of an infix call
/// (`} get (Table.id)`), which the grammar takes for an accessor.
fn with_infix_accessors(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    let mut found = Vec::new();
    for (start, word) in text
        .match_indices(" get (")
        .chain(text.match_indices(" set ("))
    {
        let before = text[..start]
            .trim_end_matches([' ', '\t'])
            .chars()
            .next_back();
        let follows_value = before.is_some_and(|char| {
            matches!(char, ')' | ']' | '}' | '"' | '`') || char.is_alphanumeric() || char == '_'
        });
        let open = start + word.len() - 1;
        let mut depth = 0;
        let close = text[open..].char_indices().find_map(|(at, char)| {
            match char {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(open + at)
        });
        let Some(close) =
            close.filter(|close| follows_value && !text[open + 1..*close].trim().is_empty())
        else {
            continue;
        };
        // An accessor has a body.
        let after = text[close + 1..].trim_start();
        let is_accessor =
            after.starts_with(['{', ':']) || after.starts_with('=') && !after.starts_with("==");
        if !is_accessor {
            found.push(start + 2);
        }
    }
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for at in found {
        replaced.replace_range(at..at + 1, "E");
    }
    std::borrow::Cow::Owned(replaced)
}

/// semadex: `text` with a space for the line break before a `->`, which the
/// grammar takes for the end of a statement (`{ kmFunction` `->`).
fn with_joined_arrows(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    let mut found = Vec::new();
    for (arrow, _) in text.match_indices("->") {
        let before = &text[..arrow];
        let line = before.trim_end();
        let in_comment = line[line.rfind('\n').map_or(0, |at| at + 1)..].contains("//");
        if !in_comment {
            let gap = &before[line.len()..];
            let breaks = gap.match_indices(['\n', '\r']);
            found.extend(breaks.map(|(at, _)| line.len() + at));
        }
    }
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for at in found {
        replaced.replace_range(at..at + 1, " ");
    }
    std::borrow::Cow::Owned(replaced)
}

/// semadex: `text` with a `;` for the line break between a value and a block
/// below it (`val scope = this`, `{ … }`), which the grammar takes for a call
/// of the value with the block.
fn with_separated_blocks(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    // With these the block belongs to the line above.
    const OPENS_BLOCK: &[&str] = &[
        "object",
        "fun",
        "if",
        "else",
        "when",
        "try",
        "finally",
        "do",
        "get",
        "set",
        "by",
        "class",
        "interface",
        "where",
        "for",
        "while",
    ];
    let mut found = Vec::new();
    for (open, _) in text.match_indices('{') {
        let before = &text[..open];
        let above = before.trim_end();
        let gap = &before[above.len()..];
        let Some(line_break) = gap.find('\n') else {
            continue;
        };
        let line = above[above.rfind('\n').map_or(0, |at| at + 1)..].trim_start();
        let has_value = line.starts_with("return ")
            || (line.starts_with("val ") || line.starts_with("var ")) && line.contains(" = ");
        let mut words = line.split(|c: char| !c.is_alphanumeric() && c != '_');
        let ends_with_value =
            |c: char| c.is_alphanumeric() || matches!(c, '_' | '`' | '"' | '\'' | ']');
        if has_value
            && above.ends_with(ends_with_value)
            && !line.contains("//")
            && !is_inside_string(line)
            && !words.any(|word| OPENS_BLOCK.contains(&word))
        {
            found.push(above.len() + line_break);
        }
    }
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for at in found {
        replaced.replace_range(at..at + 1, ";");
    }
    std::borrow::Cow::Owned(replaced)
}

/// Whether a string that starts in `line` is still open at its end.
fn is_inside_string(line: &str) -> bool {
    let mut open = false;
    let mut escaped = false;
    for char in line.chars() {
        open ^= char == '"' && !escaped;
        escaped = char == '\\' && !escaped;
    }
    open
}

/// semadex: `text` with `null` for the `else` of a `when` branch with a guard
/// (`else if ready() ->`), which the grammar has only after a condition.
fn with_guarded_else(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    let found: Vec<usize> = text
        .match_indices("else if ")
        .filter(|(start, word)| {
            let before = text[..*start].trim_end_matches([' ', '\t']);
            let after = &text[start + word.len()..];
            let guard = &after[..after.find(['\n', '{', '}']).unwrap_or(after.len())];
            before.ends_with(['\n', '{', ';']) && guard.contains("->")
        })
        .map(|(start, _)| start)
        .collect();
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for at in found {
        replaced.replace_range(at..at + "else".len(), "null");
    }
    std::borrow::Cow::Owned(replaced)
}

/// semadex: `text` with spaces for the line breaks between `for (…)` and its
/// body, which the grammar takes for the end of a loop inside another one:
/// `for (y in 0..h)` `for (x in 0..w)` `set(x, y)`, each on its own line.
fn with_joined_loops(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    let is_name_char = |char: char| char.is_alphanumeric() || char == '_' || char == '`';
    let mut found = Vec::new();
    // Where a `while` belongs to the loop before it and isn't a `do`'s.
    let mut body = None;
    for (start, keyword) in text
        .match_indices("for")
        .chain(text.match_indices("while"))
        .collect::<std::collections::BTreeMap<_, _>>()
    {
        let is_nested = body == Some(start);
        if (keyword == "while" && !is_nested)
            || text[..start].chars().next_back().is_some_and(is_name_char)
        {
            continue;
        }
        let line = text[..start].rfind('\n').map_or(0, |at| at + 1);
        if text[line..start].contains("//") || is_inside_string(&text[line..start]) {
            continue;
        }
        let after = &text[start + keyword.len()..];
        let header = after.trim_start_matches([' ', '\t']);
        let Some(length) = parenthesized_length(header) else {
            continue;
        };
        let end = text.len() - header.len() + length;
        let rest = &text[end..];
        let gap = &rest[..rest.len() - rest.trim_start().len()];
        body = Some(end + gap.len());
        let breaks = gap.match_indices(['\n', '\r']);
        found.extend(breaks.map(|(at, _)| end + at));
    }
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for at in found {
        replaced.replace_range(at..at + 1, " ");
    }
    std::borrow::Cow::Owned(replaced)
}

/// semadex: `text` with spaces for the line breaks between a class's name and
/// its primary constructor where a comment is between them, which the grammar
/// takes for the end of the class.
fn with_joined_constructors(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    let mut found = Vec::new();
    for (start, _) in text.match_indices("constructor") {
        let before = &text[..start];
        let mut header = before.trim_end();
        let mut comments = 0;
        while let Some(comment) = header.strip_suffix("*/") {
            let Some(opening) = comment.rfind("/*") else {
                break;
            };
            header = comment[..opening].trim_end();
            comments += 1;
        }
        let line = &header[header.rfind('\n').map_or(0, |at| at + 1)..];
        let names_class = {
            let mut words = line.split_whitespace().skip_while(|word| *word != "class");
            words.next().is_some()
                && words.next().is_some_and(|name| {
                    name.chars()
                        .all(|char| char.is_alphanumeric() || "_`<,>".contains(char))
                })
        };
        let is_whole = !line.contains(['(', ':', '{', '/']);
        if comments > 0 && names_class && is_whole {
            let breaks = before[header.len()..].match_indices(['\n', '\r']);
            found.extend(breaks.map(|(at, _)| header.len() + at));
        }
    }
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for at in found {
        replaced.replace_range(at..at + 1, " ");
    }
    std::borrow::Cow::Owned(replaced)
}

/// The length of the `(…)` that `text` starts with.
fn parenthesized_length(text: &str) -> Option<usize> {
    if !text.starts_with('(') {
        return None;
    }
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (at, char) in text.char_indices() {
        if let Some(open) = quote {
            if char == open && !escaped {
                quote = None;
            }
            escaped = char == '\\' && !escaped;
            continue;
        }
        match char {
            '"' | '\'' => quote = Some(char),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// semadex: `text` with spaces for the annotations of a class's supertypes (`class A : I,
/// @Suppress("x") J`), which the grammar doesn't have.
fn without_supertype_annotations(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    let is_name_char = |char: char| char.is_alphanumeric() || char == '_' || char == '`';
    let mut found: Vec<std::ops::Range<usize>> = Vec::new();
    for (start, keyword) in text
        .match_indices("class ")
        .chain(text.match_indices("interface "))
    {
        let line = &text[text[..start].rfind('\n').map_or(0, |at| at + 1)..start];
        if line.chars().next_back().is_some_and(is_name_char)
            || line.contains("//")
            || line.trim_start().starts_with('*')
            || is_inside_string(line)
        {
            continue;
        }
        let mut at = start + keyword.len();
        let mut angles = 0usize;
        let mut in_supertypes = false;
        while let Some(char) = text[at..].chars().next() {
            let mut next = at + char.len_utf8();
            match char {
                '(' => match parenthesized_length(&text[at..]) {
                    Some(length) => next = at + length,
                    None => break,
                },
                '<' => angles += 1,
                '>' => angles = angles.saturating_sub(1),
                '{' | '}' | '=' | ';' | '"' => break,
                '/' if text[at..].starts_with("//") || text[at..].starts_with("/*") => break,
                '\n' if !text[..at].trim_end().ends_with([',', ':'])
                    && !text[at..].trim_start().starts_with([',', ':', '(']) =>
                {
                    break;
                }
                ':' | ',' if angles == 0 => {
                    in_supertypes |= char == ':';
                    next = text.len() - text[next..].trim_start().len();
                    while in_supertypes && text[next..].starts_with('@') {
                        let from = next;
                        let name = text[from + 1..]
                            .find(|char| !is_name_char(char) && char != '.')
                            .map_or(text.len(), |length| from + 1 + length);
                        let end = name + parenthesized_length(&text[name..]).unwrap_or(0);
                        found.push(from..end);
                        next = text.len() - text[end..].trim_start().len();
                    }
                }
                _ => {}
            }
            at = next;
        }
    }
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for range in found {
        let spaces: String = replaced[range.clone()]
            .bytes()
            .map(|byte| if byte == b'\n' { '\n' } else { ' ' })
            .collect();
        replaced.replace_range(range, &spaces);
    }
    std::borrow::Cow::Owned(replaced)
}

/// semadex: `text` with spaces for the parentheses of `(name) infix …`, `(name) ?: …`, `(name).member`
/// and `(name)` where a statement starts, which the grammar takes for a destructuring declaration.
fn without_leading_parentheses(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    const OPERATORS: [&str; 18] = [
        "?:", "==", "!=", "&&", "||", "<", ">", "+", "-", "*", "/", "%", ".", "?.", "!!", "[", "(",
        "..",
    ];
    let is_name_char = |char: char| char.is_alphanumeric() || char == '_';
    let starts_statement = |before: &str| {
        let ends_with_word = |before: &str, word: &str| {
            let rest = before.strip_suffix(word);
            rest.is_some_and(|rest| !rest.ends_with(is_name_char))
        };
        before.is_empty()
            || before.ends_with(['\n', '{', ';'])
            || before.ends_with("->")
            || ends_with_word(before, "else")
            || ends_with_word(before, "do")
            || before.ends_with(')')
                && opening_parenthesis(before).is_some_and(|open| {
                    let head = before[..open].trim_end();
                    ["if", "while", "for"]
                        .iter()
                        .any(|word| ends_with_word(head, word))
                })
    };
    let mut found = Vec::new();
    for (open, _) in text.match_indices('(') {
        let before = text[..open].trim_end_matches([' ', '\t']);
        let inside = &text[open + 1..];
        let length = inside.find(|char| !is_name_char(char)).unwrap_or(0);
        let Some(after) = inside[length..].strip_prefix(')') else {
            continue;
        };
        if !starts_statement(before) {
            continue;
        }
        let next = after.trim_start_matches([' ', '\t']);
        let is_operator = OPERATORS.iter().any(|operator| next.starts_with(operator));
        let is_infix = next.starts_with(|next: char| next.is_alphabetic() || next == '`');
        let is_all = next.starts_with(['\n', '\r', '}']);
        let is_pattern = next.trim_start().starts_with("->");
        if length > 0 && (is_infix || is_operator || is_all) && !is_pattern {
            found.extend([open, open + 1 + length]);
        }
    }
    if found.is_empty() {
        return text;
    }
    let mut replaced = text.into_owned();
    for at in found {
        replaced.replace_range(at..at + 1, " ");
    }
    std::borrow::Cow::Owned(replaced)
}

/// Where the parenthesis starts that `text` ends with.
fn opening_parenthesis(text: &str) -> Option<usize> {
    let mut depth = 0;
    for (at, char) in text.char_indices().rev() {
        match char {
            ')' => depth += 1,
            '(' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(at);
        }
    }
    None
}

impl Parse {
    pub fn root(&self) -> SyntaxNode<'_> {
        self.tree.root_node()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn shared_text(&self) -> &Arc<str> {
        &self.text
    }

    pub fn language(&self) -> Language {
        self.language
    }

    /// The source text of `node`.
    pub fn text_of(&self, node: SyntaxNode<'_>) -> &str {
        &self.text[node.byte_range()]
    }

    /// Every place the parser couldn't make sense of.
    pub fn errors(&self) -> Vec<SyntaxError> {
        let mut errors = Vec::new();
        for node in descendants(self.root()) {
            if node.is_missing() {
                errors.push(SyntaxError {
                    range: TextRange::of(node),
                    message: format!("missing `{}`", node.kind()),
                });
            } else if node.is_error() && GrammarGap::of(node, &self.text).is_none() {
                errors.push(SyntaxError {
                    range: TextRange::of(node),
                    message: "syntax error".to_owned(),
                });
            }
        }
        errors
    }

    /// The tree as indented text, for debugging and snapshot tests.
    pub fn debug_tree(&self) -> String {
        let mut output = String::new();
        let mut depth = 0usize;
        let mut cursor = self.root().walk();
        loop {
            let node = cursor.node();
            if node.is_named() || node.is_missing() {
                let label = match node.kind() {
                    _ if node.is_missing() => format!("MISSING {}", node.kind()),
                    "simple_identifier" | "type_identifier" | "identifier" => {
                        format!("{} {:?}", node.kind(), self.text_of(node))
                    }
                    kind => kind.to_owned(),
                };
                output.push_str(&"  ".repeat(depth));
                output.push_str(&label);
                output.push('\n');
            }
            if cursor.goto_first_child() {
                depth += 1;
                continue;
            }
            loop {
                if cursor.goto_next_sibling() {
                    break;
                }
                if !cursor.goto_parent() {
                    return output;
                }
                depth -= 1;
            }
        }
    }
}

/// A place the parser rejected.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SyntaxError {
    pub range: TextRange,
    pub message: String,
}

/// Kotlin the grammar doesn't know, where it leaves an error node though
/// the code is valid.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GrammarGap {
    /// An anonymous function's parameters without types (`fun(_, value) =
    /// …`, which Kotlin allows where the function's type is known).
    UntypedAnonymousFunctionParameters,
    /// A guard on a `when`'s `else` branch (`else if ready -> …`, Kotlin
    /// 2.2); the grammar knows guards after other conditions only.
    GuardedElse,
    /// A lambda whose first statement starts with a parenthesized
    /// expression (`{ (handler)(call, it) }`), which the grammar takes for
    /// destructured parameters though no `->` follows.
    LambdaStartingWithParentheses,
}

impl GrammarGap {
    /// The gap `error` is, if it is one.
    pub fn of(error: SyntaxNode<'_>, text: &str) -> Option<GrammarGap> {
        let parent = error.parent()?;
        let in_anonymous_function_parameters = parent.kind() == "function_value_parameters"
            && parent
                .parent()
                .is_some_and(|function| function.kind() == "anonymous_function");
        if in_anonymous_function_parameters
            && named_children(error).all(|child| child.kind() == "simple_identifier")
        {
            return Some(GrammarGap::UntypedAnonymousFunctionParameters);
        }
        let written: String = text[error.byte_range()]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if parent.kind() == "when_expression" && written == "else if" {
            return Some(GrammarGap::GuardedElse);
        }
        // `(handler)(call, it)` read as destructuring: one name in the first
        // parentheses — the callee — then the call's arguments. Two names
        // first (`{ (a, b) }`) is a real error.
        let mut groups = named_children(error);
        let callee_alone = groups.next().is_some_and(|first| {
            first.kind() == "multi_variable_declaration" && named_children(first).count() == 1
        });
        let destructures_only =
            callee_alone && groups.all(|child| child.kind() == "multi_variable_declaration");
        if parent.kind() == "lambda_literal" && destructures_only && !has_token(parent, "->") {
            return Some(GrammarGap::LambdaStartingWithParentheses);
        }
        None
    }
}

/// Every node under `root` (itself included), in document order, walked
/// with a cursor so deep trees don't grow the stack.
pub fn descendants(root: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    descendants_pruned(root, |_| false)
}

/// Like [`descendants`], but a node `prune` takes is yielded without its
/// subtree.
pub fn descendants_pruned<'tree>(
    root: SyntaxNode<'tree>,
    prune: impl Fn(SyntaxNode<'tree>) -> bool,
) -> impl Iterator<Item = SyntaxNode<'tree>> {
    let mut cursor = root.walk();
    let mut finished = false;
    std::iter::from_fn(move || {
        if finished {
            return None;
        }
        let node = cursor.node();
        if !prune(node) && cursor.goto_first_child() {
            return Some(node);
        }
        loop {
            if cursor.goto_next_sibling() {
                return Some(node);
            }
            if !cursor.goto_parent() {
                finished = true;
                return Some(node);
            }
        }
    })
}

/// The named children of `node` of kind `kind`.
pub fn children_of_kind<'tree>(
    node: SyntaxNode<'tree>,
    kind: &'static str,
) -> impl Iterator<Item = SyntaxNode<'tree>> {
    named_children(node).filter(move |child| child.kind() == kind)
}

/// The next named sibling of `node`, past comments (see
/// [`named_children`]).
pub fn next_named_sibling(node: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let mut next = node.next_named_sibling();
    while let Some(sibling) = next.filter(|sibling| sibling.is_extra()) {
        next = sibling.next_named_sibling();
    }
    next
}

/// The previous named sibling of `node`, past comments (see
/// [`named_children`]).
pub fn previous_named_sibling(node: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let mut previous = node.prev_named_sibling();
    while let Some(sibling) = previous.filter(|sibling| sibling.is_extra()) {
        previous = sibling.prev_named_sibling();
    }
    previous
}

/// The named children of `node`, without comments. A comment is an extra
/// in both grammars: it may sit between any two nodes, so the first child
/// of a body, a lambda or parentheses can be a comment instead of the code.
pub fn named_children(node: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    children(node).filter(|child| child.is_named() && !child.is_extra())
}

/// Every child of `node`, named or not, walked with a cursor: asking for a
/// child by index costs as much as walking to it.
pub fn children(node: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    let mut cursor = node.walk();
    let mut position = ChildPosition::BeforeFirst;
    std::iter::from_fn(move || {
        let moved = match position {
            ChildPosition::BeforeFirst => cursor.goto_first_child(),
            ChildPosition::At => cursor.goto_next_sibling(),
            ChildPosition::Past => false,
        };
        if !moved {
            position = ChildPosition::Past;
            return None;
        }
        position = ChildPosition::At;
        Some(cursor.node())
    })
}

/// Where a walk over a node's children is.
#[derive(Clone, Copy)]
enum ChildPosition {
    BeforeFirst,
    At,
    Past,
}

/// Whether `node` has an anonymous child token spelled `token`
/// (`class`, `interface`, `enum`, …).
pub fn has_token(node: SyntaxNode<'_>, token: &str) -> bool {
    self::token(node, token).is_some()
}

/// The anonymous child `token` of `node` (`!!`, `?.`, `?:`).
pub fn token<'tree>(node: SyntaxNode<'tree>, token: &str) -> Option<SyntaxNode<'tree>> {
    children(node).find(|child| !child.is_named() && child.kind() == token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siblings_and_children_skip_comments() {
        let text = "class A {\n    val a: Int\n        // read\n        get() = 1\n}\n";
        let parse = parse(Arc::from(text), Language::Kotlin);
        let nodes: Vec<SyntaxNode<'_>> = descendants(parse.root()).collect();
        let find = |kind: &str| *nodes.iter().find(|node| node.kind() == kind).unwrap();
        let (property, getter) = (find("property_declaration"), find("getter"));
        assert_eq!(next_named_sibling(property), Some(getter));
        assert_eq!(previous_named_sibling(getter), Some(property));
        assert_eq!(
            property.next_named_sibling().unwrap().kind(),
            "line_comment"
        );
        let body = find("class_body");
        let kinds: Vec<&str> = named_children(body).map(|child| child.kind()).collect();
        assert_eq!(kinds, ["property_declaration", "getter"]);
    }

    #[test]
    fn a_statement_may_start_with_a_name_in_parentheses() {
        let source = "fun f() {\n    (x) shouldBe y\n    a.each { (one, two) -> one }\n}\n";
        let parsed = parse(source.into(), Language::Kotlin);
        assert!(parsed.errors().is_empty(), "{:?}", parsed.errors());
        assert!(parsed.debug_tree().contains("infix_expression"));
        assert_eq!(parsed.text(), source);
    }

    #[test]
    fn errors_report_broken_code_and_nothing_for_valid_code() {
        let valid = parse(Arc::from("class A { fun f() = 1 }\n"), Language::Kotlin);
        assert!(valid.errors().is_empty(), "{:?}", valid.errors());
        let broken = parse(Arc::from("class A { fun f( }\n"), Language::Kotlin);
        assert!(!broken.errors().is_empty());
    }

    #[test]
    fn where_named_like_a_value_parses_and_constraints_stay_constraints() {
        let code = "fun f() {\n    val where = Builder()\n    where.and(1)\n    where\n        .or(2)\n    use(where, where?.x, where!!)\n}\nfun <T> g(t: T): T where T : Comparable<T> = t\n";
        let parse = parse(Arc::from(code), Language::Kotlin);
        assert!(parse.errors().is_empty(), "{:?}", parse.errors());
        assert_eq!(parse.text(), code);
        let names: Vec<&str> = descendants(parse.root())
            .filter(|node| node.kind() == "simple_identifier")
            .map(|node| parse.text_of(node))
            .filter(|name| *name == "where")
            .collect();
        assert_eq!(names.len(), 6);
        assert!(descendants(parse.root()).any(|node| node.kind() == "type_constraints"));
    }

    #[test]
    fn an_anonymous_functions_untyped_parameters_are_valid_kotlin() {
        let valid = parse(
            Arc::from("fun f() { listen(fun(_, value) = load(value)) }\n"),
            Language::Kotlin,
        );
        assert!(valid.errors().is_empty(), "{:?}", valid.errors());
        let broken = parse(
            Arc::from("fun f() { listen(fun(1 +) = 2) }\n"),
            Language::Kotlin,
        );
        assert!(!broken.errors().is_empty());
    }

    #[test]
    fn declarations_on_one_line_need_nothing_between_them() {
        let text = "class A(val a: Int) { constructor(s: String) : this(1) { } constructor(b: Boolean) : this(2) }\n\
                    class B { fun f() { } val x = 1 }\n";
        let parsed = parse(Arc::from(text), Language::Kotlin);
        assert!(parsed.errors().is_empty(), "{:?}", parsed.errors());
        // The text is kept as it was written.
        assert_eq!(parsed.text(), text);
        let constructors = descendants(parsed.root())
            .filter(|node| node.kind() == "secondary_constructor")
            .count();
        assert_eq!(constructors, 2);
    }

    #[test]
    fn a_block_below_a_value_is_its_own() {
        let calls = |text: &str| {
            let parse = parse(text.into(), Language::Kotlin);
            assert!(parse.errors().is_empty(), "{text}");
            descendants(parse.root())
                .filter(|node| node.kind() == "annotated_lambda")
                .count()
        };
        assert_eq!(
            calls("fun f() = make {\n    val scope = this\n    { g(scope) }\n}"),
            1
        );
        assert_eq!(calls("fun f() {\n    val a = b\n    { 1 }\n}"), 0);
        for whole in [
            "val a = object : Any()\n{\n}",
            "val a = object : List\n{\n}",
            "val a = if (b) c else\n{\n    d\n}",
            "fun f(): Int\n{\n    return 1\n}",
            "class A : B\n{\n}",
            "val a = fun(): Int\n{\n    return 1\n}",
        ] {
            assert_eq!(calls(whole), 0, "{whole}");
        }
    }

    #[test]
    fn an_arrow_may_be_on_the_next_line() {
        let parse = parse(
            Arc::from("fun f(l: List<Int>) = l.map { some\n    ->\n    some\n}\n"),
            Language::Kotlin,
        );
        assert_eq!(parse.errors(), []);
        assert!(parse.debug_tree().contains("lambda_parameters"));
    }

    #[test]
    fn a_loop_in_a_loop_has_its_body_on_the_next_line() {
        let text = "fun f(h: Int) {\n    for (y in 0..h)\n        for (x in 0..h)\n            set(x, y)\n    \
                    for (y in 0..h) // each\n        while (true)\n            set(y, y)\n}\n";
        let parse = parse(Arc::from(text), Language::Kotlin);
        assert_eq!(parse.errors(), []);
        assert_eq!(parse.text(), text);
        let tree = parse.debug_tree();
        let depth_of = |kind: &str| {
            let line = tree.lines().find(|line| line.trim_start() == kind).unwrap();
            line.len() - kind.len()
        };
        assert!(
            depth_of("call_expression") > depth_of("for_statement") + 4,
            "{tree}"
        );
    }

    #[test]
    fn a_text_that_reads_like_a_loop_is_a_text() {
        let text = "fun f() {\n    it.a should contain(\"1) for (n, \\\"s\\\") b\")\n    \
                    it.b should contain(\"c\")\n}\n";
        let parse = parse(Arc::from(text), Language::Kotlin);
        assert_eq!(parse.errors(), []);
        let tree = parse.debug_tree();
        assert_eq!(tree.matches("infix_expression").count(), 2, "{tree}");
    }

    #[test]
    fn an_else_has_a_guard() {
        let text = "fun f(a: Any) = when (a) {\n    1 -> 1\n    else if g() -> 2\n    else -> 3\n}\n\
                    fun h(a: Int) {\n    if (a == 1) {\n    }\n    else if (a == 2) {\n        k { b -> b }\n    }\n}\n";
        let parse = parse(Arc::from(text), Language::Kotlin);
        assert_eq!(parse.errors(), []);
        assert_eq!(parse.text(), text);
        let tree = parse.debug_tree();
        assert_eq!(tree.matches("guard_condition").count(), 1, "{tree}");
        assert_eq!(tree.matches("null_literal").count(), 1, "{tree}");
    }

    #[test]
    fn get_and_set_are_called_like_operators() {
        let text = "fun f() {\n    val a = t.insert { 1 } get (t.id)\n    a set (1)\n}\n\
                    val b: Int get () = 1\nvar c: Int = 1\n    private set (value) { field = value }\n";
        let parse = parse(Arc::from(text), Language::Kotlin);
        assert_eq!(parse.errors(), []);
        assert_eq!(parse.text(), text);
        let tree = parse.debug_tree();
        assert_eq!(tree.matches("infix_expression").count(), 2, "{tree}");
        assert_eq!(tree.matches("etter").count(), 2, "{tree}");
    }

    #[test]
    fn a_supertype_may_have_annotations() {
        let text = "class A : I, @Suppress(\"x\") Comparable<Int> { val a = 1 }\n\
             class B : @T I\nclass C<X, Y>(val a: Int, @T val b: Int = f(1)) :\n    I,\n    @a.T @U B()\n\
             class D(i: I) : @Suppress(\"x\") I by i\nclass E(@T val x: Int)\n@T class F : I";
        let parse = parse(text.into(), Language::Kotlin);
        assert!(parse.errors().is_empty(), "{:?}", parse.errors());
        let supertypes = descendants(parse.root())
            .filter(|node| node.kind() == "delegation_specifier")
            .map(|node| &text[node.byte_range()]);
        assert_eq!(
            supertypes.collect::<Vec<_>>(),
            ["I", "Comparable<Int>", "I", "I", "B()", "I by i", "I"]
        );
    }

    #[test]
    fn parentheses_at_the_start_are_no_destructuring() {
        let text = "fun f(a: Int?) = run { (a) ?: 1 }\nfun g(a: Int) {\n    (a) + 1\n    (a) == 2\n    \
                    h { (a) -> a }\n    (a)\n    (a).b(1)\n    (a)?.b()[1]\n    if (a) (a).b() else (a)!!.b\n}\n";
        let parse = parse(Arc::from(text), Language::Kotlin);
        assert_eq!(parse.errors(), []);
        assert_eq!(parse.text(), text);
    }

    #[test]
    fn a_comment_stands_between_a_class_and_its_constructor() {
        let text = "class A<T>\n    /** Doc.\n     * More.\n     */\n    constructor(val a: T) {\n    \
                    fun b() = a\n}\n\nclass B {\n    /* c */\n    constructor(a: Int)\n}\n";
        let parse = parse(Arc::from(text), Language::Kotlin);
        assert_eq!(parse.errors(), []);
        assert_eq!(parse.text(), text);
        let tree = parse.debug_tree();
        assert_eq!(tree.matches("primary_constructor").count(), 1, "{tree}");
        assert_eq!(tree.matches("secondary_constructor").count(), 1, "{tree}");
    }

    #[test]
    fn a_guarded_else_and_a_lambda_starting_with_parentheses_are_valid_kotlin() {
        let errors = |text: &str| parse(Arc::from(text), Language::Kotlin).errors();
        let valid = "fun f(x: Any, y: Int?) = when (x) {\n    is String if x.isEmpty() -> 1\n    else if y != null -> 2\n    else -> 3\n}\n\
                     fun g(c: String?, h: (String) -> Int) = c?.let { (h)(it) }\n\
                     fun k(c: String?, h: (String, String) -> Int) = c?.let { (h)(c, it) }\n";
        assert!(errors(valid).is_empty(), "{:?}", errors(valid));
        // An `if`-`else` chain is still parsed as one.
        let chain = "fun h(a: Boolean) = if (a) 1\nelse if (!a) 2\nelse 3\n";
        assert!(errors(chain).is_empty(), "{:?}", errors(chain));
        // Two names in parentheses with no `->` are no expression.
        assert!(!errors("fun g() = run { (a, b) }\n").is_empty());
        assert!(!errors("fun f(x: Any) = when (x) { else if -> 1 }\n").is_empty());
    }

    #[test]
    fn descendants_visit_every_node_once_in_document_order() {
        let parse = parse(Arc::from("package a.b\nclass C\n"), Language::Kotlin);
        let starts: Vec<usize> = descendants(parse.root())
            .map(|node| node.start_byte())
            .collect();
        let mut sorted = starts.clone();
        sorted.sort();
        assert_eq!(starts, sorted);
        assert_eq!(
            descendants(parse.root()).count(),
            descendants(parse.root())
                .map(|node| node.id())
                .collect::<std::collections::HashSet<_>>()
                .len()
        );
    }

    #[test]
    fn languages_by_extension() {
        assert_eq!(Language::of_path(Path::new("A.kt")), Some(Language::Kotlin));
        assert_eq!(
            Language::of_path(Path::new("build.gradle.kts")),
            Some(Language::Kotlin)
        );
        assert_eq!(Language::of_path(Path::new("A.java")), Some(Language::Java));
        assert_eq!(Language::of_path(Path::new("A.swift")), None);
    }
}
