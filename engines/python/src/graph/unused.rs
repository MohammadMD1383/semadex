//! `semadex run unused`: code that nothing uses, or only tests.

use super::{Graph, Kind, Node, packages, shown, tests};
use crate::imports;
use ruff_db::system::{SystemPath, SystemPathBuf};
use rustc_hash::FxHashSet;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use ty_project::{Db, ProjectDatabase};

/// So many lines are printed; the data has all.
const PRINTED: usize = 100;

/// Decorators that hand the function to nobody.
const INERT: &[&str] = &[
    "property", "staticmethod", "classmethod", "abstractmethod", "cached_property", "cache", "lru_cache", "wraps", "contextmanager", "asynccontextmanager",
    "dataclass", "total_ordering", "override", "overload", "final", "runtime_checkable", "no_type_check", "deprecated", "singledispatch", "setter", "getter",
    "deleter", "define", "frozen", "attrs", "unique", "dataclass_transform", "coroutine", "abstractproperty", "type_check_only",
];

/// What Python and its libraries call on any object that is given to them.
const BY_CONVENTION: &[&str] = &[
    "read", "write", "flush", "close", "readline", "readlines", "readinto", "writelines", "seek", "tell", "fileno", "isatty", "readable", "writable", "seekable",
    "keys", "items", "find_spec", "exec_module", "create_module", "load_module", "find_module", "get_data", "get_code", "is_package", "emit", "filter", "format", "run", "info",
    "application", "app", "handler", "lambda_handler", "celery", "urlpatterns", "main", "upgrade", "downgrade", "default_app_config", "load_tests",
    "Meta", "Config", "Params", "Arguments", "Media",
];

fn is_special(name: &str) -> bool {
    name.starts_with("__") && name.ends_with("__") || name == "_"
}

/// Words of files that name code: settings, templates, scripts, documentation of commands.
pub struct Words {
    pub all: FxHashSet<String>,
}

impl Words {
    fn read(root: &SystemPath) -> Words {
        let mut all = FxHashSet::default();
        let walk = ignore::WalkBuilder::new(root.as_std_path()).hidden(false).max_filesize(Some(1 << 20)).filter_entry(|e| !matches!(e.file_name().to_str(), Some("node_modules" | ".git" | ".venv" | "venv"))).build();
        for e in walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_file())) {
            let name = e.file_name().to_string_lossy();
            let ending = name.rsplit_once('.').map_or("", |(_, e)| e);
            let is_template = matches!(ending, "html" | "htm" | "jinja" | "jinja2" | "j2" | "djhtml" | "mako" | "tmpl" | "ipynb" | "pyx" | "pxd" | "pyi" | "rs" | "c" | "cpp");
            let is_setting = matches!(ending, "toml" | "cfg" | "ini" | "yaml" | "yml" | "json" | "xml" | "sh" | "env" | "service" | "zcml" | "in") || matches!(&*name, "Procfile" | "Dockerfile" | "Makefile" | "justfile");
            if !is_template && !is_setting {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
            for w in text.split(|c: char| !(c.is_alphanumeric() || "_.:".contains(c))) {
                if is_template || w.contains(['.', ':']) || ending == "sh" || !name.contains('.') {
                    all.extend(w.split(['.', ':']).filter(|p| !p.is_empty()).map(str::to_string));
                }
            }
        }
        Words { all }
    }
}

/// Whether others can install the project, by its settings.
fn is_library(root: &SystemPath) -> bool {
    let read = |f: &str| std::fs::read_to_string(root.join(f).as_std_path()).unwrap_or_default();
    let pyproject: toml::Table = read("pyproject.toml").parse().unwrap_or_default();
    if read("pyproject.toml").contains("Private :: Do Not Upload") {
        return false;
    }
    let poetry = pyproject.get("tool").and_then(|t| t.get("poetry"));
    let is_built = pyproject.contains_key("build-system") && (pyproject.contains_key("project") || poetry.is_some());
    let is_off = poetry.and_then(|p| p.get("package-mode")).and_then(|p| p.as_bool()) == Some(false);
    is_built && !is_off || read("setup.py").contains("setup(") || read("setup.cfg").contains("[metadata]")
}

pub const NOT_OFFERED: &[&str] = &["tests", "test", "docs", "doc", "examples", "example", "scripts", "benchmarks", "tools", "setup", "noxfile", "tasks"];

