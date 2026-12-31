//! Packages that a package.json lists and nothing uses.
//!
//! Tools load packages by many names: `eslint-plugin-a` is `a` in one config and `plugin:a/b` in
//! another, and a script starts a program of another name. So a package counts as used when any
//! file says one of its names, and when another package asks for it. What is left is hardly wrong.

use aho_corasick::{AhoCorasick, MatchKind};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct Unused {
    /// Its package.json.
    pub file: PathBuf,
    pub line: usize,
    pub section: &'static str,
    pub name: String,
    /// A package that is used and brings it anyway.
    pub brought_by: Option<String>,
    /// Without the packages at hand, nobody knows what they ask for beside them.
    pub guessed: bool,
}

const SECTIONS: [&str; 3] = ["dependencies", "devDependencies", "optionalDependencies"];

/// Parts of a package.json that name packages without using them.
const LISTS: [&str; 17] = [
    "name", "description", "keywords", "dependencies", "devDependencies", "optionalDependencies", "peerDependencies", "peerDependenciesMeta", "bundledDependencies", "bundleDependencies",
    "resolutions", "overrides", "catalog", "catalogs", "pnpm", "trustedDependencies", "exports",
];

const CODE: [&str; 13] = ["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte", "astro", "mdx", "coffee"];
/// Files that say nothing of use: pictures, archives, text for people.
const OTHER: &[&str] = &[
    "md", "markdown", "txt", "png", "jpg", "jpeg", "gif", "webp", "avif", "ico", "svg", "woff", "woff2", "ttf", "otf", "eot", "pdf", "zip", "gz", "tgz", "mp3", "mp4", "webm", "wasm", "map", "snap", "lock",
    "patch", "csv", "node", "go", "rs", "cs", "ex", "exs", "py", "java", "kt", "swift", "dart", "rb", "php", "c", "cc", "cpp", "h",
];

/// What stands in front of a plugin's own name. Configs may leave it out.
const BEFORE: [&str; 26] = [
    "eslint-plugin-", "eslint-config-", "eslint-import-resolver-", "eslint-formatter-", "babel-plugin-", "babel-preset-", "prettier-plugin-", "stylelint-config-", "stylelint-", "commitlint-config-",
    "jest-environment-", "jest-", "karma-", "mocha-", "grunt-contrib-", "grunt-", "gulp-", "postcss-", "remark-", "rehype-", "coverage-", "plugin-", "preset-", "config-", "reporter-", "release-",
];

/// Programs with another name than their package.
const PROGRAMS: [(&str, &str); 5] = [("@angular/cli", "ng"), ("@playwright/test", "playwright"), ("@vue/cli-service", "vue-cli-service"), ("npm-run-all", "run-s"), ("npm-run-all2", "npm-run-all")];

#[derive(Clone, Copy, PartialEq)]
enum Term {
    /// The whole name, as an import says it.
    Name,
    /// A name that only configs know.
    Short,
    /// A program it brings.
    Program,
}

struct Listed {
    package: usize,
    section: &'static str,
    name: String,
    used: bool,
}

