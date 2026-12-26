//! What a project sets for the rules of `lint`, from the configs of ESLint and Oxlint. These are
//! read and not run: presets and what a program works out are not followed.

use globset::{GlobBuilder, GlobMatcher};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use oxc_allocator::Allocator;
use oxc_ast::ast::{CallExpression, Expression, ObjectExpression, ObjectPropertyKind};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

const FLAT: [&str; 6] = ["eslint.config.js", "eslint.config.mjs", "eslint.config.cjs", "eslint.config.ts", "eslint.config.mts", "eslint.config.cts"];
const NESTED: [&str; 6] = [".eslintrc.js", ".eslintrc.cjs", ".eslintrc.yaml", ".eslintrc.yml", ".eslintrc.json", ".eslintrc"];
const OXLINT: [&str; 3] = [".oxlintrc.json", ".oxlintrc.jsonc", "oxlint.config.ts"];
/// The names that these tools have for typescript-eslint.
const PLUGINS: [&str; 4] = ["@typescript-eslint/", "typescript-eslint/", "typescript/", "ts/"];

/// What stands here in front of ESLint's own rules, which have no plugin.
pub const OWN: &str = "eslint:";

/// ESLint's own rules that a project turns off for a file.
pub fn switched_off(file: &Path, root: &Path) -> HashSet<String> {
    set_for(file, root).into_iter().filter(|(_, s)| *s == Setting::Off).filter_map(|(n, _)| Some(n.strip_prefix(OWN)?.to_owned())).collect()
}

/// Whether a rule is on, with its options.
#[derive(Clone, Debug, PartialEq)]
pub enum Setting {
    Off,
    On(Value),
}

/// An object with `rules`.
struct Entry {
    files: Option<Vec<GlobMatcher>>,
    ignores: Vec<GlobMatcher>,
    rules: Vec<(String, Setting)>,
}

#[derive(Default)]
struct Config {
    entries: Vec<Entry>,
    /// `root: true`: those in the folders above do not count.
    is_root: bool,
    /// What no rule looks at, as lines of a `.gitignore`.
    ignored: Vec<String>,
}

/// Files that nobody means to be right: those that ESLint leaves out, and tests and samples that
/// Prettier does. Test cases of a parser are such.
pub struct LeftOut(Vec<(Gitignore, bool)>);

impl LeftOut {
    /// `dirs` are the folders that may have settings.
    pub fn new(dirs: impl Iterator<Item = PathBuf>) -> LeftOut {
        let mut all = Vec::new();
        for d in dirs {
            let mut add = |lines: &[String], weak: bool| {
                let mut b = GitignoreBuilder::new(&d);
                lines.iter().for_each(|l| _ = b.add_line(None, l));
                all.extend(b.build().ok().filter(|g| !g.is_empty()).map(|g| (g, weak)));
            };
            for names in [&FLAT, &NESTED] {
                if let Some(c) = in_dir(&d, names) {
                    add(&read(&c).ignored, false);
                }
            }
            for (name, weak) in [(".eslintignore", false), (".prettierignore", true)] {
                if let Ok(t) = std::fs::read_to_string(d.join(name)) {
                    add(&t.lines().map(str::to_owned).collect::<Vec<_>>(), weak);
                }
            }
        }
        LeftOut(all)
    }

    pub fn has(&self, file: &Path) -> bool {
        let is_sample = |top: &Path| file.strip_prefix(top).unwrap_or(file).iter().filter_map(|c| c.to_str()).any(|c| matches!(c.trim_matches('_'), "test" | "tests" | "spec" | "fixtures" | "fixture" | "testdata" | "samples" | "examples" | "vendor" | "vendors" | "third_party" | "third-party"));
        self.0.iter().any(|(g, weak)| file.starts_with(g.path()) && g.matched_path_or_any_parents(file, false).is_ignore() && (!weak || is_sample(g.path())))
    }
}

/// What each rule is set to for a file, by its name without the plugin.
pub fn set_for(file: &Path, root: &Path) -> BTreeMap<String, Setting> {
    let nearest = |names: &[&str]| dirs(file, root).find_map(|d| in_dir(d, names));
    let mut out = BTreeMap::new();
    if let Some(flat) = nearest(&FLAT) {
        apply(&flat, file, &mut out);
    } else {
        let mut all = Vec::new();
        for path in dirs(file, root).filter_map(|d| in_dir(d, &NESTED)) {
            let is_root = read(&path).is_root;
            all.push(path);
            if is_root {
                break;
            }
        }
        all.iter().rev().for_each(|c| apply(c, file, &mut out));
    }
    let mut second = BTreeMap::new();
    if let Some(c) = nearest(&OXLINT) {
        apply(&c, file, &mut second);
    }
    // One is often switched off because the other tool has it.
    for (name, setting) in second {
        if setting != Setting::Off || !matches!(out.get(&name), Some(Setting::On(_))) {
            out.insert(name, setting);
        }
    }
    out
}

