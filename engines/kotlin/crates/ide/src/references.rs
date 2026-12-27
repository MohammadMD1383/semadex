//! `textDocument/references` and `textDocument/rename`: every place a name
//! means the same declaration (or local) — found by searching the files
//! that spell the name and asking, at each occurrence, what it means.

use hir::{FileId, ItemKind, ItemLocation, Language, LocalKind, RootDatabase, SourceDatabase};
use rayon::prelude::*;
use syntax::{SyntaxNode, TextRange};

use crate::diagnostics::TextEdit;
use crate::goto_definition::{NameTarget, name_at};
use crate::implicit_uses::implicit_uses;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct FileRange {
    pub file: FileId,
    pub range: TextRange,
}

/// Edits across files.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct SourceChange {
    pub edits: Vec<(FileId, Vec<TextEdit>)>,
    /// semadex: new files with their text.
    pub created: Vec<(std::path::PathBuf, String)>,
}

/// Why a rename can't happen.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RenameError {
    NothingToRename,
    /// A library's or a Java declaration: not ours to change.
    ReadOnly,
    /// semadex: it overrides, or is overridden by, a member of this library class.
    OfALibrary(String),
    InvalidName(String),
    /// semadex: what calls it by a sign (`a + b`) needs the name: the function, and one such
    /// line.
    CalledBySign {
        name: String,
        line: String,
    },
    /// semadex: this line may use it: what has the name there isn't known.
    MayBeUsed(String),
}

impl std::fmt::Display for RenameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenameError::NothingToRename => formatter.write_str("No symbol to rename here"),
            RenameError::ReadOnly => {
                formatter.write_str("Only Kotlin declarations in the workspace can be renamed")
            }
            RenameError::OfALibrary(class) => write!(
                formatter,
                "This overrides a member of `{class}` in a library, which can't be renamed"
            ),
            RenameError::InvalidName(name) => {
                write!(formatter, "`{name}` isn't a valid Kotlin name")
            }
            RenameError::MayBeUsed(line) => write!(
                formatter,
                "This may be used in `{line}` too, where what is before the name has a type that isn't known"
            ),
            RenameError::CalledBySign { name, line } => write!(
                formatter,
                "`{name}` can't have another name: it is called without it, as in `{line}`"
            ),
        }
    }
}

/// What the name at a position refers to, as something to compare others
/// with.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Target {
    Local {
        file: FileId,
        declared: TextRange,
        /// `it` and `field` aren't declared in the source: no declaration
        /// to list, nothing to rename; a local class's uses as a type
        /// aren't recorded: nothing to rename either.
        kind: LocalKind,
    },
    Declarations(Vec<ItemLocation>),
}

impl Target {
    /// semadex: as [`Self::at`], also what `this@Outer` and `return@function` name.
    fn of_label_or_at(
        db: &RootDatabase,
        file: FileId,
        offset: usize,
    ) -> Option<(Target, TextRange)> {
        match crate::labels::of(db, file, offset) {
            Some((range, named)) => {
                let (target, _) = Target::at(db, file, named)?;
                Some((target, range))
            }
            None => Target::at(db, file, offset),
        }
    }

    fn at(db: &RootDatabase, file: FileId, offset: usize) -> Option<(Target, TextRange)> {
        let name = name_at(db, file, offset)?;
        // semadex: the name of a member of `object : Base { … }` itself.
        if let Some(overridden) = overridden_at(db, file, name.range) {
            return Some((Target::Declarations(overridden), name.range));
        }
        let target = match name.target {
            // semadex: a named argument is a use of a parameter in another file.
            NameTarget::Local { file, local } => Target::Local {
                file: file.file_id(db),
                declared: local.name_range,
                kind: local.kind,
            },
            NameTarget::Declarations(declarations) if declarations.is_empty() => {
                Target::Declarations(member_of_object_around(db, file, name.range)?)
            }
            NameTarget::Declarations(declarations) => Target::Declarations(declarations),
        };
        Some((target.overridden_by_local(db), name.range))
    }

    /// semadex: a member of `object : Base { … }` as the one of `Base`.
    fn overridden_by_local(self, db: &RootDatabase) -> Target {
        let Target::Local { file, declared, .. } = &self else {
            return self;
        };
        let overridden = overridden_at(db, *file, *declared);
        overridden.map_or(self, Target::Declarations)
    }

    /// The target with the `expect` or `actual` declarations its
    /// declarations pair with: one declaration on every platform.
    fn with_counterparts(self, db: &RootDatabase) -> Target {
        self.expanded(|declaration| hir::expect_actual_family(db, declaration))
    }

