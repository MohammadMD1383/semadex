//! semadex: imports what new code needs, and takes out imports that only
//! the old code needed.

use hir::{
    ItemKind, ItemLocation, Name, Path, Resolution, RootDatabase, Signature, SourceFile, Ty,
};
use syntax::{Parse, SyntaxNode, TextRange};

use super::pattern::{Match, Needed, is_identifier, leaves, name_text, needed};
use super::rewrite::Rewriter;
use super::{ShapeChange, type_of};
use crate::TextEdit;
use crate::diagnostics::imports::{ImportPlacement, Wanted, importable};

pub(super) fn follow(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
    rewriter: &Rewriter<'_, '_>,
    change: &mut ShapeChange,
) {
    let Some(first) = rewriter.matches.first() else {
        return;
    };
    let mut names: Vec<Needed> = Vec::new();
    let mut members: Vec<(String, Option<Ty>)> = Vec::new();
    if let Some(reading) = rewriter.new.and_then(|new| new.reading_for(first.node)) {
        for root in reading.roots() {
            names.extend(needed(reading.source(), root));
            for node in syntax::descendants(root) {
                members.extend(member(db, file, reading.source(), node, first));
            }
        }
    }
    let mut paths = Vec::new();
    for one in &names {
        match missing(db, file, first, one) {
            Missing::Nothing => {}
            Missing::Import(path) => paths.push(path),
            Missing::Unknown => change.unknown.push(one.name.clone()),
        }
    }
    for (name, receiver) in &members {
        match missing_extension(db, file, name, receiver.as_ref()) {
            Missing::Nothing => {}
            Missing::Import(path) => paths.push(path),
            Missing::Unknown => change.unknown.push(name.clone()),
        }
    }
    paths.sort();
    paths.dedup();
    change.unknown.sort();
    change.unknown.dedup();
    let kept: Vec<&str> = names
        .iter()
        .map(|one| &one.name[..])
        .chain(members.iter().map(|(name, _)| &name[..]))
        .collect();
    let removed = unused(parse, rewriter, &kept);
    change.edits.extend(removed);
    if !paths.is_empty() {
        change
            .edits
            .push(ImportPlacement::of(parse).edit_all(&paths));
    }
}

enum Missing {
    Nothing,
    Import(String),
    /// Nothing or several things have the name.
    Unknown,
}

/// The name after `$a.`, with the type of what `$a` stands for.
fn member(
    db: &RootDatabase,
    file: SourceFile,
    source: &str,
    node: SyntaxNode<'_>,
    found: &Match<'_>,
) -> Option<(String, Option<Ty>)> {
    let parent = node.parent()?;
    let receiver = match parent.kind() {
        "navigation_suffix" => syntax::named_children(parent.parent()?).next()?,
        "infix_expression" => syntax::named_children(parent).next()?,
        _ => return None,
    };
    let is_member = node.kind() == "simple_identifier"
        && receiver.id() != node.id()
        && (parent.kind() == "navigation_suffix"
            || syntax::named_children(parent).nth(1)?.id() == node.id());
    let name = name_text(source, node);
    let gap = super::pattern::gap(source, receiver);
    let is_gap = gap.is_some() || receiver.kind().ends_with("_literal");
    if !is_member || !is_gap || name.starts_with("__") {
        return None;
    }
    let ty = gap
        .and_then(|(gap, _)| found.capture(&gap))
        .and_then(|capture| type_of(db, file, capture));
    Some((name.to_owned(), ty))
}

fn missing(db: &RootDatabase, file: SourceFile, found: &Match<'_>, needed: &Needed) -> Missing {
    let name = Name::new(&needed.name);
    let at = found.node.start_byte();
    if needed.is_type || needed.name.starts_with(char::is_uppercase) {
        let there = hir::resolve_type_path(db, file, &Path::new([name]), at);
        if there != Resolution::Unresolved {
            return Missing::Nothing;
        }
    }
    let is_there = hir::top_level_levels(db, file, name)
        .iter()
        .flatten()
        .any(|one| needed.is_type || !is_extension(db, *one));
    if is_there {
        return Missing::Nothing;
    }
    let wanted = match needed.is_type {
        true => Wanted::Classifier,
        false => Wanted::Value,
    };
    if !needed.is_type && is_near(db, file, name, at) {
        return Missing::Nothing;
    }
    best(importable(db, file, name, &wanted))
}

