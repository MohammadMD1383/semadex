//! Which declaration a written type name means, by the levels of
//! `docs/spec/resolution.md`: type parameters, nested classifiers of
//! enclosing classes (and of their supertypes), explicit imports, the file's
//! package, star imports, default imports. The first level with the name
//! wins; two candidates there make it ambiguous.

use base_db::{SourceDatabase, SourceFile};
use intern::{Name, Path};
use rustc_hash::FxHashMap;
use syntax::{SyntaxNode, named_children};

use crate::def_map::{classpath_complete, package_exists, sees_jdk_from, visible_top_level};
use crate::item_tree::{
    ClassKind, ImportTarget, Item, ItemId, ItemKind, Modifiers, Signature, TypeRef,
};
use crate::{ItemContainer, ItemLocation, file_item_source_map, file_item_tree, item_tree};

/// Kotlin's own default imports.
pub const DEFAULT_IMPORT_PACKAGES: &[&str] = &[
    "kotlin",
    "kotlin.annotation",
    "kotlin.collections",
    "kotlin.comparisons",
    "kotlin.io",
    "kotlin.ranges",
    "kotlin.sequences",
    "kotlin.text",
];

/// The platforms' default imports, one level below Kotlin's own:
/// `String` is `kotlin.String`, not `java.lang.String`. semadex: a source set
/// sees no packages of another platform.
pub const PLATFORM_DEFAULT_IMPORT_PACKAGES: &[&str] = &[
    "java.lang",
    "kotlin.jvm",
    "kotlin.js",
    "kotlin.wasm",
    "kotlin.native",
];

/// The default imports as paths, parsed once: Kotlin's level, then the
/// platform's.
fn default_import_levels() -> &'static [Box<[Path]>; 2] {
    static LEVELS: std::sync::OnceLock<[Box<[Path]>; 2]> = std::sync::OnceLock::new();
    LEVELS.get_or_init(|| {
        [DEFAULT_IMPORT_PACKAGES, PLATFORM_DEFAULT_IMPORT_PACKAGES]
            .map(|level| level.iter().map(|package| Path::parse(package)).collect())
    })
}

/// Whether `from` is built with the Android SDK on its classpath — by the
/// Android Gradle plugin, which generates classes (`R`, `BuildConfig`) a
/// build makes before compiling.
pub fn sees_android_sdk(db: &dyn SourceDatabase, from: SourceFile) -> bool {
    package_exists(db, from, &Path::parse("android.app"))
}

/// Whether `from` sees the packages default imports come from: the Kotlin
/// standard library's `kotlin` and the platform's `java.lang`. Without them
/// (a model guessed from the directory layout knows no libraries) any
/// simple name nothing resolves may still be a default import's.
pub fn default_imports_visible(db: &dyn SourceDatabase, from: SourceFile) -> bool {
    // semadex: only JVM code has `java.lang`.
    let platform = sees_jdk_from(db, from).then_some("java.lang");
    std::iter::once("kotlin")
        .chain(platform)
        .all(|package| package_exists(db, from, &Path::parse(package)))
        // What Kotlin/Native has itself is missing where it isn't installed.
        && (classpath_complete(db, from)
            || (platform.is_some() && standard_library_visible(db, from)))
}

/// semadex: whether the Kotlin standard library itself is there: others
/// have a `kotlin` package too.
fn standard_library_visible(db: &dyn SourceDatabase, from: SourceFile) -> bool {
    let visible = |package: &str, name: &str| {
        !visible_top_level(db, from, &Path::parse(package), Name::new(name)).is_empty()
    };
    visible("kotlin", "let") && visible("kotlin.collections", "listOf")
}

/// Whether what `from` sees beyond its own sources is known whole: the
/// default imports' packages are visible, and every star import resolves.
/// Otherwise any name may come from what's missing, so nothing found for
/// one is a fact.
pub fn imported_scope_known(db: &dyn SourceDatabase, from: SourceFile) -> bool {
    // semadex: with a library missing, only what is imported from it is
    // unknown: names come from it by an import, which then doesn't resolve.
    if !default_imports_visible(db, from) {
        return false;
    }
    file_item_tree(db, from)
        .imports
        .iter()
        .filter(|import| import.target == ImportTarget::Everything)
        .all(|import| resolve_import_path(db, from, &import.path) != Resolution::Unresolved)
}

