//! The plugin interface: a folder with a `plugin.toml` and the programs it names.
//! `docs/plugins.md` is the reference for authors; keep the two in step.

use crate::error::{Error, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const SCHEMA: u32 = 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Plugin {
    pub schema: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    /// What an agent should know about the language here, one sentence or two each, for the skill.
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default, rename = "engine")]
    pub engines: Vec<EngineSpec>,
    #[serde(default, rename = "task")]
    pub tasks: Vec<TaskSpec>,
    #[serde(default, rename = "debugger")]
    pub debuggers: Vec<DebuggerSpec>,
    /// The folder the manifest was read from.
    #[serde(skip)]
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct EngineSpec {
    pub id: String,
    /// Program and arguments. `{plugin}` is the plugin's folder.
    pub command: Vec<String>,
    /// LSP language id by file extension.
    pub languages: std::collections::BTreeMap<String, String>,
    /// Extensions that others use too: such files belong to the engine only below one of `roots`.
    #[serde(default)]
    pub shared: Vec<String>,
    /// Files name their package as in `package a.b` and lie in the folder `a/b` of a source root.
    #[serde(default)]
    pub packages: bool,
    /// Extensions of files in another language, such as C in a Go project, of which the engine knows
    /// no more than their errors. They belong to it only below one of `roots`.
    #[serde(default)]
    pub checks: Vec<String>,
    /// Files that mark a project root, for example `pom.xml`.
    #[serde(default)]
    pub roots: Vec<String>,
    /// What says that a project has those in folders below as its parts, such as `go.work`, or `Cargo.toml: [workspace]`
    /// for a file with that text. Tasks asked for in a part are those of the whole; elsewhere those of the folder.
    #[serde(default)]
    pub whole: Vec<String>,
    /// One engine for all roots of a project, which use each other: it starts in the folder with all of them.
    #[serde(default)]
    pub together: bool,
    /// Extra files whose changes the engine must hear about: `*.ext` or an exact name.
    #[serde(default)]
    pub watch: Vec<String>,
    /// Folders below that of each of `roots` where a build writes source, such as `build/generated`. The engine hears of
    /// changes there although git ignores them.
    #[serde(default)]
    pub generated: Vec<String>,
    /// Files that the engine reads only when it starts, as paths below the root. It is started again when
    /// one of them changes. Git may ignore them, as with what a build writes.
    #[serde(default)]
    pub restart: Vec<String>,
    /// The engine starts to read the project when a file is opened, so the core opens one first.
    #[serde(default)]
    pub open_first: bool,
    /// The engine hears of changes only in files that are open, so the core opens what changed.
    #[serde(default)]
    pub open_changed: bool,
    /// Regular expressions for files that are no source although they look like it, such as test
    /// data. Matched against `/path/in/project`; `--all` and folders leave them out.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Progress tokens that start with one of these don't mean the engine is busy.
    #[serde(default)]
    pub ignore_progress: Vec<String>,
    /// Progress tokens that start with one of these mean that the engine is still loading but answers already. What it
    /// can't answer yet may take as long as loading does.
    #[serde(default)]
    pub background_progress: Vec<String>,
    /// Whether `check` reports every error the compiler would, or only the ones it is certain of.
    #[serde(default)]
    pub check: Coverage,
    #[serde(default)]
    pub initialization_options: Option<toml::Value>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Another engine's files, written down in this engine's language.
    #[serde(default)]
    pub stubs: Option<StubSpec>,
    /// How long loading a project may take, in seconds.
    #[serde(default = "default_load_timeout")]
    pub load_timeout: u64,
}

/// Where an engine that can't read a language it lives with gets to know it from.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct StubSpec {
    /// Id of the engine that writes the stubs.
    pub from: String,
    /// The request it answers by writing them.
    pub request: String,
    /// Extensions of the files stubs are made of. Without any in the project, none are asked for.
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Coverage {
    Complete,
    #[default]
    Certain,
}