/// Whether a name is a local or a member of what is around the code.
fn is_near(db: &RootDatabase, file: SourceFile, name: Name, at: usize) -> bool {
    let text = file.text(db);
    let mut probed = text.to_string();
    probed.insert_str(at, hir::PLACEHOLDER);
    let Some(scope) = hir::completion_scope(db, file, probed.into(), at as u32, true) else {
        return false;
    };
    let types = hir::Types::new(db, file);
    let has = |receiver: &Ty| !types.members_named(receiver, name).is_empty();
    scope.locals.iter().any(|local| local.name == name) || scope.receivers.iter().any(has)
}

fn missing_extension(
    db: &RootDatabase,
    file: SourceFile,
    name: &str,
    receiver: Option<&Ty>,
) -> Missing {
    let name = Name::new(name);
    let extends = |one: ItemLocation| {
        is_extension(db, one)
            && receiver.is_none_or(|receiver| hir::extends(db, file, one, receiver))
    };
    let mut visible = hir::top_level_levels(db, file, name)
        .iter()
        .flatten()
        .copied()
        .collect::<Vec<_>>()
        .into_iter();
    if visible.any(extends) {
        return Missing::Nothing;
    }
    // Without the type, a member may have the name: the check says it.
    let Some(receiver) = receiver else {
        return Missing::Nothing;
    };
    let types = hir::Types::new(db, file);
    let non_null = receiver.clone().non_null();
    if !types.members_named(&non_null, name).is_empty()
        || !types.java_getters(&non_null, name).is_empty()
    {
        return Missing::Nothing;
    }
    best(importable(
        db,
        file,
        name,
        &Wanted::Extension(receiver.clone()),
    ))
}

fn is_extension(db: &RootDatabase, declaration: ItemLocation) -> bool {
    let tree = hir::item_tree(db, declaration.container);
    let item = tree.item(declaration.item);
    let has_receiver = match &item.signature {
        Signature::Function { receiver, .. } | Signature::Property { receiver, .. } => {
            receiver.is_some()
        }
        _ => false,
    };
    has_receiver && !matches!(item.kind, ItemKind::Class(_))
}

fn best(mut paths: Vec<String>) -> Missing {
    paths.sort_by_key(|path| rank(path));
    match &paths[..] {
        [only] => Missing::Import(only.clone()),
        [first, second, ..] if rank(first) < rank(second) => Missing::Import(first.clone()),
        _ => Missing::Unknown,
    }
}

/// Kotlin's first, then the JDK's, then the project and its libraries, then
/// what no one should use.
fn rank(path: &str) -> u8 {
    let starts = |all: &[&str]| all.iter().any(|start| path.starts_with(start));
    if starts(&["com.sun.", "sun.", "jdk."]) {
        4
    } else if starts(&["kotlin."]) {
        0
    } else if starts(&["java.util."]) {
        1
    } else if starts(&["java."]) {
        2
    } else {
        3
    }
}

/// The edits that take out imports that only the old code needed.
fn unused(parse: &Parse, rewriter: &Rewriter<'_, '_>, kept: &[&str]) -> Vec<TextEdit> {
    let text = parse.text();
    let is_gone = |node: SyntaxNode<'_>| {
        let range = TextRange::of(node);
        rewriter.matches.iter().any(|found| {
            let is_kept = found.captures.iter().any(|capture| {
                let lambda = capture.lambda.map(TextRange::of);
                capture.range.contains_range(range)
                    || lambda.is_some_and(|lambda| lambda.contains_range(range))
            });
            found.range.contains_range(range) && !is_kept
        })
    };
    let is_header =
        |node: SyntaxNode<'_>| matches!(node.kind(), "import_header" | "package_header");
    let mut gone: Vec<&str> = Vec::new();
    let mut used: Vec<&str> = kept.to_vec();
    for node in syntax::descendants_pruned(parse.root(), is_header) {
        if is_identifier(node) {
            let name = name_text(text, node);
            match is_gone(node) {
                true => gone.push(name),
                false => used.push(name),
            }
        } else if node.kind().ends_with("comment") {
            let is_word = |char: char| char.is_alphanumeric() || char == '_';
            used.extend(text[node.byte_range()].split(|char| !is_word(char)));
        }
    }
    let headers = syntax::descendants(parse.root()).filter(|node| node.kind() == "import_header");
    let is_unused = |header: &SyntaxNode<'_>| {
        let shown = &text[header.byte_range()];
        let name = leaves(*header).filter(|leaf| is_identifier(*leaf)).last();
        name.is_some_and(|name| {
            let name = name_text(text, name);
            !shown.contains('*') && gone.contains(&name) && !used.contains(&name)
        })
    };
    headers
        .filter(is_unused)
        .map(|header| TextEdit {
            range: rewriter.with_its_line(super::pattern::trimmed(text, header)),
            new_text: String::new(),
        })
        .collect()
}
