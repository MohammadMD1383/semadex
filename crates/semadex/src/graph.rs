//! What each declaration of a Java or Kotlin project uses, as the engines understand it. The answers to
//! "what does nothing use" and "which tests notice this change" are walks through this graph.

use crate::error::Result;
use crate::session::{self, Session};
use crate::text;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// What an engine answers that can tell all uses of a file at once.
const USES: &str = "semadex/uses";
/// So many files at a time, so that a large project is never one answer.
const FILES: usize = 400;

/// Line and character, both from 0, as engines count them.
pub type At = (u32, u32);

pub struct File {
    pub path: PathBuf,
    /// From the root of the project.
    pub shown: String,
    pub text: String,
    /// Where each line begins.
    lines: Vec<usize>,
    pub tests: bool,
    pub package: String,
}

impl File {
    fn new(path: PathBuf, shown: String, text: String) -> File {
        let lines = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
        let tests = crate::dependencies::of_tests(&shown);
        let package = crate::stubs::package_of(&text);
        File { path, shown, text, lines, tests, package }
    }

    pub fn offset(&self, at: At) -> usize {
        let Some(&start) = self.lines.get(at.0 as usize) else { return self.text.len() };
        let line = self.text[start..].split('\n').next().unwrap_or("");
        let mut left = at.1 as usize;
        let mut end = start;
        for c in line.chars() {
            if left == 0 {
                break;
            }
            left = left.saturating_sub(c.len_utf16());
            end += c.len_utf8();
        }
        end
    }

    /// Of a place in the text.
    pub fn at(&self, offset: usize) -> At {
        let line = self.lines.partition_point(|l| *l <= offset) - 1;
        (line as u32, self.text[self.lines[line]..offset].encode_utf16().count() as u32)
    }

    pub fn line(&self, n: u32) -> &str {
        self.lines.get(n as usize).map_or("", |s| self.text[*s..].lines().next().unwrap_or(""))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Type,
    Constructor,
    Function,
    Value,
    /// A constant of an enum.
    Entry,
}

pub struct Decl {
    pub file: usize,
    pub name: String,
    pub kind: Kind,
    /// Where its name is.
    pub at: At,
    pub from: At,
    pub to: At,
    /// The type it is a member of.
    pub parent: Option<usize>,
    /// What is written before its name: annotations and modifiers, without comments and texts.
    pub head: String,
}

impl Decl {
    pub fn says(&self, word: &str) -> bool {
        self.head.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '@' || c == '.' || c == ':')).any(|w| w == word)
    }

    /// The names of its annotations, without package.
    pub fn annotations(&self) -> impl Iterator<Item = &str> {
        self.head.split('@').skip(1).filter_map(|a| {
            let a = a.trim_start_matches(|c: char| c.is_alphabetic()).strip_prefix(':').unwrap_or(a).trim_start_matches('[');
            let end = a.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.')).unwrap_or(a.len());
            a[..end].rsplit('.').next().filter(|n| !n.is_empty() && *n != "interface")
        })
    }
}

pub struct Use {
    /// The declaration that the name is in, if any.
    pub by: Option<usize>,
    pub of: usize,
    pub file: usize,
    pub at: At,
}

pub struct Graph {
    pub files: Vec<File>,
    pub decls: Vec<Decl>,
    pub uses: Vec<Use>,
    /// Members and what they override; `None` for something of a library.
    pub overrides: Vec<(usize, Option<usize>)>,
    /// By the file they are in.
    pub of_file: Vec<Vec<usize>>,
}

impl Graph {
    /// The innermost declaration around a place.
    pub fn around(&self, file: usize, at: At) -> Option<usize> {
        self.of_file[file].iter().copied().filter(|d| self.decls[*d].from <= at && at <= self.decls[*d].to).max_by_key(|d| (self.decls[*d].from, std::cmp::Reverse(self.decls[*d].to)))
    }

    /// `Cart.total`, with all types around it.
    pub fn title(&self, d: usize) -> String {
        let d = &self.decls[d];
        match d.parent {
            Some(p) => format!("{}.{}", self.title(p), d.name),
            None => d.name.clone(),
        }
    }