impl Graph {
    fn is_offered(&self, n: &Node) -> bool {
        let m = &self.modules[n.file];
        let Some(module) = &m.name else { return false };
        let is_private = |p: &str| p.starts_with('_') && !p.ends_with("__");
        let top = module.split('.').next().unwrap_or("");
        !m.is_test && !NOT_OFFERED.contains(&top) && !module.split('.').any(is_private) && !n.name.split('.').any(is_private)
    }

    /// Loaded by its place or name, whatever imports it.
    fn is_entry(&self, m: usize) -> bool {
        let m = &self.modules[m];
        let name = m.path.file_name().unwrap_or("");
        let in_folder = |f: &str| m.path.components().any(|c| c.as_str() == f);
        m.is_program || m.is_test || m.name.is_none() || m.is_init
            || matches!(name, "__main__.py" | "setup.py" | "manage.py" | "wsgi.py" | "asgi.py" | "conf.py" | "noxfile.py" | "fabfile.py" | "tasks.py" | "main.py" | "app.py" | "apps.py" | "admin.py" | "models.py" | "urls.py" | "signals.py" | "sitecustomize.py" | "env.py" | "hatch_build.py" | "build.py")
            || name.contains("settings") || name.contains("config")
            || ["migrations", "commands", "templatetags", "versions", "docs", "examples", "scripts", "bin", "benchmarks", "plugins"].iter().any(|f| in_folder(f))
    }

    fn is_root(&self, i: usize) -> bool {
        let n = &self.nodes[i];
        let m = &self.modules[n.file];
        let name = imports::last(&n.name);
        let file = m.path.file_name().unwrap_or("");
        let in_folder = |f: &str| m.path.components().any(|c| c.as_str() == f);
        if n.kind == Kind::Body || is_special(name) || n.is_test || tests::PREPARES.contains(&name) || BY_CONVENTION.contains(&name) || m.reads_globals {
            return true;
        }
        if n.fixture.as_ref().is_some_and(|f| f.is_automatic) {
            return true;
        }
        if n.fixture.is_none() && n.decorators.iter().any(|d| !INERT.contains(&imports::last(d))) {
            return true;
        }
        if n.kind == Kind::Variable && (matches!(file, "conf.py" | "setup.py") || file.contains("settings") || file.contains("config") || in_folder("settings") || in_folder("versions")) {
            return true;
        }
        if n.kind == Kind::Variable && m.is_test && matches!(name, "pytest_plugins" | "collect_ignore" | "collect_ignore_glob") {
            return true;
        }
        if matches!(n.kind, Kind::Class | Kind::Function) && (in_folder("migrations") || in_folder("commands") || in_folder("versions") || file == "apps.py") {
            return true;
        }
        if n.kind == Kind::Class {
            let a = &self.above[i];
            return a.is_unknown || !a.names.is_empty() || a.ours.iter().any(|o| self.above[*o].is_unknown || self.members(*o).any(|m| self.nodes[m].name.ends_with(".__init_subclass__")));
        }
        if n.kind == Kind::Attribute {
            // Fields of dataclasses, enums and the like mean something as a whole.
            let Some(p) = n.parent else { return true };
            let a = &self.above[p];
            return !self.nodes[p].decorators.is_empty() || !a.outside.is_empty() || a.is_unknown || !a.names.is_empty() || m.is_test;
        }
        if let Some(p) = n.parent {
            let a = &self.above[p];
            return a.outside.contains(name) || a.is_unknown || !a.names.is_empty();
        }
        false
    }
}

