//! SQL in calls that run it, in heredocs named so, and in texts that can be nothing else.

use super::{BRANCH, Mistake, PRINTED, Piece, mistake};
use sqlparser::dialect::*;
use sqlparser::parser::Parser;
use tower_lsp_server::gen_lsp_types::DiagnosticSeverity as Severity;

/// What a statement can begin with in some database.
const VERBS: &[&str] = &[
    "select", "insert", "update", "delete", "replace", "create", "alter", "drop", "truncate", "with", "values", "table", "set", "show", "describe", "desc", "explain", "use", "begin", "start",
    "commit", "rollback", "savepoint", "release", "lock", "unlock", "grant", "revoke", "call", "do", "exec", "execute", "prepare", "deallocate", "declare", "merge", "pragma", "vacuum", "analyze",
    "analyse", "optimize", "repair", "check", "checksum", "flush", "kill", "load", "copy", "comment", "listen", "notify", "unlisten", "refresh", "reindex", "cluster", "attach", "detach", "rename",
    "handler", "reset", "purge", "change", "install", "uninstall", "cache", "import", "restore", "backup", "print", "if", "while", "go", "discard", "fetch", "close", "open", "move", "end", "abort", "from",
    "binlog", "help", "signal", "resignal", "get", "xa", "stop", "shutdown", "clone", "security", "reassign", "tablesample", "upsert", "database", "waitfor", "raiserror", "throw", "bulk", "deny", "dbcc",
];

fn words(p: &Piece) -> String {
    String::from_utf8_lossy(&p.text).trim_start().to_owned()
}

/// Whether a text that is given to nothing known can only be a query.
pub fn is_query(p: &Piece) -> bool {
    let text = words(p);
    let mut all = text.split_whitespace();
    let (Some(first), Some(second)) = (all.next(), all.next()) else { return false };
    match first {
        "SELECT" => text.split_whitespace().any(|w| w == "FROM"),
        "INSERT" => second == "INTO",
        "DELETE" => second == "FROM",
        "UPDATE" => text.split_whitespace().nth(2) == Some("SET"),
        _ => false,
    }
}

/// The query with plain names for `{users}`, `{{%users}}` and `[id]`, as libraries write names that they
/// quote or put a prefix before.
fn with_plain_names(p: &Piece) -> Piece {
    let mut p = p.clone();
    // Oracle and Firebird have names such as `v$session`.
    let part = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    for i in 1..p.text.len() {
        if p.text[i] == b'$' && part(p.text.get(i - 1)) && part(p.text.get(i + 1)) {
            p.text[i] = b'_';
        }
    }
    let mut at = 0;
    while at < p.text.len() {
        let close = match p.text[at] {
            b'{' => b'}',
            b'[' => b']',
            _ => {
                at += 1;
                continue;
            }
        };
        let open = p.text[at];
        // `:ids[]` stands for a list.
        let word = p.text[..at].iter().rev().take_while(|b| b.is_ascii_alphanumeric() || **b == b'_').count();
        if p.text[at..].starts_with(b"[]") && word > 0 && p.text[..at - word].last() == Some(&b':') {
            p.text[at..at + 2].fill(b'_');
        }
        let run = |from: usize, is: &dyn Fn(u8) -> bool| from + p.text[from..].iter().take_while(|b| is(**b)).count();
        let name = run(at, &|b| b == open || b == b'%');
        let after = run(name, &|b| b.is_ascii_alphanumeric() || b == b'_' || b == PRINTED);
        let end = run(after, &|b| b == close || b == b'%');
        // `tags[1]` is an element of an array.
        let is_name = after > name && !p.text[name].is_ascii_digit() && p.text[after..end].contains(&close) && (at == 0 || !p.text[at - 1].is_ascii_alphanumeric());
        if is_name {
            p.text[at..name].fill(b'_');
            p.text[after..end].fill(b'_');
        }
        at = end.max(at + 1);
    }
    p
}

