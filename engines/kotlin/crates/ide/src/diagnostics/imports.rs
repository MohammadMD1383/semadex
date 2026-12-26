//! Names nothing resolves (`missing-import` when an import would fix it,
//! `unresolved-reference` otherwise) and imports nothing uses
//! (`unused-import`).

use hir::{
    Certainty, ClassKind, ItemKind, ItemLocation, Name, NameSite, Path, Resolution, RootDatabase,
    Signature, SourceFile, Ty,
};
use rustc_hash::FxHashSet;
use syntax::{Parse, SyntaxNode, TextRange, has_token, named_children};

use super::{Check, Diagnostic, DiagnosticsConfig, Fix, Severity, TextEdit};

/// Functions called through operators and conventions (`a + b`, `by
/// lazy`, `for (x in xs)`, `val (a, b) = …`, and `property = value` with
/// Kotlin's assignment plugin, which Gradle's `kotlin-dsl` applies): an
/// import of one is used without its name appearing.
const CONVENTION_NAMES: &[&str] = &[
    "assign",
    "plus",
    "minus",
    "times",
    "div",
    "rem",
    "mod",
    "rangeTo",
    "rangeUntil",
    "contains",
    "get",
    "set",
    "invoke",
    "getValue",
    "setValue",
    "provideDelegate",
    "iterator",
    "next",
    "hasNext",
    "compareTo",
    "equals",
    "inc",
    "dec",
    "unaryMinus",
    "unaryPlus",
    "not",
    "plusAssign",
    "minusAssign",
    "timesAssign",
    "divAssign",
    "remAssign",
];

/// The classes the Android Gradle plugin generates in a module's namespace
/// package before compiling it: not on disk, not on the classpath, until a
/// build has run.
const ANDROID_GENERATED_CLASSES: &[&str] = &["R", "BuildConfig", "Manifest"];

/// Whether `name` is one of the function types the compiler makes up
/// rather than reads from a library: `Function0`…, `SuspendFunction1`…,
/// `KFunction2`…, `KSuspendFunction3`… (in `kotlin` and `kotlin.reflect`).
fn is_synthetic_function_type(name: &str) -> bool {
    let arity = [
        "KSuspendFunction",
        "SuspendFunction",
        "KFunction",
        "Function",
    ]
    .iter()
    .find_map(|prefix| name.strip_prefix(prefix));
    arity.is_some_and(|digits| {
        !digits.is_empty() && digits.chars().all(|char| char.is_ascii_digit())
    })
}

/// semadex: for so many unknown names of a file the ones that were meant are looked for.
const MOST_MEANT: usize = 20;

/// What kind of declaration a missing name needs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Wanted {
    /// A type name.
    Classifier,
    /// A name on its own in an expression: a class, function or property
    /// that isn't an extension.
    Value,
    /// After `receiver.`: an extension the receiver can use.
    Extension(Ty),
    /// semadex: after a type or package: no import helps.
    Inside,
}

pub(super) fn diagnostics(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
    config: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    let checks_names = config.runs(Check::MissingImport) || config.runs(Check::UnresolvedReference);
    if checks_names {
        let imports = ImportPlacement::of(parse);
        for (range, name, wanted) in missing_names(db, file, parse) {
            // semadex: with many unknown names something else is wrong.
            let tells_meant = found.len() < MOST_MEANT;
            found.extend(missing_name(
                db,
                file,
                &imports,
                range,
                name,
                wanted,
                config,
                tells_meant,
            ));
        }
    }
    if config.runs(Check::UnresolvedReference) {
        found.extend(broken_imports(db, file, parse));
    }
    if config.runs(Check::UnusedImport) {
        // semadex: of an import nothing has, only that is said.
        let broken: Vec<TextRange> = found
            .iter()
            .filter(|diagnostic| diagnostic.check == Check::UnresolvedReference)
            .map(|diagnostic| diagnostic.range)
            .collect();
        let unused = unused_imports(parse).into_iter().filter(|unused| {
            !broken
                .iter()
                .any(|range| unused.range.start <= range.start && range.end <= unused.range.end)
        });
        found.extend(unused);
    }
    found
}

