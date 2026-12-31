//! Packages of a repository that are not built yet. What their `package.json` offers is in `dist`,
//! which isn't there, so all who import them would see nothing. Here they see what `dist` is built
//! from, `./dist/esm/a.js` as `./src/a.ts`.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tsrs_vfs::{Entries, FS, FileInfo};

/// The endings of what is built, longest first, and those of what it is built from.
const BUILT: [&str; 7] = [".d.ts", ".d.mts", ".d.cts", ".mjs", ".cjs", ".js", ".jsx"];
const WRITTEN: [&str; 5] = [".ts", ".tsx", ".mts", ".cts", ".d.ts"];
const PLACES: [&str; 5] = ["src/", "", "source/", "lib/", "src/lib/"];

/// The sources of `./dist/a.js`, if that is missing. More than one only for `./dist/*.js`.
fn written(dir: &Path, target: &str) -> Option<Vec<String>> {
    let path = target.strip_prefix("./").unwrap_or(target);
    if path.starts_with(['.', '/']) || path.contains("node_modules/") {
        return None;
    }
    let (stem, ending) = match BUILT.iter().find(|e| path.ends_with(**e)) {
        Some(e) => (&path[..path.len() - e.len()], Some(*e)),
        // `"main": "dist/index"`, and `"./*": "./dist/*"`.
        None if path.ends_with('*') || Path::new(path).extension().is_none() => (path, None),
        None => return None,
    };
    if stem.contains('*') {
        let folder = stem.split('*').next().unwrap_or("");
        if dir.join(folder).exists() {
            return None;
        }
        let rest = &stem[folder.len()..];
        let (place, folder) = places(folder).find(|(p, f)| {
            // The package's own folder has all kinds of files, unless its code is there.
            let at = !p.is_empty() || !f.is_empty() || ["index.ts", "index.tsx"].iter().any(|i| dir.join(i).is_file());
            at && dir.join(p).join(f).is_dir()
        })?;
        let base = format!("./{place}{folder}{rest}");
        return Some(match ending {
            Some(_) => vec![format!("{base}.ts"), format!("{base}.tsx"), format!("{base}/index.ts")],
            None => vec![base],
        });
    }
    let there = BUILT.iter().chain(&WRITTEN).any(|e| dir.join(format!("{stem}{e}")).is_file());
    if there || dir.join(path).exists() {
        return None;
    }
    places(stem).find_map(|(place, rest)| {
        let names = if rest.is_empty() { vec!["index".to_owned()] } else { vec![rest.to_owned(), format!("{rest}/index")] };
        names.into_iter().flat_map(|n| WRITTEN.map(|e| format!("{place}{n}{e}"))).find(|p| dir.join(p).is_file()).map(|p| vec![format!("./{p}")])
    })
}

/// `dist/esm/a/b` as `src/esm/a/b`, `esm/a/b`, .. `src/a/b` and so on. The first folder is where the build puts it.
fn places(stem: &str) -> impl Iterator<Item = (&'static str, &str)> {
    let cuts = stem.match_indices('/').map(|(i, _)| i + 1).take(3);
    cuts.flat_map(move |c| PLACES.iter().map(move |p| (*p, &stem[c..])))
}

