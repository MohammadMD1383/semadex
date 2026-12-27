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
use ty_project::{ProjectDatabase, SemanticDb as _};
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
            // `rteurn False`, `form . import a`.
            if is_in_broken_line(&s, n.range()) {
                let has_import = s.str(TextRange::new(n.end(), s.line_end(n.end()))).contains(" import ");
                let words = if has_import { &["from"] } else { KEYWORDS };
                if nearest(n.id.as_str(), words.iter().copied()).is_some() {
                    return Some((n.range(), words.iter().map(|k| k.to_string()).collect::<Vec<_>>()));
                }
            }
            let names = if is_module { vec![] } else { s.model.scoped_completions((*n).into()) };
            let later = given_later(&s, &all, n.range());
            Some((n.range(), names.into_iter().map(|c| c.name.to_string()).filter(|n| !later.contains(n)).collect::<Vec<_>>()))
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

/// Names of the function or module that have no value yet at a place: `with Client() as client`.
fn given_later(s: &Source, around: &[AnyNodeRef], at: TextRange) -> Vec<String> {
    let mut parameters = Vec::new();
    let mut body = s.body();
    for n in around {
        if let AnyNodeRef::StmtFunctionDef(f) = n
            && f.body.iter().any(|b| b.range().contains_range(at))
        {
            body = &f.body;
            parameters.extend(f.parameters.iter().map(|p| p.name().to_string()));
            break;
        }
    }
    let in_loop = |name: TextRange| {
        around.iter().any(|n| match n {
            AnyNodeRef::StmtWhile(w) => w.range().contains_range(name),
            AnyNodeRef::StmtFor(f) => f.range().contains_range(name) && !f.iter.range().contains_range(at),
            _ => false,
        })
    };
    // `x = f(y)`, `for x in y`, `class X(Y)`: the value comes after what is asked for.
    let statement = around.iter().find(|n| n.is_statement()).map_or(at, |n| n.range());
    let all = crate::scopes::bound(body);
    let has_value = |name: &str| parameters.iter().any(|p| p == name) || all.iter().any(|(n, r)| *n == name && (r.end() <= at.start() && !statement.contains_range(*r) || in_loop(*r)));
    all.iter().filter(|(n, _)| !has_value(n)).map(|(n, _)| n.to_string()).collect()
}

const KEYWORDS: &[&str] = &[
    "and", "assert", "async", "await", "class", "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "import", "lambda", "nonlocal", "not", "raise", "return", "while", "with",
    "yield",
];

/// Whether the line isn't Python, so that a name in it may be none.
pub fn is_in_broken_line(s: &Source, at: TextRange) -> bool {
    let line = TextRange::new(s.line_start(at.start()), s.line_end(at.end()));
    s.parsed.errors().iter().any(|e| line.contains_inclusive(e.location.start()))
}

/// How an annotation can name a class that stands further down, or the one that it is in.
pub fn early(db: &ProjectDatabase, file: File, range: TextRange) -> Option<Vec<Value>> {
    let s = Source::new(db, file);
    let all = nodes(&s, range);
    let AnyNodeRef::ExprName(name) = all.iter().find(|n| matches!(n, AnyNodeRef::ExprName(_)))? else { return None };
    if !crate::scopes::bound(s.body()).iter().any(|(n, at)| *n == name.id.as_str() && class_at(&s, *at).is_some_and(|c| c.name.range() == *at)) {
        return None;
    }
    let is_it = |e: &Expr| e.range().contains_range(name.range());
    let whole = all.iter().find_map(|n| match n {
        AnyNodeRef::Parameter(p) => p.annotation.as_deref().filter(|a| is_it(a)),
        AnyNodeRef::StmtFunctionDef(f) => f.returns.as_deref().filter(|a| is_it(a)),
        AnyNodeRef::StmtAnnAssign(a) => Some(&*a.annotation).filter(|a| is_it(a)),
        _ => None,
    })?;
    let imported = |lines: &[String]| {
        let first = s.body().iter().find(|b| !crate::imports::is_docstring(b));
        match first {
            Some(Stmt::ImportFrom(i)) if i.module.as_ref().is_some_and(|m| m == "__future__") => (TextRange::empty(i.start()), format!("{}\n", lines[0])),
            Some(b) if b.start() == s.body()[0].start() => {
                let (at, text) = crate::imports::add_imports(&s, lines);
                // Before all other imports.
                if at.start() > b.start() { (TextRange::empty(s.line_start(b.start())), format!("{}\n\n", lines[0])) } else { (at, text) }
            }
            _ => (TextRange::empty(s.body()[0].end()), format!("\n\n{}", lines[0])),
        }
    };
    let edit = |(at, text): (TextRange, String)| json!([{"range": text::range(db, file, at), "newText": text}]);
    let mut out = vec![json!({"title": "Add `from __future__ import annotations`", "edits": edit(imported(&["from __future__ import annotations".to_string()]))})];
    let text = s.str(whole.range());
    if !text.contains(['"', '\'', '\n']) {
        out.push(json!({"title": "Put the type in quotes", "edits": edit((whole.range(), format!("\"{text}\"")))}));
    }
    Some(out)
}

/// How far away a module is: of the project, of Python, of a package that the project asks for, or of another one.
pub fn distance_of(db: &ProjectDatabase, file: File, name: &str) -> u32 {
    let model = ty_python_semantic::SemanticModel::new(db, db.program_file(file));
    let top = name.split('.').next().unwrap_or("");
    let Some(module) = model.resolve_module(Some(top), 0) else { return 5 };
    let Some(path) = module.search_path(db) else { return 5 };
    if path.is_first_party() {
        0
    } else if path.is_standard_library() {
        // `xml.parsers.expat.errors.codes` is hardly ever meant.
        if name.matches('.').count() > 2 { 4 } else { 1 }
    } else if crate::certain::is_wanted(db, top) {
        2
    } else {
        3
    }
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
