//! `package.json`: what is wrong with one, and what its words mean.
//!
//! npm says little of a mistake there until a script is run or somebody installs the package. What
//! only a build makes can't be told from what is missing for good, so a file counts as missing only
//! when git doesn't ignore it and its folder is there.

pub mod ask;
mod script;

use crate::text;
use oxc_ast::ast::{ArrayExpressionElement, Expression, ObjectPropertyKind, PropertyKey};
use oxc_span::{GetSpan, SourceType, Span};
use semver::{Version, VersionReq};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn is_manifest(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n == "package.json")
}

/// A value with its place. Offsets are those of the file.
pub struct Item {
    /// Empty in a list.
    key: String,
    key_at: Range<usize>,
    at: Range<usize>,
    value: Of,
}

enum Of {
    Text(String),
    Object(Vec<Item>),
    List(Vec<Item>),
    Other,
}

const SECTIONS: [&str; 4] = ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies"];

impl Item {
    fn items(&self) -> &[Item] {
        match &self.value {
            Of::Object(v) | Of::List(v) => v,
            _ => &[],
        }
    }

    fn get(&self, key: &str) -> Option<&Item> {
        // The last one counts.
        self.items().iter().rev().find(|i| i.key == key)
    }

    fn text(&self) -> Option<&str> {
        match &self.value {
            Of::Text(s) => Some(s),
            _ => None,
        }
    }

    /// All texts below it.
    fn texts(&self) -> Vec<&Item> {
        match &self.value {
            Of::Text(_) => vec![self],
            _ => self.items().iter().flat_map(Item::texts).collect(),
        }
    }
}