/// The names in the file nothing resolves, with certainty: not one an
/// explicit import names (that import is what's broken), and none at all
/// when a star import doesn't resolve or the default imports' packages
/// aren't visible (anything could come from them).
fn missing_names(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
) -> Vec<(TextRange, Name, Wanted)> {
    if !hir::imported_scope_known(db, file) {
        return Vec::new();
    }
    let tree = hir::file_item_tree(db, file);
    let imported: FxHashSet<Name> = tree
        .imports
        .iter()
        .filter_map(|import| import.visible_name())
        .collect();
    let mut missing = Vec::new();
    let is_of_a_tool = hir::is_script_of_a_tool(db, file, parse);
    // What the file says it knows to be out of sight.
    let sees_hidden = suppresses_invisible(db, file);
    let is_script_by_itself = hir::is_script_by_itself(db, file);
    let complete = hir::classpath_complete(db, file);
    let inference = hir::infer_file(db, file);
    for unresolved in inference.unresolved() {
        if unresolved.certainty != Certainty::Certain {
            continue;
        }
        // semadex: a package may have more in a library that is missing.
        if matches!(unresolved.site, NameSite::Package) && !complete {
            continue;
        }
        // semadex: what runs a script gives it more names (`args`).
        if matches!(unresolved.site, NameSite::Scope) && is_of_a_tool {
            continue;
        }
        let wanted = match &unresolved.site {
            NameSite::Scope => Wanted::Value,
            NameSite::Member(receiver) => Wanted::Extension(receiver.clone()),
            NameSite::Static(_) | NameSite::Package | NameSite::Constructor => Wanted::Inside,
        };
        missing.push((unresolved.range, unresolved.name, wanted));
    }
    // semadex: what runs a script (Gradle: `Test`, `JavaCompile`) imports for it.
    if is_of_a_tool {
        return missing;
    }
    let local_type_names = local_type_names(parse);
    for user_type in syntax::descendants(parse.root()).filter(|node| node.kind() == "user_type") {
        let segments: Vec<SyntaxNode<'_>> = named_children(user_type)
            .filter(|child| child.kind() == "type_identifier")
            .collect();
        let only = match segments[..] {
            [only] => only,
            // semadex: `Map.Entri`, where `Map` is known.
            [first, ..] => {
                let path_of = |count: usize| {
                    let names = segments[..count].iter();
                    Path::new(
                        names.map(|segment| Name::new(parse.text_of(*segment).trim_matches('`'))),
                    )
                };
                let names_class = |count: usize| {
                    !matches!(
                        hir::resolve_type_path(db, file, &path_of(count), first.start_byte()),
                        Resolution::Unresolved | Resolution::Package(_)
                    )
                };
                let known = |count: usize| {
                    let path = path_of(count);
                    names_class(count)
                        || count < segments.len() && hir::package_prefix_exists(db, file, &path)
                };
                if known(segments.len()) {
                    continue;
                }
                match (1..=segments.len()).find(|count| !known(*count)) {
                    None => continue,
                    Some(1) => first,
                    Some(_) if sees_hidden => continue,
                    Some(n) => {
                        if !names_class(n - 1) && !complete {
                            continue;
                        }
                        let name = Name::new(parse.text_of(segments[n - 1]).trim_matches('`'));
                        missing.push((TextRange::of(segments[n - 1]), name, Wanted::Inside));
                        continue;
                    }
                }
            }
            [] => continue,
        };
        let name = Name::new(parse.text_of(only).trim_matches('`'));
        if local_type_names.contains(&name) {
            continue;
        }
        // semadex: `kotlin` imports them for the script.
        if is_script_by_itself && OF_SCRIPTS.contains(&name.as_str()) {
            continue;
        }
        let resolution = hir::resolve_type_path(db, file, &Path::new([name]), only.start_byte());
        if resolution == Resolution::Unresolved && !may_be_inherited(db, file, parse, only) {
            missing.push((TextRange::of(only), name, Wanted::Classifier));
        }
    }
    missing.retain(|(_, name, _)| {
        !imported.contains(name) && !is_synthetic_function_type(name.as_str())
    });
    if hir::sees_android_sdk(db, file) {
        missing.retain(|(_, name, _)| !ANDROID_GENERATED_CLASSES.contains(&name.as_str()));
    }
    missing
}