/// `sure` where the text is given to something that runs queries.
pub fn check(p: &Piece, sure: bool) -> Option<Mistake> {
    let p = &with_plain_names(p);
    let text = words(p);
    let first: String = text.chars().take_while(char::is_ascii_alphabetic).collect::<String>().to_ascii_lowercase();
    // `query('div.a')` asks for something else, and a query can begin with what is printed.
    if p.has(BRANCH) || text.split_whitespace().count() < 3 || first.is_empty() {
        return None;
    }
    // Shortened for a reader.
    if text.contains("...") {
        return None;
    }
    // A subquery that is still open: more is added later.
    let mut closed = 0;
    let open = text.rfind(|c: char| {
        closed += i32::from(c == ')') - i32::from(c == '(');
        closed < 0
    });
    if open.is_some_and(|i| text[i + 1..].trim_start().get(..6).is_some_and(|w| w.eq_ignore_ascii_case("select"))) {
        return None;
    }
    // Doctrine has a language of its own, with classes for tables.
    if text.contains('\\') || text.contains("::") && !text.contains('\'') {
        return None;
    }
    if !VERBS.contains(&first.as_str()) {
        let near = ["select", "insert", "update", "delete", "create", "alter", "replace", "truncate", "drop"].into_iter().find(|v| is_near(v, &first))?;
        let looks = text.split_whitespace().any(|w| ["from", "into", "set", "table", "values", "where"].contains(&w.to_ascii_lowercase().as_str()));
        if !sure || !looks || text.as_bytes().get(first.len()).is_none_or(|b| *b == PRINTED) {
            return None;
        }
        let at = p.text.iter().position(|b| b.is_ascii_alphabetic())?;
        return Some(mistake((at, first.len(), format!("SQL: `{}` is no statement; `{}`?", &text[..first.len()], near.to_ascii_uppercase())), Severity::Warning));
    }
    // Databases have many statements of their own. These four are nearly the same everywhere.
    if !["select", "insert", "update", "delete"].contains(&first.as_str()) {
        return None;
    }
    let fills: [(&[u8], u8); 6] = [(b"a", b'a'), (b"1", b'1'), (b" ", b' '), (b"(1)", b' '), (b", a", b' '), (b"and a", b' ')];
    p.certain(&fills, |code| {
        let dialects: [&dyn Dialect; 5] = [&MySqlDialect {}, &PostgreSqlDialect {}, &SQLiteDialect {}, &MsSqlDialect {}, &OracleDialect {}];
        let mut first: Option<String> = None;
        for d in dialects {
            let Err(e) = Parser::parse_sql(d, code) else { return None };
            let e = e.to_string();
            first = Some(match first {
                None => e,
                Some(known) if place(code, &known) >= place(code, &e) => known,
                Some(_) => e,
            });
        }
        let e = first?;
        let at = place(code, &e);
        // What only MySQL has and the parser doesn't know everywhere.
        let rest: Vec<String> = code[at..].split_whitespace().take(2).map(str::to_ascii_uppercase).collect();
        let is_known = matches!((rest.first().map(String::as_str), rest.get(1).map(String::as_str)), (Some("ON"), Some("DUPLICATE")) | (Some("FORCE" | "USE" | "IGNORE"), Some(_)));
        // A text that is not run here can be the beginning of one.
        if is_known || !sure && code[at..].trim().is_empty() {
            return None;
        }
        let message = e.trim_start_matches("sql parser error: ").trim_start_matches("ParserError(").split(" at Line").next().unwrap_or("").replace("an SQL statement", "a statement");
        let length = code[at..].split(|c: char| !c.is_alphanumeric() && c != '_').next().map_or(1, str::len).max(1);
        Some((at, length, format!("SQL: {message}")))
    })
    .map(|m| mistake(m, Severity::Warning))
}

/// Where an error says it is, or the end.
fn place(code: &str, e: &str) -> usize {
    let number = |after: &str| e.rsplit_once(after).and_then(|(_, r)| r.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<usize>().ok());
    let end = code.trim_end().len();
    let (Some(line), Some(column)) = (number("Line: "), number("Column: ")) else { return end };
    if line == 0 || column == 0 {
        return end;
    }
    let start = if line == 1 { 0 } else { code.match_indices('\n').nth(line - 2).map_or(end, |(i, _)| i + 1) };
    code[start.min(end)..].char_indices().nth(column - 1).map_or(end, |(i, _)| start + i).min(end)
}

/// One letter wrong, missing, too many, or two that changed places.
fn is_near(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let same = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let rest = |x: usize, y: usize| a.get(same + x..) == b.get(same + y..) && same + x <= a.len() && same + y <= b.len();
    a != b && (rest(1, 1) || rest(1, 0) || rest(0, 1) || rest(2, 2) && a[same] == b[same + 1] && a[same + 1] == b[same])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_with_one_slip_are_near() {
        for (a, b, is) in [("select", "selec", true), ("select", "slect", true), ("select", "selcet", true), ("select", "selectt", true), ("select", "select", false), ("delete", "div", false)] {
            assert_eq!(is_near(a, b), is, "{a} {b}");
        }
    }
}
