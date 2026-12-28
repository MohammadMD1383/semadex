//! `semadex run affected-tests`: the tests that a change can break.

use super::{Graph, Kind, shown};
use crate::git;
use crate::imports;
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use ty_project::{Db, ProjectDatabase};

/// A name that so many items share says nothing where the type is unknown.
const SHARED: usize = 12;
const PRINTED: usize = 60;

pub fn run(db: &ProjectDatabase, args: &[&str], cwd: &SystemPathBuf) -> Result<(bool, String, Value), String> {
    let (mut since, mut named, mut rest) = (None, Vec::new(), args.iter());
    while let Some(a) = rest.next() {
        match *a {
            "--since" => since = Some(rest.next().ok_or("`--since` needs a commit")?.to_string()),
            f if f.starts_with('-') => return Err(format!("`{f}` is not known; there is only --since COMMIT")),
            f => {
                let (file, line) = match f.rsplit_once(':') {
                    Some((p, l)) if l.parse::<usize>().is_ok() => (p, l.parse().ok()),
                    _ => (f, None),
                };
                let path = SystemPath::absolute(file, cwd);
                if !path.as_std_path().exists() {
                    return Err(format!("{file} doesn't exist"));
                }
                named.push((path, line));
            }
        }
    }
    let root = db.project().root(db).to_path_buf();
    let mut changed: BTreeMap<SystemPathBuf, Option<BTreeSet<usize>>> = BTreeMap::new();
    let mut gone = Vec::new();
    if named.is_empty() {
        let c = git::changed(&root, since.as_deref().unwrap_or("HEAD"), true)?;
        changed = c.lines;
        gone = c.gone;
        if changed.is_empty() && gone.is_empty() {
            return Ok((true, format!("Nothing changed since {}.", since.as_deref().unwrap_or("the last commit")), json!({"tests": [], "changed": []})));
        }
    } else {
        for (path, line) in named {
            match line {
                Some(l) => _ = changed.entry(path).or_insert_with(|| Some(BTreeSet::new())).as_mut().map(|s| s.insert(l)),
                None => _ = changed.insert(path, None),
            }
        }
    }
    let g = Graph::new(db);
    let mut start: BTreeSet<usize> = BTreeSet::new();
    let mut notes: Vec<String> = Vec::new();
    for (path, lines) in &changed {
        let modules: Vec<usize> = (0..g.modules.len()).filter(|m| g.modules[*m].path.starts_with(path)).collect();
        if modules.is_empty() {
            if path.extension() == Some("py") {
                continue;
            }
            // Data, templates and the like, where code names them.
            let name = path.file_name().unwrap_or("");
            let readers: Vec<usize> = (0..g.nodes.len()).filter(|n| !name.is_empty() && g.strings[*n].iter().any(|s| s.rsplit(['/', '\\']).next() == Some(name))).collect();
            let is_setting = matches!(name, "pyproject.toml" | "setup.cfg" | "setup.py" | "tox.ini" | "pytest.ini" | "uv.lock" | "poetry.lock" | "Pipfile.lock") || name.starts_with("requirements");
            if is_setting {
                notes.push(format!("{} can change how every test runs.", shown(path, cwd)));
            }
            start.extend(readers);
            continue;
        }
        for m in modules {
            match lines {
                None => start.extend(g.modules[m].nodes.iter().copied()),
                Some(lines) => start.extend(lines.iter().flat_map(|l| g.changed_at(db, m, *l))),
            }
        }
    }
    for path in &gone {
        let name = crate::moving::module_at(&g.modules.first().map(|m| crate::moving::roots(db, m.file)).unwrap_or_default(), path);
        let users = g.modules.iter().enumerate().filter(|(_, m)| m.imports.iter().any(|(n, _)| Some(n) == name.as_ref()));
        start.extend(users.map(|(m, _)| g.body(m)));
    }

    let Reached { near, far, tests, vague } = g.reached(&start);
    let is_test = |i: usize| g.is_test(i);
    let all_tests = (0..g.nodes.len()).filter(|i| is_test(*i)).count();
    let names = |unsure: bool| {
        let mut by_file: Vec<(usize, Vec<usize>)> = Vec::new();
        for (_, _, n) in tests.iter().filter(|(u, ..)| *u == unsure) {
            match by_file.iter_mut().find(|(f, _)| *f == g.nodes[*n].file) {
                Some((_, all)) => all.push(*n),
                None => by_file.push((g.nodes[*n].file, vec![*n])),
            }
        }
        let mut lines = Vec::new();
        for (f, own) in &by_file {
            let path = shown(&g.modules[*f].path, cwd);
            let there = g.modules[*f].nodes.iter().filter(|n| is_test(**n)).count();
            if own.len() == there {
                lines.push(if there == 1 { path } else { format!("{path}  # all {there}") });
            } else {
                lines.extend(own.iter().map(|n| format!("{path}::{}", g.nodes[*n].name.replace('.', "::"))));
            }
        }
        lines
    };
    let touched: Vec<String> = start.iter().filter(|n| g.nodes[**n].kind != Kind::Body).map(|n| g.nodes[*n].name.clone()).collect();
    let mut out = Vec::new();
    if tests.is_empty() {
        let what = if touched.is_empty() { "the change".to_string() } else { some(&touched) };
        out.push(format!("No test gets to {what}, as far as the code shows."));
    }
    for unsure in [false, true] {
        let count = tests.iter().filter(|(u, ..)| *u == unsure).count();
        if count == 0 {
            continue;
        }
        out.push(match unsure {
            false => format!("{count} of {all_tests} tests get to it, the nearest first (`semadex run test FILE::NAME ..` runs them):"),
            true => format!("{count} {}may, by way of overrides, operators, libraries that call back, or objects of unknown type:", if out.is_empty() { format!("of {all_tests} tests ") } else { "more ".to_string() }),
        });
        let lines = names(unsure);
        let more = lines.len().saturating_sub(PRINTED);
        out.extend(lines.iter().take(PRINTED).map(|l| format!("  {l}")));
        if more > 0 {
            out.push(format!("  and {more} more; `--json` has all"));
        }
    }
    let related: Vec<String> = vague.into_iter().filter(|v| far.keys().any(|n| imports::last(&g.nodes[*n].name) == v.as_str())).collect();
    if !related.is_empty() {
        let shown: Vec<String> = related.iter().map(|r| format!("`.{r}`")).collect();
        notes.push(format!("Uses of {} on objects of unknown type were not followed.", some_of(&shown)));
    }
    out.extend(notes.iter().cloned());
    // From the test down to what changed.
    let way = |n: usize| {
        let (mut all, mut now) = (Vec::new(), n);
        let from = if near.contains_key(&n) { &near } else { &far };
        while let Some((_, before)) = from.get(&now).filter(|(d, _)| *d > 0) {
            now = *before;
            let n = &g.nodes[now];
            let module = g.modules[n.file].name.as_deref().unwrap_or("");
            all.push(if n.kind == Kind::Body { module.to_string() } else { format!("{module}.{}", n.name) });
        }
        all
    };
    let data = json!({
        "tests": tests.iter().map(|(unsure, d, n)| json!({"sure": !unsure, "through": way(*n), "file": g.modules[g.nodes[*n].file].path.as_str(), "line": g.nodes[*n].line, "name": g.nodes[*n].name, "distance": d})).collect::<Vec<_>>(),
        "changed": touched, "all": all_tests, "notes": notes,
    });
    Ok((true, out.join("\n"), data))
}

