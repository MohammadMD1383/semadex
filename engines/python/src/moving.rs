//! What has to change when files or folders move or get another name.

use crate::cycles;
use crate::imports::{self, Moved, ProjectFiles, Source, in_text, last, parent};
use crate::{packages, text};
use ruff_db::files::{File, system_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_text_size::TextRange;
use rustc_hash::{FxHashSet};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use ty_module_resolver::{package_around, ModuleResolveMode, search_paths};
use ty_project::{Db as _, ProjectDatabase, SemanticDb as _};

/// Files outside Python that name modules.
const SETTINGS: &[&str] = &[
    "pyproject.toml", "setup.cfg", "tox.ini", "pytest.ini", "mypy.ini", ".mypy.ini", "pyrightconfig.json", "ruff.toml", ".ruff.toml", "Procfile",
    "Dockerfile", ".coveragerc", "docker-compose.yml", "alembic.ini", "noxfile.py", "MANIFEST.in",
];

/// Changes to files, by path, and files that are new.
#[derive(Default)]
pub struct Change {
    pub edits: BTreeMap<SystemPathBuf, (File, imports::Edits)>,
    pub created: BTreeMap<SystemPathBuf, String>,
}

impl Change {
    /// Takes the edits of one file out.
    pub fn take(&mut self, file: File) -> imports::Edits {
        let path = self.edits.iter().find(|(_, (f, _))| *f == file).map(|(p, _)| p.clone());
        path.and_then(|p| self.edits.remove(&p)).map(|(_, e)| e).unwrap_or_default()
    }

    pub fn add(&mut self, db: &ProjectDatabase, file: File, edits: imports::Edits) {
        if let Some(path) = text::disk_path(db, file)
            && !edits.is_empty()
        {
            let all = &mut self.edits.entry(path.to_path_buf()).or_insert((file, vec![])).1;
            // Two projects can say the same about a file.
            for e in edits {
                if !all.contains(&e) {
                    all.push(e);
                }
            }
            all.sort_by_key(|(r, _)| (r.start(), r.end()));
        }
    }

    pub fn into_edit(self, db: &ProjectDatabase) -> Value {
        let mut all: Vec<Value> = Vec::new();
        for (path, content) in &self.created {
            let uri = text::uri_of(path);
            all.push(json!({"kind": "create", "uri": uri}));
            if !content.is_empty() {
                let start = json!({"line": 0, "character": 0});
                all.push(json!({"textDocument": {"uri": uri, "version": null}, "edits": [{"range": {"start": start, "end": start}, "newText": content}]}));
            }
        }
        for (path, (file, edits)) in self.edits {
            let edits = text::replace_parts(db, file, &edits);
            all.push(json!({"textDocument": {"uri": text::uri_of(&path), "version": null}, "edits": edits}));
        }
        if all.is_empty() { Value::Null } else { json!({"documentChanges": all}) }
    }
}

pub fn is_python(p: &SystemPath) -> bool {
    matches!(p.extension(), Some("py" | "pyi"))
}

pub fn is_init(p: &SystemPath) -> bool {
    p.file_stem() == Some("__init__")
}

/// The folders that imports start from, the innermost first.
pub fn roots(db: &ProjectDatabase, file: File) -> Vec<SystemPathBuf> {
    let environment = db.program_file(file).resolver_environment(db);
    let all = search_paths(db, environment, ModuleResolveMode::Typing);
    let mut roots: Vec<SystemPathBuf> = all.filter(|p| p.is_first_party()).filter_map(|p| Some(p.as_system_path()?.to_path_buf())).collect();
    // An example of its own, which only its own files import from.
    let own = text::disk_path(db, file).and_then(package_around);
    roots.extend(own.into_iter().flat_map(|p| &p.roots).filter_map(|p| Some(p.as_system_path()?.to_path_buf())));
    roots.sort_by_key(|p| std::cmp::Reverse(p.as_str().len()));
    roots.dedup();
    roots
}

/// The name that a file or folder is imported by. None where Python can't import it by a name.
pub fn module_at(roots: &[SystemPathBuf], path: &SystemPath) -> Option<String> {
    let root = roots.iter().find(|r| path.starts_with(r))?;
    let mut parts: Vec<&str> = path.strip_prefix(root).ok()?.components().map(|c| c.as_str()).collect();
    if is_python(path) {
        parts.pop();
        if !is_init(path) {
            parts.push(path.file_stem()?);
        }
    }
    let is_name = |p: &str| !p.is_empty() && !p.starts_with(|c: char| c.is_ascii_digit()) && p.chars().all(|c| c == '_' || c.is_alphanumeric());
    (!parts.is_empty() && parts.iter().all(|p| is_name(p))).then(|| parts.join("."))
}

/// `workspace/willRenameFiles`: every import and every use of what moves, in code and settings.
pub fn files(projects: &[ProjectDatabase], params: &Value) -> Result<Value, String> {
    let mut pairs: Vec<(SystemPathBuf, SystemPathBuf)> = Vec::new();
    for f in params["files"].as_array().into_iter().flatten() {
        let path = |k: &str| f[k].as_str().and_then(text::path_of).ok_or_else(|| format!("{} is not a path", f[k]));
        pairs.push((path("oldUri")?, path("newUri")?));
    }
    let mut change = Change::default();
    for db in projects {
        in_project(db, &pairs, &mut change)?;
    }
    Ok(match projects.first() {
        Some(db) => change.into_edit(db),
        None => Value::Null,
    })
}

fn in_project(db: &ProjectDatabase, pairs: &[(SystemPathBuf, SystemPathBuf)], change: &mut Change) -> Result<(), String> {
    let after = |p: &SystemPath| pairs.iter().find_map(|(old, new)| p.strip_prefix(old).ok().map(|rest| if rest.as_str().is_empty() { new.clone() } else { new.join(rest) }));
    // The projects of a repository call the same file by different names: `flaskr.db` in
    // `examples/tutorial` and its tests, `examples.tutorial.flaskr.db` elsewhere.
    let mut projects: BTreeMap<&SystemPath, (Vec<SystemPathBuf>, Vec<File>)> = BTreeMap::new();
    let mut leaves: Vec<SystemPathBuf> = Vec::new();
    for file in db.project_files() {
        projects.entry(packages::home(db, file)).or_insert_with(|| (roots(db, file), Vec::new())).1.push(file);
        leaves.extend(text::disk_path(db, file).filter(|p| after(p).is_some()).map(SystemPath::to_path_buf));
    }
    let roots_at = |p: &SystemPath| {
        let around = projects.iter().filter(|(home, _)| p.starts_with(home)).max_by_key(|(home, _)| home.as_str().len());
        around.or(projects.iter().next()).map_or(&[][..], |(_, (roots, _))| roots.as_slice())
    };
    for (home, (roots, files)) in &projects {
        let mut unnamed: Vec<(String, SystemPathBuf)> = Vec::new();
        let moved = names_of(roots, home, &leaves, pairs, &after, &mut unnamed);
        let found: Vec<Result<(File, imports::Edits), String>> = imports::in_each(db, files.clone(), |db, file| {
            let Some(path) = text::disk_path(db, file) else { return Ok((file, vec![])) };
            let new = after(path).unwrap_or_else(|| path.to_path_buf());
            if *new == *path && !imports::concerns(source_text(db, file).as_str(), &moved) && unnamed.is_empty() {
                return Ok((file, vec![]));
            }
            if let Some((module, to)) = unnamed.iter().find(|(m, _)| imports_module(db, file, m)) {
                let place = path.as_str();
                return Err(format!("{place} imports `{module}`, and Python can't import {to} by a name"));
            }
            let name = |p: &SystemPath| module_at(roots, p).unwrap_or_else(|| p.file_stem().unwrap_or("").to_string());
            let s = Source::new(db, file);
            let edits = salsa::attach(db, || imports::rewrite(&s, &moved, &name(path), &name(&new), is_init(path), is_init(&new)))?;
            Ok((file, edits))
        });
        for f in found {
            let (file, edits) = f?;
            change.add(db, file, edits);
        }
    }
    let after_all = |p: &SystemPath| module_at(roots_at(p), &after(p).unwrap_or_else(|| p.to_path_buf()));
    if let Some(why) = cycles::new_failure(db, change, &|p| module_at(roots_at(p), p), &after_all) {
        return Err(why);
    }
    let own = pairs.first().map_or(&[][..], |(old, _)| roots_at(old));
    settings(db, &names_of(own, db.project().root(db), &leaves, pairs, &after, &mut Vec::new()), pairs, change);
    packages(pairs, own, change);
    Ok(())
}

/// The old and new names of modules, and those that can't be imported where they go.
fn names_of(roots: &[SystemPathBuf], home: &SystemPath, leaves: &[SystemPathBuf], pairs: &[(SystemPathBuf, SystemPathBuf)], after: &dyn Fn(&SystemPath) -> Option<SystemPathBuf>, unnamed: &mut Vec<(String, SystemPathBuf)>) -> Moved {
    let mut moved = Moved::default();
    let mut note = |old: &SystemPath| {
        let Some(new) = after(old) else { return };
        // `tests.helper` of another project isn't the one that is meant here.
        let is_hidden = |name: &str| !old.starts_with(home) && roots.iter().filter(|r| r.starts_with(home)).any(|r| {
            let own = r.join(name.replace('.', "/"));
            own.as_std_path().is_dir() || own.with_extension("py").as_std_path().is_file()
        });
        if module_at(roots, old).is_none_or(|name| is_hidden(&name)) {
            return;
        }
        match (module_at(roots, old), module_at(roots, &new)) {
            (Some(a), Some(b)) if a != b => _ = moved.modules.insert(a, b),
            (Some(a), None) => unnamed.push((a, new)),
            _ => {}
        }
    };
    for path in leaves {
        note(path);
        // Folders are packages too, with or without `__init__.py`.
        path.ancestors().skip(1).take_while(|p| pairs.iter().any(|(old, _)| p.starts_with(old))).for_each(&mut note);
    }
    moved
}

fn imports_module(db: &ProjectDatabase, file: File, module: &str) -> bool {
    let source = source_text(db, file);
    source.as_str().contains(last(module)) && source.as_str().lines().any(|l| {
        let l = l.trim_start();
        let is_it = |m: &str| m == module || m.starts_with(&format!("{module}."));
        l.strip_prefix("import ").is_some_and(|r| r.split(',').any(|m| is_it(m.split_whitespace().next().unwrap_or(""))))
            || l.strip_prefix("from ").and_then(|r| r.split_once(" import ")).is_some_and(|(m, names)| {
                is_it(m.trim()) || m.trim() == parent(module) && names.split(',').any(|n| n.split_whitespace().next() == Some(last(module)))
            })
    })
}

/// Full names, and paths of what moves, in the project's settings.
pub fn settings(db: &ProjectDatabase, moved: &Moved, pairs: &[(SystemPathBuf, SystemPathBuf)], change: &mut Change) {
    let root = db.project().root(db);
    let settings = SETTINGS.iter().filter_map(|name| system_path_to_file(db, root.join(name)).ok());
    // What old versions had stays in their history.
    let documentation = crate::docs::files(db).into_iter().filter(|(_, is_history)| !is_history).map(|(f, _)| f);
    for file in settings.chain(documentation) {
        let source = source_text(db, file);
        let mut found = in_text(source.as_str(), moved);
        // From the root, and from the project that it is in: `flaskr/db.py` in the tutorial of Flask.
        let home = |p: &SystemPath| package_around(p).map_or(root, |p| &p.folder);
        let slash = |p: &SystemPath| if cfg!(windows) { p.as_str().replace('\\', "/") } else { p.as_str().to_owned() };
        let from = |(old, new): &(SystemPathBuf, SystemPathBuf), base: &SystemPath| Some((slash(old.strip_prefix(base).ok()?), slash(new.strip_prefix(base).ok()?)));
        let mut paths: Vec<_> = pairs.iter().flat_map(|p| [from(p, root), from(p, home(&p.0))]).flatten().collect();
        paths.dedup();
        for (old, new) in &paths {
            for (at, _) in source.as_str().match_indices(old.as_str()) {
                let is_part = |c: char| c.is_alphanumeric() || "_-./".contains(c);
                let (before, end) = (source.as_str()[..at].chars().next_back(), at + old.len());
                let after = source.as_str()[end..].chars().next();
                // `cart` alone is a word, not a path.
                let is_path = old.contains('/') || old.contains('.');
                if is_path && before.is_none_or(|c| !is_part(c) || source.as_str()[..at].ends_with("./")) && after.is_none_or(|c| !is_part(c) || c == '/') {
                    found.push((at..end, new.clone()));
                }
            }
        }
        let edits = found.into_iter().map(|(r, t)| (TextRange::new(text::size(r.start), text::size(r.end)), t)).collect();
        change.add(db, file, edits);
    }
}

/// `__init__.py` in folders that are new, where the package that it comes from has one.
pub fn packages(pairs: &[(SystemPathBuf, SystemPathBuf)], roots: &[SystemPathBuf], change: &mut Change) {
    let targets: FxHashSet<&SystemPath> = pairs.iter().map(|(_, new)| new.as_path()).collect();
    for (old, new) in pairs {
        let has_init = old.parent().is_some_and(|p| p.join("__init__.py").as_std_path().is_file());
        // A module that becomes a package brings its own.
        if !has_init || is_init(new) || !(is_python(old) || old.as_std_path().is_dir()) {
            continue;
        }
        for folder in new.ancestors().skip(1).take_while(|p| roots.iter().all(|r| *p != r.as_path()) && !p.as_std_path().exists()) {
            let init = folder.join("__init__.py");
            if !targets.contains(init.as_path()) {
                change.created.insert(init, String::new());
            }
        }
    }
}

