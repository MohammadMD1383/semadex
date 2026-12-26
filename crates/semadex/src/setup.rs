//! Telling an agent about semadex: an entry in the list of MCP servers that the agent reads, and the
//! skill (see `skill`). Of the list only the entry is written; comments, order and spacing of the rest
//! of the file stay.

use crate::error::{Error, Result};
use crate::skill::{self, State};
use serde_json::{Value, json};
use std::ops::Range;
use std::path::{Path, PathBuf};

struct Agent {
    id: &'static str,
    /// The file in a project, the first that exists or else the first; none where the agent has no
    /// such file.
    project: &'static [&'static str],
    /// The file for all projects, from the home folder, and the variable that moves its folder.
    user: &'static str,
    moved: Option<&'static str>,
    entry: Entry,
    /// The folders it reads skills from, in a project and from the home folder.
    skills: (&'static str, &'static str),
}

/// Most agents read these, so they share one copy.
const SHARED: (&str, &str) = (".agents/skills", ".agents/skills");

enum Entry {
    /// `{"mcpServers": {"semadex": …}}`
    Servers(fn(&str) -> Value),
    /// `{"mcp": {"semadex": …}}`
    Mcp { newer_too: bool },
    Toml,
}

fn plain(program: &str) -> Value {
    json!({"command": program, "args": ["mcp"]})
}

const AGENTS: &[Agent] = &[
    Agent { id: "claude-code", project: &[".mcp.json"], user: ".claude.json", moved: None, entry: Entry::Servers(plain), skills: (".claude/skills", ".claude/skills") },
    Agent { id: "codex", project: &[".codex/config.toml"], user: ".codex/config.toml", moved: Some("CODEX_HOME"), entry: Entry::Toml, skills: SHARED },
    Agent { id: "cursor", project: &[".cursor/mcp.json"], user: ".cursor/mcp.json", moved: None, entry: Entry::Servers(plain), skills: SHARED },
    Agent {
        id: "copilot",
        project: &[".mcp.json", ".github/mcp.json"],
        user: ".copilot/mcp-config.json",
        moved: Some("COPILOT_HOME"),
        entry: Entry::Servers(|p| json!({"type": "local", "command": p, "args": ["mcp"]})),
        skills: SHARED,
    },
    Agent {
        id: "opencode",
        project: &["opencode.json", "opencode.jsonc"],
        user: ".config/opencode/opencode.jsonc",
        moved: None,
        entry: Entry::Mcp { newer_too: true },
        skills: SHARED,
    },
    Agent {
        id: "kilo",
        project: &["kilo.jsonc", ".kilo/kilo.jsonc", "kilo.json"],
        user: ".config/kilo/kilo.jsonc",
        moved: None,
        entry: Entry::Mcp { newer_too: false },
        skills: SHARED,
    },
    Agent {
        id: "cline",
        project: &[],
        user: ".cline/data/settings/cline_mcp_settings.json",
        moved: None,
        entry: Entry::Servers(|p| json!({"transport": {"type": "stdio", "command": p, "args": ["mcp"]}})),
        skills: (".cline/skills", ".cline/skills"),
    },
    Agent {
        id: "antigravity",
        project: &[".agents/mcp_config.json"],
        user: ".gemini/config/mcp_config.json",
        moved: None,
        entry: Entry::Servers(plain),
        skills: (".agents/skills", ".gemini/config/skills"),
    },
    Agent {
        id: "windsurf",
        project: &[".devin/mcp_config.json"],
        user: ".config/devin/mcp_config.json",
        moved: None,
        entry: Entry::Servers(plain),
        skills: SHARED,
    },
    Agent {
        id: "aider-desk",
        project: &[".aider-desk/mcp-servers.json"],
        user: ".aider-desk/mcp-servers.json",
        moved: Some("AIDER_DESK_HOME_DIR"),
        entry: Entry::Servers(plain),
        skills: (".aider-desk/skills", ".aider-desk/skills"),
    },
];