/// Whether `from` imports `name` explicitly from somewhere nothing
/// resolves: the import is what's broken, and what it names is unknown.
pub fn import_of_name_unresolved(db: &dyn SourceDatabase, from: SourceFile, name: Name) -> bool {
    file_item_tree(db, from)
        .imports
        .iter()
        .filter(|import| import.visible_name() == Some(name))
        .any(|import| resolve_import_path(db, from, &import.path) == Resolution::Unresolved)
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Resolution {
    /// Exactly one declaration.
    Declaration(ItemLocation),
    /// The `index`-th type parameter of `owner`.
    TypeParameter { owner: ItemLocation, index: usize },
    /// Several declarations at the level that has the name.
    Ambiguous(Vec<ItemLocation>),
    /// A package, as the qualifier of a qualified name.
    Package(Path),
    /// Nothing visible has the name.
    Unresolved,
}

impl Resolution {
    fn of_candidates(mut candidates: Vec<ItemLocation>) -> Option<Resolution> {
        keep_first_of_each(&mut candidates);
        match candidates.len() {
            0 => None,
            1 => Some(Resolution::Declaration(candidates[0])),
            _ => Some(Resolution::Ambiguous(candidates)),
        }
    }

    /// The declarations it names: one, several, or none.
    pub fn declarations(&self) -> Vec<ItemLocation> {
        match self {
            Resolution::Declaration(location) => vec![*location],
            Resolution::Ambiguous(locations) => locations.clone(),
            _ => Vec::new(),
        }
    }
}

/// Drops each value seen before in `values`, keeping the order of the
/// rest — in place: a list of candidates is usually one or two.
fn keep_first_of_each<T: PartialEq>(values: &mut Vec<T>) {
    let mut kept = 0;
    for index in 0..values.len() {
        let seen = values[..kept].contains(&values[index]);
        if !seen {
            values.swap(kept, index);
            kept += 1;
        }
    }
    values.truncate(kept);
}

/// What the type name `path` written at `offset` in `file` refers to (in
/// a body, or wherever an editor asks).
pub fn resolve_type_path(
    db: &dyn SourceDatabase,
    file: SourceFile,
    path: &Path,
    offset: usize,
) -> Resolution {
    if let Some(found) = inherited_in_body(db, file, path, offset) {
        return found;
    }
    let tree = file_item_tree(db, file);
    let enclosing = file_item_source_map(db, file).items_enclosing(&tree, offset);
    // semadex: `class Web : Browser { class Browser }` extends the one outside.
    if let (Some((class, around)), Some(first)) = (enclosing.split_last(), path.segments().first())
        && !tree.named(Some(*class), *first).is_empty()
        && is_in_supertypes(db, file, offset)
    {
        return resolve_type_path_within(db, file, path, around);
    }
    resolve_type_path_within(db, file, path, &enclosing)
}

/// semadex: the body of an object or class made inside a body, with what it
/// extends as written and where.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BodyClass {
    start: usize,
    end: usize,
    supertypes: Vec<(Path, usize)>,
}

/// semadex: the objects and classes made inside bodies, outermost first: no
/// item tree has them.
#[salsa::tracked(returns(clone), lru = 256)]
fn body_classes(db: &dyn SourceDatabase, file: SourceFile) -> std::sync::Arc<[BodyClass]> {
    let parse = base_db::parse(db, file);
    if !file.text(db).contains("object") && !file.text(db).contains("class") {
        return std::sync::Arc::new([]);
    }
    fn of_kind<'tree>(node: SyntaxNode<'tree>, kind: &str) -> Vec<SyntaxNode<'tree>> {
        named_children(node)
            .filter(|child| child.kind() == kind)
            .collect()
    }
    let classes = syntax::descendants(parse.root()).filter(|node| match node.kind() {
        "object_literal" => true,
        "class_declaration" => node
            .parent()
            .is_some_and(|parent| parent.kind() == "statements"),
        _ => false,
    });
    classes
        .filter_map(|class| {
            let body = *of_kind(class, "class_body").first()?;
            let supertypes = of_kind(class, "delegation_specifier")
                .into_iter()
                .filter_map(|specifier| {
                    let written =
                        syntax::descendants(specifier).find(|node| node.kind() == "user_type")?;
                    let names = of_kind(written, "type_identifier");
                    let path = Path::new(
                        names
                            .iter()
                            .map(|name| Name::new(parse.text_of(*name).trim_matches('`'))),
                    );
                    Some((path, written.start_byte()))
                })
                .collect();
            Some(BodyClass {
                start: body.start_byte(),
                end: body.end_byte(),
                supertypes,
            })
        })
        .collect()
}

