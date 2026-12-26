//! Finds the name that was probably meant where one doesn't exist: tells it with the finding and
//! offers it as a fix.

use std::collections::HashMap;

use phpantom_lsp::Backend;
use phpantom_lsp::semadex::MemberKind;
use serde_json::json;
use tower_lsp_server::gen_lsp_types::*;
use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::LanguageServer;

use crate::certainty::{covered, full_name, FileFacts};
use crate::text::message;

/// More of them in one file have another reason than spelling.
const MOST: usize = 50;

/// Words of the language that stand where a class or a function can.
const CLASS_WORDS: [&str; 3] = ["static", "self", "parent"];
const FUNCTION_WORDS: [&str; 13] = ["isset", "empty", "unset", "exit", "die", "declare", "array", "list", "eval", "require", "require_once", "include", "include_once"];

/// What may stand in the place of a wrong name.
struct Meant {
    /// As the message tells it.
    shown: String,
    /// What to write there, unless the mistake is elsewhere.
    text: Option<String>,
    /// The part to compare with the wrong name.
    name: String,
}

impl Meant {
    fn new(name: &str, before: &str, after: &str) -> Self {
        let text = format!("{before}{name}");
        Self { shown: format!("{text}{after}"), text: Some(text), name: name.to_owned() }
    }
}

/// Adds to findings on a name what was probably meant.
pub fn tell(b: &Backend, facts: &FileFacts, uri: &str, text: &str, found: &mut [Diagnostic]) {
    let mut known: HashMap<(String, String), Vec<Meant>> = HashMap::new();
    let wrong = found.iter_mut().filter(|d| matches!(d.severity, Some(DiagnosticSeverity::Error | DiagnosticSeverity::Warning)));
    for d in wrong.filter(|d| matches!(&d.code, Some(Code::String(c)) if c.starts_with("unknown_"))).take(MOST) {
        let Some(Code::String(code)) = &d.code else { continue };
        // Variables depend on the place.
        let place = if code == "unknown_variable" { format!("{:?}", d.range.start) } else { String::new() };
        if let Some((names, texts)) = elsewhere(b, facts, uri, text, d) {
            d.message = format!("{}, {names} isn't imported", message(d)).into();
            d.data = Some(json!({"meant": texts}));
            continue;
        }
        let key = (code.clone(), format!("{} {} {place}", message(d), covered(text, d)));
        let best = known.entry(key).or_insert_with(|| meant(b, facts, uri, text, d));
        let Some(first) = best.first() else { continue };
        let more = best.get(1).map(|m| format!(" or `{}`", m.shown)).unwrap_or_default();
        d.message = format!("{}, did you mean `{}`{more}?", message(d), first.shown).into();
        d.data = Some(json!({"meant": best.iter().filter_map(|m| m.text.as_ref()).collect::<Vec<_>>()}));
    }
}

/// The classes or functions of exactly this name in other namespaces, for the message, and what a fix
/// writes: a forgotten `use` is a more likely mistake than another name.
fn elsewhere(b: &Backend, facts: &FileFacts, uri: &str, text: &str, d: &Diagnostic) -> Option<(String, Vec<String>)> {
    let function = match &d.code {
        Some(Code::String(c)) if c == "unknown_class" => false,
        Some(Code::String(c)) if c == "unknown_function" => true,
        _ => return None,
    };
    let written = covered(text, d);
    if written.is_empty() || written.contains('\\') || !function && b.imports(uri).iter().any(|(n, _)| n.eq_ignore_ascii_case(written)) {
        return None;
    }
    let full = full_name(facts, text, d);
    let names = if function { b.function_names() } else { b.class_names() };
    let same = |n: &&String| n.rsplit('\\').next().is_some_and(|s| s.eq_ignore_ascii_case(written)) && !n.eq_ignore_ascii_case(full.trim_start_matches('\\'));
    let mut same: Vec<String> = names.iter().filter(same).map(|n| format!("\\{n}")).collect();
    // Extensions that PHP doesn't come with are rarely meant.
    if !function {
        let rare = |n: &String| b.class_named(n.trim_start_matches('\\')).is_some_and(|c| c.from_unbundled_extension);
        if same.iter().any(|n| !rare(n)) {
            same.retain(|n| !rare(n));
        }
    }
    // PHP's own, then the nearest to the root.
    same.sort_by_cached_key(|n| (n.matches('\\').count(), n.len(), n.clone()));
    same.dedup();
    let shown = match same.as_slice() {
        [] => return None,
        [one] => format!("`{one}`"),
        [one, two] => format!("`{one}` or `{two}`"),
        [one, two, rest @ ..] => format!("`{one}`, `{two}` or {} more", rest.len()),
    };
    // The fixes for classes are there already: they add the `use`.
    Some((shown, if function { same.into_iter().take(3).collect() } else { Vec::new() }))
}

