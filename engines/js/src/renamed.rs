//! Other names that an export goes by. A project that only knows one of them does not mention the
//! name asked for, so it would not be searched.

use crate::text::{is_name_char, mentions};
use std::path::{Path, PathBuf};

/// Enough for real code; a common name could lead anywhere.
const LIMIT: usize = 12;

#[derive(Default, Debug, PartialEq)]
pub struct Others {
    pub names: Vec<String>,
    /// How imports name the files that have it as their default export: `/button`, `"@a/ui`.
    pub modules: Vec<String>,
}

fn first_name(t: &str) -> &str {
    let t = t.trim_start();
    &t[..t.find(|c| !is_name_char(c)).unwrap_or(t.len())]
}

/// Whether a place is between the braces of an `export { .. }`.
fn in_export(text: &str, at: usize) -> bool {
    let Some(open) = text[..at].rfind('{') else { return false };
    let before = text[..open].trim_end();
    !text[open..at].contains('}') && (before.ends_with("export") || before.ends_with("export type"))
}

/// The names that one file gives to the export `word`, with `default` for the default one.
fn given(text: &str, word: &str) -> Vec<String> {
    let mut out = Vec::new();
    for i in mentions(text, word) {
        let after = text[i + word.len()..].trim_start();
        if let Some(rest) = after.strip_prefix("as ").filter(|_| in_export(text, i)) {
            out.push(first_name(rest).to_owned());
        }
        let line = text[..i].rsplit(['\n', ';']).next().unwrap_or("").trim_start();
        // `export default function word`, `export default word`
        let words = line.strip_prefix("export default").map(|l| l.split_whitespace().all(|w| matches!(w, "async" | "function" | "function*" | "abstract" | "class" | "interface")));
        if words == Some(true) {
            out.push("default".into());
        }
    }
    out
}

/// The names under which a file passes on the default export of a module.
fn passed_on(text: &str, module: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (i, _) in text.match_indices(module) {
        if !names_module(&text[i + module.len()..]) {
            continue;
        }
        let statement = text[..i].rfind(['{', ';']).map_or(0, |s| if text[s..].starts_with('{') { s } else { s + 1 });
        for d in mentions(&text[statement..i], "default") {
            let rest = text[statement + d + "default".len()..i].trim_start();
            if let Some(n) = rest.strip_prefix("as ").filter(|_| in_export(text, statement + d)) {
                out.push(first_name(n).to_owned());
            }
        }
        // `import A from "./a"; export { A }`
        let line = text[..i].rsplit('\n').next().unwrap_or("").trim_start();
        if let Some(n) = line.strip_prefix("import ").map(first_name).filter(|n| !n.is_empty() && *n != "type") {
            out.extend(mentions(text, n).any(|i| in_export(text, i)).then(|| n.to_owned()));
        }
    }
    out
}

/// The end of a module name comes next, perhaps after the ending of a file.
fn names_module(after: &str) -> bool {
    let end = after.strip_prefix('.').map_or(after, |a| a.trim_start_matches(|c: char| c.is_ascii_alphanumeric()));
    end.starts_with(['"', '\'', '`'])
}

/// Whether a text imports one of the modules.
pub fn imports(text: &str, modules: &[String]) -> bool {
    modules.iter().any(|m| text.match_indices(m.as_str()).any(|(i, _)| names_module(&text[i + m.len()..])))
}

fn modules_of(file: &Path, root: &Path) -> Vec<String> {
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let entry = matches!(stem, "index" | "main" | "mod" | "lib");
    let name = if stem == "index" { file.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str()).unwrap_or("") } else { stem };
    let mut out = vec![format!("/{name}")];
    let package = file.ancestors().skip(1).take_while(|d| d.starts_with(root)).find_map(|d| std::fs::read_to_string(d.join("package.json")).ok());
    let package = package.filter(|_| entry).and_then(|p| serde_json::from_str::<serde_json::Value>(&p).ok());
    if let Some(n) = package.as_ref().and_then(|p| p["name"].as_str()) {
        out.extend(['"', '\''].map(|q| format!("{q}{n}")));
    }
    out
}

type Texts<'a> = dyn Fn(&dyn Fn(&str) -> bool) -> Vec<(PathBuf, String)> + 'a;

/// `texts` gives the files that satisfy a condition, with what is in them.
pub fn others(root: &Path, word: &str, texts: &Texts) -> Others {
    let mut out = Others::default();
    let (mut names, mut at) = (vec![word.to_owned()], 0);
    while at < names.len() && names.len() < LIMIT {
        let name = names[at].clone();
        at += 1;
        for (file, text) in texts(&|t| t.contains("export") && mentions(t, &name).next().is_some()) {
            for n in given(&text, &name) {
                if n != "default" {
                    if !names.contains(&n) {
                        names.push(n);
                    }
                    continue;
                }
                let new: Vec<String> = modules_of(&file, root).into_iter().filter(|m| !out.modules.contains(m)).collect();
                for (_, text) in texts(&|t| t.contains("export") && imports(t, &new)) {
                    for n in new.iter().flat_map(|m| passed_on(&text, m)) {
                        if !names.contains(&n) && n != "default" {
                            names.push(n);
                        }
                    }
                }
                out.modules.extend(new);
            }
        }
    }
    out.names = names.split_off(1);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_names_are_followed_through_files() {
        let files = [
            ("/p/ui/button.tsx", "export default function Button() {}"),
            ("/p/ui/index.ts", "export { default as PushButton } from './button';\nexport { x as y } from './x'"),
            ("/p/ui/x.ts", "export const x = 1; const z = { x: x as number }"),
            ("/p/ui/all.ts", "export {\n  y as why,\n} from '.'"),
        ];
        let texts = |want: &dyn Fn(&str) -> bool| files.iter().filter(|(_, t)| want(t)).map(|(f, t)| (PathBuf::from(f), t.to_string())).collect::<Vec<_>>();
        let of = |w: &str| others(Path::new("/p"), w, &texts);
        assert_eq!(of("Button"), Others { names: vec!["PushButton".into()], modules: vec!["/button".into()] });
        assert_eq!(of("x").names, ["y", "why"]);
        assert_eq!(of("z"), Others::default());
    }

    #[test]
    fn a_module_is_named_with_or_without_its_ending() {
        let m = ["/button".to_owned()];
        assert!(imports("import B from '../button.js'", &m) && imports("require(\"./button\")", &m));
        assert!(!imports("import B from './buttons'", &m) && !imports("'./button/x'", &m));
    }
}
