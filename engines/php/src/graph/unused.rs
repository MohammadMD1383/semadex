//! `run unused`: declarations that nothing uses, or only tests.

use super::{Asked, Graph, PRINTED};
use crate::graph::read::{Seen, What};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;

/// Names in files that are not PHP: services in YAML, templates, scripts in `composer.json`.
#[derive(Default)]
struct Elsewhere {
    classes: HashSet<String>,
    words: HashSet<String>,
}

const TEXTS: &[&str] = &["twig", "latte", "tpl", "html", "phtml", "xml", "dist", "yaml", "yml", "neon", "json", "ini", "conf", "env"];
const BINARY: &[&str] = &["png", "jpg", "jpeg", "gif", "ico", "webp", "pdf", "zip", "gz", "phar", "woff", "woff2", "ttf", "mp4", "sqlite", "md", "js", "css", "map", "lock"];
const NOT_OURS: &[&str] = &["vendor", "node_modules", ".git", "var", "cache", ".idea", "storage"];

impl Elsewhere {
    fn of(root: &Path) -> Elsewhere {
        let mut out = Elsewhere::default();
        let mut open = vec![root.to_owned()];
        while let Some(dir) = open.pop() {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let (path, name) = (e.path(), e.file_name());
                let name = name.to_string_lossy();
                let Ok(kind) = e.file_type() else { continue };
                if kind.is_dir() && !NOT_OURS.contains(&name.as_ref()) {
                    open.push(path);
                    continue;
                }
                let ending = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                if !kind.is_file() || ending == "php" || BINARY.contains(&ending.as_str()) || e.metadata().is_ok_and(|m| m.len() > 1 << 20) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                // Examples for tests are often PHP under another name.
                if TEXTS.contains(&ending.as_str()) || text.contains("<?php") || text.contains("->") {
                    out.read(&text);
                }
            }
        }
        out
    }

    fn read(&mut self, text: &str) {
        for w in text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '\\'))).filter(|w| !w.is_empty()) {
            if w.contains('\\') {
                self.classes.insert(w.replace("\\\\", "\\").trim_matches('\\').to_ascii_lowercase());
            } else {
                self.words.insert(w.to_ascii_lowercase());
            }
        }
    }

    /// `{{ cart.total }}` in a template also calls `getTotal`, `isTotal` and `hasTotal`.
    fn has(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        self.words.contains(&name) || ["get", "is", "has"].iter().any(|p| name.strip_prefix(p).is_some_and(|n| self.words.contains(n)))
    }
}

/// Whether others can install the project with Composer and use its classes.
fn is_library(root: &Path) -> bool {
    let text = std::fs::read_to_string(root.join("composer.json")).unwrap_or_default();
    let json: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    json["name"].is_string() && json["type"].as_str() != Some("project")
}

