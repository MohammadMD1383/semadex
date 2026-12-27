//! semadex: uses of a function that don't have its name: `a + b` of `plus`, `for` of `iterator`,
//! `val (a, b) = pair` of what a data class is given, `this(…)` of a constructor.

use hir::{FileId, ItemKind, ItemLocation, Language, Modifiers, RootDatabase, SourceDatabase};
use rayon::prelude::*;

use crate::references::FileRange;

/// What a file has to contain to call the function, `None` when it always has its name.
fn signs(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "plus" | "unaryPlus" => &["+"],
        "minus" | "unaryMinus" => &["-"],
        "times" => &["*"],
        "div" => &["/"],
        "rem" => &["%"],
        "plusAssign" => &["+="],
        "minusAssign" => &["-="],
        "timesAssign" => &["*="],
        "divAssign" => &["/="],
        "remAssign" => &["%="],
        "inc" => &["++"],
        "dec" => &["--"],
        "not" => &["!"],
        "rangeTo" => &[".."],
        "rangeUntil" => &["..<"],
        "get" | "set" => &["["],
        "contains" => &["in "],
        "iterator" | "hasNext" | "next" => &["for"],
        "getValue" | "setValue" | "provideDelegate" => &["by "],
        "compareTo" => &["<", ">"],
        "equals" => &["==", "!="],
        "invoke" => &["(", "{"],
        "constructor" => &["this", "super", ":", "enum"],
        _ if is_component(name) => &["("],
        _ => return None,
    })
}

fn is_component(name: &str) -> bool {
    name.strip_prefix("component")
        .is_some_and(|index| index.parse::<usize>().is_ok())
}

/// The name by which `declaration` is called without being named.
fn called_as(db: &RootDatabase, declaration: ItemLocation) -> Option<String> {
    let tree = hir::item_tree(db, declaration.container);
    let item = tree.item(declaration.item);
    let name = item.name.to_string();
    let is_operator = item.modifiers.contains(Modifiers::OPERATOR)
        || item.modifiers.contains(Modifiers::OVERRIDE);
    match item.kind {
        ItemKind::Constructor | ItemKind::Class(_) => Some("constructor".to_owned()),
        ItemKind::Function if is_operator => signs(&name).is_some().then_some(name),
        ItemKind::Property { .. } => {
            let class = tree.item(item.parent?);
            let is_data = class.modifiers.contains(Modifiers::DATA);
            is_data.then(|| "component1".to_owned())
        }
        _ => None,
    }
}

/// Where the workspace calls one of `declarations` without its name.
pub(crate) fn implicit_uses(db: &RootDatabase, declarations: &[ItemLocation]) -> Vec<FileRange> {
    let called: Vec<(ItemLocation, String)> = declarations
        .iter()
        .filter_map(|declaration| Some((*declaration, called_as(db, *declaration)?)))
        .collect();
    if called.is_empty() {
        return Vec::new();
    }
    let files: Vec<FileId> = db
        .all_files()
        .into_iter()
        .filter(|file| file.language(db) == Language::Kotlin)
        .filter(|file| {
            let text = file.text(db);
            called.iter().any(|(declaration, name)| {
                let signs = signs(name).unwrap_or_default();
                signs.iter().any(|sign| text.contains(sign))
                    && (!is_component(name) || may_take_apart(text))
                    && hir::sees(db, *file, *declaration)
            })
        })
        .map(|file| file.file_id(db))
        .collect();
    let size = files.len().div_ceil(rayon::current_num_threads().max(1));
    let work: Vec<(RootDatabase, Vec<FileId>)> = files
        .chunks(size.max(1))
        .map(|chunk| (db.clone(), chunk.to_vec()))
        .collect();
    work.into_par_iter()
        .flat_map(|(snapshot, chunk)| {
            let in_file = |file| uses_in(&snapshot, file, declarations);
            chunk.into_iter().flat_map(in_file).collect::<Vec<_>>()
        })
        .collect()
}

fn uses_in(db: &RootDatabase, file: FileId, declarations: &[ItemLocation]) -> Vec<FileRange> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    hir::infer_file(db, source)
        .implicit_calls()
        .into_iter()
        .filter(|call| {
            call.functions
                .iter()
                .any(|function| declarations.contains(function))
        })
        .map(|call| FileRange {
            file,
            range: call.range,
        })
        .collect()
}

/// `val (a, b)`, `for ((a, b) in …)` or `{ (a, b) -> … }`.
fn may_take_apart(text: &str) -> bool {
    text.match_indices('(').any(|(at, _)| {
        let before = text[..at].trim_end();
        ["val", "var", "(", "{", ","]
            .iter()
            .any(|word| before.ends_with(word))
    })
}
