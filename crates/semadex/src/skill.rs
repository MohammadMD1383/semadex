//! The skill: what an agent reads to learn when and how to use semadex, in the format of agentskills.io.
//!
//! Commands, options, MCP tools and tasks are taken from their definitions, and only the advice in
//! `skill.md` is written by hand. The files that semadex wrote for an agent are brought up to date by
//! themselves, whenever a background process starts or a plugin comes or goes.

use crate::error::{Error, Result};
use crate::plugin::Plugin;
use crate::setup::save;
use crate::workspace::Workspace;
use clap::{Arg, Command};
use serde_json::{Value, json};
use std::fmt::Write;
use std::path::{Path, PathBuf};

const TEMPLATE: &str = include_str!("skill.md");
const NAME: &str = "semadex";
const MARK: &str = "<!-- Written by semadex ";

/// For people and for agents' settings, not for an agent's work.
const LEFT_OUT: &[&str] = &["mcp", "setup", "skill", "help"];

/// Without the plugin, only the core's version counts.
fn marker(plugin: Option<&Plugin>) -> String {
    let of = plugin.map_or(String::new(), |p| format!(" and its plugin {} {}", p.id, p.version));
    format!("{MARK}{}{of}. It keeps this file up to date. Delete this line to keep changes of your own. -->", env!("CARGO_PKG_VERSION"))
}

/// The versions in the marker of a file, core first. None if the file is somebody's own.
fn written_by(text: &str) -> Option<Vec<Vec<u64>>> {
    let line = text.lines().find_map(|l| l.strip_prefix(MARK))?;
    let head = line.split(". ").next().unwrap_or("");
    let number = |w: &str| w.split(['.', '-', '+']).map(|n| n.parse().ok()).take_while(Option::is_some).flatten().collect::<Vec<u64>>();
    Some(head.split(' ').map(number).filter(|v| !v.is_empty()).collect())
}

/// What an option or argument is called in a command.
fn usage(a: &Arg) -> String {
    let names: Vec<String> = a.get_value_names().into_iter().flatten().map(|n| n.to_string()).collect();
    let value = if a.get_action().takes_values() { names.join(" ") } else { String::new() };
    let several = if a.get_num_args().is_some_and(|n| n.max_values() > 1) { ".." } else { "" };
    match a.get_long() {
        Some(long) if value.is_empty() => format!("--{long}"),
        Some(long) => format!("--{long} {value}{several}"),
        None if a.is_last_set() => format!("-- {value}{several}"),
        None if a.is_required_set() => format!("{value}{several}"),
        None => format!("[{value}{several}]"),
    }
}

fn shown(c: &Command) -> impl Iterator<Item = &Arg> {
    c.get_arguments().filter(|a| !a.is_hide_set() && !matches!(a.get_id().as_str(), "help" | "version"))
}

fn described(a: &Arg) -> Option<String> {
    let default: Vec<_> = a.get_default_values().iter().map(|v| v.to_string_lossy()).collect();
    let default = if default.is_empty() || !a.get_action().takes_values() { String::new() } else { format!(", by default {}", default.join(" ")) };
    Some(format!("`{}`: {}{default}", usage(a), a.get_help()?))
}

/// Commands side by side. Options that several of them have are explained once, at the end.
fn commands(all: &[&Command], before: &str) -> String {
    let mut out = String::new();
    let name = |c: &Command| format!("{before}{}", c.get_name());
    let having = |text: &String| all.iter().filter(|c| shown(c).filter_map(described).any(|t| t == *text)).map(|c| format!("`{}`", name(c))).collect::<Vec<_>>();
    let mut common: Vec<String> = Vec::new();
    for c in all {
        let words: Vec<String> = shown(c).filter(|a| a.is_positional()).map(usage).collect();
        let _ = writeln!(out, "- `{}`: {}", [&[name(c)], &words[..]].concat().join(" "), c.get_about().unwrap_or_default());
        for text in shown(c).filter_map(described) {
            if having(&text).len() < 3 {
                let _ = writeln!(out, "  - {text}");
            } else if !common.contains(&text) {
                common.push(text);
            }
        }
    }
    if !common.is_empty() {
        out.push_str("\nOptions of several of these:\n\n");
        for text in common {
            let _ = writeln!(out, "- {text} ({})", having(&text).join(", "));
        }
    }
    out
}

fn below(c: &Command) -> impl Iterator<Item = &Command> {
    c.get_subcommands().filter(|c| !c.is_hide_set() && !LEFT_OUT.contains(&c.get_name()))
}