fn dirs<'a>(file: &'a Path, root: &'a Path) -> impl Iterator<Item = &'a Path> {
    file.ancestors().skip(1).take_while(move |d| d.starts_with(root))
}

fn in_dir(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

fn apply(config: &Path, file: &Path, out: &mut BTreeMap<String, Setting>) {
    let Some(path) = config.parent().and_then(|d| file.strip_prefix(d).ok()) else { return };
    for e in &read(config).entries {
        let is_in = |globs: &[GlobMatcher]| globs.iter().any(|g| g.is_match(path));
        if e.files.as_ref().is_none_or(|f| is_in(f)) && !is_in(&e.ignores) {
            out.extend(e.rules.iter().cloned());
        }
    }
}

/// A config as it is on the disk now.
fn read(path: &Path) -> Arc<Config> {
    type Known = HashMap<PathBuf, (Option<SystemTime>, Arc<Config>)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);
    let time = path.metadata().and_then(|m| m.modified()).ok();
    if let Some((t, c)) = KNOWN.lock().unwrap().get(path)
        && *t == time
    {
        return c.clone();
    }
    let config = Arc::new(parse(path, &std::fs::read_to_string(path).unwrap_or_default(), 0));
    KNOWN.lock().unwrap().insert(path.to_owned(), (time, config.clone()));
    config
}

fn parse(path: &Path, text: &str, depth: usize) -> Config {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_data = name.ends_with(".json") || name.ends_with(".jsonc") || name == ".eslintrc";
    if name.ends_with(".yml") || name.ends_with(".yaml") || (name == ".eslintrc" && !text.trim_start().starts_with(['{', '/'])) {
        return yaml(text);
    }
    let code = if is_data { format!("({}\n)", text.trim_start_matches('\u{feff}')) } else { text.to_owned() };
    let allocator = Allocator::default();
    let kind = if is_data { SourceType::cjs() } else { SourceType::from_path(path).unwrap_or_default() };
    let mut found = Objects { is_flat: name.starts_with("eslint.config"), config: Config::default() };
    found.visit_program(&Parser::new(&allocator, &code, kind).parse().program);
    let mut config = found.config;
    // `"extends": ["./base.json"]`
    if is_data && let Some(base) = first_object(&code).map(|v| v["extends"].clone()) {
        let names = base.as_array().cloned().unwrap_or_else(|| vec![base]);
        let more = names.iter().filter_map(Value::as_str).filter(|n| n.starts_with('.')).filter_map(|n| {
            let base = path.parent()?.join(n);
            // Two that extend each other would never end.
            let text = std::fs::read_to_string(&base).ok().filter(|_| depth < 5)?;
            Some(parse(&base, &text, depth + 1))
        });
        let mut entries: Vec<Entry> = more.flat_map(|c| c.entries).collect();
        entries.append(&mut config.entries);
        config.entries = entries;
    }
    config
}

fn first_object(code: &str) -> Option<Value> {
    let allocator = Allocator::default();
    let program = Parser::new(&allocator, code, SourceType::cjs()).parse().program;
    match program.body.first()? {
        oxc_ast::ast::Statement::ExpressionStatement(e) => Some(value(&e.expression)),
        _ => None,
    }
}

/// The rules in a YAML file, without those for some files only.
fn yaml(text: &str) -> Config {
    let mut rules = Vec::new();
    for l in text.lines().take_while(|l| !l.starts_with("overrides:")) {
        let Some((name, set)) = l.trim().split_once(':').filter(|(_, s)| s.starts_with(' ')) else { continue };
        let set = set.split('#').next().unwrap_or("").trim().trim_start_matches('[').split([',', ']']).next().unwrap_or("").trim().trim_matches(['"', '\'']);
        rules.extend(rule(name.trim_matches(['"', '\'']), &set.parse::<i64>().map_or_else(|_| json!(set), |n| json!(n))));
    }
    Config { entries: vec![Entry { files: None, ignores: Vec::new(), rules }], is_root: text.lines().any(|l| l.trim_end() == "root: true"), ignored: Vec::new() }
}

fn rule(name: &str, set: &Value) -> Option<(String, Setting)> {
    let name = PLUGINS.iter().find_map(|p| name.strip_prefix(p)).map(str::to_owned).or_else(|| {
        let own = name.strip_prefix("sonarjs/").or_else(|| name.strip_prefix("eslint/")).unwrap_or(name);
        (!own.contains('/')).then(|| format!("{OWN}{own}"))
    })?;
    let (level, options) = match set {
        Value::Array(a) => (a.first()?, a.get(1).cloned().unwrap_or_default()),
        s => (s, Value::Null),
    };
    let setting = match (level.as_str(), level.as_i64()) {
        (Some("off" | "allow"), _) | (_, Some(0)) => Setting::Off,
        (Some("warn" | "error" | "deny"), _) | (_, Some(1 | 2)) => Setting::On(options),
        _ => return None,
    };
    Some((name, setting))
}

