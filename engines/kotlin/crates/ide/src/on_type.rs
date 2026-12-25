//! `textDocument/onTypeFormatting`'s questions about the text: which block
//! a `}` just closed, and how a line just started inside a block comment
//! goes on.

use hir::{FileId, RootDatabase, SourceDatabase};
use syntax::TextRange;

/// The text that makes a line just started in a block comment one of its
/// lines: its indentation replaced by the comment's, and `* `.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CommentContinuation {
    /// The new line's indentation.
    pub replaced: TextRange,
    pub text: String,
}

/// The `{ … }` that the `}` just before `offset` closes: the innermost
/// node that starts with `{` and ends there.
pub(crate) fn closed_block(db: &RootDatabase, file: FileId, offset: usize) -> Option<TextRange> {
    let source = db.source_file(file)?;
    let parse = hir::parse(db, source);
    let text = parse.text();
    let closes = offset > 0 && text.as_bytes().get(offset - 1) == Some(&b'}');
    if !closes {
        return None;
    }
    syntax::descendants(parse.root())
        .map(TextRange::of)
        .filter(|range| range.end as usize == offset && !range.is_empty())
        .filter(|range| text[range.start as usize..].starts_with('{'))
        .min_by_key(|range| range.len())
}

/// How the line `offset` is on goes on, when it was just started inside a
/// block comment (`/** …`, `/* …`) and doesn't continue it yet: nothing
/// but its indentation before `offset`, whatever comes after.
pub(crate) fn comment_continuation(
    db: &RootDatabase,
    file: FileId,
    offset: usize,
) -> Option<CommentContinuation> {
    let source = db.source_file(file)?;
    let parse = hir::parse(db, source);
    let text = parse.text();
    let offset = offset.min(text.len());
    let line_start = text[..offset].rfind('\n')? + 1;
    let indentation_end = line_start
        + text[line_start..]
            .find(|char: char| char != ' ' && char != '\t')
            .unwrap_or(text.len() - line_start);
    let continued = text[indentation_end..].starts_with('*');
    let typed_after_cursor = indentation_end < offset;
    if continued || typed_after_cursor {
        return None;
    }
    let previous_start = text[..line_start - 1].rfind('\n').map_or(0, |end| end + 1);
    let previous = &text[previous_start..line_start - 1];
    let in_comment = within_block_comment(&parse, line_start) || opens_comment(previous);
    if !in_comment {
        return None;
    }
    Some(CommentContinuation {
        replaced: TextRange::new(line_start, indentation_end),
        text: format!("{}* ", star_column(previous)),
    })
}

/// Whether `offset` is inside a block comment that began before it.
fn within_block_comment(parse: &syntax::Parse, offset: usize) -> bool {
    syntax::descendants(parse.root())
        .filter(|node| matches!(node.kind(), "multiline_comment" | "block_comment"))
        .map(TextRange::of)
        .any(|range| (range.start as usize) < offset && offset < range.end as usize)
}

/// A line that starts a block comment it doesn't end: `/**` just typed,
/// with no `*/` yet.
fn opens_comment(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("/*") && !trimmed.contains("*/")
}

/// The whitespace before a comment line's `*`: the `*` of `/*`, or of a
/// line that has one, so the stars line up.
fn star_column(line: &str) -> String {
    let indentation: String = line
        .chars()
        .take_while(|char| *char == ' ' || *char == '\t')
        .collect();
    let opens = line.trim_start().starts_with("/*");
    if opens {
        format!("{indentation} ")
    } else {
        indentation
    }
}