    /// The target with its counterparts and every member its members
    /// override or are overridden by: what renaming one renames.
    fn with_overrides(self, db: &RootDatabase) -> Target {
        // semadex: what overrides a member of a class with an `actual` for
        // each platform goes with that of all the others.
        let mut target = self;
        loop {
            let before = target.clone();
            target = target
                .with_counterparts(db)
                .expanded(|declaration| hir::override_family(db, declaration));
            if target.has_as_many_as(&before) {
                return target;
            }
        }
    }

    fn is_constructor(&self, db: &RootDatabase) -> bool {
        matches!(self, Target::Declarations(declarations) if declarations.iter().any(|it| {
            hir::item_tree(db, it.container).item(it.item).kind == ItemKind::Constructor
        }))
    }

    fn has_as_many_as(&self, other: &Target) -> bool {
        match (self, other) {
            (Target::Declarations(ours), Target::Declarations(theirs)) => {
                ours.len() == theirs.len()
            }
            _ => true,
        }
    }

    fn expanded(self, family_of: impl Fn(ItemLocation) -> Vec<ItemLocation>) -> Target {
        match self {
            Target::Declarations(declarations) => {
                let mut family: Vec<ItemLocation> = Vec::new();
                for declaration in declarations {
                    for member in family_of(declaration) {
                        if !family.contains(&member) {
                            family.push(member);
                        }
                    }
                }
                Target::Declarations(family)
            }
            local => local,
        }
    }

    /// The target with each constructor replaced by its class: what is
    /// renamed where the name of a class calls one of its constructors.
    fn with_constructed_classes(self, db: &RootDatabase) -> Target {
        self.expanded(|declaration| vec![constructed_class(db, declaration).unwrap_or(declaration)])
    }

    /// Whether an occurrence meaning `other` refers to this target. The
    /// call of a constructor refers to the class too, whose name it is.
    fn includes(&self, db: &RootDatabase, other: &Target) -> bool {
        match (self, other) {
            (Target::Local { .. }, Target::Local { .. }) => self == other,
            (Target::Declarations(ours), Target::Declarations(theirs)) => {
                theirs.iter().any(|declaration| {
                    ours.contains(declaration)
                        || constructed_class(db, *declaration)
                            .is_some_and(|class| ours.contains(&class))
                })
            }
            _ => false,
        }
    }
}

/// semadex: what the name at `offset` declares or means, unless it's a local.
pub(crate) fn declared_at(db: &RootDatabase, file: FileId, offset: usize) -> Vec<ItemLocation> {
    match Target::at(db, file, offset) {
        Some((Target::Declarations(all), _)) => all,
        _ => Vec::new(),
    }
}

/// semadex: what the member with this name of `object : Base { … }` overrides.
fn overridden_at(db: &RootDatabase, file: FileId, name: TextRange) -> Option<Vec<ItemLocation>> {
    let source = db
        .source_file(file)
        .filter(|source| source.language(db) == Language::Kotlin)?;
    let inference = hir::infer_file(db, source);
    let mut overrides = inference.local_overrides().iter();
    let (_, overridden) = overrides.find(|(declared, _)| *declared == name)?;
    Some(overridden.to_vec())
}

/// semadex: what a name without a meaning is in `object : Base { … }` with members of its own,
/// whose `this` has no type: `open()` or `this.open()` of the `open` that it overrides.
fn member_of_object_around(
    db: &RootDatabase,
    file: FileId,
    name: TextRange,
) -> Option<Vec<ItemLocation>> {
    let source = db
        .source_file(file)
        .filter(|source| source.language(db) == Language::Kotlin)?;
    let parse = hir::parse(db, source);
    let (start, end) = (name.start as usize, name.end as usize);
    let node = parse.root().named_descendant_for_byte_range(start, end)?;
    if let Some(suffix) = node.parent().filter(|p| p.kind() == "navigation_suffix") {
        let receiver = suffix
            .parent()
            .and_then(|chain| syntax::named_children(chain).next())?;
        if parse.text_of(receiver) != "this" {
            return None;
        }
    }
    let inference = hir::infer_file(db, source);
    let bodies = std::iter::successors(Some(node), |node| node.parent())
        .filter(|node| node.kind() == "class_body");
    for body in bodies {
        let range = TextRange::of(body);
        let found = inference.local_overrides().iter().find(|(declared, _)| {
            let is_direct = parse
                .root()
                .named_descendant_for_byte_range(declared.start as usize, declared.end as usize)
                .and_then(|name| {
                    std::iter::successors(Some(name), |node| node.parent())
                        .find(|node| node.kind() == "class_body")
                })
                .is_some_and(|around| TextRange::of(around) == range);
            is_direct && parse.text()[declared.as_range()] == parse.text()[name.as_range()]
        });
        if let Some((_, overridden)) = found {
            return Some(overridden.to_vec());
        }
    }
    None
}