/// semadex: a class that an object or class made in a body has from what it
/// extends: `object : IdTable() { val key: PrimaryKey }`.
fn inherited_in_body(
    db: &dyn SourceDatabase,
    file: SourceFile,
    path: &Path,
    offset: usize,
) -> Option<Resolution> {
    let (&first, rest) = path.segments().split_first()?;
    let classes = body_classes(db, file);
    let around = classes
        .iter()
        .rev()
        .filter(|class| class.start < offset && offset < class.end);
    for class in around {
        for (supertype, written_at) in &class.supertypes {
            let Resolution::Declaration(supertype) =
                resolve_type_path(db, file, supertype, *written_at)
            else {
                continue;
            };
            if is_interface(db, supertype) {
                continue;
            }
            let mut walk = HierarchyWalk::new(db);
            let found = walk.nested_classifiers(file, supertype, first);
            if let Some(Resolution::Declaration(found)) = Resolution::of_candidates(found) {
                return Some(walk.walk_nested(file, found, rest));
            }
        }
    }
    None
}

fn is_interface(db: &dyn SourceDatabase, class: ItemLocation) -> bool {
    let kind = item_tree(db, class.container).item(class.item).kind;
    matches!(kind, ItemKind::Class(ClassKind::Interface))
}

/// semadex: whether the type at `offset` is what a class extends.
fn is_in_supertypes(db: &dyn SourceDatabase, file: SourceFile, offset: usize) -> bool {
    let parse = base_db::parse(db, file);
    let mut node = parse.root().descendant_for_byte_range(offset, offset);
    while let Some(current) = node {
        match current.kind() {
            "delegation_specifier" => {
                return current.parent().is_some_and(|parent| {
                    matches!(parent.kind(), "class_declaration" | "object_declaration")
                });
            }
            "value_arguments"
            | "class_body"
            | "class_declaration"
            | "function_value_parameters" => {
                return false;
            }
            _ => node = current.parent(),
        }
    }
    false
}

/// What the type name `path` written in the signature of `declaration`
/// (in `file`) refers to: it and the declarations around it are in scope.
/// Asks only the item tree, so an edit that moves declarations doesn't
/// change the answer's inputs.
pub fn resolve_type_path_in_declaration(
    db: &dyn SourceDatabase,
    file: SourceFile,
    path: &Path,
    declaration: ItemId,
) -> Resolution {
    let mut enclosing = file_item_tree(db, file).ancestors(declaration);
    enclosing.push(declaration);
    resolve_type_path_within(db, file, path, &enclosing)
}

/// What the type name `path` written in a body inside `innermost` (and the
/// items around it; at the top level of `file` without one) refers to. Asks
/// only the item tree, as [`resolve_type_path_in_declaration`] does: a
/// body's types don't depend on where in the file it is.
pub fn resolve_type_path_inside(
    db: &dyn SourceDatabase,
    file: SourceFile,
    path: &Path,
    innermost: Option<ItemId>,
) -> Resolution {
    match innermost {
        Some(item) => resolve_type_path_in_declaration(db, file, path, item),
        None => resolve_type_path_within(db, file, path, &[]),
    }
}

/// `path` resolved inside the items `enclosing` (outermost first).
fn resolve_type_path_within(
    db: &dyn SourceDatabase,
    file: SourceFile,
    path: &Path,
    enclosing: &[ItemId],
) -> Resolution {
    let Some((&first, rest)) = path.segments().split_first() else {
        return Resolution::Unresolved;
    };
    let mut walk = HierarchyWalk::new(db);
    let head = walk.resolve_simple_classifier(file, first, enclosing);
    // semadex: `Content.Meta` in a class `Content` without a `Meta` means that
    // of a `Content` further out.
    if let (Some(Resolution::Declaration(_)), Some((_, around))) =
        (&head, enclosing.split_last().filter(|_| !rest.is_empty()))
    {
        let found = match &head {
            Some(Resolution::Declaration(location)) => walk.walk_nested(file, *location, rest),
            _ => Resolution::Unresolved,
        };
        return match found {
            Resolution::Unresolved => resolve_type_path_within(db, file, path, around),
            found => found,
        };
    }
    match head {
        Some(Resolution::Declaration(location)) => walk.walk_nested(file, location, rest),
        Some(Resolution::TypeParameter { .. }) if rest.is_empty() => {
            head.unwrap_or(Resolution::Unresolved)
        }
        Some(Resolution::Ambiguous(_)) if rest.is_empty() => head.unwrap_or(Resolution::Unresolved),
        _ if !rest.is_empty() => walk.resolve_classifier_by_package(file, path),
        _ => Resolution::Unresolved,
    }
}

