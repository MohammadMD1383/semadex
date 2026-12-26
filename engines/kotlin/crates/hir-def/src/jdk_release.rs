//! semadex: the JDK's API at the release that a source set compiles against (`-Xjdk-release=8`),
//! where the JDK read is a newer one: the `main` of a project for Java 8, its tests for Java 11.

use std::sync::Arc;

use base_db::{ArchiveKind, LibraryPackage, SourceDatabase, SourceFile};
use intern::Name;

use crate::item_tree::{Item, ItemId, ItemTree, Parameter, Signature, TypeRef};
use crate::library::{class_at, read_entries, release_letter};
use crate::{ItemContainer, ItemLocation};

/// The release that `from`'s source set compiles against, when it is older than the JDK read.
pub fn older_release(db: &dyn SourceDatabase, from: SourceFile) -> Option<char> {
    let model = db.workspace().model(db);
    let compiler = &model.source_set(from.source_set(db)?).compiler;
    let wanted = release_letter(compiler.jdk_release?)?;
    let jdk = db.classpaths().jdk(db)?;
    let ArchiveKind::JdkSymbols { release, .. } = jdk.source(db).kind else {
        return None;
    };
    (wanted < release).then_some(wanted)
}

/// The declarations of a package of the JDK as `release` had them: none if it didn't have the
/// package, `None` if the JDK doesn't say what that release had.
#[salsa::tracked(returns(clone))]
fn package_at(
    db: &dyn SourceDatabase,
    package: LibraryPackage,
    release: char,
) -> Option<Arc<ItemTree>> {
    // What the release had without documenting it, as `sun.misc.Unsafe`, isn't told.
    if package.module(db)?.as_str() == "jdk.unsupported" {
        return None;
    }
    let library = package.library(db);
    library.stamp(db);
    let symbols = library.source(db).archive.with_file_name("ct.sym");
    let mut archive = classfile::Archive::open(&symbols).ok()?;
    let directory = package.package(db).to_string().replace('.', "/");
    let mut is_told = false;
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let Some(of_package) = archive.name(index).map(|name| class_at(name, release)) else {
            continue;
        };
        is_told |= of_package.is_some();
        if of_package == Some(directory.as_str()) {
            entries.push(index as u32);
        }
    }
    is_told.then(|| Arc::new(read_entries(&mut archive, &entries, package.package(db))))
}

/// Whether `release` had the class or function `name` in the package.
pub fn declares_at(
    db: &dyn SourceDatabase,
    release: char,
    package: LibraryPackage,
    name: Name,
) -> bool {
    if db.classpaths().jdk(db) != Some(package.library(db)) {
        return true;
    }
    package_at(db, package, release).is_none_or(|tree| !tree.named(None, name).is_empty())
}

/// Whether `class` had `member` at `release`; `None` if it is no class of the JDK, or none that
/// the release had.
pub fn class_has_at(
    db: &dyn SourceDatabase,
    release: char,
    class: ItemLocation,
    member: &Item,
) -> Option<bool> {
    let ItemContainer::Library(package) = class.container else {
        return None;
    };
    if db.classpaths().jdk(db) != Some(package.library(db)) {
        return None;
    }
    let then = package_at(db, package, release)?;
    let now = crate::item_tree(db, class.container);
    let class = same_class(&now, class.item, &then)?;
    let same_name = then.named(Some(class), member.name).iter();
    Some(same_name.map(|id| then.item(*id)).any(|item| {
        let is_kind =
            item.kind == member.kind || item.kind.is_classifier() && member.kind.is_classifier();
        is_kind && takes_the_same(item, member)
    }))
}

fn same_class(now: &ItemTree, class: ItemId, then: &ItemTree) -> Option<ItemId> {
    let item = now.item(class);
    let parent = match item.parent {
        Some(parent) => Some(same_class(now, parent, then)?),
        None => None,
    };
    let mut same = then.named(parent, item.name).iter().copied();
    same.find(|id| then.item(*id).kind.is_classifier())
}

fn takes_the_same(one: &Item, other: &Item) -> bool {
    let (
        Signature::Function {
            parameters: one, ..
        },
        Signature::Function {
            parameters: other, ..
        },
    ) = (&one.signature, &other.signature)
    else {
        return true;
    };
    let is_same = |(one, other): (&Parameter, &Parameter)| {
        let types = one.type_ref.as_ref().zip(other.type_ref.as_ref());
        types.is_none_or(|(one, other)| is_same_class(one, other))
    };
    one.len() == other.len() && one.iter().zip(other.iter()).all(is_same)
}

/// Whether two types are of one class: their arguments change from release to release.
fn is_same_class(one: &TypeRef, other: &TypeRef) -> bool {
    match (one, other) {
        (
            TypeRef::Qualified {
                package, classes, ..
            },
            TypeRef::Qualified {
                package: other_package,
                classes: other_classes,
                ..
            },
        ) => {
            let names = classes.iter().map(|class| class.name);
            package == other_package && names.eq(other_classes.iter().map(|class| class.name))
        }
        (TypeRef::Primitive { name }, TypeRef::Primitive { name: other }) => name == other,
        (TypeRef::Array { element }, TypeRef::Array { element: other }) => {
            is_same_class(element, other)
        }
        (TypeRef::Primitive { .. } | TypeRef::Array { .. }, TypeRef::Qualified { .. })
        | (TypeRef::Qualified { .. }, TypeRef::Primitive { .. } | TypeRef::Array { .. })
        | (TypeRef::Primitive { .. }, TypeRef::Array { .. })
        | (TypeRef::Array { .. }, TypeRef::Primitive { .. }) => false,
        // A type parameter that is a class in the other: too little to tell.
        _ => true,
    }
}