/// The class whose constructor `declaration` is.
fn constructed_class(db: &RootDatabase, declaration: ItemLocation) -> Option<ItemLocation> {
    let tree = hir::item_tree(db, declaration.container);
    let item = tree.item(declaration.item);
    let class = item.parent.filter(|_| item.kind == ItemKind::Constructor)?;
    Some(ItemLocation {
        container: declaration.container,
        item: class,
    })
}

pub(crate) fn references(
    db: &RootDatabase,
    file: FileId,
    offset: usize,
    include_declaration: bool,
) -> Vec<FileRange> {
    let Some((target, range)) = Target::of_label_or_at(db, file, offset) else {
        return Vec::new();
    };
    let target = target.with_counterparts(db);
    let names = searched_names(db, file, &target, written_name(db, file, range));
    let mut found = target_references(db, &target, &names, include_declaration);
    found.extend(label_occurrences(
        db,
        &target,
        &written_name(db, file, range),
    ));
    if let Target::Declarations(declarations) = &target {
        let functions: Vec<ItemLocation> = declarations
            .iter()
            .copied()
            .filter(|it| !is_class(db, *it))
            .collect();
        found.extend(implicit_uses(db, &functions));
        found.sort();
        found.dedup();
    }
    found
}

fn is_class(db: &RootDatabase, declaration: ItemLocation) -> bool {
    let tree = hir::item_tree(db, declaration.container);
    tree.item(declaration.item).kind.is_classifier()
}

/// semadex: as [`references`], with the uses of what a member overrides and of what overrides it:
/// a call by the type of one may run the other.
pub(crate) fn references_of_family(
    db: &RootDatabase,
    file: FileId,
    offset: usize,
    include_declaration: bool,
) -> Vec<FileRange> {
    let mut found = references(db, file, offset, include_declaration);
    if let Some((Target::Declarations(declarations), _)) = Target::at(db, file, offset) {
        for declaration in declarations {
            for member in related_members(db, declaration) {
                found.extend(declaration_uses(db, member));
            }
        }
        found.sort();
        found.dedup();
    }
    found
}

/// semadex: what `member` overrides and what overrides it, directly or not. What only has the
/// same base is left out.
pub(crate) fn related_members(db: &RootDatabase, member: ItemLocation) -> Vec<ItemLocation> {
    if is_class(db, member) {
        return Vec::new();
    }
    let mut related = hir::implementations(db, member);
    let mut next = vec![member];
    while let Some(member) = next.pop() {
        for above in hir::overridden_directly(db, member) {
            if !related.contains(&above) {
                related.push(above);
                next.push(above);
            }
        }
    }
    related.retain(|other| *other != member);
    related
}

/// semadex: where `declaration` is used, with and without its name.
pub(crate) fn declaration_uses(db: &RootDatabase, declaration: ItemLocation) -> Vec<FileRange> {
    let mut found = declaration_occurrences(db, declaration);
    let target = Target::Declarations(vec![declaration]).with_counterparts(db);
    if let Target::Declarations(declarations) = &target {
        found.extend(implicit_uses(db, declarations));
    }
    found.sort();
    found.dedup();
    found
}

