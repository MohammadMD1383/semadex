//! Warnings that need types: the rules of typescript-eslint that find mistakes, not matters of
//! style, as ported to Rust in `tsrs_lint`. The project's own linter is the task `lint`.

use super::fixes::Fix;
use super::{Edit, File, bytes};
use crate::text;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ops::Range;
use tsrs_lint::engine::Options;
use tsrs_lint::payload::ConfiguredRule;
use tsrs_lint::protocol::Diagnostic;
use tsrs_lint::rule::{Listener, RuleContext, visit_lint_nodes};

pub const SOURCE: &str = "lint";

const RULES: [&str; 9] = [
    "await-thenable",
    "no-array-delete",
    "no-floating-promises",
    "no-for-in-array",
    "no-implied-eval",
    "no-misused-promises",
    "no-misused-spread",
    "no-unsafe-unary-minus",
    "require-array-sort-compare",
];

fn run(f: &mut File, names: &[&str], fix: bool) -> Vec<Diagnostic> {
    let options = Options { fix, fix_suggestions: fix, ..Options::default() };
    let mut found = Vec::new();
    let mut rules = Vec::new();
    for &name in names {
        let config = ConfiguredRule { name: name.into(), ..Default::default() };
        let Ok(mut rule) = tsrs_lint::registry::create_rule(&config) else { continue };
        rule.initialize(&mut RuleContext { source_file: f.file, program: f.program, checker: f.checker, rule_name: name, options, diagnostics: &mut found });
        rules.push((name, rule));
    }
    let mut listeners: HashMap<Listener, Vec<usize>> = HashMap::new();
    visit_lint_nodes(f.file, &mut |listener, node| {
        let active = listeners.entry(listener).or_insert_with(|| (0..rules.len()).filter(|&i| rules[i].1.listens_to(listener)).collect());
        for &i in active.iter() {
            let (name, rule) = &mut rules[i];
            let mut context = RuleContext { source_file: f.file, program: f.program, checker: f.checker, rule_name: name, options, diagnostics: &mut found };
            rule.visit(listener, node, &mut context);
        }
    });
    let off = disabled(f.text);
    found.retain(|d| {
        let (Some(r), Some(rule)) = (d.range, d.rule.as_deref()) else { return false };
        !off.iter().any(|(lines, name)| lines.contains(&f.line(r.pos as usize)) && name.as_deref().is_none_or(|n| n == rule))
    });
    found
}

/// The warnings of one file, as LSP diagnostics.
pub fn warnings(f: &mut File) -> Vec<Value> {
    // Without types there is little to go by, and a generated file is nobody's to mend.
    if f.js || f.file.is_declaration_file() {
        return Vec::new();
    }
    let found = run(f, &RULES, false);
    let diagnostic = |d: Diagnostic| {
        let r = d.range?;
        // Awaiting a plain value does no harm.
        let severity = if d.rule.as_deref() == Some("await-thenable") { 3 } else { 2 };
        Some(json!({
            "range": text::range(f.text, r.pos as usize, r.end as usize),
            "severity": severity, "source": SOURCE, "code": d.rule?, "message": d.message.description,
        }))
    };
    found.into_iter().filter_map(diagnostic).collect()
}

/// What the rules themselves suggest for a warning.
pub fn fixes(f: &mut File, problem: &Value) -> Vec<Fix> {
    let Some(rule) = problem["code"].as_str().and_then(|c| RULES.iter().find(|r| **r == c)) else { return Vec::new() };
    let at = bytes(f.text, &problem["range"]);
    let mut out = Vec::new();
    for d in run(f, &[rule], true) {
        if d.range.is_none_or(|r| r.pos as usize != at.start || r.end as usize != at.end) {
            continue;
        }
        let own = (!d.fixes.is_empty()).then(|| (format!("Fix {rule}"), d.fixes));
        for (title, fixes) in own.into_iter().chain(d.suggestions.into_iter().map(|s| (s.message.description, s.fixes))) {
            let edits = fixes.into_iter().map(|x| Edit { at: x.range.pos as usize..x.range.end as usize, text: x.text }).collect();
            out.push(Fix { title: title.trim_end_matches('.').to_owned(), edits, problem: json!([problem]) });
        }
    }
    out
}

/// Lines where comments for ESLint or Oxlint turn a rule off, or all rules.
fn disabled(source: &str) -> Vec<(Range<usize>, Option<String>)> {
    let mut out: Vec<(Range<usize>, Option<String>)> = Vec::new();
    for (i, l) in source.lines().enumerate().map(|(i, l)| (i + 1, l)) {
        let Some(at) = ["eslint-disable", "oxlint-disable", "eslint-enable", "oxlint-enable"].iter().find_map(|w| l.find(w)) else { continue };
        let words = &l[at + "eslint-".len()..];
        let (command, names) = words.split_at(words.find(|c: char| !c.is_ascii_lowercase() && c != '-').unwrap_or(words.len()));
        let names = names.split("--").next().unwrap_or("").split("*/").next().unwrap_or("");
        let rule = |n: &str| n.trim().rsplit('/').next().unwrap_or("").to_owned();
        let names: Vec<Option<String>> = names.split(',').map(rule).filter(|n| !n.is_empty()).map(Some).collect();
        let names = if names.is_empty() { vec![None] } else { names };
        match command {
            "disable-next-line" => out.extend(names.into_iter().map(|n| (i + 1..i + 2, n))),
            "disable-line" => out.extend(names.into_iter().map(|n| (i..i + 1, n))),
            "disable" => out.extend(names.into_iter().map(|n| (i..usize::MAX, n))),
            "enable" => {
                for (lines, n) in out.iter_mut().filter(|(l, _)| l.end == usize::MAX) {
                    if names.contains(&None) || names.contains(n) {
                        lines.end = i;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_turn_rules_off() {
        let source = "/* eslint-disable a, @typescript-eslint/b -- why */\n// eslint-disable-next-line\nx\n/* eslint-enable a */\ny // oxlint-disable-line typescript/c";
        let off = disabled(source);
        let is = |line: usize, rule: &str| off.iter().any(|(l, n)| l.contains(&line) && n.as_deref().is_none_or(|n| n == rule));
        assert!(is(2, "a") && is(5, "b") && is(3, "z") && is(5, "c"));
        assert!(!is(4, "a") && !is(2, "z") && !is(4, "c"));
    }
}
