//! Warnings that need types: the rules of typescript-eslint that find mistakes, not matters of
//! style, as ported to Rust in `tsrs_lint`. The project's own linter is the task `lint`.

use super::fixes::Fix;
use super::rules::{self, Setting};
use super::{Edit, File, bytes};
use crate::text;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::Path;
use tsrs_ast::{self as ast, ModifierFlags, Node};
use tsrs_core::P;
use tsrs_lint::engine::Options;
use tsrs_lint::payload::{ConfiguredRule, deserialize_payload};
use tsrs_lint::protocol::Diagnostic;
use tsrs_lint::rule::{Listener, RuleContext, visit_lint_nodes};

pub const SOURCE: &str = "lint";
const UNDECLARED: &str = "undeclared-package";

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

/// The rules for a file: those that are always on, as the project changes them. With their options.
fn wanted(f: &File, root: &Path) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = RULES.iter().map(|r| ((*r).to_owned(), Value::Null)).collect();
    for (name, setting) in rules::set_for(Path::new(f.file.file_name()), root).into_iter().filter(|(n, _)| !n.starts_with(rules::OWN)) {
        match setting {
            Setting::Off => _ = out.remove(&name),
            Setting::On(options) => _ = out.insert(name, options),
        }
    }
    out
}

/// A rule in the form that `tsrs_lint` reads.
fn configured(name: &str, options: &Value) -> Option<ConfiguredRule> {
    let text = json!({"version": 2, "configs": [{"file_paths": [], "rules": [{"name": name, "options": options}]}]}).to_string();
    deserialize_payload(&text).ok()?.configs.pop()?.rules.pop()
}

