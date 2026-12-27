//! semadex: tries a change on a copy of the project, so that a refactoring is refused instead of
//! leaving code that no longer compiles.

use std::sync::Arc;

use base_db::{Db, FileEntry, FileKind, SourceFile};
use ide_db::{RootDatabase, TextEdit};
use ide_diagnostics::{Diagnostic, DiagnosticCode, DiagnosticsConfig, Severity};
use rustc_hash::{FxHashMap, FxHashSet};
use salsa::Setter;
use syntax::{TextRange, TextSize};

use crate::{assists, rename::SourceChange, FileId, FileRange};

/// A copy of the project whose files can be changed. It shares the texts and the libraries with
/// the project and computes everything else when it is asked for.
pub(crate) struct Trial {
    db: RootDatabase,
}

impl Trial {
    pub(crate) fn new(original: &dyn Db) -> Trial {
        let mut db = RootDatabase::new();
        let from = base_db::workspace(original);
        let copied = Trial::copied_files(original, &db);
        let into = base_db::workspace(&db);
        into.set_files(&mut db).to(Arc::new(copied));
        let project = from.project(original).clone();
        into.set_project(&mut db).to(project);
        let platforms = from.platforms(original).clone();
        into.set_platforms(&mut db).to(platforms);
        let class_paths = from.class_paths(original).clone();
        into.set_class_paths(&mut db).to(class_paths);
        let resources = from.resources(original).clone();
        into.set_resources(&mut db).to(resources);
        let lombok = from.lombok_configs(original).clone();
        into.set_lombok_configs(&mut db).to(lombok);
        Trial { db }
    }

    fn copied_files(original: &dyn Db, db: &RootDatabase) -> base_db::FileSet {
        let mut files = base_db::FileSet::default();
        for (file_id, entry) in base_db::workspace(original).files(original).iter() {
            if matches!(entry.kind, FileKind::Library { .. }) {
                continue;
            }
            let source = SourceFile::new(
                db,
                file_id,
                entry.source.text(original).clone(),
                entry.source.name(original).clone(),
                entry.source.dir(original).clone(),
            );
            let kind = entry.kind;
            files.insert(file_id, FileEntry { source, kind });
        }
        files
    }

    pub(crate) fn db(&self) -> &RootDatabase {
        &self.db
    }

    pub(crate) fn set_text(&mut self, file_id: FileId, text: &str) {
        if let Some(file) = base_db::source_file(&self.db, file_id) {
            if **file.text(&self.db) != *text {
                file.set_text(&mut self.db).to(Arc::from(text));
            }
        }
    }

    /// A new file in the folder of another one. Gives its id.
    fn create(&mut self, beside: FileId, name: &str, text: &str) -> Option<FileId> {
        let workspace = base_db::workspace(&self.db);
        let mut files = workspace.files(&self.db).clone();
        let entry = files.get(beside)?;
        let highest = files.iter().map(|(id, _)| id.0).max()?;
        let file_id = FileId(highest + 1);
        let path = moved(entry.source.dir(&self.db), name);
        let source = SourceFile::new(
            &self.db,
            file_id,
            Arc::from(text),
            base_db::file_stem(&path),
            base_db::file_dir(&path),
        );
        let kind = entry.kind;
        Arc::make_mut(&mut files).insert(file_id, FileEntry { source, kind });
        workspace.set_files(&mut self.db).to(files);
        Some(file_id)
    }

    fn apply(&mut self, change: &SourceChange) -> Vec<FileId> {
        let mut touched = Vec::new();
        for (file_id, edits) in &change.edits {
            let Some(file) = base_db::source_file(&self.db, *file_id) else {
                continue;
            };
            let text = with_edits(file.text(&self.db), edits);
            self.set_text(*file_id, &text);
            touched.push(*file_id);
        }
        for (file_id, to) in &change.file_renames {
            let Some(file) = base_db::source_file(&self.db, *file_id) else {
                continue;
            };
            let path = moved(file.dir(&self.db), to);
            file.set_name(&mut self.db).to(base_db::file_stem(&path));
            file.set_dir(&mut self.db).to(base_db::file_dir(&path));
            touched.push(*file_id);
        }
        for (beside, name, text) in &change.file_creates {
            touched.extend(self.create(*beside, name, text));
        }
        touched
    }
}

