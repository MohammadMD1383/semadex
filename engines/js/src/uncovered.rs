//! Tests and scripts that no tsconfig.json includes. tsrs would check each alone with default
//! options. They get a config of semadex's own that is on no disk: one that extends the config
//! beside tsconfig.json that includes them, such as tsconfig.spec.json, or else tsconfig.json.
//! tsconfig.json then references it, which is how tsrs finds it.

use crate::projects::Config;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Of a config whose files are included nowhere.
const GUESSED: &str = "tsconfig.semadex.json";
/// More are not a project's tests and scripts.
const MANY: usize = 3000;

/// The configs that are on no disk.
#[derive(Default, Clone, PartialEq)]
pub struct Added {
    pub texts: BTreeMap<String, String>,
    /// What each config on the disk references more than it says.
    pub references: BTreeMap<String, Vec<String>>,
}

impl Added {
    /// Every config that is not the same in `other`.
    pub fn changes<'a>(&'a self, other: &'a Added) -> BTreeSet<&'a String> {
        let texts = self.texts.keys().chain(other.texts.keys()).filter(|k| self.texts.get(*k) != other.texts.get(*k));
        let references = self.references.keys().chain(other.references.keys());
        texts.chain(references.filter(|k| self.references.get(*k) != other.references.get(*k))).collect()
    }
}

/// Whether the options of the files in this config are only the nearest ones.
pub fn is_guessed(config: &Path) -> bool {
    config.ends_with(GUESSED)
}

