//! semadex: the name that was probably meant where one doesn't exist.

use base_db::{Db, SourceFile};
use ide_completion::{CompletionConfig, CompletionItem, CompletionItemKind, CompletionResolve};
use ide_diagnostics::{Diagnostic, DiagnosticCode};
use syntax::{SyntaxKind, TextRange, TextSize};

/// So many misspelled names of a file are looked at; more mean that something else is wrong.
const MOST: usize = 20;

/// A name for an unknown one.
pub(crate) struct Meant {
    /// Where the unknown name is.
    pub range: TextRange,
    pub name: String,
    /// What the name needs besides, such as an import.
    pub edits: Vec<ide_db::TextEdit>,
}

/// Tells in the messages about unknown names which one was probably meant.
pub(crate) fn tell(db: &dyn Db, file: SourceFile, diagnostics: &mut [Diagnostic]) {
    let unknown = diagnostics.iter_mut().filter(|it| is_unknown(it.code));
    for diagnostic in unknown.take(MOST) {
        db.unwind_if_revision_cancelled();
        let names = not_imported(db, file, diagnostic);
        if !names.is_empty() {
            let names = names.iter().take(3).map(|it| format!("`{it}`"));
            let names = names.collect::<Vec<_>>().join(", ");
            let hint = base_db::tr!("，没有导入：{names}", ", which isn't imported: {names}");
            diagnostic.message.push_str(&hint);
            continue;
        }
        if let Some(meant) = meant(db, file, diagnostic) {
            let name = meant.name;
            let hint = base_db::tr!("，是不是 `{name}`？", ", did you mean `{name}`?");
            diagnostic.message.push_str(&hint);
        }
    }
}

pub(crate) fn is_unknown(code: DiagnosticCode) -> bool {
    matches!(
        code,
        DiagnosticCode::UnresolvedName
            | DiagnosticCode::UnresolvedType
            | DiagnosticCode::UnresolvedField
            | DiagnosticCode::UnresolvedMethod
    )
}

/// Types with the very name, which only need an import.
fn not_imported(db: &dyn Db, file: SourceFile, diagnostic: &Diagnostic) -> Vec<String> {
    let is_type = matches!(
        diagnostic.code,
        DiagnosticCode::UnresolvedType | DiagnosticCode::UnresolvedName
    );
    let text = file.text(db);
    let word = text[diagnostic.range].to_owned();
    let before = text[..diagnostic.range.start().into()].trim_end();
    if before.ends_with('.') {
        return Vec::new();
    }
    // A name with its package, or one that is no class by custom.
    if !is_type || !word.starts_with(char::is_uppercase) || word.contains(['.', ' ', '<']) {
        return Vec::new();
    }
    let found = crate::assists::types_named(db, file, &word, false);
    let mut names: Vec<String> = found.into_iter().map(|(name, _)| name).collect();
    let order = |it: &String| {
        let is_internal = ["com.sun.", "sun.", "jdk."]
            .iter()
            .any(|start| it.starts_with(start));
        (is_internal, !it.starts_with("java"), it.clone())
    };
    names.sort_by_key(order);
    names.dedup();
    names
}