/// `../b/C.java` from `/src/a` is `/src/b/C.java`.
fn moved(dir: &str, to: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').collect();
    for part in to.split('/') {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

pub(crate) fn with_edits(text: &str, edits: &[TextEdit]) -> String {
    let mut text = text.to_owned();
    for edit in edits.iter().rev() {
        let range = usize::from(edit.range.start())..usize::from(edit.range.end());
        text.replace_range(range, &edit.new_text);
    }
    text
}

fn errors(db: &dyn Db, file_id: FileId) -> Vec<Diagnostic> {
    let Some(file) = base_db::source_file(db, file_id) else {
        return Vec::new();
    };
    let mut found = ide_diagnostics::diagnostics(db, file, &DiagnosticsConfig::default());
    found.retain(|it| it.severity == Severity::Error);
    found
}

/// Refuses a change after which the files it changes, or those in `uses`, have errors that they
/// didn't have before. What `is_meant` to come up is left to who asked for the change.
pub(crate) fn refuse_broken(
    db: &dyn Db,
    change: &SourceChange,
    uses: impl IntoIterator<Item = FileId>,
    is_meant: impl Fn(DiagnosticCode) -> bool,
) -> Result<(), String> {
    let mut trial = Trial::new(db);
    let mut files: FxHashSet<FileId> = trial.apply(change).into_iter().collect();
    files.extend(uses);
    let mut files: Vec<FileId> = files.into_iter().collect();
    files.sort();
    let mut told = Vec::new();
    for file_id in files {
        let mut known: FxHashMap<_, usize> = FxHashMap::default();
        for error in errors(db, file_id) {
            *known.entry((error.code, error.message)).or_default() += 1;
        }
        for error in errors(&trial.db, file_id) {
            if is_meant(error.code) {
                continue;
            }
            let before = known
                .entry((error.code, error.message.clone()))
                .or_default();
            if *before > 0 {
                *before -= 1;
                continue;
            }
            told.push(described(trial.db(), file_id, &error));
        }
    }
    if told.is_empty() {
        return Ok(());
    }
    let more = told.len().saturating_sub(3);
    told.truncate(3);
    let mut reason = format!("it would leave errors: {}", told.join("; "));
    if more > 0 {
        reason.push_str(&format!("; and {more} more"));
    }
    Err(reason)
}

/// `Cart.java:12: Cannot resolve symbol …`, in the text that the database has.
pub(crate) fn described(db: &dyn Db, file_id: FileId, error: &Diagnostic) -> String {
    let Some(file) = base_db::source_file(db, file_id) else {
        return error.message.clone();
    };
    let before = &file.text(db)[..usize::from(error.range.start())];
    let line = before.matches('\n').count() + 1;
    format!("{}.java:{line}: {}", file.name(db), error.message)
}

/// A change that is worked out by trying: what is still wrong in the copy says what to do next.
pub(crate) struct Draft<'a> {
    db: &'a dyn Db,
    pub(crate) trial: Trial,
    edits: FxHashMap<FileId, Vec<TextEdit>>,
    /// The files that the change can break, with the problems that they had before.
    files: FxHashMap<FileId, FxHashMap<(DiagnosticCode, String), usize>>,
    /// The full names of the classes that the change names.
    imports: FxHashMap<String, String>,
}

/// The errors that a type can lead to, and calls that compile and never do what they say.
fn problems(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let mut found = ide_diagnostics::diagnostics(db, file, &DiagnosticsConfig::default());
    found.retain(|it| {
        it.severity == Severity::Error
            || matches!(
                it.code,
                DiagnosticCode::SuspiciousCall | DiagnosticCode::NumberEquality
            )
    });
    found
}

impl<'a> Draft<'a> {
    pub(crate) fn new(db: &'a dyn Db, imports: FxHashMap<String, String>) -> Draft<'a> {
        Draft {
            db,
            trial: Trial::new(db),
            edits: FxHashMap::default(),
            files: FxHashMap::default(),
            imports,
        }
    }

    pub(crate) fn into_change(self) -> SourceChange {
        let mut edits: Vec<(FileId, Vec<TextEdit>)> = self.edits.into_iter().collect();
        edits.sort_by_key(|(file_id, _)| *file_id);
        SourceChange {
            edits,
            ..SourceChange::default()
        }
    }

    fn text(&self, file_id: FileId) -> Result<&str, String> {
        let file = base_db::source_file(self.db, file_id);
        let file = file.ok_or("it is declared in a library")?;
        Ok(file.text(self.db))
    }

    /// A place of the copy in the project as it is, unless it is inside of something new.
    pub(crate) fn original(&self, file_id: FileId, offset: TextSize) -> Option<TextSize> {
        let mut shift = 0i64;
        for edit in self.edits.get(&file_id).into_iter().flatten() {
            let start = i64::from(u32::from(edit.range.start())) + shift;
            let end = start + edit.new_text.len() as i64;
            let at = i64::from(u32::from(offset));
            if at < start {
                break;
            }
            if at < end {
                return None;
            }
            shift += edit.new_text.len() as i64 - i64::from(u32::from(edit.range.len()));
        }
        TextSize::try_from((i64::from(u32::from(offset)) - shift) as usize).ok()
    }

    pub(crate) fn edit(&mut self, file_id: FileId, edit: TextEdit) -> Result<(), String> {
        let edits = self.edits.entry(file_id).or_default();
        let at = edits.partition_point(|it| it.range.start() < edit.range.start());
        edits.insert(at, edit);
        let edits = edits.clone();
        let text = with_edits(self.text(file_id)?, &edits);
        self.trial.set_text(file_id, &text);
        Ok(())
    }

    pub(crate) fn watch(&mut self, file_id: FileId) {
        if self.files.contains_key(&file_id) {
            return;
        }
        let mut known: FxHashMap<_, usize> = FxHashMap::default();
        if let Some(file) = base_db::source_file(self.db, file_id) {
            for problem in problems(self.db, file) {
                *known.entry((problem.code, problem.message)).or_default() += 1;
            }
        }
        self.files.insert(file_id, known);
    }

    /// The problems that the files didn't have before.
    pub(crate) fn new_problems(&self) -> Vec<(FileId, Diagnostic)> {
        let mut files: Vec<_> = self.files.iter().collect();
        files.sort_by_key(|(file_id, _)| **file_id);
        let mut new = Vec::new();
        for (file_id, known) in files {
            let Some(file) = base_db::source_file(self.trial.db(), *file_id) else {
                continue;
            };
            let mut known = known.clone();
            for problem in problems(self.trial.db(), file) {
                let key = (problem.code, problem.message.clone());
                match known.get_mut(&key).filter(|count| **count > 0) {
                    Some(count) => *count -= 1,
                    None => new.push((*file_id, problem)),
                }
            }
        }
        new
    }

    pub(crate) fn import(&mut self, file_id: FileId, range: TextRange) -> Result<bool, String> {
        let db = self.trial.db();
        let file = base_db::source_file(db, file_id).ok_or("the file is gone")?;
        let name = file.text(db)[usize::from(range.start())..usize::from(range.end())].to_owned();
        let all = assists::assists(db, FileRange { file_id, range });
        let all = all.into_iter().filter(|it| it.id == "add_import");
        let offers: Vec<(String, TextEdit)> = all
            .filter_map(|it| {
                let edit = it.change.edits.first()?.1.first()?.clone();
                let full = edit.new_text.split_once("import ")?.1;
                Some((full.split(';').next()?.to_owned(), edit))
            })
            .collect();
        let wanted = self.imports.get(&name);
        let in_java = |full: &str| full.starts_with("java.");
        let several = offers.iter().filter(|(full, _)| in_java(full)).count() != 1;
        let chosen = offers.iter().find(|(full, _)| match wanted {
            Some(wanted) => full == wanted,
            None => offers.len() == 1 || (!several && in_java(full)),
        });
        let Some((full, edit)) = chosen.cloned() else {
            if offers.is_empty() {
                return Ok(false);
            }
            let names: Vec<&str> = offers.iter().map(|(full, _)| full.as_str()).collect();
            return Err(format!("say which `{name}`: {}", names.join(", ")));
        };
        let at = self.original(file_id, edit.range.start());
        let at = at.ok_or("there is no place for an import")?;
        self.imports.insert(name, full);
        self.edit(file_id, TextEdit::insert(at, edit.new_text))?;
        Ok(true)
    }
}