fn meant(b: &Backend, facts: &FileFacts, uri: &str, text: &str, d: &Diagnostic) -> Vec<Meant> {
    let Some(Code::String(code)) = &d.code else { return Vec::new() };
    let written = covered(text, d);
    let full = full_name(facts, text, d);
    let (path, short) = written.rsplit_once('\\').map_or(("", written), |(p, s)| (&written[..p.len() + 1], s));
    let space = full.rsplit_once('\\').map_or("", |(n, _)| n);
    let split = |n: &str| n.rsplit_once('\\').map_or((String::new(), n.to_owned()), |(s, n)| (s.to_owned(), n.to_owned()));
    let (short, all): (&str, Vec<Meant>) = match code.as_str() {
        "unknown_function" | "unknown_constant" => {
            let function = code == "unknown_function";
            let mut names = if function { b.function_names() } else { b.constant_names() };
            if !function {
                names.extend(["true", "false", "null"].map(str::to_owned));
            }
            // PHP looks into the global namespace too if no other is written.
            let fits = |s: &str| s.eq_ignore_ascii_case(space) || (path.is_empty() && s.is_empty());
            let names = names.iter().map(|n| split(n)).filter(|(s, _)| fits(s));
            let words = FUNCTION_WORDS.iter().filter(|_| function && path.is_empty()).map(|w| (String::new(), (*w).to_owned()));
            (short, names.chain(words).map(|(_, n)| Meant::new(&n, path, if function { "()" } else { "" })).collect())
        }
        "unknown_class" => {
            let imports = if path.is_empty() { b.imports(uri) } else { Vec::new() };
            let is_imported = imports.iter().any(|(n, _)| n.eq_ignore_ascii_case(short));
            let mut all: Vec<Meant> = imports.iter().filter(|(_, full)| b.class_named(full).is_some()).map(|(n, _)| Meant::new(n, "", "")).collect();
            if path.is_empty() {
                all.extend(CLASS_WORDS.iter().map(|w| Meant::new(w, "", "")));
            }
            for (s, n) in b.class_names().iter().map(|n| split(n)) {
                if is_imported {
                    if s.eq_ignore_ascii_case(space) {
                        all.push(Meant { shown: format!("{s}\\{n}"), text: None, name: n });
                    }
                } else if s.eq_ignore_ascii_case(space) {
                    all.push(Meant::new(&n, path, ""));
                } else if path.is_empty() && s.is_empty() {
                    all.push(Meant::new(&n, "\\", ""));
                }
            }
            let short = if is_imported { full.rsplit('\\').next().unwrap_or(short) } else { short };
            (short, all)
        }
        "unknown_member" => {
            // `Method A\B::c() not found`
            let mut words = message(d).split([' ', ',']);
            let kind = match words.next() {
                Some("Method") => MemberKind::Method,
                Some("Property") => MemberKind::Property,
                Some("Constant") => MemberKind::Constant,
                _ => return Vec::new(),
            };
            let Some((class, _)) = words.next().and_then(|m| m.rsplit_once("::")) else { return Vec::new() };
            let start = crate::text::offset(text, d.range.start.line, d.range.start.character);
            let before = text[..start].trim_end();
            let on_class = before.ends_with("::");
            let inside = before.trim_end_matches(['?', '-', '>', ':']).trim_end().to_ascii_lowercase();
            let inside = ["$this", "self", "static", "parent"].iter().any(|w| inside.ends_with(w));
            let sigil = if written.starts_with('$') { "$" } else { "" };
            let fits = |m: &phpantom_lsp::semadex::NamedMember| {
                let reached = match kind {
                    MemberKind::Constant => true,
                    // A parent's method is called the same way.
                    MemberKind::Method => m.is_static || !on_class || inside,
                    MemberKind::Property => m.is_static == on_class,
                };
                m.kind == kind && (m.is_public || inside) && reached
            };
            let after = if kind == MemberKind::Method { "()" } else { "" };
            let all = b.members_of(class);
            (written.trim_start_matches('$'), all.iter().filter(|m| fits(m)).map(|m| Meant::new(&m.name, sigil, after)).collect())
        }
        "unknown_variable" => {
            let at = crate::text::offset(text, d.range.start.line, d.range.start.character);
            let sigil = if written.starts_with('$') { "$" } else { "" };
            let all = b.variables_at(uri, at as u32);
            (written.trim_start_matches('$'), all.iter().map(|v| Meant::new(v.trim_start_matches('$'), sigil, "")).collect())
        }
        "unknown_named_argument" => {
            let names = d.data.as_ref().and_then(|v| v["parameters"].as_array()).into_iter().flatten().filter_map(|n| n.as_str());
            (written, names.map(|n| Meant::new(n, "", "")).collect())
        }
        _ => return Vec::new(),
    };
    nearest(short, all)
}