/// Adds semadex to the agents named, or removes it. Without names it only says where it is.
pub fn run(cli: &clap::Command, project: &Path, names: &[String], user: bool, remove: bool, with_skill: bool) -> Result<Value> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| Error::usage("the variable HOME is not set"))?;
    let agents: Vec<&Agent> = match names {
        [] => AGENTS.iter().collect(),
        _ => names.iter().map(|n| find(n)).collect::<Result<_>>()?,
    };
    let program = program();
    let mut items = Vec::new();
    for a in &agents {
        let everywhere = user || a.project.is_empty();
        let file = if everywhere { a.user_file(&home) } else { a.project_file(project) };
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(Error::io(file.display(), e)),
        };
        let mut item = json!({"agent": a.id, "file": file, "scope": if everywhere { "user" } else { "project" }});
        if names.is_empty() {
            item["connected"] = json!(a.connected(&text));
        } else {
            let new = if remove { a.without(&text) } else { a.with(&text, &program) };
            let new = new.map_err(|why| Error::usage(format!("{}: {why}. Nothing was changed there. The entry is {}", file.display(), a.entry_text(&program))))?;
            item["changed"] = json!(new != text);
            item["connected"] = json!(a.connected(&new));
            if new != text {
                save(&file, &new)?;
            }
        }
        items.push(item);
    }
    for (a, item) in agents.iter().zip(&mut items) {
        let everywhere = user || a.project.is_empty();
        let file = |b: &Agent| if everywhere { b.user_file(&home) } else { b.project_file(project) };
        let folder = |b: &Agent| b.skill_folder(if everywhere { None } else { Some(project) }, &home);
        let dir = folder(a);
        if !names.is_empty() && remove {
            // Agents can share the list of servers, the skill, or both. A copy goes with its last reader.
            for dir in AGENTS.iter().filter(|b| file(b) == file(a)).map(folder) {
                let read = AGENTS.iter().filter(|b| folder(b) == dir).any(|b| std::fs::read_to_string(file(b)).is_ok_and(|t| b.connected(&t)));
                if !read && skill::remove(&dir)? {
                    item["changed"] = json!(true);
                }
            }
        } else if !names.is_empty() && with_skill {
            match skill::write(cli, project, &dir)? {
                State::Changed => item["changed"] = json!(true),
                State::Own => item["own_skill"] = json!(dir.join("semadex")),
                State::Current => {}
            }
        }
        if skill::is_in(&dir) {
            item["skill"] = json!(dir.join("semadex"));
        }
    }
    Ok(json!({"total": items.len(), "items": items, "program": program}))
}

/// Every folder where an agent of this user or project looks for skills.
pub fn skill_folders(project: &Path) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut all: Vec<PathBuf> = AGENTS.iter().flat_map(|a| [a.skill_folder(Some(project), &home), a.skill_folder(None, &home)]).collect();
    all.sort();
    all.dedup();
    all
}

fn find(name: &str) -> Result<&'static Agent> {
    let name = if name == "claude" { "claude-code" } else { name };
    AGENTS.iter().find(|a| a.id == name).ok_or_else(|| {
        let known: Vec<&str> = AGENTS.iter().map(|a| a.id).collect();
        Error::usage(format!("no agent `{name}`; there are {}", known.join(", ")))
    })
}

/// `semadex` where the agent finds it by that name, or else its address.
fn program() -> String {
    let own = std::env::current_exe().and_then(|p| p.canonicalize()).unwrap_or_else(|_| "semadex".into());
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path).map(|d| d.join("semadex")).find_map(|p| p.canonicalize().ok());
    if found.as_ref() == Some(&own) { "semadex".into() } else { own.display().to_string() }
}

/// In one step, so that an agent never reads half a file. A link stays a link.
pub(crate) fn save(file: &Path, text: &str) -> Result<()> {
    let file = file.canonicalize().unwrap_or_else(|_| file.to_owned());
    let failed = |e: std::io::Error| Error::io(file.display(), e);
    let dir = file.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(failed)?;
    let new = dir.join(format!(".semadex-{}", std::process::id()));
    std::fs::write(&new, text).map_err(failed)?;
    if let Ok(m) = std::fs::metadata(&file) {
        std::fs::set_permissions(&new, m.permissions()).map_err(failed)?;
    }
    std::fs::rename(&new, &file).map_err(failed)
}