pub fn run(db: &ProjectDatabase, args: &[&str], cwd: &SystemPathBuf) -> Result<(bool, String, Value), String> {
    let (mut paths, mut public) = (Vec::new(), false);
    for a in args {
        match *a {
            "--public" => public = true,
            f if f.starts_with('-') => return Err(format!("`{f}` is not known; there is only --public")),
            f => paths.push(SystemPath::absolute(f, cwd)),
        }
    }
    let root = db.project().root(db).to_path_buf();
    let g = Graph::new(db);
    // Each project of a repository has settings of its own.
    let homes: Vec<&SystemPath> = g.modules.iter().map(|m| crate::packages::home(db, m.file)).collect();
    let libraries: FxHashSet<&SystemPath> = homes.iter().copied().collect::<FxHashSet<_>>().into_iter().filter(|h| is_library(h)).collect();
    let is_public_in = |m: usize| !public && libraries.contains(homes[m]);
    let library = !libraries.is_empty();
    let words = Words::read(&root);
    let count = g.nodes.len();
    // A member that is used through one class above or below is no leftover in the others.
    let mut along = g.uses.clone();
    for i in 0..count {
        let n = &g.nodes[i];
        if n.kind == Kind::Method {
            for u in &g.uses[i] {
                let t = &g.nodes[*u];
                if t.kind == Kind::Method && imports::last(&t.name) == imports::last(&n.name) {
                    along[*u].insert(i);
                }
            }
        }
        along[i].extend(g.loads[i].iter().chain(&g.given[i]).copied());
        for name in &g.maybe[i] {
            along[i].extend(g.by_name.get(name).into_iter().flatten().copied());
        }
        for s in &g.strings[i] {
            for w in s.split(|c: char| c != '_' && !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
                along[i].extend(g.by_name.get(w).into_iter().flatten().copied());
            }
        }
        // What a protocol asks for is called on anything that has it.
        if let Some(p) = n.parent
            && g.nodes[p].kind == Kind::Class
            && g.above[p].outside.is_empty()
            && g.is_protocol(db, p)
        {
            along[i].extend(g.by_name.get(imports::last(&n.name)).into_iter().flatten().copied());
        }
        // Who uses an item doesn't use the class and the module around it.
        along[i].retain(|t| !(n.parent == Some(*t)));
    }
    let mut offered: BTreeSet<usize> = BTreeSet::new();
    if library && !public {
        offered.extend((0..count).filter(|i| is_public_in(g.nodes[*i].file) && g.is_offered(&g.nodes[*i])));
        // `from ._impl import Thing` in a package that others import.
        for (i, m) in g.modules.iter().enumerate().filter(|(i, m)| m.is_init && !m.is_test && m.name.is_some() && is_public_in(*i)) {
            for (name, _) in &m.imports {
                offered.extend(g.called(i, name));
            }
        }
        for m in &g.modules {
            offered.extend(m.exported.iter().flat_map(|e| g.by_name.get(e).into_iter().flatten().copied()));
        }
        // A public class also offers what it inherits from a private one.
        let mut giving: FxHashSet<usize> = offered.iter().copied().filter(|i| g.nodes[*i].kind == Kind::Class).collect();
        let mut next: Vec<usize> = giving.iter().copied().collect();
        while let Some(class) = next.pop() {
            next.extend(g.above[class].ours.iter().copied().filter(|up| giving.insert(*up)));
        }
        let public_members: Vec<usize> = (0..count).filter(|i| g.nodes[*i].parent.is_some_and(|p| offered.contains(&p) || giving.contains(&p)) && !imports::last(&g.nodes[*i].name).starts_with('_')).collect();
        offered.extend(public_members);
    }
    let named = |i: usize| {
        let name = imports::last(&g.nodes[i].name);
        words.all.contains(name) || g.beginnings.iter().any(|b| name.starts_with(b.as_str()))
    };
    let is_test = |i: usize| g.modules[g.nodes[i].file].is_test;
    let roots: Vec<usize> = (0..count).filter(|i| g.is_root(*i) || offered.contains(i) || named(*i)).collect();
    let by_code = Graph::reach(&along, roots.iter().copied().filter(|i| !is_test(*i)));
    let by_tests = Graph::reach(&along, roots.iter().copied().filter(|i| is_test(*i)));

    // Files that nothing imports.
    let imported: FxHashSet<&str> = g.modules.iter().flat_map(|m| m.imports.iter().map(|(n, _)| n.as_str())).collect();
    let in_strings: FxHashSet<&str> = g.strings.iter().flatten().map(String::as_str).collect();
    let mut lone: BTreeSet<usize> = BTreeSet::new();
    for (i, m) in g.modules.iter().enumerate() {
        let Some(name) = &m.name else { continue };
        let last = imports::last(name);
        let is_public = is_public_in(i) && g.is_offered(&g.nodes[m.nodes[0]]);
        if !g.is_entry(i) && !is_public && !imported.contains(name.as_str()) && !in_strings.iter().any(|s| s.contains(last)) && !words.all.contains(last) && m.nodes.len() > 1 {
            lone.insert(i);
        }
    }

    let wanted = |i: usize| paths.is_empty() || paths.iter().any(|p| g.modules[g.nodes[i].file].path.starts_with(p));
    let (mut unused, mut only_tests, mut seen) = (Vec::new(), Vec::new(), FxHashSet::default());
    for i in 0..count {
        let n = &g.nodes[i];
        if n.kind == Kind::Body || by_code.contains_key(&i) || !wanted(i) || lone.contains(&n.file) || !seen.insert((n.file, n.name.as_str())) {
            continue;
        }
        // One line for a class, not one for each member.
        let mut p = n.parent;
        let is_inside = std::iter::from_fn(|| {
            let now = p?;
            p = g.nodes[now].parent;
            Some(now)
        }).any(|c| !by_code.contains_key(&c) && by_tests.contains_key(&c) == by_tests.contains_key(&i));
        if is_inside {
            continue;
        }
        if !by_tests.contains_key(&i) {
            unused.push(i);
        } else if !is_test(i) {
            only_tests.push(i);
        }
    }
    let order = |i: &usize| (g.modules[g.nodes[*i].file].path.clone(), g.nodes[*i].line);
    unused.sort_by_key(order);
    only_tests.sort_by_key(order);
    let line = |i: &usize| {
        let n = &g.nodes[*i];
        let what = if n.fixture.is_some() { "fixture" } else { n.kind.title() };
        let size = n.last_line.saturating_sub(n.line) + 1;
        format!("{}:{}: {what} `{}`{}", shown(&g.modules[n.file].path, cwd), n.line, n.name, if size > 3 { format!(" ({size} lines)") } else { String::new() })
    };
    let mut out: Vec<String> = Vec::new();
    let mut section = |title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            let more = lines.len().saturating_sub(PRINTED);
            out.push(format!("{title}:"));
            out.extend(lines.into_iter().take(PRINTED).map(|l| format!("  {l}")));
            if more > 0 {
                out.push(format!("  and {more} more; name a folder, or take `--json`"));
            }
        }
    };
    let files: Vec<String> = lone.iter().filter(|m| wanted(g.modules[**m].nodes[0])).map(|m| shown(&g.modules[*m].path, cwd)).collect();
    section("Nothing uses", unused.iter().map(line).collect());
    section("Only tests use", only_tests.iter().map(line).collect());
    section("Nothing imports these files", files.clone());
    let found = if paths.is_empty() { packages::compare(&g, &root, &homes, &words) } else { packages::Packages::default() };
    let undeclared: Vec<String> = found.undeclared.iter().map(|(p, m, l)| format!("{p}, imported in {}:{l}", shown(&g.modules[*m].path, cwd))).collect();
    section("Nothing imports these packages, which the project asks for", found.unused.clone());
    section("Imported, but the project doesn't ask for them", undeclared);
    if out.is_empty() {
        out.push("Everything here is used.".into());
    }
    if library && !public {
        out.push(if homes.iter().all(|h| libraries.contains(h)) { "Others can install this project, so its public names count as used; `--public` lists them too." } else { "Others can install some of the projects here, whose public names count as used; `--public` lists them too." }.into());
    }
    let item = |i: &usize| {
        let n = &g.nodes[*i];
        json!({"file": g.modules[n.file].path.as_str(), "line": n.line, "end": n.last_line, "kind": n.kind.title(), "name": n.name})
    };
    let data = json!({"unused": unused.iter().map(item).collect::<Vec<_>>(), "onlyTests": only_tests.iter().map(item).collect::<Vec<_>>(), "files": files, "library": library, "packages": found.unused, "undeclared": found.undeclared.iter().map(|(p, m, l)| json!({"package": p, "file": g.modules[*m].path.as_str(), "line": l})).collect::<Vec<_>>()});
    Ok((true, out.join("\n"), data))
}

impl Graph {
    fn is_protocol(&self, db: &ProjectDatabase, class: usize) -> bool {
        let n = &self.nodes[class];
        let text = ruff_db::source::source_text(db, self.modules[n.file].file);
        let head = text[n.at.start().to_usize()..n.range.end().to_usize()].split(':').next().unwrap_or("");
        head.contains("Protocol")
    }
}
