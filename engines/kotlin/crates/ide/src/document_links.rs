//! `textDocument/documentLink`: the web addresses in comments, and the
//! names KDoc links to — `[Name]`, `[Class.member]`, `[label][Name]`,
//! `@see Name`, `@throws Name`, `@sample Name`, never in code — resolved as
//! the Kotlin documentation tools do: the documented declaration's
//! parameters, its members and those of the classes around it, then the
//! classes and top-level declarations the file sees, then a fully
//! qualified name.

use hir::{FileId, ItemLocation, Name, Path, RootDatabase, SourceDatabase, SourceFile};
use syntax::{Parse, SyntaxNode, TextRange};

use crate::{NavigationFile, NavigationTarget, SymbolKind};

/// A link in a file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DocumentLink {
    pub range: TextRange,
    pub target: LinkTarget,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LinkTarget {
    /// A web address.
    Url(String),
    /// A declaration of the workspace, where it is.
    Declaration(NavigationTarget),
    /// A library declaration: where it is (in its sources, read then) is
    /// found on `resolve_document_link`.
    LibraryDeclaration,
}

/// What a KDoc name means.
enum KdocTarget {
    /// A declaration: a class, a member, a top-level one.
    Declaration(ItemLocation),
    /// A parameter (or type parameter) of the documented declaration.
    Parameter(NavigationTarget),
}

impl KdocTarget {
    fn navigation(self, db: &RootDatabase) -> Option<NavigationTarget> {
        match self {
            KdocTarget::Declaration(location) => NavigationTarget::of(db, location),
            KdocTarget::Parameter(target) => Some(target),
        }
    }
}

/// The tags whose first word names a declaration.
const NAMING_TAGS: &[&str] = &["@see", "@throws", "@exception", "@sample"];

pub(crate) fn document_links(db: &RootDatabase, file: FileId) -> Vec<DocumentLink> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let parse = hir::parse(db, source);
    let mut links = Vec::new();
    for comment in comments(&parse) {
        let start = comment.start_byte();
        let text = parse.text_of(comment);
        links.extend(urls(text).into_iter().map(|range| DocumentLink {
            range: shifted(range, start),
            target: LinkTarget::Url(text[range.start as usize..range.end as usize].to_owned()),
        }));
        if !text.starts_with("/**") {
            continue;
        }
        for range in kdoc_names(text) {
            let range = shifted(range, start);
            let target = match kdoc_target(db, source, &parse, range) {
                None => continue,
                Some(KdocTarget::Declaration(location)) if location.file().is_none() => {
                    LinkTarget::LibraryDeclaration
                }
                Some(found) => match found.navigation(db) {
                    Some(target) => LinkTarget::Declaration(target),
                    None => continue,
                },
            };
            links.push(DocumentLink { range, target });
        }
    }
    links.sort_by_key(|link| link.range.start);
    links
}

/// Where the KDoc name starting at `offset` is declared.
pub(crate) fn resolve_document_link(
    db: &RootDatabase,
    file: FileId,
    offset: usize,
) -> Option<NavigationTarget> {
    let source = db.source_file(file)?;
    let parse = hir::parse(db, source);
    let comment = comments(&parse).find(|comment| {
        let range = TextRange::of(*comment);
        (range.start as usize) < offset && offset < range.end as usize
    })?;
    let start = comment.start_byte();
    let range = kdoc_names(parse.text_of(comment))
        .into_iter()
        .map(|range| shifted(range, start))
        .find(|range| range.start as usize == offset)?;
    kdoc_target(db, source, &parse, range)?.navigation(db)
}

fn comments(parse: &Parse) -> impl Iterator<Item = SyntaxNode<'_>> {
    syntax::descendants(parse.root()).filter(|node| node.kind().contains("comment"))
}

fn shifted(range: TextRange, by: usize) -> TextRange {
    TextRange::new(range.start as usize + by, range.end as usize + by)
}

/// The web addresses in `text`, without what ends a sentence after them.
fn urls(text: &str) -> Vec<TextRange> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = ["https://", "http://"]
        .iter()
        .filter_map(|scheme| text[from..].find(scheme))
        .min()
    {
        let start = from + at;
        let length = text[start..]
            .find(|char: char| char.is_whitespace() || "<>\"'`()[]{}".contains(char))
            .unwrap_or(text.len() - start);
        let address =
            text[start..start + length].trim_end_matches(['.', ',', ';', ':', '!', '?', '*']);
        let end = start + address.len();
        let past_scheme = address
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.is_empty());
        if past_scheme {
            found.push(TextRange::new(start, end));
        }
        from = start + length.max(1);
    }
    found
}

