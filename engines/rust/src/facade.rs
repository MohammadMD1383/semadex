//! Names that a crate passes on from another one: `serde::Serialize` is declared in `serde_core`, and people know it
//! only by the first name.

use crate::cargo;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use syn::UseTree;

/// `pub use a::b::C as D` or `pub use a::b::*` at the root of a crate.
#[derive(Debug, PartialEq)]
struct Passed {
    /// `a::b`
    from: String,
    /// `None` for all.
    name: Option<String>,
    by: String,
}

/// By the crate that declares them.
type All = HashMap<String, Vec<Passed>>;

#[derive(Default)]
pub struct Facades(Mutex<Option<(Option<SystemTime>, Arc<All>)>>);

impl Facades {
    /// The other places where the item `name` of the module `path` is known. `known` are those that are clear already.
    pub fn others(&self, root: &Path, name: &str, path: &str, known: &[String]) -> Vec<String> {
        let all = self.all(root);
        let mut out: Vec<String> = Vec::new();
        let mut places: Vec<String> = std::iter::once(path.to_owned()).chain(known.iter().cloned()).collect();
        // A crate may pass on what another one passes on.
        while let Some(place) = places.pop() {
            let krate = place.split("::").next().unwrap_or("");
            for p in all.get(krate).into_iter().flatten() {
                let has = match &p.name {
                    // The way there can be another than the module where it stands.
                    Some(n) => n == name && path.starts_with(krate) && (p.by != krate || p.from == place),
                    None => p.from == place,
                };
                if has && p.by != place && !out.contains(&p.by) && !known.contains(&p.by) {
                    out.push(p.by.clone());
                    places.push(p.by.clone());
                }
            }
        }
        out
    }

    fn all(&self, root: &Path) -> Arc<All> {
        let made = root.join("Cargo.lock").metadata().and_then(|m| m.modified()).ok();
        let mut kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, a)) = kept.as_ref().filter(|(at, _)| *at == made) {
            return a.clone();
        }
        let a = Arc::new(read(root));
        *kept = Some((made, a.clone()));
        a
    }
}

fn read(root: &Path) -> All {
    let known = cargo::everything(root);
    let mut libraries: BTreeMap<String, PathBuf> = BTreeMap::new();
    for t in known["packages"].as_array().into_iter().flatten().flat_map(|p| p["targets"].as_array().into_iter().flatten()) {
        let is_library = t["kind"].as_array().is_some_and(|k| k.iter().any(|k| k.as_str().is_some_and(|k| k.ends_with("lib"))));
        if let (true, Some(name), Some(src)) = (is_library, t["name"].as_str(), t["src_path"].as_str()) {
            libraries.insert(name.replace('-', "_"), src.into());
        }
    }
    let mut out = All::new();
    for (by, src) in &libraries {
        for (from, name) in std::fs::read_to_string(src).map(|t| passed(&t)).unwrap_or_default() {
            // From a module of its own.
            let from = from.strip_prefix("crate").or(from.strip_prefix("self")).map_or(from.clone(), |rest| format!("{by}{rest}"));
            let krate = from.split("::").next().unwrap_or("").to_owned();
            if libraries.contains_key(&krate) {
                out.entry(krate).or_default().push(Passed { from, name, by: by.clone() });
            }
        }
    }
    out
}

/// Module and name of each `pub use` in the text of a crate's root, also of those inside a macro.
fn passed(text: &str) -> Vec<(String, Option<String>)> {
    fn walk(t: &UseTree, path: &mut Vec<String>, out: &mut Vec<(String, Option<String>)>) {
        match t {
            UseTree::Path(p) => {
                path.push(p.ident.to_string());
                walk(&p.tree, path, out);
                path.pop();
            }
            UseTree::Name(n) if n.ident != "self" => out.push((path.join("::"), Some(n.ident.to_string()))),
            UseTree::Glob(_) => out.push((path.join("::"), None)),
            UseTree::Group(g) => g.items.iter().for_each(|t| walk(t, path, out)),
            // Under another name it is not found by this one.
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (i, _) in text.match_indices("pub use ") {
        let line = text[..i].rsplit('\n').next().unwrap_or("");
        let Some(end) = text[i..].find(';').filter(|_| !line.contains("//")) else { continue };
        if let Ok(u) = syn::parse_str::<syn::ItemUse>(&text[i..=i + end]) {
            walk(&u.tree, &mut Vec::new(), &mut out);
        }
    }
    out.retain(|(from, _)| !from.is_empty() && from.split("::").next() != Some("super"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_crate_passes_on_is_known() {
        let serde = "macro_rules! crate_root {\n () => {\n  pub use $crate::a;\n  pub use serde_core::{\n    de, ser, Serialize};\n }}\n";
        let found = passed(serde);
        assert_eq!(found.len(), 3, "{found:?}");
        let passed = |from: &str, name: Option<&str>, by: &str| Passed { from: from.into(), name: name.map(str::to_owned), by: by.into() };
        let all = All::from([
            ("serde_core".to_owned(), vec![passed("serde_core", Some("Serialize"), "serde")]),
            ("builder".to_owned(), vec![passed("builder", None, "clap")]),
            ("clap".to_owned(), vec![passed("clap", Some("Command"), "tool")]),
        ]);
        let f = Facades(Mutex::new(Some((None, Arc::new(all)))));
        let none = Path::new("/nowhere");
        assert_eq!(f.others(none, "Serialize", "serde_core::ser", &[]), ["serde"]);
        assert!(f.others(none, "Command", "builder::command", &[]).is_empty());
        assert_eq!(f.others(none, "Command", "builder::command", &["builder".into()]), ["clap", "tool"]);
    }
}