fn default_load_timeout() -> u64 {
    300
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoreTask {
    Dependencies,
    Unused,
    AffectedTests,
    Coverage,
    Profile,
    /// Has the build write its sources.
    Generate,
    /// Of the build's libraries: which there are, who needs one, newer versions, known vulnerabilities.
    Packages,
    Why,
    Outdated,
    Audit,
    /// Code by its shape.
    Find,
    Replace,
    /// Of every language, so it is no plugin's.
    Duplicates,
}

impl CoreTask {
    /// Whether it runs programs of the project, which see the caller's environment, or needs no engine. The
    /// others ask an engine that is loaded already.
    pub fn is_of_caller(self) -> bool {
        use CoreTask::*;
        matches!(self, Coverage | Profile | Generate | Packages | Why | Outdated | Audit | Duplicates)
    }

    /// Whether it starts the project's Gradle or Maven.
    pub fn builds(self) -> bool {
        self.is_of_caller() && !matches!(self, CoreTask::Duplicates | CoreTask::Profile)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct TaskSpec {
    /// `build`, `test`, `lint`, `verify`, `format`, or a name of the plugin's own.
    pub name: String,
    /// The task applies when this file, or one of these, exists in the project root. The first match wins.
    #[serde(default, deserialize_with = "one_or_more")]
    pub when: Vec<String>,
    #[serde(default)]
    pub command: Vec<String>,
    /// Instead of a command: the engine that does it, asked with `semadex/task`.
    #[serde(default)]
    pub engine: Option<String>,
    /// With `engine`: semadex does it itself, for the languages of that engine. `dependencies` reads `package` and
    /// `import` of Java and Kotlin.
    #[serde(default)]
    pub core: Option<CoreTask>,
    /// The engine can do it before it has loaded the project.
    #[serde(default)]
    pub early: bool,
    /// The engine can do it where the project has nothing of its language, such as a question about a library.
    #[serde(default)]
    pub anywhere: bool,
    /// What it does and takes, for the list of tasks.
    #[serde(default)]
    pub about: Option<String>,
    /// Regular expressions with the groups `file`, `line`, `col`, `severity`, `code` and `message`.
    #[serde(default)]
    pub problems: Vec<String>,
    /// How many lines after a problem belong to it, unless an empty line or another problem comes first.
    #[serde(default)]
    pub details: usize,
    /// Regular expressions with some of the groups `passed`, `failed`, `skipped` and `total`, which tell
    /// how many tests ran. The numbers of all lines are added up; a group that is no number counts as
    /// one. The first expression that fits a line wins, and one without groups says that no test ran.
    #[serde(default)]
    pub counts: Vec<String>,
    /// What `counts` counts, if not tests.
    #[serde(default)]
    pub counted: Option<String>,
    /// A JSON file in the project root with an object `scripts`, or `x.json#tasks` for one with
    /// another name. The task stands for one task for
    /// each of them, and `{script}` in `name` and `command` for its name.
    #[serde(default)]
    pub scripts: Option<String>,
    /// The output is what the task is for, so it is shown when nothing failed, too.
    #[serde(default)]
    pub show: bool,
    /// The folder it runs in, when that is not the project root.
    #[serde(skip)]
    pub dir: Option<PathBuf>,
    /// The id of its plugin.
    #[serde(skip)]
    pub plugin: String,
}

/// A debug adapter.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct DebuggerSpec {
    pub id: String,
    /// Program and arguments. `{plugin}` is the plugin's folder.
    pub command: Vec<String>,
    /// Programs it debugs, by the first word of the command to debug.
    #[serde(default)]
    pub programs: Vec<String>,
    /// Extensions of the files its breakpoints are in.
    #[serde(default)]
    pub files: Vec<String>,
    /// Arguments of the `launch` request. `{command}`, `{args}` and `{env}` as a whole value are
    /// the command to debug, what follows its first word, and its environment; `{program}` is
    /// the first word and `{cwd}` the folder.
    pub launch: toml::Table,
    /// Arguments of the `attach` request, for programs that run already. `{pid}` as a whole value
    /// is the number of the process, and `{cwd}` the folder.
    #[serde(default)]
    pub attach: Option<toml::Table>,
}

/// What semadex does for every language.
pub fn own_tasks() -> Vec<TaskSpec> {
    let about = "Code that repeats, also with other names in it: [PATH..] [--changed [--base REV]] [--tokens N], by default from 75 words and signs on";
    let one = toml::toml! {
        name = "duplicates"
        core = "duplicates"
        about = about
    };
    vec![one.try_into().expect("a fixed task")]
}

impl DebuggerSpec {
    /// The arguments of `launch` for a command.
    pub fn launch(&self, command: &[String], cwd: &str, env: &serde_json::Value) -> serde_json::Value {
        let whole = |s: &str| match s {
            "{command}" => Some(command.into()),
            "{args}" => Some(command[1..].into()),
            "{env}" => Some(env.clone()),
            _ => None,
        };
        let part = |s: &str| s.replace("{program}", &command[0]).replace("{cwd}", cwd);
        fill(&toml::Value::Table(self.launch.clone()), &whole, &part)
    }

    /// The arguments of `attach` for a process.
    pub fn attach(&self, pid: u64, cwd: &str) -> Option<serde_json::Value> {
        let whole = |s: &str| (s == "{pid}").then(|| pid.into());
        Some(fill(&toml::Value::Table(self.attach.clone()?), &whole, &|s| s.replace("{cwd}", cwd)))
    }
}

/// A value of the manifest with its placeholders filled in, those that are a whole string first.
fn fill(v: &toml::Value, whole: &dyn Fn(&str) -> Option<serde_json::Value>, part: &dyn Fn(&str) -> String) -> serde_json::Value {
    match v {
        toml::Value::String(s) => whole(s).unwrap_or_else(|| part(s).into()),
        toml::Value::Array(a) => a.iter().map(|v| fill(v, whole, part)).collect(),
        toml::Value::Table(t) => t.iter().map(|(k, v)| (k.clone(), fill(v, whole, part))).collect(),
        v => serde_json::to_value(v).unwrap_or_default(),
    }
}

fn one_or_more<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Given {
        One(String),
        More(Vec<String>),
    }
    Ok(match Given::deserialize(d)? {
        Given::One(s) => vec![s],
        Given::More(all) => all,
    })
}

/// Whether a folder has a file, or for `*.php` any file with that ending.
fn holds(dir: &Path, when: &str) -> bool {
    let Some(ending) = when.strip_prefix('*') else { return dir.join(when).exists() };
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    files.map(|f| f.file_name()).any(|name| name.to_string_lossy().ends_with(ending))
}

/// JSON without comments and without commas after the last element.
fn without_comments(text: &str) -> String {
    let (mut out, mut rest) = (String::with_capacity(text.len()), text);
    while let Some(c) = rest.chars().next() {
        let mut len = c.len_utf8();
        if c == '"' {
            let mut escaped = false;
            let ends = |c| {
                let ends = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                ends
            };
            len = rest[1..].find(ends).map_or(rest.len(), |i| i + 2);
            out.push_str(&rest[..len]);
        } else if rest.starts_with("//") {
            len = rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            len = rest.find("*/").map_or(rest.len(), |i| i + 2);
        } else {
            if matches!(c, '}' | ']') && out.trim_end().ends_with(',') {
                out.truncate(out.trim_end().len() - 1);
            }
            out.push(c);
        }
        rest = &rest[len..];
    }
    out
}

impl TaskSpec {
    /// The tasks this one stands for in a folder of a project. What says which build tool the
    /// project has, such as a lock file, can also be in the root.
    pub fn in_project(&self, root: &Path, dir: &Path) -> Vec<TaskSpec> {
        if !self.when.is_empty() && !self.when.iter().any(|w| holds(dir, w) || holds(root, w)) {
            return Vec::new();
        }
        let Some(file) = &self.scripts else { return vec![self.clone()] };
        let (file, key) = file.split_once('#').unwrap_or((file, "scripts"));
        let text = std::fs::read_to_string(dir.join(file)).unwrap_or_default();
        let text = without_comments(text.trim_start_matches('\u{feff}'));
        let json: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let names = json[key].as_object().into_iter().flatten().map(|(name, _)| name);
        let fill = |s: &String, name: &str| s.replace("{script}", name);
        names.map(|n| TaskSpec { name: fill(&self.name, n), command: self.command.iter().map(|c| fill(c, n)).collect(), ..self.clone() }).collect()
    }
}

impl EngineSpec {
    /// Whether the project in a folder has parts below.
    pub fn is_whole(&self, dir: &Path) -> bool {
        self.whole.iter().any(|w| match w.split_once(": ") {
            Some((file, text)) => std::fs::read_to_string(dir.join(file)).is_ok_and(|t| t.contains(text)),
            None => dir.join(w).exists(),
        })
    }

    pub fn language_of(&self, path: &Path) -> Option<&str> {
        // A whole name, such as `Cargo.toml`, goes before an extension.
        let part = |p: Option<&std::ffi::OsStr>| self.languages.get(p?.to_str()?).map(String::as_str);
        part(path.file_name()).or_else(|| part(path.extension()))
    }

    pub fn only_checks(&self, path: &Path) -> bool {
        path.extension().is_some_and(|e| self.checks.iter().any(|c| e == c.as_str()))
    }

    /// The manifest's options with `{stubs}` filled in.
    pub fn with_stubs(&self, dir: &Path) -> EngineSpec {
        fn fill(v: &mut toml::Value, dir: &str) {
            match v {
                toml::Value::String(s) => *s = s.replace("{stubs}", dir),
                toml::Value::Array(a) => a.iter_mut().for_each(|v| fill(v, dir)),
                toml::Value::Table(t) => t.iter_mut().for_each(|(_, v)| fill(v, dir)),
                _ => {}
            }
        }
        let mut spec = self.clone();
        if let Some(o) = &mut spec.initialization_options {
            fill(o, &dir.display().to_string());
        }
        spec
    }

    pub fn watches(&self, path: &Path) -> bool {
        if self.language_of(path).is_some() {
            return true;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
        self.roots.iter().chain(&self.watch).any(|w| match w.strip_prefix('*') {
            Some(suffix) => name.ends_with(suffix),
            None => name == w,
        })
    }

    /// Whether it marks the folder of a project or of a part of one.
    pub fn is_marker(&self, path: &Path) -> bool {
        path.file_name().and_then(|n| n.to_str()).is_some_and(|n| self.roots.iter().any(|r| r == n))
    }
}

pub fn parse(text: &str, dir: &Path) -> Result<Plugin> {
    let bad = |m: String| Error::usage(format!("{}: {m}", dir.join("plugin.toml").display()));
    let mut p: Plugin = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
    if p.schema != SCHEMA {
        return Err(bad(format!("schema {} is not supported, this semadex reads {SCHEMA}", p.schema)));
    }
    if let Some(e) = p.engines.iter().find(|e| e.command.is_empty() || e.languages.is_empty()) {
        return Err(bad(format!("engine `{}` needs a command and at least one language", e.id)));
    }
    for e in &p.engines {
        for r in &e.exclude {
            regex_lite::Regex::new(r).map_err(|x| bad(format!("engine `{}`: {x}", e.id)))?;
        }
    }
    for t in &p.tasks {
        if t.core.is_some_and(|c| c == CoreTask::Duplicates || t.engine.is_none()) {
            return Err(bad(format!("task `{}`: `core` is a task that semadex does itself, such as \"unused\", and needs an engine", t.name)));
        }
        match &t.engine {
            None if t.command.is_empty() => return Err(bad(format!("task `{}` has no command", t.name))),
            Some(_) if !t.command.is_empty() => return Err(bad(format!("task `{}` has a command and an engine", t.name))),
            Some(e) if !p.engines.iter().any(|x| x.id == *e) => {
                return Err(bad(format!("task `{}`: there is no engine `{e}`", t.name)));
            }
            _ => {}
        }
        for r in &t.problems {
            regex_lite::Regex::new(r).map_err(|e| bad(format!("task `{}`: {e}", t.name)))?;
        }
    }
    if let Some(d) = p.debuggers.iter().find(|d| d.command.is_empty() || d.programs.is_empty() && d.files.is_empty()) {
        return Err(bad(format!("debugger `{}` needs a command, and programs or files", d.id)));
    }
    p.dir = dir.to_owned();
    let here = dir.display().to_string();
    let expand = |s: &mut String| *s = s.replace("{plugin}", &here);
    p.engines.iter_mut().flat_map(|e| e.command.iter_mut().chain(e.env.values_mut())).for_each(expand);
    p.tasks.iter_mut().flat_map(|t| t.command.iter_mut()).for_each(expand);
    p.tasks.iter_mut().for_each(|t| t.plugin.clone_from(&p.id));
    p.debuggers.iter_mut().flat_map(|d| d.command.iter_mut()).for_each(expand);
    Ok(p)
}

/// Where plugins are installed for this user.
pub fn user_dir() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let data = set("XDG_DATA_HOME").or_else(|| Some(set("HOME")?.join(".local/share")));
    data.map(|d| d.join("semadex/plugins"))
}

/// Folders searched for plugins, first match for an id wins.
pub fn search_path() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("SEMADEX_PLUGIN_PATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    dirs.extend(user_dir());
    // Next to the program: `<prefix>/bin/semadex` with `<prefix>/plugins`, or a source checkout.
    if let Ok(exe) = std::env::current_exe().and_then(|e| e.canonicalize()) {
        dirs.extend(exe.ancestors().skip(1).take(4).map(|a| a.join("plugins")));
    }
    dirs
}

/// Every installed plugin, plus one message for each that could not be read.
pub fn discover() -> (Vec<Plugin>, Vec<String>) {
    let (mut found, mut problems): (Vec<Plugin>, Vec<String>) = Default::default();
    for dir in search_path() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for d in dirs {
            let Ok(text) = std::fs::read_to_string(d.join("plugin.toml")) else { continue };
            match parse(&text, &d) {
                Ok(p) if found.iter().any(|f| f.id == p.id) => {}
                Ok(p) => found.push(p),
                Err(e) => problems.push(e.message),
            }
        }
    }
    (found, problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_can_need_any_file_with_an_ending() {
        let dir = std::env::temp_dir().join(format!("semadex-when-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.php"), "").unwrap();
        assert!(holds(&dir, "*.php") && holds(&dir, "a.php"));
        let of = |when: &str| {
            let text = format!("schema=1\nid='x'\nname='X'\nversion='1'\n[[task]]\nname='t'\ncommand=['c']\nwhen={when}");
            !parse(&text, &dir).unwrap().tasks[0].in_project(&dir, &dir).is_empty()
        };
        assert!(of("'a.php'") && of("['b.php', 'a.php']") && !of("['b.php', 'c.php']"));
        assert!(!holds(&dir, "*.js") && !holds(&dir.join("sub"), "*.php") && !holds(&dir.join("none"), "*.php"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_bundled_manifests_parse() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let mut n = 0;
        for d in std::fs::read_dir(root).unwrap().flatten() {
            let text = std::fs::read_to_string(d.path().join("plugin.toml")).unwrap();
            parse(&text, &d.path()).unwrap();
            n += 1;
        }
        assert!(n > 0);
    }

    #[test]
    fn mistakes_are_refused_with_the_file_named() {
        let head = "schema = 1\nid = 'x'\nname = 'X'\nversion = '1'\n";
        for bad in [
            "schema = 9\nid = 'x'\nname = 'X'\nversion = '1'\n".to_owned(),
            format!("{head}typo = 1\n"),
            format!("{head}[[engine]]\nid = 'e'\ncommand = []\nlanguages = {{ a = 'a' }}\n"),
            format!("{head}[[task]]\nname = 't'\ncommand = ['x']\nproblems = ['(']\n"),
        ] {
            let e = parse(&bad, Path::new("/p")).unwrap_err();
            assert!(e.message.starts_with("/p/plugin.toml: "), "{}", e.message);
        }
    }

    #[test]
    fn watching_covers_languages_roots_and_patterns() {
        let p = parse(
            "schema=1\nid='x'\nname='X'\nversion='1'\n[[engine]]\nid='e'\ncommand=['{plugin}/e']\nlanguages={ java='java', 'Make.toml'='make' }\nroots=['pom.xml']\nwatch=['*.gradle.kts']\n",
            Path::new("/p"),
        )
        .unwrap();
        let e = &p.engines[0];
        assert_eq!(e.command, ["/p/e"]);
        let of = |f: &str| e.language_of(Path::new(f));
        assert_eq!([of("/x/A.java"), of("/x/Make.toml"), of("/x/other.toml")], [Some("java"), Some("make"), None]);
        for (f, yes) in [("a/B.java", true), ("pom.xml", true), ("build.gradle.kts", true), ("x.kts", false)] {
            assert_eq!(e.watches(Path::new(f)), yes, "{f}");
        }
    }
}