struct Objects {
    is_flat: bool,
    config: Config,
}

impl<'a> Visit<'a> for Objects {
    fn visit_object_expression(&mut self, o: &ObjectExpression<'a>) {
        let get = |k: &str| {
            o.properties.iter().find_map(|p| match p {
                ObjectPropertyKind::ObjectProperty(p) if p.key.static_name().is_some_and(|n| n == k) => Some(&p.value),
                _ => None,
            })
        };
        self.config.is_root |= matches!(get("root"), Some(Expression::BooleanLiteral(b)) if b.value);
        let named = |p: &ObjectPropertyKind| matches!(p, ObjectPropertyKind::ObjectProperty(p) if p.key.static_name().is_some_and(|n| n == "name" || n == "ignores"));
        if self.is_flat && o.properties.iter().all(named) {
            get("ignores").into_iter().for_each(|i| self.ignore(&value(i)));
        } else if !self.is_flat {
            get("ignorePatterns").into_iter().for_each(|i| self.ignore(&value(i)));
        }
        if let Some(Expression::ObjectExpression(rules)) = get("rules") {
            let rules = rules.properties.iter().filter_map(|p| match p {
                ObjectPropertyKind::ObjectProperty(p) => rule(&p.key.static_name()?.into_cow_str()?, &value(&p.value)),
                _ => None,
            });
            let rules: Vec<_> = rules.collect();
            // Names of constants are not followed. Such an entry counts for every file.
            let globs = |k: &str| get(k).map(value).map(|v| self.globs(&v)).filter(|g| !g.is_empty());
            let entry = Entry { files: globs("files"), ignores: globs("ignores").or_else(|| globs("excludedFiles")).unwrap_or_default(), rules };
            self.config.entries.push(entry);
        }
        walk::walk_object_expression(self, o);
    }

    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        if matches!(&c.callee, Expression::Identifier(n) if n.name == "globalIgnores")
            && let Some(first) = c.arguments.first().and_then(|a| a.as_expression())
        {
            self.ignore(&value(first));
        }
        walk::walk_call_expression(self, c);
    }
}

impl Objects {
    fn ignore(&mut self, v: &Value) {
        match v {
            Value::Array(a) => a.iter().for_each(|v| self.ignore(v)),
            Value::String(s) => {
                let (not, glob) = s.strip_prefix('!').map_or(("", s.as_str()), |g| ("!", g));
                let glob = glob.trim_start_matches("./");
                // A flat config counts from its own folder.
                let from = if self.is_flat && !glob.starts_with(['/', '*']) || glob.starts_with("*.") && self.is_flat { "/" } else { "" };
                self.config.ignored.push(format!("{not}{from}{glob}"));
            }
            _ => {}
        }
    }

    fn globs(&self, v: &Value) -> Vec<GlobMatcher> {
        match v {
            Value::Array(a) => a.iter().flat_map(|v| self.globs(v)).collect(),
            Value::String(s) => {
                let s = s.trim_start_matches("./");
                // In a flat config `*.ts` is about its own folder only.
                let glob = if s.contains('/') || self.is_flat { s.to_owned() } else { format!("**/{s}") };
                GlobBuilder::new(&glob).literal_separator(true).build().map(|g| g.compile_matcher()).into_iter().collect()
            }
            _ => Vec::new(),
        }
    }
}

/// What is written there, `null` for all that has to be worked out.
fn value(e: &Expression) -> Value {
    match e {
        Expression::StringLiteral(s) => json!(s.value.as_str()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => json!(t.quasis.first().and_then(|q| q.value.cooked.as_ref()).and_then(|c| c.as_str()).unwrap_or("")),
        Expression::BooleanLiteral(b) => json!(b.value),
        Expression::NumericLiteral(n) if n.value.fract() == 0.0 => json!(n.value as i64),
        Expression::NumericLiteral(n) => json!(n.value),
        Expression::ParenthesizedExpression(p) => value(&p.expression),
        Expression::TSAsExpression(a) => value(&a.expression),
        Expression::TSSatisfiesExpression(s) => value(&s.expression),
        Expression::ArrayExpression(a) => a.elements.iter().map(|e| e.as_expression().map_or(Value::Null, value)).collect(),
        Expression::ObjectExpression(o) => {
            let pair = |p: &ObjectPropertyKind| match p {
                ObjectPropertyKind::ObjectProperty(p) => Some((p.key.static_name()?.into_cow_str()?.into_owned(), value(&p.value))),
                _ => None,
            };
            Value::Object(o.properties.iter().filter_map(pair).collect())
        }
        _ => Value::Null,
    }
}