/// Whether a problem is one with any options: a name, a member or a file that isn't there. Not the
/// names that test frameworks and runtimes bring along.
pub fn is_certain(problem: &Value) -> bool {
    if problem["data"]["certain"] == true {
        return true;
    }
    const GLOBALS: [&str; 21] = ["__DEV__", "__dirname", "__filename", "require", "module", "exports", "process", "Buffer", "Deno", "Bun", "expect", "vi", "jest", "beforeEach", "afterEach", "beforeAll", "afterAll", "before", "after", "assert", "cy"];
    let message = problem["message"].as_str().unwrap_or("");
    match problem["code"].as_i64() {
        Some(2304 | 2552) => !message.split('\'').nth(1).is_some_and(|n| GLOBALS.contains(&n) || crate::libraries::is_of_a_page(n)),
        Some(2305 | 2551 | 2554 | 2555 | 2614 | 2724) => true,
        // A package can be missing on purpose.
        // A bundler knows what `./App.vue` is.
        Some(2307) => message.split('\'').nth(1).filter(|n| n.starts_with('.')).is_some_and(|n| {
            let ending = Path::new(n).extension().and_then(|e| e.to_str());
            ending.is_none_or(|e| matches!(e, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"))
        }),
        Some(_) => false,
        // A warning of the engine's own.
        None => true,
    }
}

/// Whether a test reads a file as an example.
pub fn is_sample(root: &Path, file: &Path) -> bool {
    file.strip_prefix(root).unwrap_or(file).iter().filter_map(|c| c.to_str()).any(|c| matches!(c.trim_matches('_'), "fixtures" | "fixture" | "testfixtures" | "testdata"))
}

/// Leaves only what the options have no say in, and makes the rest warnings.
pub fn mark_guesses(root: &Path, file: &Path, problems: &mut Vec<Value>) {
    // What a test reads is wrong on purpose, or a part of something.
    let is_sample = is_sample(root, file);
    let code = |d: &Value| d["code"].as_i64().unwrap_or(0);
    // Without a package's types much that is right looks wrong.
    let lacks_types = problems.iter().any(|d| matches!(code(d), 2307 | 2882 | 7016) && !is_certain(d));
    problems.retain_mut(|d| {
        let serious = d["severity"] == 1;
        // Those of JavaScript with types in it start at 8000.
        if !serious || (8000..9000).contains(&code(d)) {
            return true;
        }
        if is_sample || is_certain(d) {
            return !is_sample;
        }
        // Syntax is looked at on its own. The others are about options: which modules, how strict,
        // which names there are.
        let by_options = matches!(code(d), 0..2000 | 5000..8000 | 2307 | 2393 | 2451 | 2564 | 2580..=2584 | 2591..=2593 | 2792 | 2834 | 2835 | 2882 | 2304 | 2552);
        if by_options || lacks_types {
            return false;
        }
        d["severity"] = json!(2);
        let message = d["message"].as_str().unwrap_or("");
        let (first, more) = message.split_at(message.find('\n').unwrap_or(message.len()));
        d["message"] = json!(format!("{first} (a guess: this file is in no tsconfig.json){more}"));
        true
    });
}

fn is_typescript(file: &Path) -> bool {
    let name = file.to_string_lossy();
    [".ts", ".tsx", ".mts", ".cts"].iter().any(|e| name.ends_with(e)) && !is_declarations(file)
}

fn is_declarations(file: &Path) -> bool {
    let name = crate::platform::slash(file);
    [".d.ts", ".d.mts", ".d.cts"].iter().any(|e| name.ends_with(e)) && !name.contains("/node_modules/")
}

/// Bytes of code without any config that are read as one project.
const LARGE: u64 = 40 << 20;

/// A project without any config, as most in JavaScript. tsrs would take each file for a project of
/// its own until it is open, and start all over with each one that is opened. One made up for all
/// lets it know them at once. The options are those that it has for such files.
fn whole(root: &Path, files: &mut HashMap<PathBuf, Vec<PathBuf>>, added: &mut Added) {
    let config = root.join("jsconfig.json");
    let loose: BTreeSet<PathBuf> = files.iter().filter(|(f, owners)| owners.is_empty() && !crate::projects::has_config_above(f, root)).map(|(f, _)| f.clone()).collect();
    // Without any package.json it can be anything, as a folder full of projects.
    let size = || loose.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum::<u64>();
    if loose.len() < 2 || crate::pnp::has_deno() || !root.join("package.json").is_file() || size() > LARGE {
        return;
    }
    for f in &loose {
        files.entry(f.clone()).or_default().push(config.clone());
    }
    let mut options = json!({"module": "esnext", "moduleResolution": "bundler", "target": "esnext", "jsx": "react-jsx", "allowJs": true, "allowImportingTsExtensions": true, "strict": false, "strictNullChecks": true,
        "strictFunctionTypes": true, "resolveJsonModule": true, "noEmit": true, "types": ["*"]});
    if let Some(node) = crate::node_types::folder(root) {
        options["typeRoots"] = json!([crate::platform::slash(&root.join("node_modules/@types")), crate::platform::slash(&node)]);
    }
    let loose_paths: Vec<String> = loose.iter().map(|f| crate::platform::slash(f)).collect();
    added.texts.insert(crate::platform::slash(&config), json!({"files": loose_paths, "include": [], "compilerOptions": options}).to_string());
}

/// Virtual `jsconfig.json` for `.flowconfig` projects that have no `tsconfig.json`/`jsconfig.json`.
/// Includes `[libs]` declarations, the Flow globals prelude, and `module.name_mapper` paths.
fn flow_projects(root: &Path, files: &mut HashMap<PathBuf, Vec<PathBuf>>, flow_dirs: &[PathBuf], added: &mut Added) {
    let mut dirs: Vec<&PathBuf> = flow_dirs.iter().collect();
    // Deepest `.flowconfig` directories first so nested Flow projects claim their own files.
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        if dir.join("tsconfig.json").exists() || dir.join("jsconfig.json").exists() {
            continue;
        }
        let Some(cfg) = crate::flow::config::at_dir(dir) else { continue };
        let config = dir.join("jsconfig.json");
        let mut included: BTreeSet<PathBuf> = files
            .iter()
            .filter(|(f, owners)| owners.is_empty() && f.starts_with(dir) && !cfg.is_ignored(&crate::flow::ts_to_orig_path(f)))
            .map(|(f, _)| f.clone())
            .collect();
        if included.is_empty() {
            continue;
        }
        let size: u64 = included.iter().filter_map(|f| crate::flow::ts_to_orig_path(f).metadata().ok()).map(|m| m.len()).sum();
        if size > LARGE {
            continue;
        }
        for f in &included {
            files.entry(f.clone()).or_default().push(config.clone());
        }
        for lib in cfg.lib_files() {
            included.insert(crate::flow::orig_to_ts_path(&lib));
        }
        included.insert(dir.join(crate::flow::VIRTUAL_LIB_NAME));
        let mut options = json!({
            "module": "esnext", "moduleResolution": "bundler", "target": "esnext", "jsx": "react-jsx",
            "allowJs": true, "allowImportingTsExtensions": true, "strict": false, "strictNullChecks": true,
            "strictFunctionTypes": true, "resolveJsonModule": true, "noEmit": true, "types": ["*"]
        });
        let paths = cfg.ts_paths();
        if !paths.is_empty() {
            options["paths"] = Value::Object(paths);
        }
        if let Some(node) = crate::node_types::folder(root) {
            options["typeRoots"] = json!([
                crate::platform::slash(&dir.join("node_modules/@types")),
                crate::platform::slash(&root.join("node_modules/@types")),
                crate::platform::slash(&node),
            ]);
        }
        let included_paths: Vec<String> = included.iter().map(|f| crate::platform::slash(f)).collect();
        added.texts.insert(crate::platform::slash(&config), json!({"files": included_paths, "include": [], "compilerOptions": options}).to_string());
    }
}

/// Gives the files without an owner one.
pub fn add(root: &Path, files: &mut HashMap<PathBuf, Vec<PathBuf>>, configs: &HashMap<PathBuf, Config>, flow_dirs: &[PathBuf], read: impl Fn(&Path) -> Option<Config>) -> Added {
    let mut groups: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    for (f, _) in files.iter().filter(|(f, owners)| owners.is_empty() && is_typescript(f)) {
        if let Some(c) = f.ancestors().skip(1).map(|d| d.join("tsconfig.json")).find(|c| configs.contains_key(c)) {
            groups.entry(c).or_default().insert(f.clone());
        }
    }
    let mut added = Added::default();
    flow_projects(root, files, flow_dirs, &mut added);
    whole(root, files, &mut added);
    for (main, mut rest) in groups {
        let mut own = |base: &Path, name: String, included: BTreeSet<PathBuf>, declarations: &[PathBuf], more: Value| {
            let path = main.with_file_name(name);
            for f in &included {
                files.entry(f.clone()).or_default().push(path.clone());
            }
            let all: Vec<String> = included
                .iter()
                .chain(declarations.iter().filter(|d| is_declarations(d)))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|p| crate::platform::slash(p))
                .collect();
            let main_slash = crate::platform::slash(&main);
            let root_dir = if crate::platform::has_drive_prefix(&main_slash) { &main_slash[..3] } else { "/" };
            let mut text = json!({"extends": crate::platform::slash(base), "files": all, "include": [], "exclude": [], "compilerOptions": {"composite": false, "noEmit": true, "rootDir": root_dir}});
            if let Some(more) = more.as_object() {
                text["compilerOptions"].as_object_mut().expect("just made").extend(more.clone());
            }
            let path = crate::platform::slash(&path);
            added.texts.insert(path.clone(), text.to_string());
            added.references.entry(main_slash).or_default().push(path);
        };
        for beside in beside(&main).into_iter().filter(|b| !configs.contains_key(b)) {
            if rest.is_empty() {
                break;
            }
            let Some(config) = read(&beside) else { continue };
            let included: BTreeSet<PathBuf> = config.files.iter().filter(|f| rest.contains(*f)).cloned().collect();
            if !included.is_empty() {
                rest.retain(|f| !included.contains(f));
                let name = beside.file_name().unwrap_or_default().to_string_lossy().replacen("tsconfig", "tsconfig.semadex", 1);
                own(&beside, name, included, &config.files, json!({}));
            }
        }
        if !rest.is_empty() && rest.len() <= MANY {
            // One that only references others says nothing about how files are written.
            let referenced = configs[&main].references.iter().filter(|_| configs[&main].files.is_empty()).filter(|r| r.parent() == main.parent());
            let base = referenced.max_by_key(|r| configs.get(*r).map_or(0, |c| c.files.len())).unwrap_or(&main);
            let Some(config) = configs.get(base) else { continue };
            let types: BTreeSet<&str> = config.types.iter().map(String::as_str).chain(["*"]).collect();
            own(base, GUESSED.to_owned(), rest, &config.files, json!({"types": types}));
        }
    }
    added
}

/// The other configs in the folder of `main`, those for tests first. Without those that only hold
/// options for others.
fn beside(main: &Path) -> Vec<PathBuf> {
    let entries = main.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten();
    let names = entries.filter_map(|e| e.file_name().into_string().ok());
    let mut names: Vec<String> = names
        .filter(|n| n.starts_with("tsconfig.") && n.ends_with(".json") && n != "tsconfig.json")
        .filter(|n| !["base", "common", "shared", "options"].iter().any(|w| n.contains(w)))
        .collect();
    names.sort_by_key(|n| (!["spec", "test"].iter().any(|w| n.contains(w)), n.clone()));
    names.into_iter().map(|n| main.with_file_name(n)).collect()
}