fn some(names: &[String]) -> String {
    some_of(&names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>())
}

fn some_of(all: &[String]) -> String {
    let more = all.len().saturating_sub(5);
    all[..all.len().min(5)].join(", ") + &if more > 0 { format!(" and {more} more") } else { String::new() }
}

struct Reached {
    /// By uses that are sure, and by all.
    near: FxHashMap<usize, (usize, usize)>,
    far: FxHashMap<usize, (usize, usize)>,
    /// Whether it is unsure, the steps to it, and the test.
    tests: Vec<(bool, usize, usize)>,
    /// Names that were not followed.
    vague: BTreeSet<String>,
}

pub struct Tests {
    /// As pytest takes them; a file where all of its tests count.
    pub names: Vec<String>,
    pub count: usize,
    pub all: usize,
}

/// The tests that can get to these lines, sure or not.
pub fn tests_for(db: &ProjectDatabase, changed: &crate::coverage::Lines, root: &SystemPath) -> Tests {
    let g = Graph::new(db);
    let mut start: BTreeSet<usize> = BTreeSet::new();
    for (m, module) in g.modules.iter().enumerate() {
        match changed.get(&module.path) {
            Some(None) => start.extend(module.nodes.iter().copied()),
            Some(Some(lines)) => start.extend(lines.iter().flat_map(|l| g.changed_at(db, m, *l))),
            None => {}
        }
    }
    let found = g.reached(&start);
    let mut by_file: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    found.tests.iter().for_each(|(_, _, n)| by_file.entry(g.nodes[*n].file).or_default().push(*n));
    let mut names = Vec::new();
    for (f, own) in by_file {
        let path = shown(&g.modules[f].path, root);
        let there = g.modules[f].nodes.iter().filter(|n| g.is_test(**n)).count();
        if own.len() == there {
            names.push(path);
        } else {
            names.extend(own.iter().map(|n| format!("{path}::{}", g.nodes[*n].name.replace('.', "::"))));
        }
    }
    Tests { names, count: found.tests.len(), all: (0..g.nodes.len()).filter(|i| g.is_test(*i)).count() }
}

