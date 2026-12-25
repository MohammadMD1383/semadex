//! `textDocument/inlineValue`: while a debugger is stopped, which names to
//! show the values of — the parameters and locals of the function it's
//! stopped in, where they're written up to the line it's stopped on (what
//! comes after hasn't run yet).

use hir::{FileId, RootDatabase, SourceDatabase};
use rustc_hash::FxHashSet;
use syntax::{SyntaxNode, TextRange};

use crate::semantic_tokens::{SemanticToken, TokenKind, TokenModifiers, semantic_tokens};

/// A name whose value the debugger looks up by itself.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InlineValue {
    pub range: TextRange,
    pub name: String,
}

/// The nodes a debugger's frame is: a function, a lambda, an accessor, an
/// initializer.
const FRAMES: &[&str] = &[
    "function_declaration",
    "anonymous_function",
    "lambda_literal",
    "getter",
    "setter",
    "anonymous_initializer",
    "secondary_constructor",
];

/// The nodes inside a frame whose names end with them: nested frames,
/// blocks, a `for`'s variable, a `catch`'s parameter.
const SCOPES: &[&str] = &["statements", "for_statement", "catch_block"];

/// A scope inside the frame that the run has left: the names declared in
/// it mean nothing at the stop.
struct FinishedScope {
    range: TextRange,
    declared: FxHashSet<String>,
}

pub(crate) fn inline_values(
    db: &RootDatabase,
    file: FileId,
    visible: TextRange,
    stopped_at: usize,
) -> Vec<InlineValue> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let parse = hir::parse(db, source);
    let text = parse.text();
    let stopped_at = stopped_at.min(text.len());
    let Some(frame) = syntax::descendants(parse.root())
        .filter(|node| FRAMES.contains(&node.kind()))
        .filter(|node| TextRange::of(*node).contains(stopped_at))
        .min_by_key(|node| TextRange::of(*node).len())
    else {
        return Vec::new();
    };
    let frame_range = TextRange::of(frame);
    let line_end = text[stopped_at..]
        .find('\n')
        .map_or(text.len(), |line_break| stopped_at + line_break);
    let run_so_far = TextRange::new(
        frame_range.start as usize,
        line_end.min(frame_range.end as usize),
    );
    let name_of = |range: TextRange| {
        text[range.start as usize..range.end as usize]
            .trim_matches('`')
            .to_owned()
    };
    let names: Vec<SemanticToken> = semantic_tokens(db, file)
        .into_iter()
        .filter(|token| matches!(token.kind, TokenKind::Parameter | TokenKind::Variable))
        .filter(|token| {
            run_so_far.contains_range(token.range) && visible.contains_range(token.range)
        })
        .collect();
    let finished = finished_scopes(frame, stopped_at, &names, &name_of);
    names
        .iter()
        .filter(|token| {
            let name = name_of(token.range);
            let out_of_scope = finished.iter().any(|scope| {
                scope.range.contains_range(token.range) && scope.declared.contains(&name)
            });
            !out_of_scope
        })
        .map(|token| InlineValue {
            range: token.range,
            name: name_of(token.range),
        })
        .collect()
}

/// The scopes inside `frame` the run has left by `stopped_at`, with the
/// names `names` declares in each.
fn finished_scopes(
    frame: SyntaxNode<'_>,
    stopped_at: usize,
    names: &[SemanticToken],
    name_of: &impl Fn(TextRange) -> String,
) -> Vec<FinishedScope> {
    syntax::descendants(frame)
        .filter(|node| *node != frame)
        .filter(|node| FRAMES.contains(&node.kind()) || SCOPES.contains(&node.kind()))
        .map(TextRange::of)
        .filter(|range| !range.contains(stopped_at))
        .map(|range| FinishedScope {
            range,
            declared: names
                .iter()
                .filter(|token| token.modifiers.has(TokenModifiers::DECLARATION))
                .filter(|token| range.contains_range(token.range))
                .map(|token| name_of(token.range))
                .collect(),
        })
        .filter(|scope| !scope.declared.is_empty())
        .collect()
}