/// Reads JSON with its places. Forgives what `serde_json` complains about.
fn read(source: &str) -> Option<Item> {
    fn item(e: &Expression, key: String, key_at: Range<usize>) -> Item {
        let of = |s: Span| s.start as usize..s.end as usize;
        let value = match e {
            Expression::StringLiteral(s) => Of::Text(s.value.as_str().unwrap_or("").to_owned()),
            Expression::ObjectExpression(o) => Of::Object(
                o.properties
                    .iter()
                    .filter_map(|p| match p {
                        ObjectPropertyKind::ObjectProperty(p) => match &p.key {
                            PropertyKey::StaticStringLiteral(k) => Some(item(&p.value, k.value.as_str().unwrap_or("").to_owned(), of(k.span))),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect(),
            ),
            Expression::ArrayExpression(a) => {
                let inner = a.elements.iter().filter_map(|x: &ArrayExpressionElement| x.as_expression());
                Of::List(inner.map(|x| item(x, String::new(), of(x.span()))).collect())
            }
            _ => Of::Other,
        };
        Item { key, key_at, at: of(e.span()), value }
    }
    let allocator = oxc_allocator::Allocator::default();
    let e = oxc_parser::Parser::new(&allocator, source, SourceType::default()).parse_expression().ok()?;
    Some(item(&e, String::new(), 0..0)).filter(|i| matches!(i.value, Of::Object(_)))
}

/// What the version of a dependency asks for, if it is a range.
fn range_of(wanted: &str) -> Option<Vec<VersionReq>> {
    let any = |part: &str| matches!(part, "" | "*" | "x" | "X");
    let part = |part: &str| {
        let part = part.trim();
        if any(part) {
            return Some(VersionReq::STAR);
        }
        if let Some((from, to)) = part.split_once(" - ") {
            return VersionReq::parse(&format!(">={}, <={}", from.trim().trim_start_matches('v'), to.trim().trim_start_matches('v'))).ok();
        }
        // `>=1.0<2` has two, and `>= 1.0` is one.
        let mut list: Vec<String> = Vec::new();
        let mut open = false;
        let (mut last, mut after) = (' ', false);
        for c in part.chars() {
            let op = matches!(c, '<' | '>' | '=' | '^' | '~');
            if c.is_whitespace() || c == ',' {
                open &= after;
            } else {
                if op && !after || !open {
                    list.push(String::new());
                    open = true;
                }
                // `~>` is `~`.
                if !(last == '~' && c == '>') {
                    list.last_mut()?.push(c);
                }
                after = op;
                last = c;
            }
        }
        let list: Option<Vec<String>> = list
            .into_iter()
            .map(|w| {
                let number = w.trim_start_matches(['<', '>', '=', '^', '~']);
                let op = &w[..w.len() - number.len()];
                let number = number.trim_start_matches(['v', '=']);
                // `^1.x` is `^1`, and `1.2` is `1.2.x`.
                let (core, rest) = number.split_at(number.find(['-', '+']).unwrap_or(number.len()));
                let kept: Vec<&str> = core.split('.').take_while(|p| !any(p)).collect();
                if core.split('.').any(str::is_empty) {
                    return None;
                }
                Some(if kept.is_empty() { "*".to_owned() } else { format!("{}{}{rest}", if op.is_empty() { "=" } else { op }, kept.join(".")) })
            })
            .collect();
        VersionReq::parse(&list?.join(", ")).ok()
    };
    wanted.split("||").map(part).collect()
}

/// Whether npm would look for this in a registry.
fn is_plain(wanted: &str) -> bool {
    !wanted.contains([':', '/'])
}

/// Everything that can be asked of the packages of a repository.
pub struct Repository {
    root: PathBuf,
    packages: OnceLock<HashMap<PathBuf, Value>>,
}

fn json_of(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

impl Repository {
    pub fn new(root: &Path) -> Repository {
        Repository { root: root.to_owned(), packages: OnceLock::new() }
    }

    /// The package.json files outside of `node_modules`, by their folder.
    fn packages(&self) -> &HashMap<PathBuf, Value> {
        self.packages.get_or_init(|| {
            let walk = ignore::WalkBuilder::new(&self.root).require_git(false).filter_entry(|e| e.file_name() != "node_modules").build();
            // By folder, since zod has a `.gitignore` that names files which git has.
            walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_dir())).filter_map(|e| Some((e.path().to_owned(), json_of(&e.path().join("package.json"))?))).collect()
        })
    }

    pub fn files(&self) -> Vec<PathBuf> {
        let mut all: Vec<PathBuf> = self.packages().keys().map(|d| d.join("package.json")).collect();
        all.sort();
        all
    }

    fn named(&self, name: &str) -> Option<&PathBuf> {
        self.packages().iter().filter(|(_, j)| j["name"] == name).map(|(d, _)| d).min()
    }

    /// Where an installed package is, for the code of a folder.
    fn installed(&self, dir: &Path, name: &str) -> Option<PathBuf> {
        let all = dir.ancestors().take_while(|d| d.starts_with(&self.root)).map(|d| d.join("node_modules").join(name));
        all.into_iter().find(|d| d.join("package.json").is_file())
    }

    /// Whether the root's workspaces have a folder, so that installing there installs for it, too.
    pub fn is_member(&self, dir: &Path) -> bool {
        let Ok(inside) = dir.strip_prefix(&self.root) else { return false };
        let Some(json) = json_of(&self.root.join("package.json")) else { return false };
        let of_npm = json["workspaces"].as_array().or(json["workspaces"]["packages"].as_array());
        let mut globs: Vec<String> = of_npm.into_iter().flatten().filter_map(|w| Some(w.as_str()?.to_owned())).collect();
        if let Ok(t) = std::fs::read_to_string(self.root.join("pnpm-workspace.yaml")) {
            let list = t.lines().skip_while(|l| !l.starts_with("packages:")).skip(1).take_while(|l| l.starts_with([' ', '-', '#']) || l.trim().is_empty());
            globs.extend(list.filter_map(|l| Some(l.trim().strip_prefix('-')?.split(" #").next()?.trim().trim_matches(['"', '\'']).to_owned())));
        }
        let fits = |g: &str| {
            let g = g.trim_start_matches("./").trim_end_matches('/');
            globset::GlobBuilder::new(g).literal_separator(true).build().is_ok_and(|g| g.compile_matcher().is_match(inside))
        };
        let (not, yes): (Vec<_>, Vec<_>) = globs.iter().partition(|g| g.starts_with('!'));
        yes.iter().any(|g| fits(g)) && !not.iter().any(|g| fits(&g[1..]))
    }

    /// Whether git leaves a path out, which says that a tool makes it.
    fn is_ignored(&self, p: &Path) -> bool {
        p.ancestors().skip(1).take_while(|d| d.starts_with(&self.root)).any(|d| {
            let f = d.join(".gitignore");
            f.is_file() && ignore::gitignore::Gitignore::new(f).0.matched_path_or_any_parents(p, false).is_ignore()
        })
    }

    /// The file that a path in a package.json means, as Node finds it.
    fn file(dir: &Path, named: &str) -> Option<PathBuf> {
        let p = crate::graph::plain(&dir.join(named));
        let with = |x: &str| PathBuf::from(format!("{}.{x}", p.display()));
        let beside = ["js", "json", "node", "cjs", "mjs", "ts", "mts", "tsx", "d.ts"].iter().map(|x| with(x));
        if p.exists() { Some(p.clone()) } else { beside.into_iter().find(|f| f.is_file()) }
    }

    /// Whether a file isn't there and no build would make it.
    pub fn is_missing(&self, dir: &Path, named: &str) -> bool {
        let p = crate::graph::plain(&dir.join(named));
        if named.contains(['*', '$', '{', '%', '<']) || Self::file(dir, named).is_some() || !p.starts_with(&self.root) || p.components().any(|c| c.as_os_str() == "node_modules") {
            return false;
        }
        // `dist` that isn't there is one that wasn't built.
        p.parent().is_some_and(Path::is_dir) && !self.is_ignored(&p) && !crate::graph::sources(dir, named).iter().any(|s| ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"].iter().any(|x| s.with_extension(x).is_file() || s.with_extension("").with_extension(x).is_file()))
    }

    /// The scripts of the package.json of a folder.
    fn scripts(&self, dir: &Path) -> Option<Vec<String>> {
        Some(json_of(&dir.join("package.json"))?["scripts"].as_object().map(|s| s.keys().cloned().collect()).unwrap_or_default())
    }

    pub fn problems(&self, file: &Path, source: &str) -> Vec<Value> {
        let mut out = Vec::new();
        let source_ = source.trim_start_matches('\u{feff}');
        let text_ = if source_.trim().is_empty() { Err(serde_json::from_str::<Value>("").unwrap_err()) } else { serde_json::from_str::<Value>(source_) };
        if let Err(e) = text_ {
            let line = e.line().max(1) - 1;
            let from = source.split_inclusive('\n').take(line).map(str::len).sum::<usize>();
            let mut at = (from + e.column().saturating_sub(1)).min(source.len());
            while !source.is_char_boundary(at) {
                at -= 1;
            }
            let said = e.to_string();
            let message = said.split(" at line ").next().unwrap_or("");
            out.push(problem(source, &(at..at), 1, "json", format!("This is no JSON, so no tool can read it: {message}")));
            return out;
        }
        let Some(all) = read(source) else { return out };
        let dir = file.parent().unwrap_or(&self.root);
        let mut c = Check { r: self, source, dir, all: &all, out };
        c.keys(&all, 0);
        c.names();
        c.dependencies();
        c.entries();
        c.scripts();
        c.out
    }
}

fn problem(source: &str, at: &Range<usize>, severity: u8, code: &str, message: String) -> Value {
    json!({"range": text::range(source, at.start, at.end), "severity": severity, "source": "semadex", "code": code, "message": message})
}

/// How many letters are to be changed to get from one word to the other.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut before = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let next = (before + usize::from(x != *y)).min(row[j] + 1).min(row[j + 1] + 1);
            before = std::mem::replace(&mut row[j + 1], next);
        }
    }
    row[b.len()]
}