/// semadex: whether the type name `name` may be nested in what a class around
/// it is made of (`Info` in a `LineMarkerContributor`), which isn't found.
fn may_be_inherited(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
    name: SyntaxNode<'_>,
) -> bool {
    let is_found = |supertype: SyntaxNode<'_>| {
        let segments = named_children(supertype)
            .filter(|child| child.kind() == "type_identifier")
            .map(|segment| Name::new(parse.text_of(segment).trim_matches('`')));
        match hir::resolve_type_path(db, file, &Path::new(segments), supertype.start_byte()) {
            Resolution::Declaration(class) => hir::hierarchy_complete(db, file, class),
            _ => false,
        }
    };
    std::iter::successors(name.parent(), |node| node.parent())
        .filter(|node| {
            matches!(
                node.kind(),
                "class_declaration" | "object_declaration" | "companion_object" | "object_literal"
            )
        })
        .flat_map(named_children)
        .filter(|part| part.kind() == "delegation_specifier")
        .filter_map(|part| syntax::descendants(part).find(|node| node.kind() == "user_type"))
        // The supertype's own name isn't inherited from it.
        .any(|supertype| {
            !TextRange::of(supertype).contains_range(TextRange::of(name)) && !is_found(supertype)
        })
}

/// semadex: the annotations a `*.main.kts` can use without importing them.
const OF_SCRIPTS: [&str; 4] = ["DependsOn", "Repository", "Import", "CompilerOptions"];

/// semadex: said of a name that the build may still write.
const UNBUILT: &str = " (generated by a build that hasn't run?)";

/// semadex: whether `path` is of something `internal` of another module,
/// which the build may let this one see.
fn names_hidden(db: &RootDatabase, file: SourceFile, path: &Path) -> bool {
    let segments = path.segments();
    (0..segments.len()).any(|count| {
        let package = Path::new(segments[..count].iter().copied());
        hir::hidden_top_level(db, file, &package, segments[count])
            && hir::visible_top_level(db, file, &package, segments[count]).is_empty()
    })
}

/// semadex: whether the file uses what it can't see (`kotlin.internal`),
/// and says so.
fn suppresses_invisible(db: &RootDatabase, file: SourceFile) -> bool {
    file.text(db).contains("\"INVISIBLE_")
}

/// semadex: imports of what doesn't exist. Where nothing at all is known of
/// the package, a build step may write it: only a warning.
fn broken_imports(db: &RootDatabase, file: SourceFile, parse: &Parse) -> Vec<Diagnostic> {
    if !hir::classpath_complete(db, file) || !hir::default_imports_visible(db, file) {
        return Vec::new();
    }
    // What the file says it knows to be out of sight.
    if suppresses_invisible(db, file) {
        return Vec::new();
    }
    let tree = hir::file_item_tree(db, file);
    let headers: Vec<SyntaxNode<'_>> = syntax::descendants(parse.root())
        .filter(|node| node.kind() == "import_header")
        .collect();
    if headers.len() != tree.imports.len() {
        return Vec::new();
    }
    let broken = headers
        .iter()
        .zip(tree.imports.iter())
        .filter(|(_, import)| {
            hir::resolve_import_path(db, file, &import.path) == Resolution::Unresolved
                && !names_hidden(db, file, &import.path)
        });
    let unbuilt = hir::generated_sources_missing(db, file);
    broken
        .filter_map(|(header, import)| {
            let path = named_children(*header).find(|child| child.kind() == "identifier")?;
            let segments = import.path.segments();
            // Common code may use what only other platforms have
            // (`kotlin.js.JsName`), which the JVM's library leaves out.
            if let [kotlin, platform, ..] = segments
                && kotlin.as_str() == "kotlin"
                && matches!(platform.as_str(), "js" | "native" | "wasm")
            {
                return None;
            }
            if let [kotlin, .., name] = segments
                && kotlin.as_str() == "kotlin"
                && is_synthetic_function_type(name.as_str())
            {
                return None;
            }
            // What every enum has without declaring it.
            if let [owner @ .., name] = segments
                && matches!(name.as_str(), "values" | "valueOf" | "entries")
                && let Resolution::Declaration(owner) =
                    hir::resolve_import_path(db, file, &Path::new(owner.iter().copied()))
                && hir::item_tree(db, owner.container).item(owner.item).kind
                    == ItemKind::Class(ClassKind::Enum)
            {
                return None;
            }
            let known = (1..segments.len()).rev().find(|count| {
                let start = Path::new(segments[..*count].iter().copied());
                hir::resolve_import_path(db, file, &start) != Resolution::Unresolved
            });
            let (severity, message) = match known {
                Some(count) => {
                    let start = Path::new(segments[..count].iter().copied());
                    let name = &segments[count];
                    let message = format!("Unresolved import: `{start}` has no `{name}`");
                    match unbuilt {
                        true => (Severity::Warning, message + UNBUILT),
                        false => (Severity::Error, message),
                    }
                }
                None => (
                    Severity::Warning,
                    format!(
                        "Unresolved import: `{}` is in no source or dependency{UNBUILT}",
                        import.path
                    ),
                ),
            };
            Some(Diagnostic {
                check: Check::UnresolvedReference,
                severity,
                range: TextRange::of(path),
                message,
                fixes: Vec::new(),
            })
        })
        .collect()
}