struct Package {
    dir: PathBuf,
    text: String,
    json: Value,
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

fn keys(v: &Value) -> impl Iterator<Item = &String> {
    v.as_object().into_iter().flat_map(Map::keys)
}

fn last(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// The name of the package that `@types/a` or `@types/b__a` describes.
fn described(name: &str) -> Option<String> {
    let of = name.strip_prefix("@types/")?;
    Some(of.split_once("__").map_or_else(|| of.to_owned(), |(scope, name)| format!("@{scope}/{name}")))
}

fn installed(dir: &Path, root: &Path, name: &str) -> Option<PathBuf> {
    dir.ancestors().take_while(|d| d.starts_with(root)).map(|d| d.join("node_modules").join(name)).find(|d| d.join("package.json").is_file())
}

/// Whether types say something to all files, not only to those that import them.
fn is_global(types: &Path) -> bool {
    let main = read_json(&types.join("package.json")).and_then(|j| j["types"].as_str().or(j["typings"].as_str()).map(str::to_owned));
    let Ok(t) = std::fs::read_to_string(types.join(main.unwrap_or("index.d.ts".into()))) else { return true };
    t.contains("declare global") || t.contains("/// <reference path") || !t.lines().any(|l| l.starts_with("export ") || l.starts_with("import ") || l.starts_with("declare module"))
}

/// Parts of the names of functions and variables that take the name of a module.
const LOADERS: [&str; 19] =
    ["require", "import", "resolve", "load", "mock", "engine", "module", "plugin", "preset", "package", "pkg", "lib", "dep", "external", "peer", "register", "extend", "transform", "use"];

/// The name that the text ends with, as `jest.mock`, in small letters.
fn name_at_end(s: &str) -> String {
    s.rsplit(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$' | '.')).next().unwrap_or("").to_ascii_lowercase()
}

/// Whether what comes next is a module that is loaded, or handed to something that may do it.
fn imports(before: &str, loads: bool) -> bool {
    let bare = before.strip_suffix("node_modules/").unwrap_or(before).trim_end_matches(['\'', '"', '`', '!']).trim_end();
    let named = |s: &str| {
        let s = s.trim_end();
        let name = name_at_end(s);
        LOADERS.iter().any(|w| name.contains(w))
    };
    if let Some(call) = bare.strip_suffix('(') {
        // `import<T>(`
        return named(call.trim_end().strip_suffix('>').and_then(|c| c.rfind('<').map(|i| &c[..i])).unwrap_or(call));
    }
    if let Some(name) = bare.strip_suffix('=') {
        // `href='color'` is no variable.
        return !name.ends_with(['=', '!']) && (loads && name.ends_with(' ') || named(name));
    }
    ["from", "import", "module", "require", "node_modules"].iter().any(|w| bare.ends_with(w))
}

/// Whether what comes next in a script or a config is a program to start or a module to load,
/// and not a word of a sentence.
fn starts(before: &str) -> bool {
    let line = before.rsplit('\n').next().unwrap_or("").trim_end();
    if line.is_empty() || line.ends_with(['&', '|', ';', '(', '[', '{', '`', '\'', '"', '$', '-', '=', '!', '\\']) || line.ends_with(',') && line.contains('[') {
        return true;
    }
    if let Some(key) = line.strip_suffix(':') {
        return !key.contains('#');
    }
    let word = line.rsplit(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '(')).next().unwrap_or("");
    let known = [
        "npx", "bunx", "pnpx", "yarn", "pnpm", "bun", "npm", "exec", "dlx", "run", "x", "cross-env", "time", "sudo", "env", "install", "add", "node", "with", "then", "do", "else", "if", "command", "dotenv", "nice", "timeout", "turbo",
        "lerna", "RUN", "CMD", "ENTRYPOINT",
    ];
    known.contains(&word) || word.starts_with('-') || word.contains('=') || word.contains('/') || word.bytes().all(|c| c.is_ascii_digit())
}

/// Whether code hands the text that comes next to the shell.
fn shell(before: &str) -> bool {
    let runs = |name: &str| ["exec", "spawn", "fork", "command", "shell", "script"].iter().any(|w| name.contains(w)) || ["run", "sh", "cmd", "bin", "$"].iter().any(|w| name.ends_with(w));
    let line = before.rsplit('\n').next().unwrap_or("").trim_end();
    let open = before.trim_end_matches(['\'', '"', '`']);
    if open.len() == before.len() {
        // Inside of a text: `exec("npx tsx a.ts")`
        return line.contains(['\'', '"', '`']) && !line.ends_with(['\'', '"', '`', ',', '(', '[', '{', '-', '=', ':', '$']) && (line.ends_with(['&', ';', '|']) || starts(before) && !line.ends_with(char::is_alphabetic) || ["npx", "bunx", "pnpx", "exec", "dlx", "yarn", "pnpm"].iter().any(|w| line.ends_with(w)));
    }
    let open = open.trim_end().trim_end_matches([':', '=']).trim_end();
    if open.ends_with(['[', ',', '?']) {
        return line.contains("exec") || line.contains("spawn");
    }
    runs(&name_at_end(open.trim_end_matches('(')))
}

pub fn unused(root: &Path) -> Vec<Unused> {
    let skip = |n: &std::ffi::OsStr| n == "node_modules" || n == ".git" || n == ".yarn";
    let walk = ignore::WalkBuilder::new(root).hidden(false).require_git(false).filter_entry(move |e| !skip(e.file_name())).build();
    let files: Vec<PathBuf> = walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_file())).map(ignore::DirEntry::into_path).collect();
    let mut packages: Vec<Package> = Vec::new();
    for f in files.iter().filter(|f| f.file_name().is_some_and(|n| n == "package.json")) {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        if let Ok(json) = serde_json::from_str(&text) {
            packages.push(Package { dir: f.parent().unwrap_or(root).to_owned(), text, json });
        }
    }
    packages.sort_by(|a, b| a.dir.cmp(&b.dir));
    let owner = |p: &Path| (0..packages.len()).filter(|&i| p.starts_with(&packages[i].dir)).max_by_key(|&i| packages[i].dir.components().count());
    let own: HashSet<&str> = packages.iter().filter_map(|p| p.json["name"].as_str()).collect();