fn nearest<'a>(word: &str, all: impl Iterator<Item = &'a str>, limit: usize) -> Option<&'a str> {
    all.map(|a| (distance(word, a), a)).filter(|(d, _)| *d <= limit).min().map(|(_, a)| a)
}

const KEYS: [&str; 18] = [
    "dependencies", "devDependencies", "peerDependencies", "optionalDependencies", "peerDependenciesMeta", "bundleDependencies", "bundledDependencies", "scripts", "exports", "imports", "workspaces", "engines", "description",
    "repository", "keywords", "private", "version", "sideEffects",
];

struct Check<'a> {
    r: &'a Repository,
    source: &'a str,
    dir: &'a Path,
    all: &'a Item,
    out: Vec<Value>,
}

impl Check<'_> {
    fn warn(&mut self, at: &Range<usize>, code: &str, message: String) {
        self.out.push(problem(self.source, at, 2, code, message));
    }

    fn error(&mut self, at: &Range<usize>, code: &str, message: String) {
        self.out.push(problem(self.source, at, 1, code, message));
    }

    /// Keys that are there twice, and those with a mistake in them.
    fn keys(&mut self, of: &Item, depth: usize) {
        let items = of.items();
        for (i, item) in items.iter().enumerate() {
            if !item.key.is_empty() && let Some(later) = items[i + 1..].iter().find(|o| o.key == item.key) {
                let line = self.source[..later.key_at.start].matches('\n').count() + 1;
                self.warn(&item.key_at, "duplicate-key", format!("`{}` is here twice; only the one in line {line} counts", item.key));
            }
            if depth == 0
                && !KEYS.contains(&item.key.as_str())
                && let Some(right) = nearest(&item.key, KEYS.into_iter(), (item.key.len() / 4).clamp(1, 3))
                && matches!(item.value, Of::Object(_)) == matches!(right, "dependencies" | "devDependencies" | "peerDependencies" | "optionalDependencies" | "scripts" | "engines" | "exports" | "imports" | "peerDependenciesMeta")
            {
                self.warn(&item.key_at, "unknown-key", format!("npm doesn't know `{}`; did you mean `{right}`?", item.key));
            }
            self.keys(item, depth + 1);
        }
    }

    fn names(&mut self) {
        let is_private = self.all.get("private").is_some_and(|p| self.source[p.at.clone()] == *"true");
        if let Some(v) = self.all.get("version").filter(|_| !is_private)
            && v.text().is_none_or(|t| Version::parse(t.trim().trim_start_matches(['v', '='])).is_err())
            && v.text().is_none_or(|t| !t.contains(['{', '$', '%', '<']))
        {
            self.error(&v.at, "version", format!("npm refuses the version {}; it has to be like `1.2.3`", &self.source[v.at.clone()]));
        }
        if let Some((n, name)) = self.all.get("name").filter(|_| !is_private).and_then(|n| Some((n, n.text()?))) {
            let bare = name.strip_prefix('@').and_then(|n| n.split_once('/')).map_or(name, |(_, n)| n);
            let odd = |c: char| c.is_whitespace() || !c.is_ascii() || matches!(c, '/' | ':' | '?' | '#' | '~' | ')' | '(' | '\'' | '!' | '*' | '@' | '%' | '"' | '\\' | '&' | '=' | '+' | ',' | ';');
            // Templates fill these in.
            let template = name.contains(['{', '$', '<', '%']) || name.contains("__");
            if !template && (bare.chars().any(odd) || bare.starts_with(['.', '_']) || name.chars().any(char::is_uppercase) || name.len() > 214) {
                self.warn(&n.at, "name", format!("npm refuses to publish a package with the name `{name}`; it takes small letters, digits, `-`, `.` and `_`"));
            }
        }
        if let Some(t) = self.all.get("type").filter(|t| !matches!(t.text(), Some("module" | "commonjs"))) {
            self.warn(&t.at, "type", format!("Node only knows \"module\" and \"commonjs\" here, so {} does nothing", &self.source[t.at.clone()]));
        }
    }

    fn dependencies(&mut self) {
        let all = self.all;
        let json = |k: &str| all.get(k).map(Item::items).unwrap_or_default();
        for d in json("dependencies") {
            // npm takes the one of `optionalDependencies`, and else that of `dependencies`.
            for (other, takes) in [("devDependencies", "npm takes this one"), ("optionalDependencies", "npm takes that one")] {
                if json(other).iter().any(|o| o.key == d.key) {
                    self.warn(&d.key_at, "listed-twice", format!("`{}` is also in `{other}`; {takes}", d.key));
                }
            }
        }
        let root = json_of(&self.r.root.join("package.json")).unwrap_or_default();
        // Someone wants another version than the package asks for.
        let replaced = |name: &str| {
            let of = [&root["overrides"], &root["resolutions"], &root["pnpm"]["overrides"]];
            of.iter().filter_map(|o| o.as_object()).flat_map(serde_json::Map::keys).any(|k| k == name || k.rsplit('/').next() == Some(name) || k.contains(name))
                || std::fs::read_to_string(self.r.root.join("pnpm-workspace.yaml")).is_ok_and(|t| t.split("overrides:").nth(1).is_some_and(|t| t.contains(name)))
        };
        let modules = |d: &Path| d.join("node_modules").is_dir();
        let has_place = modules(self.dir) || self.dir != self.r.root && modules(&self.r.root) && self.r.is_member(self.dir);
        let (mut missing, mut others, mut there) = (Vec::new(), Vec::new(), 0);
        for section in SECTIONS {
            for d in json(section) {
                let Some(wanted) = d.text() else {
                    self.error(&d.at, "version-range", format!("the version of `{}` has to be a text", d.key));
                    continue;
                };
                let template = |s: &str| s.contains(['{', '$', '%']) || s.contains("__");
                if template(wanted) || template(&d.key) {
                    continue;
                }
                let plain = is_plain(wanted);
                let range = range_of(wanted).filter(|_| plain);
                // Anything else is a tag, as `next`.
                let tag = |w: &str| !w.starts_with(['^', '~', '<', '>', '=']) && w.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '!' | '*' | '(' | ')')) && !w.starts_with(|c: char| c.is_ascii_digit());
                if plain && range.is_none() && !tag(wanted.trim()) {
                    self.warn(&d.at, "version-range", format!("`{wanted}` is no range of versions, so npm can't install `{}`", d.key));
                    continue;
                }
                let at = self.r.installed(self.dir, &d.key);
                if let Some(of) = wanted.strip_prefix("workspace:") {
                    // `workspace:a@*` names another.
                    let name = of.rfind('@').filter(|i| *i > 0).map_or(d.key.as_str(), |i| &of[..i]);
                    if at.is_none() && self.r.named(name).is_none() && !wanted.contains("workspace:.") && !wanted.contains('/') {
                        self.warn(&d.at, "workspace", format!("no package of this repository has the name `{name}`"));
                    }
                    continue;
                }
                if section == "optionalDependencies" || section == "peerDependencies" || !has_place {
                    continue;
                }
                let Some(at) = at else {
                    missing.push(d);
                    continue;
                };
                there += 1;
                let version = json_of(&at.join("package.json")).and_then(|j| Some((j["name"].as_str()?.to_owned(), j["version"].as_str()?.to_owned())));
                if let (Some((name, version)), Some(range)) = (version, range)
                    && name == d.key
                    && let Ok(v) = Version::parse(&version)
                    && !range.iter().any(|r| r.matches(&v) || *r == VersionReq::STAR)
                    && !replaced(&d.key)
                    // A package of the repository is there as it is.
                    && std::fs::canonicalize(&at).is_ok_and(|p| p.components().any(|c| c.as_os_str() == "node_modules"))
                {
                    others.push((d, version));
                }
            }
        }
        // With none at all, somebody who installs differently knows it.
        if there == 0 {
            return;
        }
        let install = self.install();
        if missing.len() > 3 {
            let names: Vec<String> = missing.iter().take(3).map(|d| format!("`{}`", d.key)).collect();
            self.warn(&missing[0].key_at, "not-installed", format!("{} of its packages are not installed, such as {}; {install} does it", missing.len(), names.join(", ")));
            return;
        }
        for d in missing {
            self.warn(&d.key_at, "not-installed", format!("`{}` is not installed; {install} does it", d.key));
        }
        for (d, version) in others {
            let wanted = d.text().unwrap_or("");
            self.warn(&d.at, "not-installed", format!("{version} of `{}` is installed, which `{wanted}` doesn't allow; {install} gets another", d.key));
        }
    }

    /// The command that installs what is listed.
    fn install(&self) -> &'static str {
        let locks = [("pnpm-lock.yaml", "`pnpm install`"), ("yarn.lock", "`yarn install`"), ("bun.lock", "`bun install`"), ("bun.lockb", "`bun install`"), ("package-lock.json", "`npm install`")];
        let mut above = self.dir.ancestors().take_while(|d| d.starts_with(&self.r.root));
        above.find_map(|d| locks.iter().find(|(f, _)| d.join(f).is_file())).map_or("`npm install`", |(_, c)| c)
    }

    /// The files that a package offers.
    fn entries(&mut self) {
        let all = self.all;
        let is_private = all.get("private").is_some_and(|p| self.source[p.at.clone()] == *"true");
        for key in ["main", "module", "types", "typings", "bin"] {
            for t in all.get(key).map(Item::texts).unwrap_or_default() {
                let named = t.text().unwrap_or("");
                // `npm init` writes `index.js`, whether it is there or not.
                if self.r.is_missing(self.dir, named) && !(is_private && key == "main") {
                    self.warn(&t.at, "missing-file", format!("`{key}` names `{named}`, which isn't there"));
                } else if key == "bin" && let Some(p) = Repository::file(self.dir, named).filter(|p| p.extension().is_none_or(|x| x == "js" || x == "mjs" || x == "cjs")) && p.is_file() {
                    let start = std::fs::read(&p).unwrap_or_default();
                    if !start.starts_with(b"#!") {
                        self.warn(&t.at, "no-shebang", format!("`{named}` doesn't start with `#!/usr/bin/env node`, so a shell can't run it"));
                    }
                }
            }
        }
        for key in ["exports", "imports"] {
            let Some(e) = all.get(key) else { continue };
            let starts = |i: &Item| i.key.starts_with(if key == "exports" { '.' } else { '#' });
            let paths = e.items().iter().filter(|i| starts(i)).count();
            if matches!(e.value, Of::Object(_)) && (paths > 0 || key == "imports") {
                for i in e.items().iter().filter(|i| !starts(i)) {
                    let must = if key == "exports" { "`.`, as the others here do" } else { "`#`" };
                    self.error(&i.key_at, "exports", format!("Node refuses `{key}` with the key `{}`; it has to start with {must}", i.key));
                }
            }
            self.conditions(e, key);
        }
    }

    fn conditions(&mut self, of: &Item, key: &str) {
        if let Some(named) = of.text() {
            let fits = named.starts_with("./") || key == "imports" && !named.starts_with(['/', '.']);
            if !fits {
                self.error(&of.at, "exports", format!("Node refuses `{named}` in `{key}`; a path has to start with `./`"));
            } else if named.starts_with("./") && self.r.is_missing(self.dir, named) {
                self.warn(&of.at, "missing-file", format!("`{key}` names `{named}`, which isn't there"));
            }
            return;
        }
        let items = of.items();
        if matches!(of.value, Of::Object(_)) && let Some(i) = items.iter().position(|i| i.key == "default") {
            for late in &items[i + 1..] {
                self.warn(&late.key_at, "exports", format!("nothing gets to `{}`, since `default` before it fits always; it belongs last", late.key));
            }
        }
        for i in items {
            self.conditions(i, key);
        }
    }

    fn scripts(&mut self) {
        let Some(scripts) = self.all.get("scripts") else { return };
        for s in scripts.items() {
            let Some(command) = s.text() else {
                self.error(&s.at, "script", format!("the script `{}` has to be a text", s.key));
                continue;
            };
            for u in script::uses(command, self.dir) {
                if u.unsure {
                    continue;
                }
                match u.what {
                    script::What::Script(name) => {
                        let Some(known) = self.r.scripts(&u.dir) else { continue };
                        if known.contains(&name) || name == "start" && u.dir.join("server.js").is_file() || matches!(name.as_str(), "env" | "restart") {
                            continue;
                        }
                        let at = self.place(s, &u.at);
                        let right = nearest(&name, known.iter().map(String::as_str), name.len().div_ceil(3)).map_or_else(String::new, |r| format!("; did you mean `{r}`?"));
                        let of = if u.dir == self.dir { "" } else { " in that folder" };
                        self.warn(&at, "missing-script", format!("there is no script `{name}`{of}{right}"));
                    }
                    script::What::File(name) if self.r.is_missing(&u.dir, &name) => {
                        let at = self.place(s, &u.at);
                        self.warn(&at, "missing-file", format!("there is no file `{name}`"));
                    }
                    script::What::File(_) => {}
                }
            }
        }
    }

    fn place(&self, s: &Item, at: &Range<usize>) -> Range<usize> {
        place(self.source, s, at)
    }
}