    pub fn of(ws: &Workspace) -> Result<Graph> {
        let mut g = Graph { files: Vec::new(), decls: Vec::new(), uses: Vec::new(), overrides: Vec::new(), of_file: Vec::new() };
        let mut by_session: Vec<(Arc<Session>, Vec<usize>)> = Vec::new();
        let mut synced = Vec::new();
        for path in ws.source_files() {
            if !path.extension().is_some_and(|e| e == "java" || e == "kt") {
                continue;
            }
            let Ok(content) = session::read(&path) else { continue };
            let s = ws.session_for_known(&path, &mut synced)?;
            let shown = ws.shown(&path);
            g.files.push(File::new(path, shown, content));
            let n = g.files.len() - 1;
            match by_session.iter_mut().find(|(known, _)| Arc::ptr_eq(known, &s)) {
                Some((_, files)) => files.push(n),
                None => by_session.push((s, vec![n])),
            }
        }
        for (s, files) in &by_session {
            for &n in files {
                // A file that is part of no module, such as `module-info.java` for another version, has nothing to tell.
                if let Ok(tree) = s.query("textDocument/documentSymbol", json!({"textDocument": {"uri": text::uri(&g.files[n].path)}})) {
                    g.add(n, &tree, None);
                }
            }
        }
        g.of_file = vec![Vec::new(); g.files.len()];
        for (i, d) in g.decls.iter().enumerate() {
            g.of_file[d.file].push(i);
        }
        let known: HashMap<PathBuf, usize> = g.files.iter().enumerate().map(|(i, f)| (f.path.clone(), i)).collect();
        let mut named: HashMap<(usize, At), usize> = HashMap::new();
        for (i, d) in g.decls.iter().enumerate() {
            // A property in the parameters of a constructor has its name where the parameter has it.
            named.entry((d.file, d.at)).or_insert(i);
        }
        for (s, files) in &by_session {
            for some in files.chunks(FILES) {
                let uris: Vec<String> = some.iter().map(|n| text::uri(&g.files[*n].path)).collect();
                let answer = s.query_within(USES, json!({"uris": uris}), Duration::from_secs(s.spec.load_timeout))?;
                let targets: Vec<Option<PathBuf>> = answer["targets"].as_array().into_iter().flatten().map(|t| t.as_str().and_then(text::path_of)).collect();
                // Stubs lead to what they stand for; one file has many names that are asked for again and again.
                let mut met: HashMap<[u32; 3], Option<usize>> = HashMap::new();
                let mut target = |g: &Graph, t: &Value, from: usize| -> Option<usize> {
                    let n = |i: usize| t[from + i].as_u64().map(|n| n as u32);
                    let key = [n(0)?, n(1)?, n(2)?];
                    *met.entry(key).or_insert_with(|| {
                        let path = targets.get(key[0] as usize)?.clone()?;
                        let (path, line, character) = ws.unstub(path, key[1] as usize, key[2] as usize);
                        let (file, at) = (*known.get(&path)?, (line as u32, character as u32));
                        named.get(&(file, at)).copied().or_else(|| g.around(file, at))
                    })
                };
                for (&file, found) in some.iter().zip(answer["files"].as_array().into_iter().flatten()) {
                    let at = |u: &Value| Some((u[0].as_u64()? as u32, u[1].as_u64()? as u32));
                    for u in found["uses"].as_array().into_iter().flatten() {
                        if let (Some(at), Some(of)) = (at(u), target(&g, u, 2)) {
                            g.uses.push(Use { by: g.around(file, at), of, file, at });
                        }
                    }
                    for o in found["overrides"].as_array().into_iter().flatten() {
                        // A member of an object without a name is no declaration of its own.
                        if let Some(&d) = at(o).and_then(|at| named.get(&(file, at))) {
                            let of = target(&g, &o[2], 0);
                            g.overrides.push((d, of));
                        }
                    }
                }
            }
        }
        Ok(g)
    }