pub(crate) fn meant(db: &dyn Db, file: SourceFile, diagnostic: &Diagnostic) -> Option<Meant> {
    let root = base_db::parse(db, file).syntax_node();
    let covered = root.covering_element(diagnostic.range);
    let token = match covered {
        syntax::NodeOrToken::Token(token) => token,
        // `a.b.Nam`: the last name is the unknown one.
        syntax::NodeOrToken::Node(node) => node
            .descendants_with_tokens()
            .filter_map(|it| it.into_token())
            .filter(|it| it.kind() == SyntaxKind::IDENT)
            .filter(|it| diagnostic.range.contains_range(it.text_range()))
            .last()?,
    };
    let word = token.text();
    if token.kind() != SyntaxKind::IDENT || word.len() < 3 {
        return None;
    }
    if !not_imported(db, file, diagnostic).is_empty() {
        return None;
    }
    let range = token.text_range();
    let is_call = diagnostic.code == DiagnosticCode::UnresolvedMethod;
    let fits = |item: &CompletionItem| match (&item.resolve, diagnostic.code) {
        (Some(CompletionResolve::Method { .. }), _) => is_call,
        (_, DiagnosticCode::UnresolvedMethod) => false,
        (Some(CompletionResolve::Class { .. }), code) => code != DiagnosticCode::UnresolvedField,
        (_, DiagnosticCode::UnresolvedType) => false,
        _ => matches!(item.kind, CompletionItemKind::Symbol(_)),
    };
    let config = CompletionConfig {
        snippets: false,
        unimported_types: false,
        unimported_static_members: false,
        postfix: false,
        chain_limit: 0,
        limit: usize::MAX,
        ..Default::default()
    };
    let nearest = |at: TextSize, config: &CompletionConfig| {
        let list = ide_completion::completions(db, file, at, config);
        let near = list.items.into_iter().filter(fits).filter_map(|item| {
            let name = name_of(&item).to_owned();
            Some((distance(word, &name)?, name, item))
        });
        near.min_by_key(|(distance, _, _)| *distance)
    };
    let found = nearest(range.start(), &config).or_else(|| {
        // A class that isn't imported: those that start like the word.
        let start = word.get(..word.len() / 2)?;
        let is_type = word.len() > 3 && word.starts_with(char::is_uppercase);
        let config = CompletionConfig {
            unimported_types: true,
            unimported_limit: 2_000,
            ..config
        };
        let at = range.start() + TextSize::of(start);
        (is_type && !is_call).then(|| nearest(at, &config))?
    });
    let (_, name, item) = found?;
    Some(Meant {
        range,
        name,
        edits: item.additional_edits,
    })
}

fn name_of(item: &CompletionItem) -> &str {
    let name = item.label.split(['(', '<', ' ']).next();
    name.unwrap_or(&item.label)
}

/// How far a name is from the word, when it's near enough to be meant: a third of the letters
/// may differ, as in `rustc`.
fn distance(word: &str, name: &str) -> Option<usize> {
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
    use test_fixture::fixture;

    use super::{distance, tell};

    #[test]
    fn the_name_that_was_meant_is_told_and_fits_the_place() {
        let fx = fixture(
            "\
//- /java/lang/Object.java
package java.lang;
public class Object {}
//- /java/lang/String.java
package java.lang;
public class String { public int length() { return 0; } }
//- /util/Basket.java
package util;
public class Basket {}
//- /A.java
class A {
    int price;
    int total() { return price; }
    int use(A cart, String text) {
        int amount = totl();
        cart.prize = 1;
        text.lenght();
        Baskt b = null;
        Basket c = null;
        cart.price();
        return amuont + nothing;
    }
}
",
        );
        let file = fx.files.last().unwrap().source;
        let config = ide_diagnostics::DiagnosticsConfig::default();
        let mut found = ide_diagnostics::diagnostics(&fx.db, file, &config);
        tell(&fx.db, file, &mut found);
        let unknown = found.iter().filter(|it| super::is_unknown(it.code));
        let told: Vec<String> = unknown
            .map(|it| it.message.split('`').skip(1).step_by(2).collect::<Vec<_>>())
            .map(|names| names.join(" "))
            .collect();
        let expected = [
            "totl total",
            "A prize price",
            "String lenght length",
            "Baskt Basket",
            "Basket util.Basket",
            "A price",
            "amuont amount",
            "nothing",
        ];
        let sorted = |names: &str| {
            let mut names: Vec<_> = names.split(' ').map(str::to_owned).collect();
            names.sort();
            names
        };
        let told: Vec<_> = told.iter().map(|it| sorted(it)).collect();
        let expected: Vec<_> = expected.iter().map(|it| sorted(it)).collect();
        assert_eq!(told, expected);
    }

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