/// The skill's main file. It depends on nothing but this version of semadex, so everybody who works on a
/// project gets the same.
pub fn main_file(cli: &Command) -> String {
    let (groups, single): (Vec<&Command>, Vec<&Command>) = below(cli).partition(|c| c.has_subcommands());
    let mut text = commands(&single, "");
    for g in groups {
        let about = g.get_long_about().or(g.get_about()).map(|a| a.to_string()).unwrap_or_default();
        let _ = write!(text, "\n### {}\n\n{about}\n\n{}", g.get_name(), commands(&below(g).collect::<Vec<_>>(), &format!("{} ", g.get_name())));
    }
    let options: Vec<String> = shown(cli).filter_map(described).map(|o| format!("- {o}")).collect();
    let about = cli.get_long_about().map(|a| a.to_string()).unwrap_or_default();
    // The first paragraph says what semadex is.
    let about = about.split_once("\n\n").map_or("", |(_, rest)| rest);
    let mcp: Vec<String> = crate::mcp::renamed().map(|(tool, ops)| format!("- `{tool}` with `what`: {}", ops.join(", "))).collect();
    TEMPLATE
        .replace("\r\n", "\n")
        .replace("{marker}", &marker(None))
        .replace("{mcp}", &mcp.join("\n"))
        .replace("{repository}", env!("CARGO_PKG_REPOSITORY"))
        .replace("{about}", about)
        .replace("{commands}", text.trim())
        .replace("{options}", &options.join("\n"))
}

/// The file about a language, from the plugin's manifest.
fn language_file(p: &Plugin) -> String {
    let mut o = format!("{}\n\n# {}\n\n", marker(Some(p)), p.name);
    let list = |v: &[String]| v.iter().map(|w| format!("`{w}`")).collect::<Vec<_>>().join(", ");
    let unique = |all: &mut dyn Iterator<Item = &String>| {
        let mut out: Vec<String> = Vec::new();
        all.for_each(|w| if !out.contains(w) { out.push(w.clone()) });
        out
    };
    let files = unique(&mut p.engines.iter().flat_map(|e| e.languages.keys()));
    let _ = writeln!(o, "Files: {}.", list(&files));
    if p.engines.iter().any(|e| e.check == crate::plugin::Coverage::Certain) {
        o.push_str("`check` reports only what is certainly wrong and may miss errors. Run `semadex verify` before you are done.\n");
    } else {
        o.push_str("`check` finds what the compiler finds.\n");
    }
    if !p.notes.is_empty() {
        o.push_str("\n## Good to know\n\n");
        p.notes.iter().for_each(|n| { let _ = writeln!(o, "- {n}"); });
    }
    let named = |t: &&crate::plugin::TaskSpec| t.scripts.is_none();
    // Where only one variant is explained, that would be wrong for the others.
    let explained: Vec<_> = p.tasks.iter().filter(named).filter(|t| p.tasks.iter().all(|o| o.name != t.name || o.about.is_some())).collect();
    let plain = unique(&mut p.tasks.iter().filter(named).map(|t| &t.name).filter(|n| !explained.iter().any(|t| t.name == **n)));
    let scripts = unique(&mut p.tasks.iter().filter_map(|t| t.scripts.as_ref()));
    if !p.tasks.is_empty() {
        o.push_str("\n## Tasks\n\nRun one with `semadex run TASK ARGS`. `semadex tasks` lists those that this project has.\n\n");
        let mut met: Vec<&str> = Vec::new();
        for t in explained {
            if !met.contains(&t.name.as_str()) {
                met.push(&t.name);
                let _ = writeln!(o, "- `{}` {}", t.name, t.about.as_deref().unwrap_or(""));
            }
        }
        if !plain.is_empty() {
            let _ = writeln!(o, "- With the project's own tools: {}", list(&plain));
        }
        for s in scripts {
            let (file, key) = s.split_once('#').unwrap_or((&s, "scripts"));
            let _ = writeln!(o, "- Everything under `{key}` in `{file}`, by its name");
        }
    }
    if !p.debuggers.is_empty() {
        o.push_str("\n## Debugging\n\n");
        let programs = unique(&mut p.debuggers.iter().flat_map(|d| &d.programs));
        let _ = writeln!(o, "`semadex debug start -- COMMAND` works for commands that begin with {}.", list(&programs));
        if p.debuggers.iter().any(|d| d.attach.is_some()) {
            o.push_str("`semadex debug attach PID` works for a program that runs already.\n");
        }
    }
    o
}

/// All files of the skill, by their path in its folder.
fn files<'a>(cli: &Command, plugins: impl Iterator<Item = &'a Plugin>) -> Vec<(String, String)> {
    let mut out = vec![("SKILL.md".to_owned(), main_file(cli))];
    out.extend(plugins.map(|p| (format!("references/{}.md", p.id), language_file(p))));
    out
}

/// The plugins with files in a project.
fn used_in(ws: &Workspace) -> Vec<&Plugin> {
    let files = ws.source_files();
    ws.plugins.iter().filter(|p| files.iter().any(|f| p.engines.iter().any(|e| ws.handles(e, f)))).collect()
}