/// What an import's path names: a package, or declarations — top-level
/// ones of a package, or nested ones of a class (`a.b.Outer.Inner`), of any
/// kind (an import can name a function or a property).
pub fn resolve_import_path(db: &dyn SourceDatabase, file: SourceFile, path: &Path) -> Resolution {
    let segments = path.segments();
    for package_length in (0..segments.len()).rev() {
        let package = Path::new(segments[..package_length].iter().copied());
        let name = segments[package_length];
        let rest = &segments[package_length + 1..];
        let top_level = visible_top_level(db, file, &package, name);
        if top_level.is_empty() {
            continue;
        }
        if rest.is_empty() {
            return Resolution::of_candidates(top_level).unwrap_or(Resolution::Unresolved);
        }
        let classes: Vec<ItemLocation> = top_level
            .into_iter()
            .filter(|location| is_classifier(db, *location))
            .collect();
        if let Some(Resolution::Declaration(class)) = Resolution::of_candidates(classes) {
            return walk_members(db, file, class, rest);
        }
    }
    if package_exists(db, file, path) {
        return Resolution::Package(path.clone());
    }
    Resolution::Unresolved
}

/// The top-level declarations of any kind named `name` that `file` sees,
/// level by level: explicit imports, the file's package, star imports,
/// Kotlin's default imports, the platform's. Expressions take the first
/// level where a candidate fits — which may not be the first non-empty one
/// (an imported `max(Int, Int)` doesn't stop `kotlin.comparisons.max` for
/// other arguments). Asked once per file and name, whichever body asks.
#[salsa::tracked(returns(clone), lru = 4096)]
pub fn top_level_levels(
    db: &dyn SourceDatabase,
    file: SourceFile,
    name: Name,
) -> std::sync::Arc<[Vec<ItemLocation>]> {
    let tree = file_item_tree(db, file);
    let mut levels: Vec<Vec<ItemLocation>> = Vec::with_capacity(5);
    levels.push(
        tree.imports
            .iter()
            .filter(|import| import.visible_name() == Some(name))
            .flat_map(|import| resolve_import_path(db, file, &import.path).declarations())
            .collect(),
    );
    // semadex: what a missing library or an unbuilt source has comes before
    // what is found further out.
    if levels[0].is_empty() && import_of_name_unresolved(db, file, name) {
        return levels.into();
    }
    levels.push(visible_top_level(db, file, &tree.package, name));
    let mut from_star_imports = Vec::new();
    for import in tree.imports.iter() {
        if import.target == ImportTarget::Everything && !gives_way(&import.path, name) {
            from_star_imports.extend(visible_top_level(db, file, &import.path, name));
            from_star_imports.extend(class_star_import(db, file, &import.path, name));
        }
    }
    levels.push(from_star_imports);
    for level in default_import_levels() {
        levels.push(
            level
                .iter()
                .flat_map(|package| visible_top_level(db, file, package, name))
                .collect(),
        );
    }
    levels.into()
}

/// semadex: `Array` stays Kotlin's under `import java.lang.reflect.*`, and so
/// do the classes that Kotlin has its own of (`Map` under `java.util.*`).
fn gives_way(package: &Path, name: Name) -> bool {
    match name.as_str() {
        "Array" => package.to_string() == "java.lang.reflect",
        "Iterator" | "Collection" | "List" | "Set" | "Map" | "ListIterator" => {
            package.to_string() == "java.util"
        }
        "Iterable" | "String" | "CharSequence" | "Throwable" | "Cloneable" | "Number"
        | "Comparable" | "Enum" | "Byte" | "Short" | "Long" | "Float" | "Double" | "Boolean" => {
            package.to_string() == "java.lang"
        }
        "Annotation" => package.to_string() == "java.lang.annotation",
        _ => false,
    }
}