/// The names a KDoc comment links to: in brackets (the second of
/// `[label][Name]`, never a Markdown `[label](address)`), and after the
/// tags that name a declaration.
fn kdoc_names(text: &str) -> Vec<TextRange> {
    let code = code_ranges(text);
    let in_code = |offset: usize| code.iter().any(|range| range.contains(&offset));
    let mut names = Vec::new();
    let mut from = 0;
    while let Some(open) = text[from..].find('[') {
        let start = from + open + 1;
        if in_code(start - 1) {
            from = start;
            continue;
        }
        let Some(close) = text[start..].find(']') else {
            break;
        };
        let end = start + close;
        from = end + 1;
        let next = text[end + 1..].chars().next();
        let labels_another = matches!(next, Some('[' | '('));
        if !labels_another && is_name_path(&text[start..end]) {
            names.push(TextRange::new(start, end));
        }
    }
    for tag in NAMING_TAGS {
        let mut from = 0;
        while let Some(at) = text[from..].find(tag) {
            let after = from + at + tag.len();
            from = after;
            let rest = &text[after..];
            let skipped = rest.len() - rest.trim_start_matches([' ', '\t']).len();
            let start = after + skipped;
            let length = text[start..]
                .find(|char: char| !(char.is_alphanumeric() || "_.`".contains(char)))
                .unwrap_or(text.len() - start);
            let end = start + length;
            let separated = skipped > 0;
            if separated && !in_code(start) && is_name_path(&text[start..end]) {
                names.push(TextRange::new(start, end));
            }
        }
    }
    names.sort_by_key(|range| range.start);
    names
}

/// Where a KDoc comment's `text` is code: its fenced blocks (```` ``` ````
/// lines and what's between them) and its `` `inline` `` spans.
fn code_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut fence_start: Option<usize> = None;
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        let line_end = line_start + line.len();
        let content = line
            .trim_start()
            .trim_start_matches("/**")
            .trim_start_matches('*')
            .trim_start();
        let is_fence = content.starts_with("```");
        match (is_fence, fence_start) {
            (true, None) => fence_start = Some(line_start),
            (true, Some(start)) => {
                ranges.push(start..line_end);
                fence_start = None;
            }
            (false, Some(_)) => {}
            (false, None) => ranges.extend(inline_code(line, line_start)),
        }
        line_start = line_end;
    }
    if let Some(start) = fence_start {
        ranges.push(start..text.len());
    }
    ranges
}

/// The `` `code` `` spans of `line` (starting at `offset`): each backtick
/// paired with the next; one left alone starts none.
fn inline_code(line: &str, offset: usize) -> Vec<std::ops::Range<usize>> {
    let ticks: Vec<usize> = line.match_indices('`').map(|(at, _)| offset + at).collect();
    let (pairs, _alone) = ticks.as_chunks::<2>();
    pairs
        .iter()
        .map(|[open, close]| *open..*close + 1)
        .collect()
}

/// `a`, `a.B`, `` `in`.c ``: dotted identifiers.
fn is_name_path(text: &str) -> bool {
    !text.is_empty()
        && text.split('.').all(|segment| {
            let name = segment.trim_matches('`');
            let starts_well = name
                .chars()
                .next()
                .is_some_and(|char| char.is_alphabetic() || char == '_');
            starts_well
                && name
                    .chars()
                    .all(|char| char.is_alphanumeric() || char == '_')
        })
}

/// What the KDoc name at `range` means where its comment documents.
fn kdoc_target(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
    range: TextRange,
) -> Option<KdocTarget> {
    let written = &parse.text()[range.start as usize..range.end as usize];
    let documented = documented_offset(parse, range.start as usize);
    let is_one_name = !written.contains('.');
    let parameter = is_one_name
        .then(|| documented_parameter(db, file, parse, documented, written.trim_matches('`')))
        .flatten();
    if let Some(parameter) = parameter {
        return Some(KdocTarget::Parameter(parameter));
    }
    kdoc_declaration(db, file, parse, range).map(KdocTarget::Declaration)
}

/// The parameter or type parameter named `name` of the declaration
/// starting at `documented` (a function, a constructor, a class).
fn documented_parameter(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
    documented: usize,
    name: &str,
) -> Option<NavigationTarget> {
    let declaration = syntax::descendants(parse.root()).find(|node| {
        node.start_byte() == documented && DOCUMENTED_WITH_PARAMETERS.contains(&node.kind())
    })?;
    let is_body = |node: SyntaxNode<'_>| matches!(node.kind(), "function_body" | "class_body");
    let parameter_name = syntax::descendants_pruned(declaration, is_body)
        .filter(|node| PARAMETERS.contains(&node.kind()))
        .filter_map(declared_name)
        .find(|identifier| parse.text_of(*identifier).trim_matches('`') == name)?;
    let parameter = parameter_name.parent()?;
    Some(NavigationTarget {
        file: NavigationFile::Workspace(file.file_id(db)),
        name: name.to_owned(),
        kind: SymbolKind::Variable,
        full_range: TextRange::of(parameter),
        focus_range: TextRange::of(parameter_name),
        container: declared_name(declaration).map(|owner| parse.text_of(owner).to_owned()),
    })
}

