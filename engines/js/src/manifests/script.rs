//! What a script of a package.json runs: other scripts, and files.

use std::ops::Range;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
pub enum What {
    Script(String),
    File(String),
}

#[derive(Debug)]
pub struct Use {
    pub what: What,
    /// The place in the text of the script.
    pub at: Range<usize>,
    /// The folder that it is looked for in.
    pub dir: PathBuf,
    /// It may mean something else.
    pub unsure: bool,
}

struct Word {
    text: String,
    at: Range<usize>,
}

/// The words of each command. An operator ends one.
fn commands(s: &str, from: usize) -> Vec<Vec<Word>> {
    let mut out = vec![Vec::new()];
    let mut word: Option<Word> = None;
    let mut quote = None;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let at = from + i;
        let ends = quote.is_none() && (c.is_whitespace() || matches!(c, '&' | '|' | ';' | '(' | ')'));
        if ends {
            out.last_mut().expect("there is one").extend(word.take());
            if !c.is_whitespace() || c == '\n' {
                out.push(Vec::new());
            }
            continue;
        }
        let w = word.get_or_insert(Word { text: String::new(), at: at..at });
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                if w.text.is_empty() {
                    w.at.start = at + 1;
                }
            }
            (Some(q), c) if q == c => quote = None,
            (q, '\\') if q != Some('\'') && chars.peek().is_some_and(|(_, n)| matches!(n, '"' | '\'' | '\\' | ' ' | '$')) => {
                let (_, n) = chars.next().expect("it was seen");
                w.text.push(n);
                w.at.end = at + 2;
            }
            _ => {
                w.text.push(c);
                w.at.end = at + c.len_utf8();
            }
        }
    }
    out.last_mut().expect("there is one").extend(word);
    out
}

/// Flags that make another package or no package at all the one that is meant.
const ELSEWHERE: [&str; 17] =
    ["-w", "--workspace", "--workspaces", "-ws", "--prefix", "-C", "--dir", "--filter", "-F", "-r", "--recursive", "--if-present", "--cwd", "-A", "--all", "-T", "--top-level"];

/// Flags of Node whose value is the next word.
const WITH_VALUE: [&str; 10] = ["-r", "--require", "--import", "--loader", "--experimental-loader", "-C", "--conditions", "--env-file", "--project", "-P"];

const SCRIPTS: [&str; 7] = ["ts", "js", "mjs", "cjs", "mts", "cts", "tsx"];

fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

fn ends_in(w: &str, all: &[&str]) -> bool {
    Path::new(w).extension().and_then(|x| x.to_str()).is_some_and(|x| all.contains(&x))
}

pub fn uses(text: &str, dir: &Path) -> Vec<Use> {
    let mut out = Vec::new();
    look(text, 0, dir, &mut out);
    out
}

