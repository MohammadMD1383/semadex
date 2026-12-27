//! What is answered while the first index is made, which takes as long as compiling the project. The rest waits for it.

use crate::builds::{is_nothing, lock};
use crate::child::Answer;
use crate::nested::words;
use crate::{Engine, LIMIT, cargo, text};
use serde_json::{Value, json};
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::{Condvar, Mutex};

/// Needs no index, or waits for it by itself.
const FREE: [&str; 6] =
    ["initialize", "shutdown", "textDocument/diagnostic", "workspace/diagnostic", "textDocument/documentSymbol", "semadex/newErrors"];
/// Tasks that only run Cargo.
const TASKS: [&str; 3] = ["coverage", "audit", "profile"];
/// ridx reads files that it has no index of, and knows what stands in the same one.
const NEAR: [&str; 2] = ["textDocument/definition", "textDocument/hover"];

#[derive(Default)]
pub struct Loaded {
    done: Mutex<bool>,
    changed: Condvar,
}

impl Loaded {
    pub fn finish(&self) {
        *lock(&self.done) = true;
        self.changed.notify_all();
    }

    fn is_done(&self) -> bool {
        *lock(&self.done)
    }

    fn wait(&self) {
        let mut done = lock(&self.done);
        while !*done {
            done = self.changed.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Engine {
    /// An answer that the index is not needed for. `None` once the index is there.
    pub fn ask_early(&self, method: &str, p: &Value) -> Option<Answer> {
        if self.loaded.is_done() || FREE.contains(&method) || method == "semadex/task" && TASKS.iter().any(|t| p["task"] == *t) {
            return None;
        }
        let known = match method {
            "workspace/symbol" => self.declared(p["query"].as_str().unwrap_or("")),
            _ if NEAR.contains(&method) => {
                let mut a = self.ridx().ok()?.request(method, p.clone(), LIMIT);
                if let (true, Ok(a)) = (method == "textDocument/hover", &mut a) {
                    self.tidy_hover(p, a);
                }
                let empty = match &a {
                    Ok(v) => v.is_null() || v.as_array().is_some_and(Vec::is_empty),
                    Err(e) => is_nothing(e) || e["message"].as_str().is_some_and(|m| m.contains("index")),
                };
                if empty { None } else { Some(a) }
            }
            _ => None,
        };
        if known.is_none() {
            self.loaded.wait();
        }
        known
    }

    /// The items of the project with exactly this name, as their files declare them.
    fn declared(&self, name: &str) -> Option<Answer> {
        if name.is_empty() || !name.chars().all(text::is_name_char) {
            return None;
        }
        let ridx = self.ridx().ok()?;
        let targets = cargo::targets(self.root());
        let mut out = Vec::new();
        for f in text::files_below(self.root()).filter(|f| f.extension().is_some_and(|e| e == "rs")) {
            let Ok(t) = self.content(&f) else { continue };
            if words(&t, name).next().is_none() {
                continue;
            }
            let uri = json!(text::uri(&f));
            let tree = ridx.request("textDocument/documentSymbol", json!({"textDocument": {"uri": uri}}), LIMIT).ok()?;
            named(&tree, name, &module_of(&f, &targets), &uri, &mut out);
        }
        if out.is_empty() {
            return None;
        }
        self.left_out("the project is still being indexed, so this is only what its own files declare by exactly this name");
        Some(Ok(json!(out)))
    }

    /// Tells how far Cargo is, from what it writes for people.
    pub fn follow(&self, token: &str, from: impl Read) {
        let mut said = String::new();
        let mut line = Vec::new();
        for b in BufReader::new(from).bytes().map_while(Result::ok) {
            if b != b'\r' && b != b'\n' {
                line.push(b);
                continue;
            }
            if let Some(far) = built(&String::from_utf8_lossy(&line)).filter(|f| *f != said) {
                self.progress(token, json!({"kind": "report", "message": far}));
                said = far;
            }
            line.clear();
        }
    }
}

/// `45 of 105 crates` of `Building [====>   ] 45/105: serde`.
fn built(line: &str) -> Option<String> {
    let (n, all) = line.trim_start().strip_prefix("Building [")?.split_once("] ")?.1.split(':').next()?.split_once('/')?;
    Some(format!("{} of {} crates", n.trim().parse::<u32>().ok()?, all.trim().parse::<u32>().ok()?))
}

/// `shop::cart` of `src/cart.rs`, as far as the file's place tells.
pub fn module_of(file: &Path, targets: &[cargo::Target]) -> String {
    let near = |t: &&cargo::Target| t.root == file || t.kind != "custom-build" && t.root.parent().is_some_and(|d| file.starts_with(d));
    let depth = |t: &&cargo::Target| (t.root == file, t.root.components().count(), t.kind == "lib");
    let Some(t) = targets.iter().filter(near).max_by_key(depth) else { return String::new() };
    let mut path = vec![t.name.clone()];
    if t.root != file {
        let below = file.strip_prefix(t.root.parent().unwrap_or(file)).unwrap_or(file).with_extension("");
        path.extend(below.iter().map(|c| c.to_string_lossy().into_owned()).filter(|c| c != "mod"));
    }
    path.join("::")
}

fn named(tree: &Value, name: &str, inside: &str, uri: &Value, out: &mut Vec<Value>) {
    for s in tree.as_array().into_iter().flatten() {
        let own = s["name"].as_str().unwrap_or("");
        // `impl<T> Shape for Square<T>` holds what belongs to `Square`.
        let bare = match own.strip_prefix("impl") {
            Some(rest) if !rest.starts_with(text::is_name_char) => {
                let of = rest.rsplit(" for ").next().unwrap_or(rest).split(" where ").next().unwrap_or("");
                let of = if of.starts_with('<') { of.split_once("> ").map_or(of, |x| x.1) } else { of };
                of.trim().trim_start_matches(['&', '(']).split('<').next().unwrap_or("").rsplit("::").next().unwrap_or("").trim()
            }
            _ => own,
        };
        if own == name {
            out.push(json!({"name": own, "kind": s["kind"], "location": {"uri": uri, "range": s["selectionRange"]},
                "containerPath": inside, "containerName": inside}));
        }
        named(&s["children"], name, &format!("{inside}::{bare}"), uri, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargos_progress_is_read() {
        assert_eq!(built("    Building [====>    ] 45/105: serde, syn(build.rs)").as_deref(), Some("45 of 105 crates"));
        assert_eq!(built("   Compiling serde v1.0.0"), None);
    }

    #[test]
    fn members_belong_to_the_type_of_their_impl() {
        let tree = json!([
            {"name": "Square", "kind": 23, "selectionRange": 1},
            {"name": "impl<T: Into<u32>> fmt::Display for a::Square<T>", "kind": 3, "children": [{"name": "new", "kind": 12, "selectionRange": 2}]},
            {"name": "implied", "kind": 2, "children": [{"name": "new", "kind": 12, "selectionRange": 3}]},
        ]);
        let mut out = Vec::new();
        named(&tree, "new", "shop::shape", &json!("u"), &mut out);
        assert_eq!(
            out.iter().map(|s| s["containerPath"].as_str().unwrap()).collect::<Vec<_>>(),
            ["shop::shape::Square", "shop::shape::implied"]
        );
    }
}