impl Agent {
    /// Of a project, or without one of the user.
    fn skill_folder(&self, project: Option<&Path>, home: &Path) -> PathBuf {
        let moved = || std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| self.id == "claude-code" && !d.is_empty());
        match project {
            Some(p) => p.join(self.skills.0),
            None => moved().map_or_else(|| home.join(self.skills.1), |d| Path::new(&d).join("skills")),
        }
    }

    fn project_file(&self, project: &Path) -> PathBuf {
        let mut all = self.project.iter().map(|f| project.join(f));
        all.clone().find(|f| f.is_file()).or_else(|| all.next()).unwrap_or_default()
    }

    fn user_file(&self, home: &Path) -> PathBuf {
        let moved = self.moved.and_then(std::env::var_os).filter(|d| !d.is_empty());
        let file = match moved {
            Some(dir) => Path::new(&dir).join(Path::new(self.user).file_name().unwrap_or_default()),
            None => home.join(self.user),
        };
        // OpenCode and Kilo Code read both.
        let other = file.with_extension("json");
        if !file.is_file() && other.is_file() { other } else { file }
    }

    /// Where the entry goes, and what it is.
    fn places(&self, program: &str) -> Vec<(&'static [&'static str], Value)> {
        match self.entry {
            Entry::Servers(entry) => vec![(&["mcpServers", "semadex"], entry(program))],
            Entry::Mcp { newer_too } => {
                let mut all: Vec<(&'static [&'static str], Value)> =
                    vec![(&["mcp", "semadex"], json!({"type": "local", "command": [program, "mcp"], "enabled": true}))];
                if newer_too {
                    all.push((&["mcp", "servers", "semadex"], json!({"type": "local", "command": [program, "mcp"], "disabled": false})));
                }
                all
            }
            Entry::Toml => Vec::new(),
        }
    }

    fn entry_text(&self, program: &str) -> String {
        let places = self.places(program);
        match places.first() {
            Some((path, entry)) => json!({path[0]: {"semadex": entry}}).to_string(),
            None => toml_entry(program),
        }
    }

    fn connected(&self, text: &str) -> bool {
        match self.entry {
            Entry::Toml => toml_table(text).is_some(),
            _ => self.places("").iter().any(|(path, _)| lookup(text, path).is_some()),
        }
    }

    fn with(&self, text: &str, program: &str) -> std::result::Result<String, String> {
        if let Entry::Toml = self.entry {
            text.parse::<toml::Table>().map_err(|e| format!("not valid TOML, {}", e.message()))?;
            let entry = toml_entry(program);
            return Ok(match toml_table(text) {
                Some(at) if text[at.clone()].trim() == entry.trim() => text.to_owned(),
                Some(at) => format!("{}{entry}{}", &text[..at.start], &text[at.end..]),
                None if text.trim().is_empty() => entry,
                None => format!("{}\n\n{entry}", text.trim_end()),
            });
        }
        let mut text = if text.trim().is_empty() { "{}\n".to_owned() } else { text.to_owned() };
        for (path, entry) in self.places(program) {
            text = insert(&text, path, &entry)?;
        }
        Ok(text)
    }

    fn without(&self, text: &str) -> std::result::Result<String, String> {
        if let Entry::Toml = self.entry {
            return Ok(match toml_table(text) {
                Some(at) => format!("{}{}", &text[..at.start], &text[at.end..]),
                None => text.to_owned(),
            });
        }
        let mut text = text.to_owned();
        for (path, _) in self.places("") {
            if let Some(m) = lookup(&text, path) {
                text = m.cut(&text);
            }
        }
        Ok(text)
    }
}

fn toml_entry(program: &str) -> String {
    format!("[mcp_servers.semadex]\ncommand = {}\nargs = [\"mcp\"]\n", json!(program))
}

/// From the head of our table to the next one.
fn toml_table(text: &str) -> Option<Range<usize>> {
    let mut start = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let head = line.trim_start().starts_with('[');
        match start {
            None if line.trim_start().starts_with("[mcp_servers.semadex]") => start = Some(at),
            Some(start) if head && !line.trim_start().starts_with("[mcp_servers.semadex.") => return Some(start..at),
            _ => {}
        }
        at += line.len();
    }
    start.map(|s| s..text.len())
}

/// A `"key": value` in the text of an object.
struct Member {
    /// From the quote of the key to the end of the value.
    whole: Range<usize>,
    value: usize,
}

impl Member {
    /// The text without it and one of the commas beside it.
    fn cut(&self, text: &str) -> String {
        let after = skip(text, self.whole.end);
        let (mut start, mut end) = (self.whole.start, self.whole.end);
        if text[after..].starts_with(',') {
            end = after + 1;
        } else if let Some(comma) = text[..start].trim_end().strip_suffix(',') {
            return format!("{comma}{}", &text[end..]);
        }
        start = text[..start].trim_end().len();
        format!("{}{}", &text[..start], &text[end..])
    }
}

/// Past blanks and comments.
fn skip(text: &str, mut at: usize) -> usize {
    loop {
        let rest = &text[at..];
        at += rest.len() - rest.trim_start().len();
        let rest = &text[at..];
        at += match rest {
            _ if rest.starts_with("//") => rest.find('\n').unwrap_or(rest.len()),
            _ if rest.starts_with("/*") => rest.find("*/").map_or(rest.len(), |n| n + 2),
            _ => return at,
        };
    }
}

/// The end of the value that begins here.
fn value_end(text: &str, start: usize) -> Option<usize> {
    let mut depth = 0;
    let mut at = start;
    while at < text.len() {
        at = skip(text, at);
        let c = text[at..].chars().next()?;
        match c {
            '"' => at += string_end(&text[at..])?,
            '{' | '[' => {
                depth += 1;
                at += 1;
                continue;
            }
            '}' | ']' if depth > 0 => {
                depth -= 1;
                at += 1;
            }
            '}' | ']' | ',' if depth == 0 => return None,
            ',' | ':' => {
                at += 1;
                continue;
            }
            _ => at += text[at..].find(|c: char| c.is_whitespace() || ",:]}/".contains(c))?.max(1),
        }
        if depth == 0 {
            return Some(at);
        }
    }
    None
}