fn exports(dir: &Path, v: &mut Value, changed: &mut bool) {
    match v {
        Value::String(s) => {
            if let Some(mut of) = written(dir, s) {
                *changed = true;
                *v = if of.len() == 1 { json!(of.remove(0)) } else { json!(of) };
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|v| exports(dir, v, changed)),
        Value::Object(o) => o.values_mut().for_each(|v| exports(dir, v, changed)),
        _ => {}
    }
}

/// The `package.json` in `dir`, a real folder, with sources for what isn't built.
pub fn readable(dir: &Path, json: &Value) -> Option<Value> {
    let mut json = json.clone();
    let mut changed = false;
    exports(dir, &mut json["exports"], &mut changed);
    if json["exports"].is_null() {
        json.as_object_mut()?.shift_remove("exports");
    }
    let main = ["types", "typings", "main", "module"].into_iter().find_map(|k| Some((k, json[k].as_str()?)));
    if let Some((_, at)) = main
        && let Some(of) = written(dir, at)
    {
        changed = true;
        json.as_object_mut()?.shift_remove("typings");
        // Those for older versions lead to what isn't there either.
        json.as_object_mut()?.shift_remove("typesVersions");
        json["types"] = json!(of[0]);
    }
    changed.then_some(json)
}

/// Whether the sources of a package leave out the endings of their imports, which a bundler puts
/// right. Whoever finds modules as Node does then sees nothing of them.
pub fn need_a_bundler(dir: &Path, json: &Value) -> bool {
    let Some(entry) = readable(dir, json) else { return false };
    let mut named = vec![entry["types"].as_str().unwrap_or("")];
    let mut inner = vec![&entry["exports"]];
    while let Some(v) = inner.pop() {
        match v {
            Value::String(s) if s.ends_with(".ts") => named.push(s),
            Value::Object(o) => inner.extend(o.values()),
            _ => {}
        }
    }
    let bare = |l: &str| l.split_once(" from ").and_then(|(_, m)| m.trim().trim_end_matches(';').trim_matches(['"', '\'']).strip_prefix('.')).is_some_and(|m| !m.rsplit('/').next().unwrap_or("").contains('.'));
    named.iter().filter(|n| !n.is_empty()).filter_map(|n| std::fs::read_to_string(dir.join(n)).ok()).any(|t| t.lines().any(bare))
}

fn read(path: &str, text: &str) -> Option<String> {
    let dir = crate::platform::canonical(PathBuf::from(path).parent()?).ok()?;
    if dir.components().any(|c| c.as_os_str() == "node_modules") {
        return None;
    }
    let json: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    readable(&dir, &json).map(|j| j.to_string())
}

/// The package, and the file or folder in it, of a path into a folder that a build would make.
fn unbuilt(path: &str) -> Option<(PathBuf, String)> {
    let norm = path.replace('\\', "/");
    let at = ["/dist/", "/build/", "/lib/", "/esm/", "/cjs/", "/out/", "/types/"].iter().filter_map(|d| norm.find(d)).min();
    let at = at.or_else(|| norm.ends_with("/dist").then(|| norm.len() - 5))?;
    if norm.contains("/node_modules/") {
        return None;
    }
    let (package, rest) = (PathBuf::from(&norm[..at]), norm[at + 1..].to_owned());
    let folder = package.join(rest.split('/').next()?);
    (!folder.exists() && package.join("package.json").is_file()).then_some((package, rest))
}

/// What `./dist/a.d.ts` says for who names it by its path, as tests do: all that `./src/a.ts` offers.
fn stand_in(path: &str) -> Option<String> {
    let (package, rest) = path.ends_with(".d.ts").then(|| unbuilt(path))??;
    let source = written(&package, &rest)?.into_iter().next()?;
    let source = source.strip_prefix("./")?;
    let text = std::fs::read_to_string(package.join(source)).ok()?;
    let up = "../".repeat(rest.matches('/').count());
    let (stem, ending) = source.rsplit_once('.')?;
    let stem = stem.strip_suffix(".d").unwrap_or(stem);
    let ending = ending.replace("tsx", "js").replace("ts", "js");
    let default = if text.contains("export default") || text.contains("as default") { format!("export {{ default }} from \"{up}{stem}.{ending}\";\n") } else { String::new() };
    Some(format!("export * from \"{up}{stem}.{ending}\";\n{default}"))
}

/// tsrs reads `exports` when a package imports itself by name, also where the settings say that
/// nobody does. `geist` adds to its own modules that way, and to none if they are not found.
fn without_exports(path: &str, text: &str) -> Option<String> {
    let norm = path.replace('\\', "/");
    if !crate::compat::has_node10() || !norm.contains("/node_modules/") || !text.contains("\"exports\"") {
        return None;
    }
    let json: Value = serde_json::from_str(text).ok()?;
    let types = json["types"].as_str().or(json["typings"].as_str())?;
    let types = std::fs::read_to_string(Path::new(path).parent()?.join(types)).ok()?;
    let own = json["name"].as_str()?;
    let dir = Path::new(path).parent()?;
    // One that newer projects of the repository can read stays as it is.
    let lost = |sub: &str| json["exports"][format!(".{sub}")]["types"].as_str().is_some_and(|t| !dir.join(t).is_file());
    let named = types.lines().filter_map(|l| l.strip_prefix("declare module ")?.get(1..)?.strip_prefix(own)?.split(['"', '\'']).next());
    let own = named.into_iter().any(lost);
    own.then(|| text.replacen("\"exports\"", "\"_exports\"", 1))
}

pub struct WithSources(pub Arc<dyn FS>);

impl FS for WithSources {
    crate::compat::forward_changes!();

    fn stat(&self, path: &str) -> Option<FileInfo> {
        self.0.stat(path)
    }

    fn realpath(&self, path: &str) -> String {
        self.0.realpath(path)
    }

    fn file_exists(&self, path: &str) -> bool {
        self.0.file_exists(path) || stand_in(path).is_some()
    }

    fn directory_exists(&self, path: &str) -> bool {
        self.0.directory_exists(path) || unbuilt(path).is_some_and(|(p, _)| p.join("src").is_dir())
    }

    fn read_file(&self, path: &str) -> Option<String> {
        let Some(text) = self.0.read_file(path) else { return stand_in(path) };
        let is_pkg = path.replace('\\', "/").ends_with("/package.json");
        Some(if is_pkg { read(path, &text).or_else(|| without_exports(path, &text)).unwrap_or(text) } else { text })
    }

    fn get_accessible_entries(&self, path: &str) -> Entries {
        self.0.get_accessible_entries(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_not_built_is_read_from_its_sources() {
        let root = std::env::temp_dir().join(format!("semadex-sources-{}", std::process::id()));
        for f in ["src/index.ts", "src/a/b.tsx", "src/deep/index.ts", "there/x.js"] {
            std::fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
            std::fs::write(root.join(f), "").unwrap();
        }
        let of = |t: &str| written(&root, t);
        let one = |t: &str| Some(vec![t.to_owned()]);
        assert_eq!(of("./dist/index.js"), one("./src/index.ts"));
        assert_eq!(of("dist/esm/index.d.mts"), one("./src/index.ts"));
        assert_eq!(of("./dist/a/b.js"), one("./src/a/b.tsx"));
        assert_eq!(of("./dist/deep.js"), one("./src/deep/index.ts"));
        assert_eq!(of("./there/x.js"), None);
        assert_eq!(of("./there/x.d.ts"), None);
        assert_eq!(of("./dist/none.js"), None);
        assert_eq!(of("./dist/style.css"), None);
        assert_eq!(of("./dist/*.js").unwrap()[0], "./src/*.ts");
        let path = |p: &str| root.join(p).to_string_lossy().into_owned();
        assert_eq!(stand_in(&path("dist/a/b.d.ts")), None, "without a package.json");
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("src/a/b.tsx"), "export default 1;").unwrap();
        assert_eq!(stand_in(&path("dist/a/b.d.ts")).unwrap(), "export * from \"../../src/a/b.js\";\nexport { default } from \"../../src/a/b.js\";\n");
        assert_eq!(stand_in(&path("src/index.d.ts")), None);
        let json = readable(&root, &json!({"main": "dist/index.js", "exports": {"./a": {"types": "./dist/a/b.d.ts", "default": "./dist/a/b.js"}, "./package.json": "./package.json"}})).unwrap();
        assert_eq!(json, json!({"main": "dist/index.js", "exports": {"./a": {"types": "./src/a/b.tsx", "default": "./src/a/b.tsx"}, "./package.json": "./package.json"}, "types": "./src/index.ts"}));
        std::fs::remove_dir_all(root).unwrap();
    }
}