impl Graph {
    fn is_test(&self, i: usize) -> bool {
        self.nodes[i].is_test && matches!(self.nodes[i].kind, Kind::Function | Kind::Method)
    }

    fn reached(&self, start: &BTreeSet<usize>) -> Reached {
        let mut users: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); self.nodes.len()];
        let mut sure = users.clone();
        let mut vague: BTreeSet<&str> = BTreeSet::new();
        for (i, all) in self.uses.iter().enumerate() {
            for t in all {
                users[*t].insert(i);
                if !self.unsure.contains(&(i, *t)) {
                    sure[*t].insert(i);
                }
            }
            // An assertion calls little of what a test gives it.
            if self.nodes[i].kind != Kind::Class && !self.modules[self.nodes[i].file].is_test {
                self.given[i].iter().for_each(|t| _ = users[*t].insert(i));
            }
            for name in &self.maybe[i] {
                let all: Vec<usize> = self.by_name.get(name).into_iter().flatten().copied().filter(|n| self.nodes[*n].parent.is_some()).collect();
                if all.len() <= SHARED {
                    all.iter().for_each(|t| _ = users[*t].insert(i));
                } else {
                    vague.insert(name);
                }
            }
        }
        let far = Graph::reach(&users, start.iter().copied());
        let near = Graph::reach(&sure, start.iter().copied());
        // Those that surely get there go first.
        let mut tests: Vec<(bool, usize, usize)> = far.iter().filter(|(n, _)| self.is_test(**n)).map(|(n, (d, _))| (!near.contains_key(n), near.get(n).map_or(*d, |(d, _)| *d), *n)).collect();
        tests.sort_by_key(|(unsure, d, n)| (*unsure, *d, self.nodes[*n].file, self.nodes[*n].line));
        Reached { near, far, tests, vague: vague.into_iter().map(str::to_string).collect() }
    }

    /// The items that a changed line belongs to.
    fn changed_at(&self, db: &ProjectDatabase, m: usize, line: usize) -> Vec<usize> {
        let module = &self.modules[m];
        let text = source_text(db, module.file);
        let content = text.as_str().lines().nth(line.saturating_sub(1)).unwrap_or("").trim();
        if content.is_empty() || content.starts_with('#') {
            return vec![];
        }
        let covering = module.nodes[1..].iter().copied().filter(|n| self.starts(db, *n) <= line && line <= self.nodes[*n].last_line);
        if let Some(n) = covering.min_by_key(|n| self.nodes[*n].last_line - self.starts(db, *n)) {
            return vec![n];
        }
        // An import: whoever uses the names.
        let s = crate::imports::Source::new(db, module.file);
        let at_line = |b: &ruff_python_ast::Stmt| {
            use ruff_text_size::Ranged;
            super::line_of(db, module.file, b.start()) <= line && line <= super::line_of(db, module.file, b.end())
        };
        let Some(b) = s.body().iter().find(|b| at_line(b)) else { return vec![] };
        if b.is_import_stmt() || b.is_import_from_stmt() {
            let names: Vec<String> = crate::scopes::bound(std::slice::from_ref(b)).into_iter().map(|(n, _)| n).collect();
            let users: Vec<usize> = module.nodes[1..].iter().copied().filter(|n| {
                let code = &text.as_str()[self.nodes[*n].range];
                names.iter().any(|name| code.split(|c: char| c != '_' && !c.is_alphanumeric()).any(|w| w == name))
            }).collect();
            if !users.is_empty() {
                return users;
            }
        }
        if imports::is_docstring(b) { vec![] } else { vec![self.body(m)] }
    }

    /// The first line, with decorators.
    fn starts(&self, db: &ProjectDatabase, n: usize) -> usize {
        super::line_of(db, self.modules[self.nodes[n].file].file, self.nodes[n].range.start())
    }
}
