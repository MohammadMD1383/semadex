//! Which name was probably meant by one that doesn't exist.

use crate::create::is_dataclass;
use crate::imports::{Source, absolute, package_of};
use crate::members::{class_at, module};
use crate::signature::function_at;
use crate::turn::nodes;
use crate::text;
use ruff_db::diagnostic::Diagnostic;
use ruff_db::files::File;
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use serde_json::{Value, json};
use ty_module_resolver::ModuleName;
use ty_project::ProjectDatabase;
use ty_python_semantic::types::certainty;

/// The name in its place, for the kinds of problems that come from a misspelled one.
pub fn by(db: &ProjectDatabase, file: File, d: &Diagnostic) -> Option<(TextRange, String)> {
    let code = d.id();
    if !["unresolved-reference", "missing-attribute", "missing-module-member", "unknown-argument", "import-not-found"].contains(&code.as_str()) {
        return None;
    }
    let range = d.range()?;
    let s = Source::new(db, file);
    let all = nodes(&s, range);
    let (at, near) = all.iter().find_map(|n| match n {
        AnyNodeRef::ExprName(n) if code.as_str() == "unresolved-reference" => {
            // `math.pi` without the import is no misspelled `path`.
            let is_module = s.model.resolve_module(Some(n.id.as_str()), 0).is_some();
            let names = if is_module { vec![] } else { s.model.scoped_completions((*n).into()) };
            Some((n.range(), names.into_iter().map(|c| c.name.to_string()).collect::<Vec<_>>()))
        }
        AnyNodeRef::ExprAttribute(a) if code.as_str() == "missing-attribute" => Some((a.attr.range(), s.model.attribute_completions(a).into_iter().map(|c| c.name.to_string()).collect())),
        AnyNodeRef::Alias(a) if code.as_str() == "missing-module-member" => {
            let from = all.iter().find_map(|n| if let AnyNodeRef::StmtImportFrom(i) = n { Some(*i) } else { None })?;
            Some((a.name.range(), s.model.from_import_completions(from).into_iter().map(|c| c.name.to_string()).collect()))
        }
        AnyNodeRef::Keyword(k) if code.as_str() == "unknown-argument" => {
            let call = all.iter().find_map(|n| if let AnyNodeRef::ExprCall(c) = n { Some(*c) } else { None })?;
            let given: Vec<&str> = call.arguments.keywords.iter().filter_map(|k| k.arg.as_ref()).map(|n| n.as_str()).collect();
            let taken = parameters(db, &s, call)?.into_iter().filter(|n| !given.contains(&n.as_str())).collect();
            Some((k.arg.as_ref()?.range(), taken))
        }
        AnyNodeRef::StmtImportFrom(i) if code.as_str() == "import-not-found" => {
            let (own, is_init) = module(db, &s);
            let written = i.module.as_ref()?;
            let above = absolute(i.level, None, package_of(&own, is_init)).filter(|_| i.level > 0).unwrap_or_default();
            part(&s, &above, written)
        }
        AnyNodeRef::Alias(a) if code.as_str() == "import-not-found" && !all.iter().any(|n| matches!(n, AnyNodeRef::StmtImportFrom(_))) => part(&s, "", &a.name),
        _ => None,
    })?;
    let written = s.str(at);
    let best = nearest(written, near.iter().map(String::as_str))?;
    Some((at, best.to_string()))
}

/// The change as a fix of a diagnostic.
pub fn fix(db: &ProjectDatabase, file: File, at: TextRange, name: &str) -> Value {
    json!({"title": format!("Change to `{name}`"), "edits": [{"range": text::range(db, file, at), "newText": name}]})
}

/// The part of a module's name that doesn't exist, and what is there.
fn part(s: &Source, above: &str, written: &ast::Identifier) -> Option<(TextRange, Vec<String>)> {
    let mut known = above.to_string();
    let mut at = written.start();
    for name in written.as_str().split('.') {
        let next = if known.is_empty() { name.to_string() } else { format!("{known}.{name}") };
        if s.model.resolve_module(Some(&next), 0).is_none() {
            let near = if known.is_empty() { s.model.import_completions() } else { s.model.import_submodule_completions_for_name(&ModuleName::new(&known)?) };
            let range = TextRange::at(at, TextSize::of(name));
            return (s.str(range) == name).then(|| (range, near.into_iter().map(|c| c.name.to_string()).collect()));
        }
        known = next;
        at += TextSize::of(name) + TextSize::new(1);
    }
    None
}

/// The names that a call can give values to.
fn parameters(db: &ProjectDatabase, s: &Source, call: &ast::ExprCall) -> Option<Vec<String>> {
    let (file, at, _) = certainty::definition(&s.model, &call.func)?;
    let t = Source::new(db, file);
    let of = |f: &ast::StmtFunctionDef| f.parameters.args.iter().chain(&f.parameters.kwonlyargs).map(|p| p.parameter.name.to_string()).filter(|n| n != "self").collect();
    match class_at(&t, at) {
        Some(c) if is_dataclass(c) => Some(c.body.iter().filter_map(|b| if let Stmt::AnnAssign(a) = b { if let Expr::Name(n) = &*a.target { Some(n.id.to_string()) } else { None } } else { None }).collect()),
        Some(c) => c.body.iter().find_map(|b| b.as_function_def_stmt().filter(|f| f.name.as_str() == "__init__")).map(of),
        None => function_at(t.body(), at).map(|f| of(f.function)),
    }
}

/// The name most like it, if one is like it: at most one letter in three is wrong.
fn nearest<'a>(wrong: &str, names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let words = |n: &str| {
        let mut all: Vec<String> = n.to_lowercase().split('_').map(str::to_string).collect();
        all.sort();
        all
    };
    let length = wrong.chars().count();
    let most = (length / 3).max(1);
    let own = words(wrong);
    let cost = |n: &str| {
        if n.eq_ignore_ascii_case(wrong) || own.len() > 1 && words(n) == own {
            return Some(0);
        }
        // Any other short name is only one letter away.
        let d = if length < 3 { usize::MAX } else { distance(wrong, n, most) };
        (d <= most).then_some(d)
    };
    let is_hidden = |n: &str| n.starts_with('_') && !wrong.starts_with('_');
    names.filter(|n| *n != wrong && !is_hidden(n)).filter_map(|n| Some((cost(n)?, n))).min().map(|(_, n)| n)
}

/// How many letters are added, gone, other ones, or changed places with the next.
fn distance(a: &str, b: &str, most: usize) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > most {
        return usize::MAX;
    }
    let mut rows = vec![vec![0; b.len() + 1]; a.len() + 1];
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            rows[i][j] = if i == 0 || j == 0 {
                i + j
            } else {
                let mut least = (rows[i - 1][j] + 1).min(rows[i][j - 1] + 1).min(rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]));
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    least = least.min(rows[i - 2][j - 2] + 1);
                }
                least
            };
        }
    }
    rows[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::nearest;

    #[test]
    fn finds_the_name_that_was_meant() {
        let names = ["total", "price", "OrderedDict", "get_name", "_hidden", "x1", "path"];
        for (wrong, meant) in [("totl", Some("total")), ("prcie", Some("price")), ("ordereddict", Some("OrderedDict")), ("name_get", Some("get_name")), ("hidden", None), ("x2", None), ("cart", None), ("pat", Some("path"))] {
            assert_eq!(nearest(wrong, names.into_iter()), meant, "{wrong}");
        }
    }
}