/// Names of classes, type aliases and type parameters declared anywhere
/// in the file — local ones included, which the item tree doesn't hold.
fn local_type_names(parse: &Parse) -> FxHashSet<Name> {
    syntax::descendants(parse.root())
        .filter(|node| {
            matches!(
                node.kind(),
                "class_declaration" | "object_declaration" | "type_alias" | "type_parameter"
            )
        })
        .filter_map(|node| named_children(node).find(|child| child.kind() == "type_identifier"))
        .map(|name| Name::new(parse.text_of(name).trim_matches('`')))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn missing_name(
    db: &RootDatabase,
    file: SourceFile,
    imports: &ImportPlacement,
    range: TextRange,
    name: Name,
    wanted: Wanted,
    config: &DiagnosticsConfig,
    tells_meant: bool,
) -> Option<Diagnostic> {
    let candidates = match wanted {
        Wanted::Inside => Vec::new(),
        _ => importable(db, file, name, &wanted),
    };
    if candidates.is_empty() {
        if !config.runs(Check::UnresolvedReference) {
            return None;
        }
        // semadex: a library that isn't there may have it.
        if !hir::classpath_complete(db, file) && !matches!(wanted, Wanted::Inside) {
            let parse = hir::parse(db, file);
            let starts_package = name.as_str().starts_with(char::is_lowercase)
                && matches!(wanted, Wanted::Classifier)
                && parse.text()[range.end as usize..].starts_with('.');
            if starts_package || hir::package_may_be_a_librarys(db, file) {
                return None;
            }
        }
        let mut message = format!("Unresolved reference `{name}`");
        let meant = match tells_meant {
            true => crate::near_names::meant(db, file, range, &wanted),
            false => None,
        };
        let mut fixes = Vec::new();
        if let Some((name, fix)) = meant {
            message.push_str(&format!(", did you mean `{name}`?"));
            fixes.push(fix);
        }
        let (severity, message) = match hir::generated_sources_missing(db, file) {
            true => (Severity::Warning, message + UNBUILT),
            false => (Check::UnresolvedReference.severity(), message),
        };
        return Some(Diagnostic {
            check: Check::UnresolvedReference,
            severity,
            range,
            message,
            fixes,
        });
    }
    if !config.runs(Check::MissingImport) {
        return None;
    }
    let fixes = candidates
        .iter()
        .map(|qualified| Fix {
            label: format!("Import `{qualified}`"),
            edits: vec![imports.edit(qualified)],
        })
        .collect();
    let message = match &candidates[..] {
        [only] => format!("`{name}` isn't imported: `import {only}`"),
        several => format!(
            "`{name}` isn't imported; it's in {} packages",
            several.len()
        ),
    };
    Some(Diagnostic {
        check: Check::MissingImport,
        // semadex: the build may still write one of the package.
        severity: match hir::generated_sources_missing(db, file) {
            true => Severity::Warning,
            false => Check::MissingImport.severity(),
        },
        range,
        message,
        fixes,
    })
}

/// The qualified names an import could bring `name` in by.
pub(crate) fn importable(
    db: &RootDatabase,
    file: SourceFile,
    name: Name,
    wanted: &Wanted,
) -> Vec<String> {
    let own_package = hir::file_item_tree(db, file).package.clone();
    let mut qualified = Vec::new();
    for package in hir::packages_declaring(db, file, name) {
        if package == own_package {
            continue;
        }
        let declarations = hir::visible_top_level(db, file, &package, name);
        let fits = declarations
            .iter()
            .any(|declaration| matches(db, file, *declaration, wanted));
        if fits {
            qualified.push(package.join(name).to_string());
        }
    }
    qualified.sort();
    qualified.dedup();
    qualified
}

fn matches(
    db: &RootDatabase,
    file: SourceFile,
    declaration: ItemLocation,
    wanted: &Wanted,
) -> bool {
    let tree = hir::item_tree(db, declaration.container);
    let item = tree.item(declaration.item);
    let is_extension = matches!(
        &item.signature,
        Signature::Function {
            receiver: Some(_),
            ..
        } | Signature::Property {
            receiver: Some(_),
            ..
        }
    );
    match wanted {
        Wanted::Inside => false,
        Wanted::Classifier => item.kind.is_classifier(),
        Wanted::Value => {
            let is_value = matches!(item.kind, ItemKind::Function | ItemKind::Property { .. })
                || item.kind.is_classifier();
            is_value && !is_extension
        }
        Wanted::Extension(receiver) => {
            is_extension && hir::extends(db, file, declaration, receiver)
        }
    }
}

/// Where a new import goes.
pub(crate) struct ImportPlacement {
    offset: usize,
    anchor: ImportAnchor,
    /// The text before `offset` doesn't end a line (the file's last line
    /// has no line break).
    unterminated: bool,
}

/// What a new import goes after.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ImportAnchor {
    LastImport,
    /// The `package` line: a blank line between.
    Package,
    /// `@file:` annotations, which must come first: a blank line between.
    FileAnnotations,
    /// Nothing: the import starts the file, a blank line after it.
    StartOfFile,
    /// A `package` line being added at the offset, the imports going
    /// right after it: a blank line after them.
    AddedPackage,
}