fn string_end(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in text.char_indices().skip(1) {
        match c {
            '"' if !escaped => return Some(i + 1),
            _ => escaped = c == '\\' && !escaped,
        }
    }
    None
}

/// The member of the object that begins here.
fn member(text: &str, object: usize, key: &str) -> Option<Member> {
    let mut at = object + 1;
    loop {
        at = skip(text, at);
        if !text[at..].starts_with('"') {
            return None;
        }
        let end = at + string_end(&text[at..])?;
        let colon = skip(text, end);
        let value = skip(text, colon + text[colon..].starts_with(':').then_some(1)?);
        let past = value_end(text, value)?;
        if text[at + 1..end - 1] == *key {
            return Some(Member { whole: at..past, value });
        }
        at = skip(text, past);
        at += text[at..].starts_with(',').then_some(1)?;
    }
}

fn lookup(text: &str, path: &[&str]) -> Option<Member> {
    let mut at = skip(text, 0);
    let mut found = None;
    for key in path {
        if !text[at..].starts_with('{') {
            return None;
        }
        let m = member(text, at, key)?;
        at = m.value;
        found = Some(m);
    }
    found
}

/// Puts a value at a path. The objects on the way are made where they are missing.
fn insert(text: &str, path: &[&str], value: &Value) -> std::result::Result<String, String> {
    let bad = || "not a JSON object".to_owned();
    if let Some(m) = lookup(text, path) {
        let depth = path.len();
        return Ok(format!("{}{}{}", &text[..m.value], pretty(value, depth), &text[m.whole.end..]));
    }
    let start = skip(text, 0);
    value_end(text, start).filter(|end| skip(text, *end) == text.len()).ok_or_else(bad)?;
    let mut at = start;
    for (depth, key) in path.iter().enumerate() {
        if !text[at..].starts_with('{') {
            return Err(bad());
        }
        if let Some(m) = member(text, at, key) {
            at = m.value;
            continue;
        }
        let mut value = value.clone();
        for key in path[depth + 1..].iter().rev() {
            value = json!({*key: value});
        }
        let indent = "  ".repeat(depth + 1);
        let empty = text[skip(text, at + 1)..].starts_with('}');
        let new = format!("\n{indent}{}: {}", json!(key), pretty(&value, depth + 1));
        let rest = &text[at + 1..];
        return Ok(match empty {
            true if rest.trim_start().starts_with('}') => format!("{}{new}\n{}{}", &text[..=at], "  ".repeat(depth), rest.trim_start()),
            true => format!("{}{new}{rest}", &text[..=at]),
            false => format!("{}{new},{rest}", &text[..=at]),
        });
    }
    Err(bad())
}

fn pretty(value: &Value, depth: usize) -> String {
    let text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.replace('\n', &format!("\n{}", "  ".repeat(depth)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_entry_changes() {
        let cursor = find("cursor").unwrap();
        let new = cursor.with("", "semadex").unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["mcpServers"]["semadex"]["args"][0], "mcp");
        assert_eq!(cursor.with(&new, "semadex").unwrap(), new);

        let own = "{\n  // mine: { \"mcpServers\"\n  \"mcpServers\": {\n    \"other\": { \"command\": \"a, }\\\"\" }\n  },\n  \"theme\": 1\n}\n";
        let with = cursor.with(own, "semadex").unwrap();
        assert!(with.contains("// mine") && cursor.connected(&with) && !cursor.connected(own));
        assert_eq!(cursor.without(&with).unwrap(), own);
        assert!(cursor.with("[1]", "semadex").is_err());
        assert!(cursor.with("{\"a\": ", "semadex").is_err());
    }

    #[test]
    fn both_shapes_of_opencode_and_the_table_of_codex() {
        let opencode = find("opencode").unwrap();
        let v: Value = serde_json::from_str(&opencode.with("{\"mcp\": {}}", "/x/semadex").unwrap()).unwrap();
        assert_eq!(v["mcp"]["semadex"]["command"], json!(["/x/semadex", "mcp"]));
        assert_eq!(v["mcp"]["servers"]["semadex"]["disabled"], false);

        let codex = find("codex").unwrap();
        let own = "model = \"m\"\n\n[mcp_servers.other]\ncommand = \"o\"\n";
        let with = codex.with(own, "semadex").unwrap();
        assert_eq!(codex.with(&with, "semadex").unwrap(), with);
        assert!(with.parse::<toml::Table>().unwrap()["mcp_servers"]["semadex"]["command"].as_str() == Some("semadex"));
        assert_eq!(codex.without(&with).unwrap().trim_end(), own.trim_end());
    }
}