fn run(f: &mut File, names: &BTreeMap<String, Value>, fix: bool) -> Vec<Diagnostic> {
    let options = Options { fix, fix_suggestions: fix, ..Options::default() };
    let mut found = Vec::new();
    let mut rules = Vec::new();
    for (name, options_of) in names {
        // One with options that it does not know works as it does without.
        let made = configured(name, options_of).and_then(|c| tsrs_lint::registry::create_rule(&c).ok());
        let Some(mut rule) = made.or_else(|| tsrs_lint::registry::create_rule(&configured(name, &Value::Null)?).ok()) else { continue };
        rule.initialize(&mut RuleContext { source_file: f.file, program: f.program, checker: f.checker, rule_name: name, options, diagnostics: &mut found });
        rules.push((name, rule));
    }
    let mut listeners: HashMap<Listener, Vec<usize>> = HashMap::new();
    visit_lint_nodes(f.file, &mut |listener, node| {
        let active = listeners.entry(listener).or_insert_with(|| (0..rules.len()).filter(|&i| rules[i].1.listens_to(listener)).collect());
        for &i in active.iter() {
            let (name, rule) = &mut rules[i];
            let mut context = RuleContext { source_file: f.file, program: f.program, checker: f.checker, rule_name: name, options, diagnostics: &mut found };
            // Some rules are not ready for `{ [a]: b }` and the like.
            let _ = catch_unwind(AssertUnwindSafe(|| rule.visit(listener, node, &mut context)));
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
pub fn warnings(f: &mut File, root: &Path) -> Vec<Value> {
    // A generated file is nobody's to mend.
    if f.file.is_declaration_file() {
        return Vec::new();
    }
    let mut out = undeclared(f, root);
    // Without types there is little to go by.
    if f.js {
        return out;
    }
    let rules = wanted(f, root);
    let found = run(f, &rules, false);
    let diagnostic = |d: Diagnostic| {
        let r = d.range?;
        // Awaiting a plain value does no harm.
        let severity = if d.rule.as_deref() == Some("await-thenable") { 3 } else { 2 };
        Some(json!({
            "range": text::range(f.text, r.pos as usize, r.end as usize),
            "severity": severity, "source": SOURCE, "code": d.rule?, "message": d.message.description,
        }))
    };
    out.extend(found.into_iter().filter_map(diagnostic));
    out
}

/// The package that `a/b` or `@a/b/c` belongs to.
fn package(module: &str) -> Option<&str> {
    if module.starts_with(['.', '/', '#']) || module.contains(':') {
        return None;
    }
    let parts = if module.starts_with('@') { 2 } else { 1 };
    Some(module.match_indices('/').nth(parts - 1).map_or(module, |(i, _)| &module[..i]))
}

/// Imports of packages that are there only because another package needs them. They can be gone,
/// or have another version, after the next install.
fn undeclared(f: &File, root: &Path) -> Vec<Value> {
    // Yarn's map tells: such an import is an error there.
    if crate::pnp::is_used() {
        return Vec::new();
    }
    let mut found: Vec<(P<Node>, &str)> = Vec::new();
    for &m in f.file.imports() {
        let Some(name) = package(m.text()) else { continue };
        let types = format!("@types/{}", name.trim_start_matches('@').replace('/', "__"));
        let at = f.program.get_resolved_module_from_module_specifier(f.file, m).map_or("", |r| r.resolved_file_name);
        // Packages of the same workspace are not in there.
        if at.contains(&format!("/node_modules/{name}/")) || at.contains(&format!("/node_modules/{types}/")) {
            found.push((m, name));
        }
    }
    if found.is_empty() {
        return Vec::new();
    }
    let here = Path::new(f.file.file_name());
    let manifests: Vec<Value> = here
        .ancestors()
        .skip(1)
        .take_while(|d| d.starts_with(root))
        .filter_map(|d| std::fs::read_to_string(d.join("package.json")).ok())
        .map(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).unwrap_or_default())
        .collect();
    // One that can't be read may name them.
    if manifests.is_empty() || manifests.iter().any(Value::is_null) {
        return Vec::new();
    }
    let declares = |name: &str| {
        let types = format!("@types/{}", name.trim_start_matches('@').replace('/', "__"));
        manifests.iter().any(|m| {
            let lists = ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"];
            m["name"] == name || lists.iter().any(|l| !m[l][name].is_null() || !m[l][&types].is_null())
        })
    };
    let off = disabled(f.text);
    let is_off = |line: usize| off.iter().any(|(lines, rule)| lines.contains(&line) && rule.as_deref().is_none_or(|r| r == "no-extraneous-dependencies" || r == UNDECLARED));
    found.retain(|(m, name)| !declares(name) && !is_off(f.line(f.start(*m))));
    let diagnostic = |(m, name): (P<Node>, &str)| {
        json!({
            "range": text::range(f.text, f.start(m), f.end(m)),
            "severity": 2, "source": SOURCE, "code": UNDECLARED,
            "message": format!("`{name}` is installed only because another package needs it; add it to package.json."),
        })
    };
    found.into_iter().map(diagnostic).collect()
}

/// What the rules themselves suggest for a warning.
pub fn fixes(f: &mut File, root: &Path, problem: &Value) -> Vec<Fix> {
    let mut rules = wanted(f, root);
    rules.retain(|name, _| problem["code"] == name.as_str());
    let Some(rule) = rules.keys().next().cloned() else { return Vec::new() };
    let at = bytes(f.text, &problem["range"]);
    let mut out = Vec::new();
    for d in run(f, &rules, true) {
        if d.range.is_none_or(|r| r.pos as usize != at.start || r.end as usize != at.end) {
            continue;
        }
        let own = (!d.fixes.is_empty()).then(|| (format!("Fix {rule}"), d.fixes));
        for (title, fixes) in own.into_iter().chain(d.suggestions.into_iter().map(|s| (s.message.description, s.fixes))) {
            // Making the function `async` as well would change what its callers get.
            let around = d.range.and_then(|_| super::node_at(f, &at)).and_then(ast::get_containing_function);
            if title.contains("await") && around.is_some_and(|a| !a.modifier_flags().intersects(ModifierFlags::Async)) {
                continue;
            }
            let edits = fixes.into_iter().map(|x| Edit { at: x.range.pos as usize..x.range.end as usize, text: x.text }).collect();
            out.push(Fix { title: title.trim_end_matches('.').to_owned(), edits, problem: json!([problem]), other: None });
        }
    }
    out
}

/// Lines where comments for ESLint or Oxlint turn a rule off, or all rules.
pub fn disabled(source: &str) -> Vec<(Range<usize>, Option<String>)> {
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
    fn a_module_belongs_to_a_package() {
        for (module, name) in [("a", Some("a")), ("a/b/c", Some("a")), ("@a/b", Some("@a/b")), ("@a/b/c", Some("@a/b")), ("./a", None), ("node:fs", None), ("#x", None)] {
            assert_eq!(package(module), name, "{module}");
        }
    }

    #[test]
    fn comments_turn_rules_off() {
        let source = "/* eslint-disable a, @typescript-eslint/b -- why */\n// eslint-disable-next-line\nx\n/* eslint-enable a */\ny // oxlint-disable-line typescript/c";
        let off = disabled(source);
        let is = |line: usize, rule: &str| off.iter().any(|(l, n)| l.contains(&line) && n.as_deref().is_none_or(|n| n == rule));
        assert!(is(2, "a") && is(5, "b") && is(3, "z") && is(5, "c"));
        assert!(!is(4, "a") && !is(2, "z") && !is(4, "c"));
    }
}