/// The skill for the languages of a project, as text.
pub fn show(cli: &Command, project: &Path) -> Value {
    let ws = Workspace::new(project.to_owned(), None);
    let files = files(cli, used_in(&ws).into_iter());
    json!({"name": NAME, "files": files.into_iter().map(|(path, text)| json!({"path": path, "text": text})).collect::<Vec<_>>()})
}

#[derive(Debug, PartialEq)]
pub enum State {
    Changed,
    Current,
    /// There is a skill of that name that semadex didn't write, or that somebody took over.
    Own,
}

/// Writes the skill into a folder of skills. In a project it is for the languages there, and elsewhere
/// for all that are installed.
pub fn write(cli: &Command, project: &Path, skills: &Path) -> Result<State> {
    let ws = Workspace::new(project.to_owned(), None);
    let in_project = skills.starts_with(project) && Some(project) != home().as_deref();
    let dir = skills.join(NAME);
    let plugins = if in_project { used_in(&ws) } else { ws.plugins.iter().collect() };
    let files = files(cli, plugins.into_iter());
    let mut state = State::Current;
    for (path, text) in &files {
        let to = dir.join(path);
        match read(&to)? {
            Some(old) if old == *text => {}
            Some(old) => match written_by(&old) {
                None if path == "SKILL.md" => return Ok(State::Own),
                None => {}
                // Somebody else on this project has a newer semadex or plugin.
                Some(v) if v.iter().zip(written_by(text).unwrap_or_default()).any(|(theirs, ours)| *theirs > ours) => {}
                Some(_) => {
                    save(&to, text)?;
                    state = State::Changed;
                }
            },
            None => {
                save(&to, text)?;
                state = State::Changed;
            }
        }
    }
    // In a project, a plugin that is missing here can be one that others have.
    if !in_project {
        for old in references(&dir).filter(|f| !files.iter().any(|(path, _)| dir.join(path) == *f)) {
            std::fs::remove_file(&old).map_err(|e| Error::io(old.display(), e))?;
            state = State::Changed;
        }
    }
    Ok(state)
}

/// Takes away what semadex wrote. True if there was something.
pub fn remove(skills: &Path) -> Result<bool> {
    let dir = skills.join(NAME);
    if !is_ours(&dir) {
        return Ok(false);
    }
    let all: Vec<PathBuf> = references(&dir).chain([dir.join("SKILL.md")]).collect();
    for f in all {
        std::fs::remove_file(&f).map_err(|e| Error::io(f.display(), e))?;
    }
    // Only when they are empty.
    let _ = std::fs::remove_dir(dir.join("references"));
    let _ = std::fs::remove_dir(dir);
    Ok(true)
}

/// Whether a folder of skills has the one that semadex keeps up to date.
pub fn is_in(skills: &Path) -> bool {
    is_ours(&skills.join(NAME))
}

/// Brings the skills that semadex wrote up to date, for this user and in a project. It adds none.
pub fn refresh(cli: &Command, project: &Path) {
    // A build should leave the checkout as it is.
    if std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "false") {
        return;
    }
    for dir in crate::setup::skill_folders(project).into_iter().filter(|d| is_in(d)) {
        // A link in a project must not lead a file of ours to another place.
        let elsewhere = dir.starts_with(project) && !crate::platform::canonical(&dir.join(NAME)).is_ok_and(|d| d.starts_with(project));
        if elsewhere {
            continue;
        }
        if let Err(e) = write(cli, project, &dir) {
            eprintln!("{}: {}", dir.display(), e.message);
        }
    }
}

fn home() -> Option<PathBuf> {
    crate::platform::home_dir().and_then(|h| crate::platform::canonical(&h).ok())
}

fn read(file: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(file.display(), e)),
    }
}

fn is_marked(file: &Path) -> bool {
    std::fs::read_to_string(file).is_ok_and(|t| written_by(&t).is_some())
}

fn is_ours(dir: &Path) -> bool {
    is_marked(&dir.join("SKILL.md"))
}

/// The files about languages that semadex wrote.
fn references(dir: &Path) -> impl Iterator<Item = PathBuf> {
    let all = std::fs::read_dir(dir.join("references")).into_iter().flatten().flatten();
    all.map(|e| e.path()).filter(|f| is_marked(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_from_the_marker() {
        let p = crate::plugin::parse("schema=1\nid='x'\nname='X'\nversion='2.10.1'\n", Path::new("/p")).unwrap();
        let v = written_by(&format!("---\na: b\n---\n{}\ntext", marker(Some(&p)))).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[1], [2, 10, 1]);
        assert!(v[1] > vec![2, 9]);
        assert_eq!(written_by(&marker(None)).unwrap().len(), 1);
        assert_eq!(written_by("# My own\n"), None);
    }
}
