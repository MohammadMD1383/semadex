//! `run affected-tests`: the tests that can notice a change.

use super::{Asked, Graph, PRINTED};
use crate::graph::read::What;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// What can notice a change.
pub(super) struct Noticing {
    changed: BTreeSet<usize>,
    /// Changed files that are no code of the project.
    elsewhere: Vec<String>,
    /// The tests by their file.
    groups: BTreeMap<usize, Vec<usize>>,
    total: usize,
}

impl Noticing {
    pub(super) fn tests(&self) -> impl Iterator<Item = usize> {
        self.groups.values().flatten().copied()
    }
}

impl Graph {
    pub(super) fn noticing(&self, asked: &Asked) -> Result<Noticing, String> {
        let mut by_file: Vec<Vec<usize>> = vec![Vec::new(); self.files.len()];
        self.nodes.iter().enumerate().for_each(|(n, x)| by_file[x.file].push(n));
        let mut changed: BTreeSet<usize> = BTreeSet::new();
        let mut elsewhere: Vec<String> = Vec::new();
        // The innermost declaration, or all that stand on the line.
        let on_line = |i: usize, l: u32| {
            let on: Vec<usize> = by_file[i].iter().copied().filter(|&n| self.nodes[n].first_line <= l && l <= self.nodes[n].end_line).collect();
            let inside = |n: usize| {
                let d = &self.nodes[n].decl;
                on.iter().any(|m| *m != n && d.from <= self.nodes[*m].decl.from && self.nodes[*m].decl.to <= d.to)
            };
            on.iter().copied().filter(|n| !inside(*n)).collect::<Vec<_>>()
        };
        for (p, lines) in asked.paths.iter().zip(&asked.lines) {
            let inside: Vec<usize> = (0..self.files.len()).filter(|i| self.files[*i].starts_with(p)).collect();
            if inside.is_empty() {
                elsewhere.push(crate::process::slash(p.strip_prefix(&self.root).unwrap_or(p)));
            }
            match *lines {
                Some((from, to)) => inside.into_iter().for_each(|i| {
                    let last = to.min(self.nodes[by_file[i][0]].end_line);
                    (from..=last).for_each(|l| changed.extend(on_line(i, l)));
                }),
                None => changed.extend(inside.into_iter().flat_map(|i| &by_file[i])),
            }
        }
        let since = asked.since.as_deref().unwrap_or("HEAD");
        if asked.paths.is_empty() {
            for (f, lines) in crate::coverage::changed(&self.root, since, true)? {
                let Some(i) = self.files.iter().position(|x| *x == f) else {
                    elsewhere.push(crate::process::slash(f.strip_prefix(&self.root).unwrap_or(&f)));
                    continue;
                };
                let Some(lines) = lines else {
                    changed.extend(&by_file[i]);
                    continue;
                };
                lines.into_iter().for_each(|l| changed.extend(on_line(i, l)));
            }
        }
        if changed.is_empty() && elsewhere.is_empty() && !asked.paths.is_empty() {
            return Err("the file has no such line".into());
        }
        if changed.is_empty() && elsewhere.is_empty() {
            return Err(format!("no PHP file changed since {since}; name files, or a commit with --since"));
        }
        let mut users: Vec<Vec<usize>> = vec![Vec::new(); self.nodes.len()];
        for (from, e) in self.edges.iter().enumerate() {
            e.sure.iter().chain(&e.likely).for_each(|to| users[*to].push(from));
        }
        // Composer runs these files for every test.
        let always = crate::coverage::files_loaded_always(&self.root);
        let runs_always = |n: &usize| self.nodes[*n].decl.what == What::File && always.contains(&self.files[self.nodes[*n].file]);
        let all_tests = changed.iter().any(runs_always);
        let reached = Graph::reach(&users, changed.iter().copied());
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut total = 0;
        for n in (0..self.nodes.len()).filter(|&n| self.tests[n]) {
            total += 1;
            if all_tests || reached.contains(&n) {
                groups.entry(self.nodes[n].file).or_default().push(n);
            }
        }
        Ok(Noticing { changed, elsewhere, groups, total })
    }

    pub(super) fn affected(&self, asked: &Asked) -> Result<Value, String> {
        let Noticing { changed, elsewhere, groups, total } = self.noticing(asked)?;
        let count: usize = groups.values().map(Vec::len).sum();
        let tool = crate::testing::TOOLS.into_iter().find(|t| self.root.join(t).exists()).unwrap_or("vendor/bin/phpunit");
        let mut text = Vec::new();
        let mut left = PRINTED;
        for tests in groups.values() {
            text.push(format!("{tool} {}  ({})", self.shown(tests[0]), tests.len()));
            for &n in tests.iter().take(left) {
                text.push(format!("  {}  {}", self.nodes[n].line, self.full_name(n)));
            }
            if tests.len() > left {
                text.push(format!("  … and {} more", tests.len() - left));
            }
            left = left.saturating_sub(tests.len()).max(3);
        }
        let plural = if changed.len() == 1 { "" } else { "s" };
        text.push(match count {
            0 => format!("no test uses what changed ({} declaration{plural})", changed.len()),
            _ => format!("\n{count} of {total} tests can notice a change in {} declaration{plural}", changed.len()),
        });
        if !elsewhere.is_empty() {
            text.push(format!("changed, but not read as code of the project: {}", elsewhere.join(", ")));
        }
        text.push("Not followed: changes in files that are not PHP, code that tests read from data files, and what they start as another program or by HTTP".into());
        let files: Vec<Value> = groups
            .values()
            .map(|all| json!({"file": self.shown(all[0]), "tests": all.iter().map(|&n| json!({"line": self.nodes[n].line, "name": self.full_name(n)})).collect::<Vec<_>>()}))
            .collect();
        let items: Vec<String> = changed.iter().map(|&n| self.full_name(n)).collect();
        Ok(json!({"ok": true, "text": text.join("\n").trim(), "data": {"count": count, "tests": total, "changed": items, "files": files}}))
    }
}