    /// The declarations of a file, those inside of functions left out.
    fn add(&mut self, file: usize, symbols: &Value, parent: Option<usize>) {
        for s in symbols.as_array().into_iter().flatten() {
            let at = |v: &Value| (v["line"].as_u64().unwrap_or(0) as u32, v["character"].as_u64().unwrap_or(0) as u32);
            let kind = match s["kind"].as_u64() {
                Some(5 | 10 | 11 | 23 | 19) => Kind::Type,
                Some(9) => Kind::Constructor,
                Some(6 | 12) => Kind::Function,
                Some(7 | 8 | 13 | 14) => Kind::Value,
                Some(22) => Kind::Entry,
                _ => {
                    self.add(file, &s["children"], parent);
                    continue;
                }
            };
            let name = s["name"].as_str().unwrap_or("");
            // Java's have their parameters with them; in Kotlin a test may be named with a sentence.
            let java = self.files[file].path.extension().is_some_and(|e| e == "java");
            let name = if java { name.split(['(', '<', ' ']).next().unwrap_or(name) } else { name }.trim_matches('`').to_owned();
            let (from, to, at) = (at(&s["range"]["start"]), at(&s["range"]["end"]), at(&s["selectionRange"]["start"]));
            let f = &self.files[file];
            let head = f.text.get(f.offset(from)..f.offset(at)).unwrap_or("");
            let head = crate::dependencies::bare(head);
            self.decls.push(Decl { file, name, kind, at, from, to, parent, head });
            let n = self.decls.len() - 1;
            if kind == Kind::Type || kind == Kind::Entry {
                self.add(file, &s["children"], Some(n));
            }
        }
    }

    /// Whether a place is in an import, which alone uses nothing.
    pub fn in_import(&self, u: &Use) -> bool {
        u.by.is_none() && self.files[u.file].line(u.at.0).trim_start().starts_with("import ")
    }

    /// Those of `files` that arguments name; all without any.
    pub fn below(&self, cwd: &Path, asked: &[&str]) -> Vec<bool> {
        let paths: Vec<PathBuf> = asked.iter().map(|a| cwd.join(a)).map(|p| crate::platform::canonical(&p).unwrap_or(p)).collect();
        self.files.iter().map(|f| paths.is_empty() || paths.iter().any(|p| f.path.starts_with(p))).collect()
    }
}

#[cfg(test)]
pub mod sample {
    use super::*;

    /// A graph without an engine. `§` marks the names that are declared; every other place of such a name uses
    /// it, and `@Override` leads to the first method of that name, or to a library if there is no other.
    pub fn graph(root: &Path, files: &[(&str, &str)]) -> Graph {
        let mut g = Graph { files: Vec::new(), decls: Vec::new(), uses: Vec::new(), overrides: Vec::new(), of_file: Vec::new() };
        for (n, (shown, marked)) in files.iter().enumerate() {
            let text = marked.replace('§', "");
            let path = root.join(shown);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &text).unwrap();
            let f = File::new(path, (*shown).to_owned(), text);
            let mut own: Vec<usize> = Vec::new();
            for (i, (at, _)) in marked.match_indices('§').enumerate() {
                let at = at - i * '§'.len_utf8();
                let rest = &f.text[at..];
                let name: String = rest.chars().take_while(|c| c.is_alphanumeric()).collect();
                let start = f.text[..at].rfind(['\n', '{', '}', ';']).map_or(0, |s| s + 1);
                let head = f.text[start..at].trim_start().to_owned();
                let from = at - head.len();
                let mut depth = 0;
                let to = rest.char_indices().find(|(_, c)| {
                    depth += match c {
                        '{' => 1,
                        '}' => -1,
                        _ => 0,
                    };
                    depth <= 0 && matches!(c, '}' | ';')
                });
                let to = at + to.unwrap().0 + 1;
                let is_type = ["class ", "interface ", "object "].iter().any(|k| head.ends_with(k));
                let kind = if is_type { Kind::Type } else if rest[name.len()..].starts_with('(') { Kind::Function } else { Kind::Value };
                let parent = own.iter().copied().rfind(|d| g.decls[*d].kind == Kind::Type && f.offset(g.decls[*d].to) > at);
                own.push(g.decls.len());
                g.decls.push(Decl { file: n, name, kind, at: f.at(at), from: f.at(from), to: f.at(to), parent, head });
            }
            g.files.push(f);
            g.of_file.push(own);
        }
        for file in 0..g.files.len() {
            let f = &g.files[file];
            let mut at = 0;
            for word in f.text.split(|c: char| !c.is_alphanumeric()) {
                let place = f.at(at);
                at += word.len() + 1;
                if g.of_file[file].iter().any(|d| g.decls[*d].at == place) {
                    continue;
                }
                if let Some(of) = g.decls.iter().position(|d| d.name == word) {
                    g.uses.push(Use { by: g.around(file, place), of, file, at: place });
                }
            }
        }
        for (i, d) in g.decls.iter().enumerate().filter(|(_, d)| d.head.contains("@Override")) {
            g.overrides.push((i, g.decls.iter().position(|o| o.name == d.name).filter(|o| *o != i)));
        }
        g
    }
}