impl ImportPlacement {
    pub(crate) fn of(parse: &Parse) -> ImportPlacement {
        let root = parse.root();
        let header = |kind: &str| {
            named_children(root)
                .filter(|child| child.kind() == kind)
                .last()
        };
        let import_list = named_children(root).find(|child| child.kind() == "import_list");
        let last_import = import_list
            .and_then(|list| {
                named_children(list)
                    .filter(|child| child.kind() == "import_header")
                    .last()
            })
            .or_else(|| header("import_header"));
        let (anchor, after) = match (
            last_import,
            header("package_header"),
            header("file_annotation"),
        ) {
            (Some(import), _, _) => (ImportAnchor::LastImport, Some(import)),
            (None, Some(package), _) => (ImportAnchor::Package, Some(package)),
            (None, None, Some(annotation)) => (ImportAnchor::FileAnnotations, Some(annotation)),
            (None, None, None) => (ImportAnchor::StartOfFile, None),
        };
        let text = parse.text();
        let offset = after.map_or(0, |node| line_end(text, node.end_byte()));
        ImportPlacement {
            offset,
            anchor,
            unterminated: offset > 0 && !text[..offset].ends_with('\n'),
        }
    }

    /// Where imports go in a file whose `package` line is being added at
    /// `offset`: after its last import, or else right after that line.
    pub(crate) fn after_added_package(parse: &Parse, offset: usize) -> ImportPlacement {
        let placement = ImportPlacement::of(parse);
        if placement.anchor == ImportAnchor::LastImport {
            return placement;
        }
        ImportPlacement {
            offset,
            anchor: ImportAnchor::AddedPackage,
            unterminated: false,
        }
    }

    pub(crate) fn edit(&self, qualified: &str) -> TextEdit {
        self.edit_all(&[qualified.to_owned()])
    }

    /// The edit importing each of `qualified`, in that order.
    pub(crate) fn edit_all(&self, qualified: &[String]) -> TextEdit {
        let import: String = qualified.iter().map(|path| import_line(path)).collect();
        let line_break = if self.unterminated { "\n" } else { "" };
        let new_text = match self.anchor {
            ImportAnchor::LastImport => format!("{line_break}{import}"),
            ImportAnchor::Package | ImportAnchor::FileAnnotations => {
                format!("{line_break}\n{import}")
            }
            ImportAnchor::StartOfFile | ImportAnchor::AddedPackage => format!("{import}\n"),
        };
        TextEdit {
            range: TextRange::new(self.offset, self.offset),
            new_text,
        }
    }
}

