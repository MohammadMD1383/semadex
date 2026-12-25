//! semadex: questions about jars and the JDK that have no place in LSP, asked with the request
//! `semadex/task`. The answer is text, and the same as data.

mod annotations;
mod diff;
mod jars;
mod names;
mod since;
mod uses;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context};
use classfile::code::{parse_class_code, CodeClass};
use classfile::{ClassContainer, DirContainer, JarContainer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::global_state::Snapshot;

pub enum Task {}

impl lsp_types::request::Request for Task {
    type Params = TaskParams;
    type Result = Answer;
    const METHOD: &'static str = "semadex/task";
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TaskParams {
    pub task: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Where relative paths start.
    pub cwd: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Answer {
    /// False makes the command fail, as for a gate in CI.
    pub ok: bool,
    pub text: String,
    pub data: Value,
}

pub fn run(snap: Snapshot, params: TaskParams) -> anyhow::Result<Answer> {
    let cx = Tools {
        snap: &snap,
        cwd: &params.cwd,
    };
    let args = params.args;
    let answer = match params.task.as_str() {
        "api-diff" => diff::run(&cx, args),
        "since" => since::run(&cx, args),
        "literals" => jars::literals(&cx, args),
        "resources" => jars::resources(&cx, args),
        "manifest" => jars::manifest(&cx, args),
        "services" => jars::services(&cx, args),
        "modules" => jars::modules(&cx, args),
        "annotated" => annotations::run(&cx, args),
        "library-uses" => uses::run(&cx, args),
        other => bail!("the Java engine has no task `{other}`"),
    };
    // What goes wrong here is what was asked for, not the engine.
    answer.map_err(|e| match e.is::<ide::Cancelled>() {
        true => e,
        false => crate::handlers::UserError(format!("{e:#}")).into(),
    })
}

pub struct Tools<'a> {
    pub snap: &'a Snapshot,
    pub cwd: &'a Path,
}

/// A jar or folder of classes.
pub struct Archive {
    pub path: PathBuf,
    pub container: Arc<dyn ClassContainer>,
}

impl Archive {
    pub fn open(path: PathBuf) -> anyhow::Result<Archive> {
        let container: Arc<dyn ClassContainer> = if path.is_dir() {
            Arc::new(DirContainer::new(path.clone()))
        } else if path.is_file() {
            Arc::new(JarContainer::new(path.clone()))
        } else {
            bail!("no such jar or folder: {}", path.display());
        };
        Ok(Archive { path, container })
    }

    pub fn name(&self) -> String {
        let name = self.path.file_name().unwrap_or(self.path.as_os_str());
        name.to_string_lossy().into_owned()
    }

    /// Every class with its code, in the order of the archive, and its bytes.
    pub fn each(&self, f: &mut dyn FnMut(CodeClass, &[u8])) {
        self.each_with("", f);
    }

    /// The classes that have a text somewhere, which saves reading the others.
    pub fn each_with(&self, text: &str, f: &mut dyn FnMut(CodeClass, &[u8])) {
        // Other letters are written differently in class files.
        let text = if text.is_ascii() { text } else { "" };
        let finder = memchr::memmem::Finder::new(text);
        self.container.for_each_class(&mut |_, bytes| {
            if finder.find(bytes).is_none() {
                return;
            }
            if let Ok(class) = parse_class_code(bytes) {
                f(class, bytes);
            }
        });
    }
}

impl Tools<'_> {
    /// The libraries of the project, or the archives named with `--jar`, narrowed by `--in`.
    /// The JDK is left out: it is large, and rarely what is asked about.
    pub fn archives(&self, args: &mut Args) -> anyhow::Result<Vec<Archive>> {
        let named = args.values("--jar");
        let only = args.values("--in");
        let mut paths = Vec::new();
        for n in &named {
            paths.extend(self.find(n)?);
        }
        if named.is_empty() {
            let class_paths = self.snap.analysis.class_paths()?;
            for i in 0..class_paths.container_count() as u32 {
                let path = class_paths.container_path_at(i);
                if let Some(p) = path.filter(|p| !class_paths.is_jdk_container(i) && p.is_file()) {
                    paths.push(p.to_owned());
                }
            }
            paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()).then(a.cmp(b)));
            paths.dedup();
            if paths.is_empty() {
                bail!("the project has no libraries; name jars with --jar");
            }
        }
        if !only.is_empty() {
            let name = |p: &PathBuf| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            paths.retain(|p| only.iter().any(|o| Pattern::of(o).matches(&name(p))));
            if paths.is_empty() {
                bail!("no library matches --in {}", only.join(" --in "));
            }
        }
        paths.into_iter().map(Archive::open).collect()
    }

    /// The archives a jar, folder, glob or `group:artifact:version` stands for.
    pub fn find(&self, given: &str) -> anyhow::Result<Vec<PathBuf>> {
        let parts: Vec<&str> = given.split(':').collect();
        if let [group, artifact, version] = parts[..] {
            if !given.contains(['/', '\\']) {
                let coords = project_model::Coordinates {
                    group: group.to_owned(),
                    artifact: artifact.to_owned(),
                    version: version.to_owned(),
                };
                let jar = project_model::binary_jar(&coords, self.cwd);
                let jar = jar.with_context(|| {
                    format!("{given} is not in the local caches and could not be downloaded")
                })?;
                return Ok(vec![jar]);
            }
        }
        let path = self.cwd.join(given);
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if !name.contains(['*', '?']) {
            return Ok(vec![path]);
        }
        let dir = path.parent().unwrap_or(self.cwd);
        let entries =
            std::fs::read_dir(dir).with_context(|| format!("no such folder: {}", dir.display()))?;
        let pattern = Pattern::of(&name);
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| pattern.matches(&e.file_name().to_string_lossy()))
            .map(|e| e.path())
            .collect();
        found.sort();
        if found.is_empty() {
            bail!("nothing matches {given}");
        }
        Ok(found)
    }
}