    let mut listed: Vec<Listed> = Vec::new();
    for (package, p) in packages.iter().enumerate() {
        // Projects that tests and generators copy are not meant to run.
        let copied = |c: &str| c.contains("fixture") || matches!(c, "template" | "templates" | "testdata" | "test-data");
        if p.dir.strip_prefix(root).is_ok_and(|d| d.iter().any(|c| copied(&c.to_string_lossy()))) {
            continue;
        }
        for section in SECTIONS {
            listed.extend(keys(&p.json[section]).map(|name| Listed { package, section, name: name.clone(), used: false }));
        }
    }
    // The words to look for, each with those that it stands for.
    let mut terms: BTreeMap<String, Vec<(usize, Term)>> = BTreeMap::new();
    let mut asked: HashSet<(usize, String)> = HashSet::new();
    for (i, l) in listed.iter().enumerate() {
        let mut add = |t: &str, k: Term| if t.len() > 1 { terms.entry(t.to_owned()).or_default().push((i, k)) };
        add(&l.name, Term::Name);
        if let Some(of) = described(&l.name) {
            add(&of, Term::Name);
        }
        let end = last(&l.name);
        for b in BEFORE {
            if let Some(short) = end.strip_prefix(b) {
                add(short, Term::Short);
            }
        }
        // `@me` is `@me/eslint-plugin`.
        if l.name.starts_with('@') && BEFORE.iter().any(|b| end == b.trim_end_matches('-')) {
            add(l.name.split('/').next().unwrap_or(""), Term::Short);
        }
        let there = installed(&packages[l.package].dir, root, &l.name);
        let json = there.as_ref().and_then(|d| read_json(&d.join("package.json"))).unwrap_or(Value::Null);
        match &json["bin"] {
            Value::Null if there.is_some() => {}
            Value::Object(all) => all.keys().for_each(|b| add(b, Term::Program)),
            _ => {
                add(end, Term::Program);
                add(end.trim_end_matches("-cli"), Term::Program);
            }
        }
        // Where it is not installed: `nest` of `@nestjs/cli`.
        if let Some(scope) = l.name.strip_suffix("/cli").and_then(|n| n.strip_prefix('@')) {
            [scope, scope.trim_end_matches("js"), scope.trim_end_matches('s')].iter().for_each(|n| add(n, Term::Program));
        }
        if let Some((_, program)) = PROGRAMS.iter().find(|(n, _)| *n == l.name) {
            add(program, Term::Program);
        }
        asked.extend(keys(&json["peerDependencies"]).map(|n| (l.package, n.clone())));
    }
    let words: Vec<&String> = terms.keys().collect();
    let Ok(finder) = AhoCorasick::builder().match_kind(MatchKind::Standard).build(&words) else { return Vec::new() };
    let of_word: Vec<&Vec<(usize, Term)>> = words.iter().map(|w| &terms[*w]).collect();