/// semadex: the line that imports `path`, which can be `a.B as C` when a
/// refactoring takes an import along.
pub(crate) fn import_line(path: &str) -> String {
    let (path, alias) = match path.split_once(" as ") {
        Some((path, alias)) => (path, format!(" as {alias}")),
        None => (path, String::new()),
    };
    format!("import {}{alias}\n", syntax::names::escaped_path(path))
}

/// The qualified names a missing name of the file needs imported, where
/// exactly one declaration could be meant.
pub(crate) fn certain_missing_imports(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
) -> Vec<String> {
    let mut certain: Vec<String> = Vec::new();
    for (_, name, wanted) in missing_names(db, file, parse) {
        if let [only] = &importable(db, file, name, &wanted)[..]
            && !certain.contains(only)
        {
            certain.push(only.clone());
        }
    }
    certain
}

/// The edits that leave the file's imports organized: what nothing uses
/// dropped, `added` (qualified names) imported, sorted, each once; none
/// when they are already. Imports with comments between them keep their
/// order: the unused are removed and `added` follow the last. Imports
/// added to a file without any go where `placement` says.
pub(crate) fn organized(
    parse: &Parse,
    added: &[String],
    placement: &ImportPlacement,
) -> Vec<TextEdit> {
    let text = parse.text();
    let unused: FxHashSet<TextRange> = unused_imports(parse)
        .iter()
        .map(|diagnostic| diagnostic.range)
        .collect();
    let headers: Vec<SyntaxNode<'_>> = syntax::descendants(parse.root())
        .filter(|node| node.kind() == "import_header")
        .collect();
    let (Some(first), Some(last)) = (headers.first(), headers.last()) else {
        return match added {
            [] => Vec::new(),
            added => vec![placement.edit_all(added)],
        };
    };
    let region = TextRange::new(
        line_start(text, first.start_byte()),
        line_end(text, last.end_byte()),
    );
    let is_unused = |header: &SyntaxNode<'_>| unused.contains(&TextRange::of(*header));
    let mut between = text[region.start as usize..region.end as usize].to_owned();
    for header in &headers {
        between = between.replacen(parse.text_of(*header), "", 1);
    }
    let only_imports = between
        .trim_matches(|char: char| char.is_whitespace() || char == ';')
        .is_empty();
    if !only_imports {
        let mut edits: Vec<TextEdit> = headers
            .iter()
            .filter(|header| is_unused(header))
            .map(|header| TextEdit {
                range: TextRange::new(
                    line_start(text, header.start_byte()),
                    line_end(text, header.end_byte()),
                ),
                new_text: String::new(),
            })
            .collect();
        if !added.is_empty() {
            edits.push(placement.edit_all(added));
        }
        return edits;
    }
    let mut imported: Vec<String> = headers
        .iter()
        .filter(|header| !is_unused(header))
        .map(|header| imported_text(parse.text_of(*header)))
        .chain(
            added
                .iter()
                .map(|qualified| syntax::names::escaped_path(qualified)),
        )
        .collect();
    imported.sort();
    imported.dedup();
    let organized: String = imported
        .iter()
        .map(|import| format!("import {import}\n"))
        .collect();
    if organized == text[region.start as usize..region.end as usize] {
        return Vec::new();
    }
    vec![TextEdit {
        range: region,
        new_text: organized,
    }]
}