fn classifiers_in_package(
    db: &dyn SourceDatabase,
    file: SourceFile,
    package: &Path,
    name: Name,
) -> Vec<ItemLocation> {
    visible_top_level(db, file, package, name)
        .into_iter()
        .filter(|location| is_classifier(db, *location))
        .collect()
}

/// Whether the declaration is a class, interface, object or type alias.
pub fn is_classifier(db: &dyn SourceDatabase, location: ItemLocation) -> bool {
    item_tree(db, location.container)
        .item(location.item)
        .kind
        .is_classifier()
}

/// What `import a.Assertions.*` brings in named `name`, when the path is a
/// class: its static members (those its superclasses declare too) and its
/// nested classes.
fn class_star_import(
    db: &dyn SourceDatabase,
    file: SourceFile,
    path: &Path,
    name: Name,
) -> Vec<ItemLocation> {
    let Resolution::Declaration(class) = resolve_import_path(db, file, path) else {
        return Vec::new();
    };
    if !is_classifier(db, class) {
        return Vec::new();
    }
    let tree = item_tree(db, class.container);
    let own: Vec<ItemLocation> = tree
        .named(Some(class.item), name)
        .iter()
        .filter(|child| {
            let item = tree.item(**child);
            item.modifiers.contains(Modifiers::STATIC)
                || item.kind.is_classifier()
                || item.kind == ItemKind::EnumEntry
        })
        .map(|child| ItemLocation {
            container: class.container,
            item: *child,
        })
        .collect();
    if !own.is_empty() {
        return own;
    }
    HierarchyWalk::new(db).inherited_statics(file, class, name)
}

/// Follows `rest` from `class` through members of any kind (for imports:
/// `import a.Outer.Inner`, `import a.Registry.lookup`).
fn walk_members(
    db: &dyn SourceDatabase,
    file: SourceFile,
    class: ItemLocation,
    rest: &[Name],
) -> Resolution {
    let mut current = vec![class];
    for (position, name) in rest.iter().enumerate() {
        let is_last = position + 1 == rest.len();
        let Some(&container) = current.first() else {
            return Resolution::Unresolved;
        };
        let tree = item_tree(db, container.container);
        let mut members: Vec<ItemLocation> = tree
            .named(Some(container.item), *name)
            .iter()
            .filter(|child| is_last || tree.item(**child).kind.is_classifier())
            .map(|child| ItemLocation {
                container: container.container,
                item: *child,
            })
            .collect();
        // Java statics are inherited: `import ActivityCompat.checkSelfPermission`
        // names the method `ContextCompat` declares.
        if members.is_empty() && is_last {
            members = HierarchyWalk::new(db).inherited_statics(file, container, *name);
        }
        // semadex: and an object's members: `import Builder.eq`.
        let is_object = matches!(
            tree.item(container.item).kind,
            ItemKind::Class(ClassKind::Object | ClassKind::CompanionObject)
        );
        if members.is_empty() && is_last && is_object {
            members = HierarchyWalk::new(db).inherited(file, container, *name, |_| true);
        }
        if members.is_empty() {
            return Resolution::Unresolved;
        }
        current = members;
    }
    Resolution::of_candidates(current).unwrap_or(Resolution::Unresolved)
}

/// The classifiers named `name` nested in `class`, or else in its
/// supertypes (Kotlin sees a supertype's nested classes by their simple
/// name inside the subclass). `from` is the file asking: library types
/// resolve through its classpath.
pub fn nested_classifiers(
    db: &dyn SourceDatabase,
    from: SourceFile,
    class: ItemLocation,
    name: Name,
) -> Vec<ItemLocation> {
    HierarchyWalk::new(db).nested_classifiers(from, class, name)
}

/// The class a supertype reference names: for a workspace class, resolved
/// where its header is written (outside its own body); for a library class,
/// by the fully qualified name it records, through `from`'s classpath.
pub fn resolve_supertype(
    db: &dyn SourceDatabase,
    from: SourceFile,
    class: ItemLocation,
    supertype: &TypeRef,
) -> Option<ItemLocation> {
    HierarchyWalk::new(db).resolve_supertype(from, class, supertype)
}