    // Which words each file says.
    let look = |f: &PathBuf| -> Vec<(usize, Term)> {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ending = f.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        let about = name.contains("lock") && !name.contains("block") || name.starts_with("renovate") || name.starts_with("dependabot") || name.starts_with(".pnp.") || name.ends_with("ignore") || name == ".gitattributes" || name == "pnpm-workspace.yaml" || name == "npm-shrinkwrap.json";
        let people = ending.is_empty() && name.starts_with(|c: char| c.is_ascii_uppercase()) && !name.ends_with("file");
        let about = about || people || f.components().any(|c| c.as_os_str() == "ISSUE_TEMPLATE") || ending == "json" && name != "package.json" && f.metadata().is_ok_and(|m| m.len() > 256 << 10);
        if about || OTHER.contains(&ending.as_str()) || f.metadata().is_ok_and(|m| m.len() > 4 << 20) {
            return Vec::new();
        }
        let Ok(mut text) = std::fs::read_to_string(f) else { return Vec::new() };
        if name == "package.json" {
            let Ok(Value::Object(mut all)) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
            LISTS.iter().for_each(|l| drop(all.remove(*l)));
            // The names of scripts are no programs.
            if let Some(Value::Object(scripts)) = all.get_mut("scripts") {
                let all_of_them = std::mem::take(scripts).into_iter().map(|(_, v)| v).collect();
                all.insert("scripts".to_owned(), Value::Array(all_of_them));
            }
            text = Value::Object(all).to_string();
        }
        let code = CODE.contains(&ending.as_str());
        let config = !code || crate::graph::is_config(f);
        // Here names stand without quotes, as in `run: tsc`.
        let bare = name == "package.json" || matches!(ending.as_str(), "yml" | "yaml" | "toml" | "sh" | "bash" | "zsh" | "ps1" | "bat" | "") || ending.len() > 8 || name.starts_with("Dockerfile");
        let runs = !code || ["exec", "spawn", "$`", "command"].iter().any(|w| text.contains(w));
        let loads = ["import(", "require(", "resolve("].iter().any(|w| text.contains(w));
        // `#` starts a comment there.
        let hashes = bare && name != "package.json";
        let mut out = Vec::new();
        let b = text.as_bytes();
        for m in finder.find_overlapping_iter(&text) {
            let before = m.start().checked_sub(1).map_or(b' ', |i| b[i]);
            let after = b.get(m.end()).copied().unwrap_or(b' ');
            let part = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'@') || c >= 0x80;
            // `a@^1.2`
            let versioned = after == b'@' && b.get(m.end() + 1).is_some_and(|c| c.is_ascii_digit() || matches!(c, b'^' | b'~' | b'$'));
            if part(before) || before == b'.' || part(after) && !versioned || after == b'.' && b.get(m.end() + 1).is_some_and(|c| c.is_ascii_alphanumeric()) {
                continue;
            }
            let line = text[..m.start()].rsplit('\n').next().unwrap_or("").trim_start();
            if hashes && (line.starts_with('#') && !line.starts_with("#!") || line.contains(" # ")) {
                continue;
            }
            // Comments name packages in `@jest-environment a` and `<reference types="a"/>`.
            if code && (line.starts_with("//") || line.starts_with('*') || line.starts_with("/*")) && !line.contains(['@', '<']) {
                continue;
            }
            let folder = ["node_modules/", ".bin/"].iter().any(|d| text[..m.start()].ends_with(d));
            let quoted = folder || matches!(before, b'\'' | b'"' | b'`' | b'!' | b'(' | b'=' | b':' | b'~');
            // `@types/a` does not name `a`.
            let word = &text[m.start()..m.end()];
            // `three` and `open` are words too, and in code only an import is sure to mean the package.
            let common = word.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
            let text_before = &text[..m.start()];
            let ends = matches!(after, b'\'' | b'"' | b'`' | b'/' | b'?' | b'!');
            let said = if !common {
                quoted || before != b'/'
            } else if code && !config {
                (folder || matches!(before, b'\'' | b'"' | b'`' | b'!')) && ends && (after == b'/' || imports(text_before, loads))
            } else if folder {
                true
            } else if quoted {
                // `"color": true` is an option.
                let value = text[m.end()..].trim_start_matches(['\'', '"']).trim_start().strip_prefix(':').map(str::trim_start);
                let option = name != "package.json" && value.is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()) || ["true", "false", "null"].iter().any(|w| v.starts_with(w)));
                // `start:debug` is a script, `npm:debug` a package.
                let part = before == b':' && !["npm", "plugin", "npx", "jsr"].iter().any(|w| text_before[..text_before.len() - 1].ends_with(w));
                // In a config file that is code, `(vue` is a variable.
                !option && !part && (!code || !matches!(before, b'(' | b'=' | b':' | b'~')) && (!bare || ends || starts(text_before))
            } else {
                bare && before != b'/' && starts(text_before) || code && after == b':'
            };
            // Known only from inside a longer word or a sentence: `import './a'`.
            let short = said && config && (!code || !common || ends || after == b':');
            let program = if folder { true } else if code { before != b'/' && shell(text_before) } else { said || quoted && !common || bare && before != b'/' && (!common || starts(text_before)) };
            for &(i, k) in of_word[m.pattern().as_usize()] {
                if match k {
                    Term::Name => said,
                    Term::Short => short,
                    Term::Program => program && runs,
                } {
                    out.push((i, k));
                }
            }
        }
        out
    };
    let threads = std::thread::available_parallelism().map_or(2, usize::from);
    let said: Vec<(&PathBuf, Vec<(usize, Term)>)> = std::thread::scope(|s| {
        let look = &look;
        let hands: Vec<_> = files.chunks(files.len().div_ceil(threads).max(1)).map(|part| s.spawn(move || part.iter().map(|f| (f, look(f))).collect::<Vec<_>>())).collect();
        hands.into_iter().flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    });
    let locked: Vec<bool> = packages.iter().map(|p| ["package-lock.json", "yarn.lock", "pnpm-lock.yaml", "bun.lock", "bun.lockb"].iter().any(|n| p.dir.join(n).exists())).collect();
    for (f, all) in said {
        if all.is_empty() {
            continue;
        }
        let of = owner(f);
        for (i, _) in all {
            // Settings at the top speak of all packages below.
            let l = &listed[i];
            // A package below that has its own speaks of that one.
            let theirs = of.is_some_and(|o| {
                let p = &packages[o];
                let listed = || SECTIONS.iter().any(|s| p.json[*s].get(&l.name).is_some());
                // One with a lock file is installed by itself.
                o != l.package && p.dir != root && (locked[o] && listed() || p.dir.join("node_modules").join(&l.name).exists())
            });
            let here = !theirs && f.starts_with(&packages[l.package].dir) || of.is_none_or(|o| packages[o].dir == root);
            listed[i].used |= here;
        }
    }

    // What no file has to say.
    let names: Vec<(&Path, String)> = files.iter().map(|f| (f.as_path(), f.strip_prefix(root).map(crate::platform::slash).unwrap_or_default())).collect();
    let typescript = files.iter().any(|f| matches!(f.extension().and_then(|x| x.to_str()), Some("ts" | "tsx" | "mts" | "cts")));
    let configs: String = names.iter().filter(|(_, n)| last(n).starts_with("tsconfig") || last(n).contains("babel") || last(n) == "package.json").filter_map(|(p, _)| std::fs::read_to_string(p).ok()).collect();
    // `prettier` for `.prettierrc.json`, `husky` for `.husky/pre-commit`.
    let settings: HashSet<String> = names
        .iter()
        .map(|(_, n)| n.as_str())
        .filter(|n| n.starts_with('.') || n.contains("/.") || n.contains("config") || last(n).split('.').next().is_some_and(|b| b.ends_with("rc")) || last(n).ends_with("file"))
        .flat_map(|n| n.split('/').filter(|p| p.starts_with('.') || *p == last(n)).flat_map(|p| p.split(['.', '-', '_'])))
        .flat_map(|w| [w.to_ascii_lowercase(), w.trim_end_matches("rc").trim_end_matches("file").to_ascii_lowercase()])
        .collect();
    let used: HashSet<(usize, String)> = listed.iter().filter(|l| l.used).map(|l| (l.package, l.name.clone())).collect();
    let root_package = packages.iter().position(|p| p.dir == root);
    for l in &mut listed {
        let base = last(&l.name).trim_end_matches("js").trim_end_matches(['.', '-']);
        let dir = &packages[l.package].dir;
        l.used |= own.contains(l.name.as_str())
            // Another package needs it at its side.
            || asked.contains(&(l.package, l.name.clone()))
            || Some(l.package) == root_package && asked.iter().any(|(_, n)| *n == l.name)
            || base.len() > 2 && (settings.contains(base) || settings.contains(&base.replace('-', "")))
            || match l.name.as_str() {
                "typescript" => typescript,
                "tslib" => configs.contains("importHelpers"),
                "core-js" | "core-js-pure" | "regenerator-runtime" => configs.contains("useBuiltIns") || configs.contains("corejs"),
                "@babel/runtime" | "@babel/runtime-corejs3" => configs.contains("transform-runtime") || configs.contains("babel-preset"),
                "webpack-cli" => configs.contains("webpack"),
                // They load it for pictures when it is there.
                "sharp" => ["next", "astro"].iter().any(|n| used.contains(&(l.package, (*n).into()))),
                n if n.starts_with("@vitest/coverage-") => configs.contains("coverage"),
                "@vitest/ui" => configs.contains("--ui"),
                // They load the driver that the settings name in their own words.
                "mysql" | "mysql2" | "pg" | "sqlite3" | "better-sqlite3" | "mssql" | "tedious" | "oracledb" | "mariadb" | "sql.js" =>
                    ["typeorm", "knex", "sequelize", "@nestjs/typeorm", "@nestjs/sequelize"].iter().any(|n| used.contains(&(l.package, (*n).into()))),
                n if n.starts_with("karma-") => used.contains(&(l.package, "karma".into())),
                _ => false,
            };
        if !l.used && let Some(of) = described(&l.name) {
            l.used = of == "node" || used.contains(&(l.package, of)) || installed(dir, root, &l.name).is_none_or(|d| is_global(&d));
        }
    }
    let mut brought: HashMap<String, BTreeSet<String>> = HashMap::new();
    for l in listed.iter().filter(|l| l.used) {
        if let Some(j) = installed(&packages[l.package].dir, root, &l.name).and_then(|d| read_json(&d.join("package.json"))) {
            keys(&j["dependencies"]).for_each(|n| {
                brought.entry(n.clone()).or_default().insert(l.name.clone());
            });
        }
    }
    let there = |i: usize| listed.iter().filter(|l| l.package == i && l.section != "optionalDependencies").all(|l| installed(&packages[i].dir, root, &l.name).is_some());
    let there: Vec<bool> = (0..packages.len()).map(there).collect();
    listed.iter().filter(|l| !l.used).map(|l| {
        let p = &packages[l.package];
        let from = p.text.find(&format!("\"{}\"", l.section)).unwrap_or(0);
        let at = p.text[from..].find(&format!("\"{}\"", l.name)).map_or(from, |i| from + i);
        Unused { file: p.dir.join("package.json"), line: p.text[..at].matches('\n').count() + 1, section: l.section, name: l.name.clone(), brought_by: brought.get(&l.name).and_then(|b| b.first().cloned()), guessed: !there[l.package] }
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_packages_that_nothing_names_are_unused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |n: &str, t: &str| {
            let p = root.join(n);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        };
        write("package.json", r#"{
  "scripts": {"build": "tsc && run-it dist", "test": "vitest --coverage"},
  "dependencies": {"open": "1", "used": "1", "@me/sub": "1", "by-peer": "1", "gone": "1", "three": "1"},
  "devDependencies": {
    "@types/used": "1", "@types/gone": "1", "typescript": "6", "eslint-plugin-nice": "1", "runner": "1", "@vitest/coverage-v8": "1",
    "husky": "1", "in-readme": "1", "in-lock": "1", "asks": "1"
  }
}"#);
        write("src/a.ts", "import x from 'used'\nimport '@me/sub/deep'\nimport 'asks'\n// open the file\nconst n = ['three', 'open']\n");
        write("README.md", "`npm i in-readme`");
        write("package-lock.json", r#"{"in-lock": 1}"#);
        write(".eslintrc.json", r#"{"plugins": ["nice"]}"#);
        write(".husky/pre-commit", "true");
        write("node_modules/runner/package.json", r#"{"bin": {"run-it": "x.js"}}"#);
        write("node_modules/asks/package.json", r#"{"peerDependencies": {"by-peer": "1"}, "dependencies": {"gone": "1"}}"#);
        write("node_modules/@types/gone/package.json", "{}");
        write("node_modules/@types/gone/index.d.ts", "export const a: 1\n");
        write("test/fixtures/x/package.json", r#"{"dependencies": {"nobody": "1"}}"#);
        let found: Vec<(String, usize, Option<String>)> = unused(&root).into_iter().map(|u| (u.name, u.line, u.brought_by)).collect();
        let one = |n: &str, l: usize| (n.to_owned(), l, None);
        assert_eq!(found, [one("open", 3), ("gone".to_owned(), 3, Some("asks".to_owned())), one("three", 3), one("@types/gone", 5), one("in-readme", 6), one("in-lock", 6)]);
    }

    #[test]
    fn a_word_that_is_also_a_package_is_no_use_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |n: &str, t: &str| {
            let p = root.join(n);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        };
        let words = ["async", "color", "colors", "debug", "marked", "nyc", "open", "request", "tsx", "node-fetch", "three", "concurrently"];
        let used = ["ejs", "rimraf", "esbuild", "mocha", "vite", "bulma", "glob", "jest-circus", "pug", "chai"];
        let all: Map<String, Value> = words.iter().chain(&used).map(|n| ((*n).to_owned(), "1".into())).collect();
        write("package.json", &serde_json::json!({
            "scripts": {"start:debug": "node a.js", "clean": "rimraf dist && cross-env A=1 mocha"},
            "exports": {"import": "./open.js"},
            "devDependencies": all,
        }).to_string());
        write(".gitignore", "# nyc test coverage\n.nyc_output\n");
        write(".github/workflows/a.yml", "# mark the following three lines\nmessage: 'This issue has been marked as stale, open a new one'\nrun: |\n  npx vite build\n  yarn upgrade jest-circus@^27\n");
        write("settings.json", r#"{"color": true, "concurrently": false}"#);
        write("src/a.tsx", r##"// In tests node-fetch stands in, — open the file.
import * as chai from 'chai'
import { a } from './request'
el.addEventListener('open', async (request) => { exec(`npx esbuild ${a}`) })
describe("colors", () => {})
const files = ["src/a.tsx", "three"], parser = { parser: "tsx" }
if (x.name === "debug") say(<style href='color' />)
app.setViewEngine('ejs')
const load = (await import('glob')).default, styles = [["Bulma", "bulma/css/bulma.css"]]
const name = "pug"
"##);
        let mut found: Vec<String> = unused(&root).into_iter().map(|u| u.name).collect();
        found.sort();
        let mut words = words.map(str::to_owned);
        words.sort();
        assert_eq!(found, words);
    }
}
