//! semadex: the name that was probably meant where one doesn't exist.

use hir::{RootDatabase, SourceFile};
use syntax::TextRange;

use crate::{
    CompletionKind,
    diagnostics::{Fix, TextEdit, imports::Wanted},
};

/// The name in scope, of the receiver or to import that is spelled almost like the one at
/// `range`, and the fix that puts it there.
pub(crate) fn meant(
    db: &RootDatabase,
    file: SourceFile,
    range: TextRange,
    wanted: &Wanted,
) -> Option<(String, Fix)> {
    let text = file.text(db);
    let word = text.get(range.as_range())?;
    if word.len() < 3 || word.starts_with('`') {
        return None;
    }
    let after = text[range.end as usize..].trim_start_matches([' ', '\t']);
    let is_call = after.starts_with(['(', '{', '<']);
    let items = crate::completion::alike(db, file.file_id(db), range.start as usize, word);
    let fitting = items.into_iter().filter(|item| match item.kind {
        CompletionKind::Function | CompletionKind::Method => is_call,
        CompletionKind::Object => true,
        CompletionKind::NamedArgument | CompletionKind::Package => false,
        CompletionKind::Class
        | CompletionKind::Interface
        | CompletionKind::Enum
        | CompletionKind::TypeAlias => {
            *wanted == Wanted::Classifier || is_call || after.starts_with(['.', ':'])
        }
        _ => !is_call && *wanted != Wanted::Classifier,
    });
    let nearest = fitting.min_by_key(|item| (distance(word, &item.label), item.relevance))?;
    let name = nearest.insert_text().into_owned();
    let mut edits = vec![TextEdit {
        range,
        new_text: name.clone(),
    }];
    edits.extend(nearest.import_edit);
    let fix = Fix {
        label: format!("Change to `{name}`"),
        edits,
    };
    Some((name, fix))
}

/// How far a name is from the word, when it's near enough to be meant: a third of the letters
/// may differ, as in `rustc`.
pub(crate) fn distance(word: &str, name: &str) -> Option<usize> {
    if word == name || name.is_empty() {
        return None;
    }
    if word.eq_ignore_ascii_case(name) {
        return Some(0);
    }
    let most = word.chars().count().max(3) / 3;
    if word.len().abs_diff(name.len()) > most {
        return None;
    }
    Some(letters_apart(word, name)).filter(|apart| *apart <= most)
}

/// Letters to add, leave out, change or swap with the next one.
fn letters_apart(one: &str, other: &str) -> usize {
    let (one, other): (Vec<char>, Vec<char>) = (one.chars().collect(), other.chars().collect());
    let width = other.len() + 1;
    let mut before = vec![0; width];
    let mut last: Vec<usize> = (0..width).collect();
    for i in 1..=one.len() {
        let mut row = vec![i; width];
        for j in 1..width {
            let changed = usize::from(one[i - 1] != other[j - 1]);
            row[j] = (last[j] + 1).min(row[j - 1] + 1).min(last[j - 1] + changed);
            if i > 1 && j > 1 && one[i - 1] == other[j - 2] && one[i - 2] == other[j - 1] {
                row[j] = row[j].min(before[j - 2] + 1);
            }
        }
        before = std::mem::replace(&mut last, row);
    }
    last[other.len()]
}

#[cfg(test)]
mod tests {
    use super::distance;

    #[test]
    fn a_third_of_the_letters_may_differ() {
        assert_eq!(distance("totl", "total"), Some(1));
        assert_eq!(distance("sun", "sum"), Some(1));
        assert_eq!(distance("lenght", "length"), Some(1));
        assert_eq!(distance("tostring", "toString"), Some(0));
        assert_eq!(distance("isEmtpy", "isEmpty"), Some(1));
        assert_eq!(distance("get", "set"), Some(1));
        assert_eq!(distance("open", "close"), None);
        assert_eq!(distance("same", "same"), None);
    }
}