/// A class named by its exact package and nesting, as compiled code
/// records it.
pub fn resolve_qualified(
    db: &dyn SourceDatabase,
    from: SourceFile,
    package: &Path,
    classes: &[Name],
) -> Resolution {
    HierarchyWalk::new(db).resolve_qualified(from, package, classes)
}

/// A memo entry of one walk: a lookup that met itself again is part of a
/// supertype cycle, and finds nothing more there.
enum Visit<T> {
    Started,
    Finished(T),
}

/// One resolution's walk over class hierarchies. Each class's supertypes
/// are resolved once and each name is looked up in a class once, so a
/// diamond costs nothing extra and a cycle (`A : B`, `B : A` — an error,
/// but one that can be typed) ends.
///
/// Library classes resolve through the classpath of the file asking, so
/// the memo is keyed by that file too; a workspace class always resolves in
/// its own file.
struct HierarchyWalk<'db> {
    db: &'db dyn SourceDatabase,
    supertypes: FxHashMap<(SourceFile, ItemLocation), Visit<Vec<ItemLocation>>>,
    nested: FxHashMap<(SourceFile, ItemLocation, Name), Visit<Vec<ItemLocation>>>,
}

impl<'db> HierarchyWalk<'db> {
    fn new(db: &'db dyn SourceDatabase) -> Self {
        HierarchyWalk {
            db,
            supertypes: FxHashMap::default(),
            nested: FxHashMap::default(),
        }
    }

    /// The file whose classpath and imports resolve names for `class`.
    fn resolving_file(&self, from: SourceFile, class: ItemLocation) -> SourceFile {
        class.file().unwrap_or(from)
    }

    fn nested_classifiers(
        &mut self,
        from: SourceFile,
        class: ItemLocation,
        name: Name,
    ) -> Vec<ItemLocation> {
        let from = self.resolving_file(from, class);
        let key = (from, class, name);
        match self.nested.get(&key) {
            Some(Visit::Finished(found)) => return found.clone(),
            Some(Visit::Started) => return Vec::new(),
            None => {}
        }
        self.nested.insert(key, Visit::Started);
        let found = self.own_or_inherited_classifiers(from, class, name);
        self.nested.insert(key, Visit::Finished(found.clone()));
        found
    }

    fn own_or_inherited_classifiers(
        &mut self,
        from: SourceFile,
        class: ItemLocation,
        name: Name,
    ) -> Vec<ItemLocation> {
        let own = own_classifiers(self.db, class, name);
        if !own.is_empty() {
            return own;
        }
        // semadex: Kotlin has no classes from the interfaces: `Callback` in a
        // class that implements `Query` isn't `Query.Callback`. Java has.
        let is_java = class
            .file()
            .is_some_and(|file| file.language(self.db) == syntax::Language::Java);
        let mut inherited = Vec::new();
        for super_class in self.supertypes(from, class) {
            if !is_java && is_interface(self.db, super_class) {
                continue;
            }
            inherited.extend(self.nested_classifiers(from, super_class, name));
        }
        inherited
    }

    /// The static members named `name` of `class`'s supertypes, nearest
    /// first: what Java lets a subclass's name reach.
    fn inherited_statics(
        &mut self,
        from: SourceFile,
        class: ItemLocation,
        name: Name,
    ) -> Vec<ItemLocation> {
        self.inherited(from, class, name, |item| {
            item.modifiers.contains(Modifiers::STATIC)
        })
    }

    /// semadex: the members of the supertypes of `class` that `wanted` takes.
    fn inherited(
        &mut self,
        from: SourceFile,
        class: ItemLocation,
        name: Name,
        wanted: impl Fn(&Item) -> bool,
    ) -> Vec<ItemLocation> {
        let mut found = Vec::new();
        let mut visited = vec![class];
        let mut frontier = vec![class];
        while !frontier.is_empty() {
            let mut next = Vec::new();
            for current in frontier {
                for super_class in self.supertypes(from, current) {
                    if visited.contains(&super_class) {
                        continue;
                    }
                    visited.push(super_class);
                    let tree = item_tree(self.db, super_class.container);
                    let statics = tree
                        .named(Some(super_class.item), name)
                        .iter()
                        .filter(|child| wanted(tree.item(**child)))
                        .map(|child| ItemLocation {
                            container: super_class.container,
                            item: *child,
                        });
                    found.extend(statics);
                    next.push(super_class);
                }
            }
            frontier = next;
        }
        found
    }