/// What an import imports, as written after `import` (`a.b.C as D`).
fn imported_text(header: &str) -> String {
    let imported = header.trim().strip_prefix("import").unwrap_or(header);
    imported
        .trim()
        .trim_end_matches(';')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The offset the line `offset` is on starts at.
fn line_start(text: &str, offset: usize) -> usize {
    text[..offset].rfind('\n').map_or(0, |newline| newline + 1)
}

/// The offset just after the line `offset` is on.
fn line_end(text: &str, offset: usize) -> usize {
    text[offset..]
        .find('\n')
        .map(|newline| offset + newline + 1)
        .unwrap_or(text.len())
}

/// Imports whose name appears nowhere else in the file (not in code, not in
/// comments) and isn't a convention's.
fn unused_imports(parse: &Parse) -> Vec<Diagnostic> {
    let text = parse.text();
    let root = parse.root();
    let mut used: FxHashSet<&str> = FxHashSet::default();
    // The package line and the imports (aliases included) aren't uses.
    let is_header =
        |node: SyntaxNode<'_>| matches!(node.kind(), "import_header" | "package_header");
    for node in syntax::descendants_pruned(root, is_header) {
        match node.kind() {
            "simple_identifier" | "type_identifier" | "interpolated_identifier" => {
                used.insert(parse.text_of(node).trim_matches('`'));
            }
            kind if kind.contains("comment") => {
                used.extend(
                    parse
                        .text_of(node)
                        .split(|char: char| !char.is_alphanumeric() && char != '_'),
                );
            }
            _ => {}
        }
    }
    let mut unused = Vec::new();
    for import in syntax::descendants(root).filter(|node| node.kind() == "import_header") {
        if named_children(import).any(|child| child.kind() == "wildcard_import")
            || has_token(import, "*")
        {
            continue;
        }
        let alias = named_children(import)
            .find(|child| child.kind() == "import_alias")
            .and_then(|alias| named_children(alias).next());
        let last_segment = named_children(import)
            .find(|child| child.kind() == "identifier")
            .and_then(|path| named_children(path).last());
        let Some(visible) = alias.or(last_segment) else {
            continue;
        };
        let name = parse.text_of(visible).trim_matches('`');
        let is_convention = CONVENTION_NAMES.contains(&name) || name.starts_with("component");
        if is_convention || used.contains(name) {
            continue;
        }
        let start = line_start(text, import.start_byte());
        let end = line_end(text, import.end_byte());
        unused.push(Diagnostic {
            check: Check::UnusedImport,
            severity: Check::UnusedImport.severity(),
            range: TextRange::of(import),
            message: format!("Unused import `{name}`"),
            fixes: vec![Fix {
                label: "Remove the unused import".to_owned(),
                edits: vec![TextEdit {
                    range: TextRange::new(start, end),
                    new_text: String::new(),
                }],
            }],
        });
    }
    unused
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use syntax::Language;

    use super::{ImportPlacement, is_synthetic_function_type};

    /// The file with `a.in.Money` imported the way a fix would.
    fn with_import(text: &str) -> String {
        let parse = syntax::parse(Arc::from(text), Language::Kotlin);
        let edit = ImportPlacement::of(&parse).edit("a.in.Money");
        let mut result = text.to_owned();
        result.insert_str(edit.range.start as usize, &edit.new_text);
        result
    }

    #[test]
    fn function_types_the_compiler_makes_up_are_told_from_names_like_them() {
        for synthetic in [
            "Function0",
            "Function22",
            "SuspendFunction1",
            "KFunction2",
            "KSuspendFunction3",
        ] {
            assert!(is_synthetic_function_type(synthetic), "{synthetic}");
        }
        for ordinary in [
            "Function",
            "FunctionX",
            "MyFunction1",
            "Function1Factory",
            "KFunction",
        ] {
            assert!(!is_synthetic_function_type(ordinary), "{ordinary}");
        }
    }

    #[test]
    fn imports_go_after_imports_package_or_file_annotations() {
        assert_eq!(
            with_import("package b\nimport c.D\n\nfun f() {}\n"),
            "package b\nimport c.D\nimport a.`in`.Money\n\nfun f() {}\n"
        );
        assert_eq!(
            with_import("package b\nimport c.D"),
            "package b\nimport c.D\nimport a.`in`.Money\n"
        );
        assert_eq!(
            with_import("package b"),
            "package b\n\nimport a.`in`.Money\n"
        );
        assert_eq!(
            with_import("@file:JvmName(\"Utils\")\n\nfun f() {}\n"),
            "@file:JvmName(\"Utils\")\n\nimport a.`in`.Money\n\nfun f() {}\n"
        );
        assert_eq!(
            with_import("fun f() {}\n"),
            "import a.`in`.Money\n\nfun f() {}\n"
        );
    }
}