/// The names nearest to `wrong`, the best first. More than three equally near ones say nothing.
fn nearest(wrong: &str, all: Vec<Meant>) -> Vec<Meant> {
    let most = (wrong.chars().count() / 3).max(1);
    let lower = wrong.to_lowercase();
    let is_short = wrong.chars().count() < 3;
    let mut near: Vec<(usize, Meant)> = all
        .into_iter()
        .filter(|m| m.name != wrong)
        .filter_map(|m| {
            let name = m.name.to_lowercase();
            let far = if name == lower {
                0
            } else if is_short || name.chars().count() < 2 {
                return None;
            } else if words(wrong).is_some_and(|w| words(&m.name) == Some(w)) {
                1
            } else {
                distance(&lower, &name, most)?
            };
            Some((far, m))
        })
        .collect();
    // What starts alike is rather meant.
    let differs = |m: &Meant| lower.chars().next() != m.name.to_lowercase().chars().next();
    // So is what only a letter is missing from, or doubled in.
    let changes = |m: &Meant| {
        let name = m.name.to_lowercase();
        !(is_part(&lower, &name) || is_part(&name, &lower))
    };
    near.sort_by_cached_key(|(far, m)| (*far, differs(m), changes(m), m.shown.len(), m.shown.clone()));
    near.dedup_by(|a, b| a.1.shown == b.1.shown);
    let Some(best) = near.first().map(|n| n.0) else { return Vec::new() };
    near.retain(|n| n.0 == best);
    if near.len() > 3 && best > 1 {
        return Vec::new();
    }
    near.truncate(3);
    near.into_iter().map(|n| n.1).collect()
}

/// Whether `long` has all letters of `short` in their order.
fn is_part(short: &str, long: &str) -> bool {
    let mut rest = long.chars();
    short.chars().all(|c| rest.any(|l| l == c))
}

/// The words of `get_user_name` or `getUserName` in the order of the alphabet, if they are several.
fn words(name: &str) -> Option<Vec<String>> {
    let mut all = vec![String::new()];
    let mut was_lower = false;
    for c in name.chars() {
        if c == '_' || (c.is_uppercase() && was_lower) {
            all.push(String::new());
        }
        was_lower = c.is_lowercase() || c.is_numeric();
        if c != '_' {
            all.last_mut()?.extend(c.to_lowercase());
        }
    }
    all.retain(|w| !w.is_empty());
    all.sort();
    (all.len() > 1).then_some(all)
}