    /// The classes `class` extends or implements, as far as they resolve.
    fn supertypes(&mut self, from: SourceFile, class: ItemLocation) -> Vec<ItemLocation> {
        let from = self.resolving_file(from, class);
        let key = (from, class);
        match self.supertypes.get(&key) {
            Some(Visit::Finished(found)) => return found.clone(),
            Some(Visit::Started) => return Vec::new(),
            None => {}
        }
        self.supertypes.insert(key, Visit::Started);
        let tree = item_tree(self.db, class.container);
        let mut found = Vec::new();
        if let Signature::Class { supertypes, .. } = &tree.item(class.item).signature {
            for supertype in supertypes.iter() {
                let resolved = self.resolve_supertype(from, class, supertype);
                if let Some(super_class) = resolved.filter(|super_class| *super_class != class) {
                    found.push(super_class);
                }
            }
        }
        self.supertypes.insert(key, Visit::Finished(found.clone()));
        found
    }

    fn resolve_supertype(
        &mut self,
        from: SourceFile,
        class: ItemLocation,
        supertype: &TypeRef,
    ) -> Option<ItemLocation> {
        if let TypeRef::Qualified {
            package, classes, ..
        } = supertype
        {
            let names: Vec<Name> = classes.iter().map(|segment| segment.name).collect();
            return match self.resolve_qualified(from, package, &names) {
                Resolution::Declaration(found) => Some(found),
                _ => None,
            };
        }
        let ItemContainer::File(file) = class.container else {
            return None;
        };
        let path = supertype.path()?;
        let header_scope = file_item_tree(self.db, file).ancestors(class.item);
        let (&first, rest) = path.segments().split_first()?;
        // semadex: `: a.b.Base()` names the package.
        let found = match self.resolve_simple_classifier(file, first, &header_scope) {
            Some(Resolution::Declaration(location)) => self.walk_nested(file, location, rest),
            None if !rest.is_empty() => self.resolve_classifier_by_package(file, &path),
            _ => Resolution::Unresolved,
        };
        match found {
            Resolution::Declaration(found) => Some(found),
            _ => None,
        }
    }

    fn resolve_qualified(
        &mut self,
        from: SourceFile,
        package: &Path,
        classes: &[Name],
    ) -> Resolution {
        let Some((&outermost, rest)) = classes.split_first() else {
            return Resolution::Unresolved;
        };
        let candidates = classifiers_in_package(self.db, from, package, outermost);
        match Resolution::of_candidates(candidates) {
            Some(Resolution::Declaration(class)) => self.walk_nested(from, class, rest),
            Some(ambiguous) => ambiguous,
            None => Resolution::Unresolved,
        }
    }

    /// Follows `rest` from `class` through nested classifiers.
    fn walk_nested(&mut self, from: SourceFile, class: ItemLocation, rest: &[Name]) -> Resolution {
        let mut current = class;
        for name in rest {
            let found = self.nested_classifiers(from, current, *name);
            match Resolution::of_candidates(found) {
                Some(Resolution::Declaration(nested)) => current = nested,
                Some(ambiguous) => return ambiguous,
                None => return Resolution::Unresolved,
            }
        }
        Resolution::Declaration(current)
    }

    /// `a.b.C.D` read as package `a.b`, class `C`, nested `D` — the longest
    /// package prefix that has the class wins.
    fn resolve_classifier_by_package(&mut self, file: SourceFile, path: &Path) -> Resolution {
        let segments = path.segments();
        for package_length in (1..segments.len()).rev() {
            let package = Path::new(segments[..package_length].iter().copied());
            let classes = classifiers_in_package(self.db, file, &package, segments[package_length]);
            match Resolution::of_candidates(classes) {
                Some(Resolution::Declaration(class)) => {
                    return self.walk_nested(file, class, &segments[package_length + 1..]);
                }
                Some(ambiguous) => return ambiguous,
                None => {}
            }
        }
        if package_exists(self.db, file, path) {
            return Resolution::Package(path.clone());
        }
        Resolution::Unresolved
    }