impl Graph {
    pub(super) fn unused(&self, asked: &Asked) -> Result<Value, String> {
        let elsewhere = Elsewhere::of(&self.root);
        let library = is_library(&self.root);
        let own = crate::coverage::own_code(&self.root, "autoload");
        let decl = |n: usize| &self.nodes[n].decl;
        let of_tests = |n: usize| self.of_tests[self.nodes[n].file];
        // Others may use what a library offers.
        let offered = |n: usize| {
            let (d, file) = (decl(n), &self.files[self.nodes[n].file]);
            let class = d.parent.map(decl);
            library
                && !of_tests(n)
                && !d.internal
                && own.iter().any(|o| file.starts_with(o))
                && match d.what {
                    What::File | What::PestTest => false,
                    _ => match d.seen {
                        Seen::Public => true,
                        Seen::Protected => class.is_some_and(|c| !c.is_final),
                        Seen::Private => false,
                    },
                }
                && !class.is_some_and(|c| c.internal)
        };
        let is_root = |n: usize| {
            let d = decl(n);
            d.what == What::File || d.marked || d.allowed || d.what.is_class() && elsewhere.classes.contains(&d.name.to_ascii_lowercase())
        };
        let all = 0..self.nodes.len();
        let sure: Vec<Vec<usize>> = self.edges.iter().map(|e| e.sure.iter().chain(&e.needed).copied().collect()).collect();
        let every: Vec<Vec<usize>> = self.edges.iter().map(|e| e.sure.iter().chain(&e.needed).chain(&e.likely).chain(&e.vague).copied().collect()).collect();
        let run = Graph::reach(&sure, all.clone().filter(|&n| !of_tests(n) && is_root(n)));
        let named = |n: usize| decl(n).parent.is_some() && elsewhere.has(&decl(n).name);
        // Of what is only guessed, nobody is told that it is unused.
        let maybe = Graph::reach(&every, all.clone().filter(|&n| !of_tests(n) && (is_root(n) || named(n)) || !asked.public && offered(n)));
        let api = Graph::reach(&sure, all.clone().filter(|&n| offered(n)));
        let tested = Graph::reach(&sure, all.clone().filter(|&n| of_tests(n) && (self.tests[n] || is_root(n))));
        let maybe_tested = Graph::reach(&every, all.clone().filter(|&n| of_tests(n) && (self.tests[n] || is_root(n) || self.of_package.contains(&n))));
        // `json_encode($order)` reads what no code names.
        let shows_all = self.shows_properties;

        let (mut nothing, mut tests, mut found_by_package) = (Vec::new(), Vec::new(), Vec::new());
        let mut unsure = Vec::new();
        let mut open = 0;
        let mut users: Vec<Vec<usize>> = vec![Vec::new(); self.nodes.len()];
        sure.iter().enumerate().for_each(|(from, all)| all.iter().for_each(|to| users[*to].push(from)));
        let said = |n: usize| !run.contains(&n) && !(api.contains(&n) && !(asked.public && offered(n)));
        for n in all.filter(|&n| !of_tests(n) && asked.has(&self.files[self.nodes[n].file]) && !matches!(decl(n).what, What::File | What::PestTest)) {
            if run.contains(&n) {
                continue;
            }
            let d = decl(n);
            if api.contains(&n) && !(asked.public && offered(n)) {
                open += offered(n) as usize;
                continue;
            }
            // With its class, a member goes without saying; and so does what overrides an unused method.
            let along = d.parent.is_some_and(|p| said(p) && tested.contains(&p) == tested.contains(&n));
            let overrides = d.parent.is_some() && users[n].iter().any(|&m| decl(m).what == d.what && decl(m).name.eq_ignore_ascii_case(&d.name) && said(m));
            if along || overrides {
                continue;
            }
            if maybe.contains(&n) || d.what == What::Property && d.seen == Seen::Public && shows_all {
                unsure.push(n);
            } else if tested.contains(&n) {
                tests.push(n);
            } else if maybe_tested.contains(&n) {
                unsure.push(n);
            } else if self.of_package.contains(&n) {
                found_by_package.push(n);
            } else {
                nothing.push(n);
            }
        }

        let line = |n: &usize| format!("{}:{}  {} {}", self.shown(*n), self.nodes[*n].line, decl(*n).what.word(), self.full_name(*n));
        let mut text = Vec::new();
        let lists = [
            ("Nothing uses:", &nothing),
            ("Only tests use:", &tests),
            ("Nothing names these, but they extend classes of packages, which may find them by their folder or name:", &found_by_package),
        ];
        for (title, list) in lists {
            if !list.is_empty() {
                text.push(title.to_owned());
                text.extend(list.iter().take(PRINTED).map(line));
                if list.len() > PRINTED {
                    text.push(format!("… and {} more; name a file or folder, or take --json", list.len() - PRINTED));
                }
                text.push(String::new());
            }
        }
        if text.is_empty() {
            text.push("no unused code".into());
        }
        if open > 0 {
            text.push(format!("{open} public and protected declarations of this library are not used here, but others may use them: `--public` lists them. `\"type\": \"project\"` in composer.json says that nobody does, `@internal` says it for one"));
        }
        if !unsure.is_empty() {
            text.push(format!("{} more may be unused, but a string, a computed name, a template or a call on an object of unknown type may mean them", unsure.len()));
        }
        let data = |l: &[usize]| -> Vec<Value> {
            l.iter().map(|&n| json!({"file": self.shown(n), "line": self.nodes[n].line, "lines": [self.nodes[n].first_line, self.nodes[n].end_line], "kind": decl(n).what.word(), "name": self.full_name(n)})).collect()
        };
        Ok(json!({"ok": true, "text": text.join("\n").trim_end(), "data": {"unused": data(&nothing), "only_tests": data(&tests), "perhaps_found_by_packages": data(&found_by_package), "public_not_listed": open, "unsure": data(&unsure)}}))
    }
}