/// How many letters are missing, too many, wrong or swapped with the next, if not more than `most`.
fn distance(a: &str, b: &str, most: usize) -> Option<usize> {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > most {
        return None;
    }
    let mut rows = [vec![0; b.len() + 1], (0..=b.len()).collect::<Vec<_>>(), vec![0; b.len() + 1]];
    for i in 1..=a.len() {
        rows[2][0] = i;
        for j in 1..=b.len() {
            let other = usize::from(a[i - 1] != b[j - 1]);
            let mut n = (rows[1][j] + 1).min(rows[2][j - 1] + 1).min(rows[1][j - 1] + other);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                n = n.min(rows[0][j - 2] + 1);
            }
            rows[2][j] = n;
        }
        if rows[2].iter().min().is_none_or(|n| *n > most) {
            return None;
        }
        rows.rotate_left(1);
    }
    Some(rows[1][b.len()]).filter(|n| *n <= most)
}

/// PHPantom's fixes after the names that were probably meant.
pub async fn code_action(b: &Backend, params: CodeActionParams) -> Result<Option<Vec<CodeActionResponse>>> {
    let wants = params.context.only.as_ref().is_none_or(|o| o.contains(&CodeActionKind::QuickFix));
    let mut all = Vec::new();
    let mut is_a_word = false;
    for d in params.context.diagnostics.iter().filter(|_| wants) {
        let meant = d.data.as_ref().and_then(|v| v["meant"].as_array()).into_iter().flatten().filter_map(|m| m.as_str());
        for (i, name) in meant.enumerate() {
            is_a_word |= i == 0 && (CLASS_WORDS.contains(&name) || FUNCTION_WORDS.contains(&name));
            let edit = TextEdit { range: d.range, new_text: name.to_owned() };
            all.push(CodeActionResponse::CodeAction(CodeAction {
                title: format!("Change to '{name}'"),
                kind: Some(CodeActionKind::QuickFix),
                diagnostics: Some(vec![d.clone()]),
                is_preferred: Some(i == 0),
                edit: Some(WorkspaceEdit { changes: Some([(params.text_document.uri.clone(), vec![edit])].into()), ..WorkspaceEdit::default() }),
                ..CodeAction::default()
            }));
        }
    }
    // Nobody wants a class `staitc`.
    let creates = |a: &CodeActionResponse| matches!(a, CodeActionResponse::CodeAction(a) if a.title.starts_with("Create class '") || a.title.starts_with("Create function '"));
    let mut theirs = b.code_action(params).await?.unwrap_or_default();
    theirs.retain(|a| !(is_a_word && creates(a)));
    likeliest_import_first(&mut theirs);
    all.extend(theirs);
    Ok((!all.is_empty()).then_some(all))
}

/// Sorts the imports of one name, which are beside each other: `RuntimeException` before `pq\RuntimeException`.
fn likeliest_import_first(all: &mut [CodeActionResponse]) {
    let import = |a: &CodeActionResponse| match a {
        CodeActionResponse::CodeAction(a) => a.title.strip_prefix("Import `").map(|n| n.trim_end_matches('`').to_owned()),
        _ => None,
    };
    let same = |a: &CodeActionResponse, b: &CodeActionResponse| match (import(a), import(b)) {
        (Some(a), Some(b)) => a.rsplit('\\').next() == b.rsplit('\\').next(),
        _ => false,
    };
    for group in all.chunk_by_mut(same) {
        group.sort_by_cached_key(|a| import(a).map(|n| (n.matches('\\').count(), n.len(), n)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(wrong: &str, all: &[&str]) -> Vec<String> {
        nearest(wrong, all.iter().map(|n| Meant::new(n, "", "")).collect()).into_iter().map(|m| m.name).collect()
    }

    #[test]
    fn names_that_were_meant() {
        assert_eq!(near("array_colum", &["array_column", "array_count_values", "array"]), ["array_column"]);
        assert_eq!(near("totl", &["total", "tool", "count"]), ["total", "tool"]);
        assert_eq!(near("fromat", &["format", "from"]), ["format"]);
        assert_eq!(near("Total", &["total", "totals"]), ["total"]);
        assert_eq!(near("nameOfUser", &["userOfName", "x"]), ["userOfName"]);
        assert!(near("a", &["b", "c"]).is_empty());
        assert!(near("render", &["remove", "sender_id"]).is_empty());
    }
}