/// What to look for: part of a text, or with `*` and `?` the whole of it.
pub struct Pattern {
    text: String,
    glob: bool,
    ignore_case: bool,
}

impl Pattern {
    pub fn of(text: &str) -> Pattern {
        Pattern {
            text: text.to_owned(),
            glob: text.contains(['*', '?']),
            ignore_case: false,
        }
    }

    pub fn ignoring_case(mut self, yes: bool) -> Pattern {
        if yes {
            self.text = self.text.to_lowercase();
        }
        self.ignore_case = yes;
        self
    }

    pub fn literal(text: &str) -> Pattern {
        Pattern {
            glob: false,
            ..Pattern::of(text)
        }
    }

    pub fn matches(&self, text: &str) -> bool {
        let lower;
        let text = if self.ignore_case {
            lower = text.to_lowercase();
            &lower
        } else {
            text
        };
        if !self.glob {
            return text.contains(&self.text);
        }
        let (p, t): (Vec<char>, Vec<char>) = (self.text.chars().collect(), text.chars().collect());
        // Where to go on after a mismatch: behind the last `*`, one character later.
        let (mut i, mut j, mut back) = (0, 0, None);
        while j < t.len() {
            if i < p.len() && p[i] == '*' {
                back = Some((i, j));
                i += 1;
            } else if i < p.len() && (p[i] == '?' || p[i] == t[j]) {
                i += 1;
                j += 1;
            } else if let Some((star, at)) = back {
                back = Some((star, at + 1));
                i = star + 1;
                j = at + 1;
            } else {
                return false;
            }
        }
        p[i..].iter().all(|c| *c == '*')
    }
}

/// Command line arguments. Every tool takes out what it knows and then calls [`Args::done`].
pub struct Args {
    list: Vec<String>,
    usage: &'static str,
}

impl Args {
    pub fn new(list: Vec<String>, usage: &'static str) -> Args {
        Args { list, usage }
    }

    pub fn flag(&mut self, name: &str) -> bool {
        let before = self.list.len();
        self.list.retain(|a| a != name);
        self.list.len() < before
    }

    /// Every `name value` and `name=value`.
    pub fn values(&mut self, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.list.len() {
            if self.list[i] == name && i + 1 < self.list.len() {
                self.list.remove(i);
                out.push(self.list.remove(i));
            } else if let Some(v) = self.list[i]
                .strip_prefix(name)
                .and_then(|r| r.strip_prefix('='))
            {
                out.push(v.to_owned());
                self.list.remove(i);
            } else {
                i += 1;
            }
        }
        out
    }

    pub fn choice(&mut self, name: &str, allowed: &[&'static str]) -> anyhow::Result<&'static str> {
        let Some(v) = self.values(name).pop() else {
            return Ok(allowed[0]);
        };
        let found = allowed.iter().find(|a| **a == v);
        found
            .copied()
            .with_context(|| format!("{name} takes {}", allowed.join(", ")))
    }

    pub fn limit(&mut self, default: usize) -> anyhow::Result<usize> {
        match self.values("--limit").pop() {
            Some(n) => match n.parse()? {
                0 => Ok(usize::MAX),
                n => Ok(n),
            },
            None => Ok(default),
        }
    }

    /// What is left: between `min` and `max` words, and no unknown option.
    pub fn done(self, min: usize, max: usize) -> anyhow::Result<Vec<String>> {
        if let Some(o) = self.list.iter().find(|a| a.starts_with("--")) {
            bail!("unknown option {o}; usage: {}", self.usage);
        }
        if self.list.len() < min || self.list.len() > max {
            bail!("usage: {}", self.usage);
        }
        Ok(self.list)
    }
}

/// Rows of a list with one line of text each, cut to a limit.
pub fn rows(all: Vec<(String, Value)>, limit: usize, none: String) -> Answer {
    let total = all.len();
    if total == 0 {
        return Answer {
            ok: false,
            text: none,
            data: serde_json::json!({ "items": [], "total": 0 }),
        };
    }
    let (lines, items): (Vec<String>, Vec<Value>) = all.into_iter().take(limit).unzip();
    let mut text = lines.join("\n");
    if total > items.len() {
        text += &format!("\n{} of {total} shown; --limit 0 shows all", items.len());
    }
    Answer {
        ok: true,
        text,
        data: serde_json::json!({ "items": items, "total": total }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_parts_or_with_stars_the_whole() {
        assert!(Pattern::of("json").matches("gson-json.jar"));
        assert!(Pattern::of("*.mixins.json").matches("a/b.mixins.json"));
        assert!(!Pattern::of("*.json").matches("a.json5"));
        assert!(Pattern::of("a*b*c?").matches("a-b-b-cd"));
        assert!(Pattern::of("ABC").ignoring_case(true).matches("xabcx"));
    }

    #[test]
    fn arguments_are_taken_out_by_name() {
        let list = ["a", "--in", "x", "--in=y", "--all", "b"].map(str::to_owned);
        let mut args = Args::new(list.to_vec(), "");
        assert_eq!(args.values("--in"), ["x", "y"]);
        assert!(args.flag("--all"));
        assert_eq!(args.done(2, 2).unwrap(), ["a", "b"]);
    }
}
