//! semadex: what can no longer see what once files have moved to other source roots: from tests
//! to the main code, or to another module.

use std::path::{Path, PathBuf};

use base_db::{Db, DependencyTarget, FileId, FileKind, ModuleId, ProjectGraph, SourceRootKind};
use hir::{Definition, Semantics};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{ast, AstNode};

use crate::LostVisibility;

/// What is compiled together: a module, and whether it's its tests.
type Unit = (ModuleId, bool);

/// The package that a file has at `path`, by the source root there.
pub(crate) fn package_at(db: &dyn Db, path: &Path) -> Option<String> {
    let project = base_db::workspace(db).project(db);
    let (_, root) = project.source_root_of(path)?;
    let relative = path.parent()?.strip_prefix(&root.path).ok()?;
    let mut segments = Vec::new();
    for component in relative.components() {
        let segment = component.as_os_str().to_str()?;
        segments.push(segment);
    }
    let package = segments.join(".");
    crate::move_class::valid_package(&package).then_some(package)
}

fn unit_of(db: &dyn Db, file: FileId) -> Option<Unit> {
    match base_db::file_entry(db, file)?.kind {
        FileKind::Workspace {
            module: Some(module),
            root,
        } => Some((module, root == SourceRootKind::Test)),
        _ => None,
    }
}

fn sees(project: &ProjectGraph, from: Unit, to: Unit) -> bool {
    if from.0 == to.0 {
        return from.1 || !to.1;
    }
    let mut known = FxHashSet::default();
    let mut open = vec![from.0];
    while let Some(module) = open.pop() {
        for dependency in &project.module(module).dependencies {
            let next = match dependency.target {
                DependencyTarget::Module(it) if it == to.0 && !to.1 => return true,
                DependencyTarget::ModuleTests(it) if it == to.0 => return true,
                DependencyTarget::Module(it) | DependencyTarget::ModuleTests(it) => it,
                DependencyTarget::Library(_) => continue,
            };
            if known.insert(next) {
                open.push(next);
            }
        }
    }
    false
}

/// The uses that break when each file goes to the path named with it.
pub(crate) fn out_of_sight(db: &dyn Db, moves: &[(FileId, PathBuf)]) -> Vec<LostVisibility> {
    let project = base_db::workspace(db).project(db);
    let mut new_unit: FxHashMap<FileId, Unit> = FxHashMap::default();
    for (file, path) in moves {
        if let Some((module, root)) = project.source_root_of(path) {
            new_unit.insert(*file, (module, root.kind == SourceRootKind::Test));
        }
    }
    let unit = |file: FileId| new_unit.get(&file).copied().or_else(|| unit_of(db, file));
    let sema = Semantics::new(db);
    let mut lost = FxHashSet::default();
    for (&id, &to) in &new_unit {
        if unit_of(db, id).is_none_or(|it| it == to) {
            continue;
        }
        let Some(file) = base_db::source_file(db, id) else {
            continue;
        };
        // What it uses of others.
        let root = base_db::parse(db, file).syntax_node();
        for name in root.descendants().filter_map(ast::NameRef::cast) {
            let Some(definition @ Definition::Class(_)) = sema.classify_name_ref(file, &name)
            else {
                continue;
            };
            let source = definition.source(db).map(|it| it.file.file_id(db));
            let there = source.filter(|it| *it != id).and_then(unit);
            if there.is_some_and(|there| !sees(project, to, there)) {
                lost.insert(LostVisibility {
                    file: id,
                    offset: name.syntax().text_range().start(),
                    name: name.text().to_string(),
                    package: None,
                });
            }
        }
        // What others use of it.
        for declaration in root.descendants().filter_map(ast::TypeDecl::cast) {
            let Some(class) = sema.class_of_decl(file, &declaration) else {
                continue;
            };
            let definition = Definition::Class(class);
            for user in ide_db::search::find_references(db, &definition) {
                let from = unit(user.file_id).filter(|_| user.file_id != id);
                if from.is_some_and(|from| !sees(project, from, to)) {
                    lost.insert(LostVisibility {
                        file: user.file_id,
                        offset: user.range.start(),
                        name: definition
                            .name(db)
                            .map(|it| it.to_string())
                            .unwrap_or_default(),
                        package: None,
                    });
                }
            }
        }
    }
    let mut lost: Vec<_> = lost.into_iter().collect();
    lost.sort();
    lost
}
