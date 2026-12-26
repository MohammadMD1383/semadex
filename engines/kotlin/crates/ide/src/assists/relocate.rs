//! semadex: a top-level declaration moved to another file, which can be a new one of another
//! package, with the imports of everything that uses it.

use std::path::Path;

use hir::{FileId, ItemKind, ItemLocation, SourceDatabase, Visibility};
use syntax::{SyntaxNode, TextRange};

use super::java::{JavaChange, tell_java};
use super::{Change, Changes, Context, ancestors, first_byte, whole_lines};
use crate::diagnostics::TextEdit;
use crate::references::declaration_occurrences;

/// The declaration in the selection that can be moved: a top-level one.
pub(super) fn declaration<'a>(context: &'a Context<'_>) -> Option<(SyntaxNode<'a>, ItemLocation)> {
    let start = context.range.start as usize;
    let inside = context
        .parse
        .root()
        .named_descendant_for_byte_range(start, start + 1)?;
    let node = ancestors(inside).find(|n| {
        let kind = n.kind();
        let is_top = n.parent().is_some_and(|p| p.kind() == "source_file");
        is_top && (kind.ends_with("_declaration") || kind == "type_alias")
    })?;
    // The name or the head is meant, not something in the body.
    let name = context.target_name()?;
    let own =
        ancestors(name).find(|n| n.kind().ends_with("_declaration") || n.kind() == "type_alias");
    if own != Some(node) {
        return None;
    }
    let map = hir::file_item_source_map(context.db, context.source);
    let item = map.item_at(TextRange::of(node))?;
    Some((node, ItemLocation::in_file(context.source, item)))
}