/// The name a declaration node declares: its first identifier.
fn declared_name(node: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    syntax::named_children(node)
        .find(|child| matches!(child.kind(), "simple_identifier" | "type_identifier"))
}

/// The declarations whose parameters a KDoc name may mean.
const DOCUMENTED_WITH_PARAMETERS: &[&str] = &[
    "function_declaration",
    "secondary_constructor",
    "class_declaration",
];

/// The nodes declaring a parameter or a type parameter, its name first.
const PARAMETERS: &[&str] = &["parameter", "class_parameter", "type_parameter"];

/// The declaration the KDoc name at `range` means.
fn kdoc_declaration(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
    range: TextRange,
) -> Option<ItemLocation> {
    let written = &parse.text()[range.start as usize..range.end as usize];
    let segments: Vec<Name> = written
        .split('.')
        .map(|segment| Name::new(segment.trim_matches('`')))
        .collect();
    let documented = documented_offset(parse, range.start as usize);
    let tree = hir::file_item_tree(db, file);
    let enclosing = hir::file_item_source_map(db, file).items_enclosing(&tree, documented);
    let path = Path::new(segments.iter().copied());
    if let [name] = segments[..] {
        let member = enclosing
            .iter()
            .rev()
            .find_map(|item| tree.named(Some(*item), name).first().copied());
        if let Some(member) = member {
            return Some(ItemLocation::in_file(file, member));
        }
        if let Some(class) = declared(hir::resolve_type_path(db, file, &path, documented)) {
            return Some(class);
        }
        return hir::top_level_levels(db, file, name)
            .iter()
            .find_map(|level| level.first().copied());
    }
    if let Some(class) = declared(hir::resolve_type_path(db, file, &path, documented)) {
        return Some(class);
    }
    if let Some(declaration) = declared(hir::resolve_import_path(db, file, &path)) {
        return Some(declaration);
    }
    let (member, qualifier) = segments.split_last()?;
    let qualifier = Path::new(qualifier.iter().copied());
    let class = declared(hir::resolve_type_path(db, file, &qualifier, documented))?;
    let class_tree = hir::item_tree(db, class.container);
    let found = class_tree
        .named(Some(class.item), *member)
        .first()
        .copied()?;
    Some(ItemLocation {
        container: class.container,
        item: found,
    })
}

/// The first declaration a resolution found.
fn declared(resolution: hir::Resolution) -> Option<ItemLocation> {
    resolution.declarations().first().copied()
}

/// Where the declaration the comment at `offset` documents starts: the
/// first thing after the comment that isn't one; the comment itself when
/// nothing follows.
fn documented_offset(parse: &Parse, offset: usize) -> usize {
    let Some(comment) = comments(parse).find(|comment| TextRange::of(*comment).contains(offset))
    else {
        return offset;
    };
    let mut next = comment.next_named_sibling();
    while let Some(sibling) = next {
        if !sibling.kind().contains("comment") {
            return sibling.start_byte();
        }
        next = sibling.next_named_sibling();
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spelled(text: &str, ranges: &[TextRange]) -> Vec<String> {
        ranges
            .iter()
            .map(|range| text[range.start as usize..range.end as usize].to_owned())
            .collect()
    }

    #[test]
    fn addresses_end_where_their_sentence_does() {
        let text = "// See https://kotlinlang.org/docs/kotlin-doc.html. Or (http://example.com/a?b=1), https:// alone.";
        assert_eq!(
            spelled(text, &urls(text)),
            [
                "https://kotlinlang.org/docs/kotlin-doc.html",
                "http://example.com/a?b=1"
            ]
        );
    }

    #[test]
    fn kdoc_names_are_bracketed_paths_and_what_naming_tags_name() {
        let text = "/**\n * Uses [Money] and [Money.amount] — see [the docs][Pricing], [not this](https://x.org),\n * [two words], [`in`.Out].\n * @param money not a link\n * @see Totals.sum\n * @throws IllegalStateException when …\n */";
        assert_eq!(
            spelled(text, &kdoc_names(text)),
            [
                "Money",
                "Money.amount",
                "Pricing",
                "`in`.Out",
                "Totals.sum",
                "IllegalStateException"
            ]
        );
    }
}