fn look(text: &str, from: usize, dir: &Path, out: &mut Vec<Use>) {
    let mut dir = Some(dir.to_owned());
    for words in commands(text, from) {
        let start = words.iter().position(|w| !is_assignment(&w.text) && !matches!(w.text.as_str(), "cross-env" | "cross-env-shell" | "npx" | "env" | "exec" | "time" | "sudo" | "!" | "then" | "do" | "if" | "else")).unwrap_or(words.len());
        let Some((program, rest)) = words[start..].split_first() else { continue };
        if program.text == "cd" {
            dir = rest.first().filter(|w| !w.text.contains(['$', '%', '-', '~', '`'])).and_then(|w| Some(crate::graph::plain(&dir.as_ref()?.join(&w.text)))).filter(|d| d.is_dir());
            continue;
        }
        let Some(dir) = dir.as_ref() else { continue };
        let mut add = |what: What, at: &Range<usize>, unsure: bool| out.push(Use { what, at: at.clone(), dir: dir.clone(), unsure });
        let elsewhere = rest.iter().take_while(|w| w.text != "--").any(|w| ELSEWHERE.contains(&w.text.split('=').next().unwrap_or("")));
        let odd = |w: &str| w.contains(['$', '%', '*', '{', '`', '!', '?', '<', '>']);
        let first = rest.iter().find(|w| !w.text.starts_with('-'));
        match program.text.as_str() {
            tool @ ("npm" | "pnpm" | "yarn" | "bun") => match first.map(|w| w.text.as_str()) {
                Some("run" | "run-script" | "rum" | "urn") => {
                    let name = rest.iter().skip_while(|w| !w.text.starts_with('r') && !w.text.starts_with('u')).skip(1).find(|w| !w.text.starts_with('-'));
                    if let Some(w) = name.filter(|w| !elsewhere && !odd(&w.text)) {
                        // The last two run programs as well. pnpm takes a pattern: `/^build:.*/`.
                        add(What::Script(w.text.clone()), &w.at, matches!(tool, "yarn" | "bun") || w.text.starts_with('/'));
                    }
                }
                Some("test" | "t" | "start" | "stop") if tool == "npm" && !elsewhere => {
                    let w = first.expect("it was matched");
                    let name = if w.text == "t" { "test" } else { &w.text };
                    add(What::Script(name.to_owned()), &w.at, false);
                }
                // `yarn build` can be anything.
                Some(name) if !odd(name) && tool != "npm" && !elsewhere => add(What::Script(name.to_owned()), &first.expect("it was matched").at, true),
                _ => {}
            },
            "run-s" | "run-p" | "npm-run-all" | "npm-run-all2" => {
                let mut words = rest.iter();
                while let Some(w) = words.next() {
                    if matches!(w.text.as_str(), "--") {
                        break;
                    }
                    if matches!(w.text.as_str(), "--max-parallel" | "--npm-path") {
                        words.next();
                    } else if !w.text.starts_with('-') && !odd(&w.text) && !w.text.contains(' ') {
                        add(What::Script(w.text.clone()), &w.at, false);
                    }
                }
            }
            "node" | "tsx" | "ts-node" | "nodemon" | "ts-node-dev" => {
                let mut words = rest.iter();
                while let Some(w) = words.next() {
                    if WITH_VALUE.contains(&w.text.as_str()) {
                        words.next();
                    } else if matches!(w.text.as_str(), "-e" | "--eval" | "-p" | "--print" | "--test" | "--run" | "watch" | "--" | "inspect") || odd(&w.text) {
                        break;
                    } else if !w.text.starts_with('-') {
                        if w.text.contains('/') || ends_in(&w.text, &SCRIPTS) {
                            add(What::File(w.text.clone()), &w.at, w.text.starts_with('/') || program.text.starts_with("nodemon"));
                        }
                        break;
                    }
                }
            }
            tool => {
                for w in words[start..].windows(2) {
                    let takes = matches!(w[0].text.as_str(), "--config" | "-c") || matches!(tool, "tsc" | "vue-tsc" | "tsgo") && matches!(w[0].text.as_str(), "-p" | "--project");
                    if takes && ends_in(&w[1].text, &["json", "js", "ts", "mjs", "cjs", "mts", "cts", "yml", "yaml"]) && !odd(&w[1].text) {
                        add(What::File(w[1].text.clone()), &w[1].at, w[1].text.starts_with('/'));
                    }
                }
            }
        }
        // `concurrently "npm run a" "npm:b"`, `nodemon --exec "npm run a"`
        for w in rest {
            if let Some(name) = w.text.strip_prefix("npm:").filter(|n| !odd(n) && !n.contains([' ', '@', '/'])) {
                out.push(Use { what: What::Script(name.to_owned()), at: w.at.start + 4..w.at.end, dir: dir.clone(), unsure: program.text != "concurrently" });
            } else if w.text.contains(' ') && w.at.len() == w.text.len() {
                let before = out.len();
                look(&w.text, w.at.start, dir, out);
                if program.text == "echo" {
                    out.truncate(before);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_and_files_are_found_in_commands() {
        let of = |s: &str| {
            let show = |u: Use| {
                let name = match u.what {
                    What::Script(n) => n,
                    What::File(n) => format!("file {n}"),
                };
                assert!(name.ends_with(&s[u.at]) || name == "test", "{s}");
                if u.unsure { format!("{name}?") } else { name }
            };
            uses(s, Path::new("/")).into_iter().map(show).collect::<Vec<_>>().join(", ")
        };
        for (text, found) in [
            ("npm run a && npm run -s b:c -- --watch", "a, b:c"),
            ("npm run a -w packages/x", ""),
            ("npm t; yarn build | pnpm run x; pnpm -F y z", "test, build?, x"),
            ("CI=1 cross-env A=b node --require x ./scripts/a.js run", "file ./scripts/a.js"),
            ("node -e \"require('a/b')\"", ""),
            ("concurrently \"npm run a\" 'npm:b' npm:c-*", "a, b"),
            ("run-p -l a:* b c", "b, c"),
            ("tsc -p tsconfig.build.json && jest --config=x.js --config jest.e2e.js", "file tsconfig.build.json, file jest.e2e.js"),
            ("echo \"use npm run a\"", ""),
            ("npm run build:$TARGET", ""),
        ] {
            assert_eq!(of(text), found, "{text}");
        }
    }
}