/// `to` is the file at `path`, when there is one already.
pub(super) fn relocate(
    context: &Context<'_>,
    from: &Path,
    path: &Path,
    to: Option<FileId>,
) -> Change {
    let (node, location) =
        declaration(context).ok_or("only a declaration of a file can be moved")?;
    let tree = hir::file_item_tree(context.db, context.source);
    let item = tree.item(location.item);
    let own = context.file();
    if to == Some(own) {
        return Err("it is there already".to_owned());
    }
    if path.extension().is_none_or(|e| e != "kt") {
        return Err(format!("`{}` is no path of a Kotlin file", path.display()));
    }
    let mut changes = Changes::new(context);
    let old_package = tree.package.to_string();
    let new_package = match to {
        Some(file) => {
            let there = changes.context(file)?;
            hir::file_item_tree(there.db, there.source)
                .package
                .to_string()
        }
        None => package_at(context, &old_package, from, path),
    };
    let moves = old_package != new_package;
    let name = item.name.to_string();
    let qualified = |package: &str| match package {
        "" => name.clone(),
        package => format!("{package}.{name}"),
    };
    let new = qualified(&new_package);

    let own_range = super::whole_range(node);
    let mut uses = declaration_occurrences(context.db, location);
    uses.retain(|used| used.file != own || !own_range.contains_range(used.range));
    let is_private = item.visibility == Visibility::Private;
    if is_private && uses.iter().any(|used| Some(used.file) != to) {
        return Err(format!("`{name}` is private and used in its file"));
    }
    if matches!(item.kind, ItemKind::Class(_)) {
        if moves {
            tell_java(
                context,
                location.item,
                JavaChange::Package(new_package.clone()),
            )?;
        }
    } else if !matches!(item.kind, ItemKind::TypeAlias) {
        // Java finds it in a class with the name of the file.
        let facade = |parse: &syntax::Parse, path: &Path, package: &str| {
            let stem = path.file_stem()?.to_string_lossy();
            let class = crate::java_stubs::facade_name(parse, &stem)?;
            let parts = [package, &class].into_iter().filter(|p| !p.is_empty());
            Some(parts.collect::<Vec<_>>().join("."))
        };
        let old = facade(&context.parse, from, &old_package);
        let new = match to {
            Some(file) => facade(&changes.context(file)?.parse, path, &new_package),
            None => facade(
                &syntax::parse("".into(), syntax::Language::Kotlin),
                path,
                &new_package,
            ),
        };
        if old != new {
            let change = match new {
                Some(new) => JavaChange::Facade(new),
                None => JavaChange::Refused("the file has no class for Java".to_owned()),
            };
            tell_java(context, location.item, change)?;
        }
    }
    if moves {
        // Another declaration of the name stays in the package.
        let is_overloaded = context.db.all_files().into_iter().any(|file| {
            let tree = hir::file_item_tree(context.db, file);
            tree.package.to_string() == old_package
                && tree.indexed_items().any(|(id, other)| {
                    let itself = file == context.source && id == location.item;
                    other.parent.is_none() && other.name == item.name && !itself
                })
        });
        let mut import: Vec<FileId> = Vec::new();
        for used in &uses {
            if Some(used.file) == to {
                continue;
            }
            let there = changes.context(used.file)?;
            let node = there
                .node_at(used.range)
                .ok_or("a use of it wasn't found")?;
            if let Some(header) = ancestors(node).find(|n| n.kind() == "import_header") {
                let path = syntax::named_children(header)
                    .next()
                    .ok_or("an import isn't readable")?;
                if is_overloaded {
                    // The import is of those that stay, too.
                    changes.import(used.file, new.clone());
                    import.push(used.file);
                    continue;
                }
                // What follows is a member of it.
                let range = TextRange::new(path.start_byte(), used.range.end as usize);
                changes.edit(
                    used.file,
                    TextEdit {
                        range,
                        new_text: new.clone(),
                    },
                );
                import.push(used.file);
                continue;
            }
            let before = &there.parse.text()[..used.range.start as usize];
            if before.ends_with(&format!("{old_package}.")) && !old_package.is_empty() {
                let start = used.range.start as usize - old_package.len() - 1;
                let range = TextRange::new(start, used.range.end as usize);
                changes.edit(
                    used.file,
                    TextEdit {
                        range,
                        new_text: new.clone(),
                    },
                );
                import.push(used.file);
            }
        }
        // A file that found it in its own package, or with a `*`, has to name it now.
        for used in &uses {
            if Some(used.file) == to || import.contains(&used.file) {
                continue;
            }
            import.push(used.file);
            let there = changes.context(used.file)?;
            if hir::file_item_tree(there.db, there.source)
                .package
                .to_string()
                != new_package
            {
                changes.import(used.file, new.clone());
            }
        }
    }

    // The comments above it go along.
    let removed = super::inline::removed(context, node);
    let text = context.parse.text();
    let start = first_byte(context, node);
    let code = text[start..own_range.end as usize].to_owned();
    changes.edit(own, removed);
    match to {
        Some(file) => {
            for part in super::with_accessors(node) {
                changes.import_for(context, part, file)?;
            }
            let there = changes.context(file)?;
            let end = there.parse.text().trim_end().len();
            let range = TextRange::new(end, there.parse.text().len());
            changes.edit(
                file,
                TextEdit {
                    range,
                    new_text: format!("\n\n{code}\n"),
                },
            );
            // It doesn't have to import what it has.
            for used in uses.iter().filter(|used| used.file == file) {
                let node = there
                    .node_at(used.range)
                    .ok_or("a use of it wasn't found")?;
                if ancestors(node).any(|n| n.kind() == "import_header") {
                    let line = whole_lines(there.parse.text(), used.range);
                    changes.remove_line(file, line)?;
                }
            }
        }
        None => {
            let mut imports = Vec::new();
            for part in super::with_accessors(node) {
                imports.extend(changes.imports_of(context, part, &new_package)?);
            }
            imports.sort();
            imports.dedup();
            let mut out = String::new();
            if !new_package.is_empty() {
                out.push_str(&format!(
                    "package {}\n\n",
                    syntax::names::escaped_path(&new_package)
                ));
            }
            for import in &imports {
                out.push_str(&crate::diagnostics::imports::import_line(import));
            }
            if !imports.is_empty() {
                out.push('\n');
            }
            changes.create(path, format!("{out}{code}\n"));
        }
    }
    Ok(changes.finish())
}

/// The package of a new file: as far from the package of `from` as the folder is.
fn package_at(context: &Context<'_>, package: &str, from: &Path, path: &Path) -> String {
    let model = context.db.workspace().model(context.db);
    let of = |path: &Path| {
        model
            .directory_package(path)
            .map(|package| package.to_string())
    };
    let (Some(old), Some(new)) = (of(from), of(path)) else {
        return package.to_owned();
    };
    if from.parent() == path.parent() {
        return package.to_owned();
    }
    // Folders can leave out what all packages start with.
    let common = package.strip_suffix(&old).unwrap_or("");
    let common = if old.is_empty() {
        package
    } else {
        common.trim_end_matches('.')
    };
    let parts = [common, &new].into_iter().filter(|part| !part.is_empty());
    parts.collect::<Vec<_>>().join(".")
}