    /// The classifier a single name means inside the items `enclosing`
    /// (outermost first), level by level.
    fn resolve_simple_classifier(
        &mut self,
        file: SourceFile,
        name: Name,
        enclosing: &[ItemId],
    ) -> Option<Resolution> {
        let db = self.db;
        let tree = file_item_tree(db, file);
        for index in enclosing.iter().rev() {
            let item = tree.item(*index);
            if let Some(position) = item
                .type_parameters
                .iter()
                .position(|parameter| parameter.name == name)
            {
                return Some(Resolution::TypeParameter {
                    owner: ItemLocation::in_file(file, *index),
                    index: position,
                });
            }
        }

        for index in enclosing.iter().rev() {
            if !tree.item(*index).kind.is_classifier() {
                continue;
            }
            let class = ItemLocation::in_file(file, *index);
            let mut found = self.nested_classifiers(file, class, name);
            // semadex: and what its companion object declares.
            if found.is_empty() {
                let companion = tree.companion(*index);
                found.extend(companion.into_iter().flat_map(|companion| {
                    let companion = ItemLocation::in_file(file, companion);
                    self.nested_classifiers(file, companion, name)
                }));
            }
            if let Some(resolution) = Resolution::of_candidates(found) {
                return Some(resolution);
            }
        }

        let imported: Vec<ItemLocation> = tree
            .imports
            .iter()
            .filter(|import| import.visible_name() == Some(name))
            .flat_map(|import| resolve_import_path(db, file, &import.path).declarations())
            .filter(|location| is_classifier(db, *location))
            .collect();
        if let Some(resolution) = Resolution::of_candidates(imported) {
            return Some(resolution);
        }
        // semadex: what a missing library has isn't the class of that name in
        // the package or in Kotlin's own (`import result4k.Result`).
        if import_of_name_unresolved(db, file, name) {
            return Some(Resolution::Unresolved);
        }

        let same_package = classifiers_in_package(db, file, &tree.package, name);
        if let Some(resolution) = Resolution::of_candidates(same_package) {
            return Some(resolution);
        }

        let mut from_star_imports = Vec::new();
        for import in tree.imports.iter() {
            if import.target != ImportTarget::Everything || gives_way(&import.path, name) {
                continue;
            }
            if package_exists(db, file, &import.path) {
                from_star_imports.extend(classifiers_in_package(db, file, &import.path, name));
                continue;
            }
            // `import a.b.Outer.*` imports Outer's nested classifiers.
            if let Resolution::Declaration(class) = resolve_import_path(db, file, &import.path) {
                from_star_imports.extend(self.nested_classifiers(file, class, name));
            }
        }
        if let Some(resolution) = Resolution::of_candidates(from_star_imports) {
            return Some(resolution);
        }

        for level in default_import_levels() {
            let defaults: Vec<ItemLocation> = level
                .iter()
                .flat_map(|package| classifiers_in_package(db, file, package, name))
                .collect();
            if let Some(resolution) = Resolution::of_candidates(defaults) {
                return Some(resolution);
            }
        }
        None
    }
}

/// The classifiers named `name` declared directly in `class`.
fn own_classifiers(db: &dyn SourceDatabase, class: ItemLocation, name: Name) -> Vec<ItemLocation> {
    let tree = item_tree(db, class.container);
    tree.named(Some(class.item), name)
        .iter()
        .filter(|child| tree.item(**child).kind.is_classifier())
        .map(|child| ItemLocation {
            container: class.container,
            item: *child,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::keep_first_of_each;

    #[test]
    fn the_default_imports_are_parsed_once_in_their_order() {
        let [kotlin, platform] = super::default_import_levels();
        let spelled = |level: &[intern::Path]| -> Vec<String> {
            level.iter().map(|path| path.to_string()).collect()
        };
        assert_eq!(spelled(kotlin), super::DEFAULT_IMPORT_PACKAGES);
        assert_eq!(spelled(platform), super::PLATFORM_DEFAULT_IMPORT_PACKAGES);
        assert!(std::ptr::eq(kotlin, &super::default_import_levels()[0]));
    }

    #[test]
    fn the_first_of_each_value_stays_in_its_order() {
        let mut values = vec![3, 1, 3, 2, 1, 1, 4, 2];
        keep_first_of_each(&mut values);
        assert_eq!(values, [3, 1, 2, 4]);
        let mut one = vec![7];
        keep_first_of_each(&mut one);
        assert_eq!(one, [7]);
        let mut none: Vec<u8> = Vec::new();
        keep_first_of_each(&mut none);
        assert!(none.is_empty());
    }
}