/// Where a part of a text is in the file. Escapes are longer there than what they stand for.
fn place(source: &str, of: &Item, at: &Range<usize>) -> Range<usize> {
    let start = of.at.start + 1;
    let raw = &source[start..of.at.end.saturating_sub(1).max(start)];
    let (mut decoded, mut out) = (0, [None, None]);
    let mut chars = raw.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        for (o, wanted) in out.iter_mut().zip([at.start, at.end]) {
            if o.is_none() && decoded >= wanted {
                *o = Some(start + i);
            }
        }
        if c != '\\' {
            decoded += c.len_utf8();
            continue;
        }
        match chars.next() {
            Some((_, 'u')) => {
                let code = u32::from_str_radix(raw.get(i + 2..i + 6).unwrap_or(""), 16).ok().and_then(char::from_u32);
                decoded += code.map_or(3, char::len_utf8);
                (0..4).for_each(|_| _ = chars.next());
            }
            _ => decoded += 1,
        }
    }
    let end = start + raw.len();
    out[0].unwrap_or(end)..out[1].unwrap_or(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_read_as_npm_does() {
        let fits = |wanted: &str, v: &str| range_of(wanted).unwrap().iter().any(|r| r.matches(&Version::parse(v).unwrap()));
        for (wanted, yes, no) in [
            ("^1.2", "1.9.0", "2.0.0"), ("1.2", "1.2.7", "1.3.0"), ("1.x", "1.8.0", "2.0.0"), ("^2.x", "2.8.0", "3.0.0"), (">= 1.0 < 3", "2.0.0", "3.0.0"), (">=1.0<3", "2.0.0", "3.0.0"),
            ("1.0.0 - 2.0.0", "1.5.0", "2.0.1"), ("^1 || ^3", "3.1.0", "2.0.0"), ("~>1.2.3", "1.2.9", "1.3.0"), ("v1.2.3", "1.2.3", "1.2.4"), ("=1.2.3", "1.2.3", "1.2.4"), ("~1", "1.9.9", "2.0.0"),
        ] {
            assert!(fits(wanted, yes) && !fits(wanted, no), "{wanted}");
        }
        assert!(fits("*", "9.0.0") && fits("", "9.0.0") && fits("x", "1.0.0"));
        assert!(["^1..0", "latest", "^next", "1.2.3.4", "~ a"].iter().all(|w| range_of(w).is_none()));
    }

    #[test]
    fn a_part_of_a_text_is_found_behind_escapes() {
        let source = r#"{"a": "x \"b\" \u00e9 c"}"#;
        let all = read(source).unwrap();
        let t = all.get("a").unwrap();
        let at = |w: &str| t.text().unwrap().find(w).map(|i| i..i + w.len()).unwrap();
        assert_eq!((&source[place(source, t, &at("b"))], &source[place(source, t, &at("c"))]), ("b", "c"));
    }
}