/// The names the target is written by: the one at the cursor, and for a
/// Java getter both its own and its property's (`getTitle()`, `title`).
fn searched_names(
    db: &RootDatabase,
    file: FileId,
    target: &Target,
    written: String,
) -> Vec<String> {
    let mut names = vec![written];
    let (Target::Declarations(declarations), Some(source)) = (target, db.source_file(file)) else {
        return names;
    };
    let types = hir::Types::new(db, source);
    for declaration in declarations {
        // `constructor(…)` is called by the name of its class.
        if let Some(class) = constructed_class(db, *declaration) {
            let class = hir::item_tree(db, class.container)
                .item(class.item)
                .name
                .to_string();
            if !names.contains(&class) {
                names.push(class);
            }
        }
        let Some(property) = types.java_property_name(*declaration) else {
            continue;
        };
        let getter = hir::item_tree(db, declaration.container)
            .item(declaration.item)
            .name
            .to_string();
        for name in [getter, property] {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// An occurrence of a name in its file, and whether it writes the value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Highlight {
    pub range: TextRange,
    pub access: Access,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    Read,
    /// The declaration, an assignment's target, `x++`.
    Write,
}

/// The occurrences in `file` of what the name at `offset` means.
pub(crate) fn highlights(db: &RootDatabase, file: FileId, offset: usize) -> Vec<Highlight> {
    let Some((target, range)) = Target::of_label_or_at(db, file, offset) else {
        return Vec::new();
    };
    let target = target.with_counterparts(db);
    let name = written_name(db, file, range);
    let declared: Vec<TextRange> = declaration_ranges(db, &target)
        .into_iter()
        .filter(|declaration| declaration.file == file)
        .map(|declaration| declaration.range)
        .collect();
    let mut ranges: Vec<TextRange> = occurrences_in(db, &target, &name, file)
        .into_iter()
        .map(|found| found.range)
        .chain(declared.iter().copied())
        .collect();
    ranges.sort();
    ranges.dedup();
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let parse = hir::parse(db, source);
    ranges
        .into_iter()
        .map(|range| {
            let written = declared.contains(&range) || is_written(&parse, range);
            Highlight {
                range,
                access: if written { Access::Write } else { Access::Read },
            }
        })
        .collect()
}

/// Whether the name at `range` is what an assignment (`x = …`, `this.x +=
/// …`) or an increment (`x++`, `--x`) writes.
pub(crate) fn is_written(parse: &syntax::Parse, range: TextRange) -> bool {
    let Some(mut node) = parse
        .root()
        .descendant_for_byte_range(range.start as usize, range.end as usize)
    else {
        return false;
    };
    while let Some(parent) = node.parent() {
        match parent.kind() {
            // `x` of `x.y = …` is read: only the last name is written.
            "navigation_expression" if syntax::named_children(parent).next() == Some(node) => {
                return false;
            }
            // semadex: `value` and other words that are names in most places are in one more node.
            "simple_identifier"
            | "navigation_suffix"
            | "navigation_expression"
            | "directly_assignable_expression" => {
                node = parent;
            }
            "assignment" => {
                return syntax::named_children(parent).next() == Some(node);
            }
            "postfix_expression" | "prefix_expression" => {
                return syntax::has_token(parent, "++") || syntax::has_token(parent, "--");
            }
            _ => return false,
        }
    }
    false
}

/// The name written at `range` of `file`, without backticks.
fn written_name(db: &RootDatabase, file: FileId, range: TextRange) -> String {
    db.source_file(file)
        .map(|source| {
            source.text(db)[range.start as usize..range.end as usize]
                .trim_matches('`')
                .to_owned()
        })
        .unwrap_or_default()
}

fn target_references(
    db: &RootDatabase,
    target: &Target,
    names: &[String],
    include_declaration: bool,
) -> Vec<FileRange> {
    let mut found: Vec<FileRange> = names
        .iter()
        .flat_map(|name| occurrences(db, target, name))
        .collect();
    let declarations = declaration_ranges(db, target);
    if include_declaration {
        found.extend(declarations.iter().copied());
    } else {
        found.retain(|occurrence| !declarations.contains(occurrence));
        let mut files: Vec<FileId> = found.iter().map(|found| found.file).collect();
        files.dedup();
        for file in files {
            let inference = db
                .source_file(file)
                .map(|source| hir::infer_file(db, source));
            for (name, _) in inference.iter().flat_map(|found| found.local_overrides()) {
                found.retain(|found| found.file != file || found.range != *name);
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// semadex: the members of `object : Base { … }` and of classes in functions that override one
/// of `members`, which are called `name`.
pub(crate) fn local_overrides(
    db: &RootDatabase,
    members: &[ItemLocation],
    name: &str,
) -> Vec<FileRange> {
    let mut out = Vec::new();
    for source in db.all_files() {
        let text = source.text(db);
        let may_have = source.language(db) == Language::Kotlin
            && text.contains(name)
            && text.contains("override")
            && members.iter().any(|member| hir::sees(db, source, *member));
        if !may_have {
            continue;
        }
        let file = source.file_id(db);
        for (range, overridden) in hir::infer_file(db, source).local_overrides() {
            if overridden.iter().any(|member| members.contains(member)) {
                out.push(FileRange {
                    file,
                    range: *range,
                });
            }
        }
    }
    out
}

/// Where `declaration` (with its `expect`/`actual` counterparts) is used,
/// its own declaration left out.
pub(crate) fn declaration_occurrences(
    db: &RootDatabase,
    declaration: ItemLocation,
) -> Vec<FileRange> {
    let name = hir::item_tree(db, declaration.container)
        .item(declaration.item)
        .name
        .to_string();
    let target = Target::Declarations(vec![declaration]).with_counterparts(db);
    target_references(db, &target, &[name], false)
}

/// Can the name at `offset` be renamed? Its range when it can.
pub(crate) fn prepare_rename(
    db: &RootDatabase,
    file: FileId,
    offset: usize,
) -> Result<TextRange, RenameError> {
    let at = Target::of_label_or_at(db, file, offset);
    let (target, range) = at.ok_or(RenameError::NothingToRename)?;
    if written_name(db, file, range) == "constructor" && target.is_constructor(db) {
        return Err(RenameError::NothingToRename);
    }
    check_renameable(db, &target.with_constructed_classes(db).with_overrides(db))?;
    Ok(range)
}

pub(crate) fn rename(
    db: &RootDatabase,
    file: FileId,
    offset: usize,
    new_name: &str,
) -> Result<SourceChange, RenameError> {
    let at = Target::of_label_or_at(db, file, offset);
    let (target, range) = at.ok_or(RenameError::NothingToRename)?;
    if written_name(db, file, range) == "constructor" && target.is_constructor(db) {
        return Err(RenameError::NothingToRename);
    }
    // A member is renamed with what it overrides and what overrides it:
    // they are one member to the code that calls them.
    let target = target.with_constructed_classes(db).with_overrides(db);
    check_renameable(db, &target)?;
    let new_name = new_name.trim();
    if !is_valid_name(new_name) {
        return Err(RenameError::InvalidName(new_name.to_owned()));
    }
    let mut by_file: Vec<(FileId, Vec<TextEdit>)> = Vec::new();
    let name = written_name(db, file, range);
    if new_name != name {
        not_called_by_sign(db, &target, &name)?;
    }
    let mut occurrences = target_references(db, &target, std::slice::from_ref(&name), true);
    occurrences.extend(label_occurrences(db, &target, &name));
    for occurrence in &occurrences {
        let edit = match import_of_others_too(db, &target, *occurrence) {
            Some(import) => {
                // The import is of the ones that keep the name, too.
                let is_used = occurrences
                    .iter()
                    .any(|other| other.file == occurrence.file && other != occurrence);
                if !is_used {
                    continue;
                }
                TextEdit {
                    range: TextRange::new(import.end, import.end),
                    new_text: format!("\n{}{new_name}", import.start),
                }
            }
            None => TextEdit {
                range: occurrence.range,
                new_text: new_name.to_owned(),
            },
        };
        match by_file
            .iter_mut()
            .find(|(file, _)| *file == occurrence.file)
        {
            Some((_, edits)) => edits.push(edit),
            None => by_file.push((occurrence.file, vec![edit])),
        }
    }
    by_file.retain(|(file, _)| {
        db.source_file(*file)
            .is_some_and(|source| source.language(db) == Language::Kotlin)
    });
    Ok(SourceChange {
        edits: by_file,
        created: Vec::new(),
    })
}

/// semadex: `a + b` has no name that could be changed.
fn not_called_by_sign(db: &RootDatabase, target: &Target, name: &str) -> Result<(), RenameError> {
    let Target::Declarations(declarations) = target else {
        return Ok(());
    };
    let is_function = |it: &ItemLocation| {
        hir::item_tree(db, it.container).item(it.item).kind == ItemKind::Function
    };
    let functions: Vec<ItemLocation> = declarations.iter().copied().filter(is_function).collect();
    let Some(used) = implicit_uses(db, &functions).into_iter().min() else {
        return Ok(());
    };
    let line = db
        .source_file(used.file)
        .map(|source| line_at(source.text(db), used.range.start as usize));
    Err(RenameError::CalledBySign {
        name: name.to_owned(),
        line: line.unwrap_or_default(),
    })
}

/// semadex: an import by a name that others beside the target have.
struct SharedImport {
    /// `import a.b.`
    start: String,
    end: usize,
}

fn import_of_others_too(
    db: &RootDatabase,
    target: &Target,
    occurrence: FileRange,
) -> Option<SharedImport> {
    let source = db
        .source_file(occurrence.file)
        .filter(|source| source.language(db) == Language::Kotlin)?;
    let parse = hir::parse(db, source);
    let (start, end) = (
        occurrence.range.start as usize,
        occurrence.range.end as usize,
    );
    let node = parse.root().named_descendant_for_byte_range(start, end)?;
    let header = std::iter::successors(Some(node), |node| node.parent())
        .find(|node| node.kind() == "import_header")?;
    let (Target::Declarations(all), _) = Target::at(db, occurrence.file, start)? else {
        return None;
    };
    let is_last = syntax::named_children(header)
        .next()
        .is_some_and(|path| path.end_byte() == end);
    let others = all
        .iter()
        .any(|declaration| !target.includes(db, &Target::Declarations(vec![*declaration])));
    (is_last && others).then(|| SharedImport {
        start: parse.text()[header.start_byte()..start].to_owned(),
        end,
    })
}

fn check_renameable(db: &RootDatabase, target: &Target) -> Result<(), RenameError> {
    match target {
        Target::Local { kind, .. } if !kind.is_written() || !kind.uses_are_all_recorded() => {
            Err(RenameError::NothingToRename)
        }
        Target::Local { file, declared, .. } => check_member_of_a_body(db, *file, *declared),
        Target::Declarations(declarations) => {
            // semadex: Java classes of the workspace may override it, or have what it
            // overrides. Their engine renames those.
            let in_kotlin = declarations.iter().any(|declaration| {
                declaration
                    .file()
                    .is_some_and(|file| file.language(db) == Language::Kotlin)
            });
            if !in_kotlin {
                return Err(RenameError::ReadOnly);
            }
            let in_a_library = declarations.iter().find(|it| it.file().is_none());
            match in_a_library {
                Some(member) => Err(RenameError::OfALibrary(class_name(db, *member))),
                None => Ok(()),
            }
        }
    }
}

/// semadex: whether every use of a member of a class in a body, or of an
/// anonymous object, is known: their types aren't, so one of `o` in `o.name`
/// may be missed.
fn check_member_of_a_body(
    db: &RootDatabase,
    file: FileId,
    declared: TextRange,
) -> Result<(), RenameError> {
    let Some(source) = db.source_file(file) else {
        return Ok(());
    };
    let parse = hir::parse(db, source);
    let root = parse.root();
    let at = |range: TextRange| {
        root.named_descendant_for_byte_range(range.start as usize, range.end as usize)
    };
    if !at(declared).is_some_and(names_a_member) {
        return Ok(());
    }
    let name = written_name(db, file, declared);
    let unknown = syntax::descendants(root).find(|node| {
        let is_qualified = || {
            node.parent().is_some_and(|parent| {
                parent.kind() == "navigation_suffix"
                    || parent.kind() == "value_argument"
                        && syntax::has_token(parent, "=")
                        && syntax::named_children(parent).next() == Some(*node)
            })
        };
        node.kind() == "simple_identifier"
            && parse.text_of(*node) == name
            && is_qualified()
            && Target::at(db, file, node.start_byte()).is_none()
    });
    match unknown {
        Some(node) => Err(RenameError::MayBeUsed(line_at(
            parse.text(),
            node.start_byte(),
        ))),
        None => Ok(()),
    }
}

/// semadex: whether `name` is where a class declares it.
pub(crate) fn names_a_member(name: SyntaxNode<'_>) -> bool {
    let declaration = name.parent().map(|parent| match parent.kind() {
        "variable_declaration" => parent.parent().unwrap_or(parent),
        _ => parent,
    });
    declaration.is_some_and(|declaration| {
        declaration.kind() == "class_parameter"
            || declaration
                .parent()
                .is_some_and(|around| around.kind() == "class_body")
    })
}

/// semadex: where the member at `offset` may be used too: its name is after a value
/// whose type isn't known.
pub(crate) fn unsure_uses(db: &RootDatabase, file: FileId, offset: usize) -> Vec<FileRange> {
    let Some((target, range)) = Target::at(db, file, offset) else {
        return Vec::new();
    };
    // How many arguments a function takes, if that is all it is.
    let mut takes = None;
    let is_member = match &target {
        Target::Local { file, declared, .. } => db.source_file(*file).is_some_and(|source| {
            let parse = hir::parse(db, source);
            let (start, end) = (declared.start as usize, declared.end as usize);
            let name = parse.root().named_descendant_for_byte_range(start, end);
            name.is_some_and(names_a_member)
        }),
        Target::Declarations(all) => {
            let Some(source) = db.source_file(file) else {
                return Vec::new();
            };
            let types = hir::Types::new(db, source);
            let signatures: Vec<_> = all
                .iter()
                .filter(|it| {
                    hir::item_tree(db, it.container).item(it.item).kind == ItemKind::Function
                })
                .filter_map(|it| types.signature(hir::Callable::Function(*it)))
                .collect();
            let has_vararg = signatures
                .iter()
                .any(|it| it.parameters.iter().any(|parameter| parameter.vararg));
            if signatures.len() == all.len() && !has_vararg {
                takes = signatures.iter().map(|it| it.parameters.len()).max();
            }
            let is_extension = signatures.iter().any(|it| it.receiver.is_some());
            is_extension
                || all.iter().any(|it| {
                    let tree = hir::item_tree(db, it.container);
                    let item = tree.item(it.item);
                    let is_named =
                        matches!(item.kind, ItemKind::Function | ItemKind::Property { .. });
                    is_named && item.parent.is_some()
                })
        }
    };
    if !is_member {
        return Vec::new();
    }
    let name = written_name(db, file, range);
    let files = files_that_may_name(db, &target, &name);
    in_parallel(db, files, |db, file| {
        unsure_uses_in(db, &target, &name, takes, file)
    })
}

fn unsure_uses_in(
    db: &RootDatabase,
    target: &Target,
    name: &str,
    takes: Option<usize>,
    file: FileId,
) -> Vec<FileRange> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let parse = hir::parse(db, source);
    let inference = hir::infer_file(db, source);
    let is_none_there = |range: TextRange| {
        let mut unresolved = inference.unresolved().iter();
        unresolved.any(|it| it.range == range && matches!(it.site, hir::NameSite::Member(_)))
    };
    word_occurrences(parse.text(), name)
        .into_iter()
        .filter_map(|start| {
            let node = parse
                .root()
                .named_descendant_for_byte_range(start, start + name.len())?;
            let suffix = node.parent()?;
            let is_after_a_value =
                node.kind() == "simple_identifier" && suffix.kind() == "navigation_suffix";
            if !is_after_a_value || Target::at(db, file, start).is_some() {
                return None;
            }
            let range = TextRange::of(node);
            let may_be = may_be_called(suffix.parent()?, takes) && !is_none_there(range);
            may_be.then_some(FileRange { file, range })
        })
        .filter(|_| !matches!(target, Target::Declarations(all) if all.is_empty()))
        .collect()
}

/// semadex: whether `callee` is given no more arguments than what `takes` so many.
fn may_be_called(callee: SyntaxNode<'_>, takes: Option<usize>) -> bool {
    let Some(takes) = takes else { return true };
    if callee.kind() == "callable_reference" || syntax::has_token(callee, "::") {
        return true;
    }
    let call = callee.parent().filter(|call| {
        call.kind() == "call_expression" && syntax::named_children(*call).next() == Some(callee)
    });
    let Some(call) = call else { return false };
    let given: usize = syntax::named_children(call)
        .skip(1)
        .flat_map(syntax::named_children)
        .map(|part| match part.kind() {
            "value_arguments" => syntax::named_children(part)
                .filter(|argument| argument.kind() == "value_argument")
                .count(),
            "annotated_lambda" | "lambda_literal" => 1,
            _ => 0,
        })
        .sum();
    given <= takes
}

/// semadex: the line that `offset` is in, not all of a long one.
fn line_at(text: &str, offset: usize) -> String {
    let start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    let line = text[start..].lines().next().unwrap_or_default().trim();
    line.chars().take(80).collect()
}

/// The name of the class that a member is in.
fn class_name(db: &RootDatabase, member: ItemLocation) -> String {
    let tree = hir::item_tree(db, member.container);
    let item = tree.item(member.item);
    let class = item.parent.map_or(item, |parent| tree.item(parent));
    class.name.as_str().to_owned()
}

/// A plain Kotlin identifier (a keyword would need backticks: refused).
fn is_valid_name(name: &str) -> bool {
    syntax::names::is_plain_identifier(name)
}

/// Where the target is declared.
fn declaration_ranges(db: &RootDatabase, target: &Target) -> Vec<FileRange> {
    match target {
        Target::Local { kind, .. } if !kind.is_written() => Vec::new(),
        Target::Local { file, declared, .. } => vec![FileRange {
            file: *file,
            range: *declared,
        }],
        Target::Declarations(declarations) => declarations
            .iter()
            .filter_map(|declaration| {
                let file = declaration.file()?;
                let source_map = hir::file_item_source_map(db, file);
                Some(FileRange {
                    file: file.file_id(db),
                    range: source_map.ranges(declaration.item).name_range,
                })
            })
            .collect(),
    }
}

/// Every occurrence of `name` that means the target: in its file for a
/// local, in every Kotlin file spelling the name otherwise.
fn occurrences(db: &RootDatabase, target: &Target, name: &str) -> Vec<FileRange> {
    let files = files_that_may_name(db, target, name);
    in_parallel(db, files, |db, file| occurrences_in(db, target, name, file))
}

/// semadex: `this@name`, `return@name` where it means the target.
fn label_occurrences(db: &RootDatabase, target: &Target, name: &str) -> Vec<FileRange> {
    let label = format!("@{name}");
    let mut files = files_that_may_name(db, target, name);
    files.retain(|file| {
        db.source_file(*file)
            .is_some_and(|source| source.text(db).contains(&label))
    });
    in_parallel(db, files, |db, file| {
        let Some(source) = db.source_file(file) else {
            return Vec::new();
        };
        let text = source.text(db).clone();
        word_occurrences(&text, name)
            .into_iter()
            .filter(|start| text[..*start].ends_with('@'))
            .filter_map(|start| crate::labels::of(db, file, start))
            .filter(|(_, named)| {
                let named = Target::at(db, file, *named);
                named.is_some_and(|(meaning, _)| target.includes(db, &meaning))
            })
            .map(|(range, _)| FileRange { file, range })
            .collect()
    })
}

fn files_that_may_name(db: &RootDatabase, target: &Target, name: &str) -> Vec<FileId> {
    match target {
        // semadex: other files name it before the arguments of calls.
        Target::Local {
            file,
            declared,
            kind: LocalKind::Parameter,
        } => files_with_label(db, *file, *declared, name),
        Target::Local { file, .. } => vec![*file],
        // Only files that can name a declaration are searched: each
        // occurrence found is resolved, and resolving means inferring the
        // file — a common name in a large workspace is in hundreds.
        Target::Declarations(declarations) => db
            .all_files()
            .into_iter()
            .filter(|file| file.language(db) == Language::Kotlin)
            .filter(|file| {
                declarations
                    .iter()
                    .any(|declaration| hir::sees(db, *file, *declaration))
            })
            .filter(|file| file.text(db).contains(name))
            .map(|file| file.file_id(db))
            .collect(),
    }
}

/// Resolving an occurrence infers its file: the files are shared out
/// among threads, each with its own snapshot of the database.
fn in_parallel(
    db: &RootDatabase,
    files: Vec<FileId>,
    find: impl Fn(&RootDatabase, FileId) -> Vec<FileRange> + Sync,
) -> Vec<FileRange> {
    let per_thread = files
        .len()
        .div_ceil(rayon::current_num_threads().max(1))
        .max(1);
    let work: Vec<(RootDatabase, Vec<FileId>)> = files
        .chunks(per_thread)
        .map(|chunk| (db.clone(), chunk.to_vec()))
        .collect();
    work.into_par_iter()
        .flat_map(|(snapshot, chunk)| {
            chunk
                .into_iter()
                .flat_map(|file| find(&snapshot, file))
                .collect::<Vec<FileRange>>()
        })
        .collect()
}

/// semadex: the file of a parameter, and those with `name =` that name its function too.
fn files_with_label(
    db: &RootDatabase,
    own: FileId,
    declared: TextRange,
    name: &str,
) -> Vec<FileId> {
    let mut out = vec![own];
    let Some(source) = db.source_file(own) else {
        return out;
    };
    let parse = hir::parse(db, source);
    let (start, end) = (declared.start as usize, declared.end as usize);
    let node = parse.root().named_descendant_for_byte_range(start, end);
    let function = std::iter::successors(node, |node| node.parent())
        .find(|node| node.kind() == "function_declaration")
        .and_then(|node| {
            syntax::named_children(node).find(|child| child.kind() == "simple_identifier")
        })
        .map(|name| parse.text_of(name).trim_matches('`').to_owned());
    let is_label = |text: &str, start: usize| {
        let after = text[start + name.len()..].trim_start_matches(['`', ' ', '\t', '\n']);
        after.starts_with('=') && !after.starts_with("==")
    };
    out.extend(
        db.all_files()
            .into_iter()
            .filter(|file| *file != source && file.language(db) == Language::Kotlin)
            .filter(|file| {
                let text = file.text(db);
                text.contains(name)
                    && function
                        .as_ref()
                        .is_none_or(|function| text.contains(function.as_str()))
                    && word_occurrences(text, name)
                        .into_iter()
                        .any(|start| is_label(text, start))
            })
            .map(|file| file.file_id(db)),
    );
    out
}

/// The occurrences of `name` in `file` that mean the target.
fn occurrences_in(db: &RootDatabase, target: &Target, name: &str, file: FileId) -> Vec<FileRange> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let text = source.text(db).clone();
    word_occurrences(&text, name)
        .into_iter()
        .filter_map(|start| Target::at(db, file, start))
        .filter(|(meaning, _)| target.includes(db, meaning))
        .map(|(_, range)| FileRange { file, range })
        .collect()
}

/// The starts of `name` in `text` as a whole word (backticked or not).
fn word_occurrences(text: &str, name: &str) -> Vec<usize> {
    let is_word = |char: char| char.is_alphanumeric() || char == '_';
    text.match_indices(name)
        .map(|(start, _)| start)
        .filter(|start| {
            let before = text[..*start].chars().next_back();
            let after = text[start + name.len()..].chars().next();
            !before.is_some_and(is_word) && !after.is_some_and(is_word)
        })
        .collect()
}
