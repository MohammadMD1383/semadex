//! semadex: what `this@Outer`, `super@Outer` and `return@forEach` name: a class, a
//! function, or the function that a lambda is given to.

use hir::{FileId, Language, RootDatabase, SourceDatabase};
use syntax::{SyntaxNode, TextRange, named_children};

pub(crate) fn of(db: &RootDatabase, file: FileId, offset: usize) -> Option<(TextRange, usize)> {
    let source = db
        .source_file(file)
        .filter(|source| source.language(db) == Language::Kotlin)?;
    at(&hir::parse(db, source), offset)
}

/// The name after the `@` at `offset`, and the place of the name that it is
/// taken from. `None` for one that is written before what it names (`outer@
/// for …`).
fn at(parse: &syntax::Parse, offset: usize) -> Option<(TextRange, usize)> {
    let root = parse.root();
    let is_label = |node: &SyntaxNode<'_>| {
        let parent = node.parent().map(|parent| parent.kind());
        match node.kind() {
            "type_identifier" | "simple_identifier" => {
                matches!(parent, Some("this_expression" | "super_expression"))
                    && parse.text()[..node.start_byte()].ends_with('@')
            }
            "label" => parent == Some("jump_expression"),
            _ => false,
        }
    };
    let label = [Some(offset), offset.checked_sub(1)]
        .into_iter()
        .flatten()
        .filter_map(|at| root.named_descendant_for_byte_range(at, at + 1))
        .find(is_label)?;
    let text = parse.text_of(label);
    let name = text.trim_matches('@');
    let start = label.start_byte() + text.find(name)?;
    let range = TextRange::new(start, start + name.len());
    let mut around = label;
    while let Some(above) = around.parent() {
        if named_label(parse, above) == Some(name) {
            return None;
        }
        let named = match above.kind() {
            "class_declaration" | "object_declaration" => {
                named_children(above).find(|child| child.kind() == "type_identifier")
            }
            "function_declaration" => {
                named_children(above).find(|child| child.kind() == "simple_identifier")
            }
            "lambda_literal" => given_to(above),
            _ => None,
        };
        if let Some(named) = named.filter(|named| parse.text_of(*named) == name) {
            return Some((range, named.start_byte()));
        }
        around = above;
    }
    None
}

/// The label written before `node`.
fn named_label<'text>(parse: &'text syntax::Parse, node: SyntaxNode<'_>) -> Option<&'text str> {
    let before = node.prev_named_sibling()?;
    (before.kind() == "label").then(|| parse.text_of(before).trim_matches('@'))
}

/// The name of the function that `lambda` is an argument of.
fn given_to(lambda: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let mut around = lambda.parent()?;
    while matches!(
        around.kind(),
        "annotated_lambda" | "value_argument" | "value_arguments" | "call_suffix"
    ) {
        around = around.parent()?;
    }
    if around.kind() != "call_expression" {
        return None;
    }
    let callee = around.named_child(0)?;
    match callee.kind() {
        "simple_identifier" => Some(callee),
        "navigation_expression" => named_children(callee)
            .filter(|part| part.kind() == "navigation_suffix")
            .last()
            .and_then(|suffix| {
                named_children(suffix).find(|part| part.kind() == "simple_identifier")
            }),
        _ => None,
    }
}
