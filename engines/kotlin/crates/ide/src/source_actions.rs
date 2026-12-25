//! Source code actions on a whole file: organize its imports; fix what is
//! certain to be wrong with them and its `package` line.

use hir::{FileId, RootDatabase, SourceDatabase};
use syntax::Language;

use crate::diagnostics::imports::ImportPlacement;
use crate::diagnostics::{TextEdit, imports, package};

/// The edits that organize `file`'s imports: the unused dropped, the rest
/// sorted, each once; none when they are already.
pub(crate) fn organize_imports(db: &RootDatabase, file: FileId) -> Vec<TextEdit> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let parse = hir::parse(db, source);
    let is_kotlin = source.language(db) == Language::Kotlin;
    if !is_kotlin || !parse.errors().is_empty() {
        return Vec::new();
    }
    imports::organized(&parse, &[], &ImportPlacement::of(&parse))
}

/// The edits that fix what is certainly wrong: the imports organized, each
/// missing name only one declaration answers imported, the `package` line
/// the directory implies added.
pub(crate) fn fix_all(db: &RootDatabase, file: FileId) -> Vec<TextEdit> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let parse = hir::parse(db, source);
    let is_kotlin = source.language(db) == Language::Kotlin;
    if !is_kotlin || !parse.errors().is_empty() {
        return Vec::new();
    }
    let missing = imports::certain_missing_imports(db, source, &parse);
    let package_line: Vec<TextEdit> = package::missing_package(db, source, &parse)
        .into_iter()
        .flat_map(|diagnostic| diagnostic.fixes)
        .flat_map(|fix| fix.edits)
        .collect();
    let placement = match package_line.first() {
        Some(added_package) => {
            ImportPlacement::after_added_package(&parse, added_package.range.start as usize)
        }
        None => ImportPlacement::of(&parse),
    };
    // First: where both insert at one offset, `package` comes before the
    // imports (`joined` keeps their order).
    let mut edits = package_line;
    edits.extend(imports::organized(&parse, &missing, &placement));
    joined(edits)
}

/// `edits` in order, an insertion where another edit starts joined to it:
/// edits never touch.
fn joined(mut edits: Vec<TextEdit>) -> Vec<TextEdit> {
    edits.sort_by_key(|edit| (edit.range.start, !edit.range.is_empty()));
    let mut joined: Vec<TextEdit> = Vec::with_capacity(edits.len());
    for edit in edits {
        match joined.last_mut() {
            Some(previous)
                if previous.range.is_empty() && previous.range.start == edit.range.start =>
            {
                previous.range.end = edit.range.end;
                previous.new_text.push_str(&edit.new_text);
            }
            _ => joined.push(edit),
        }
    }
    joined
}
