//! semadex: everything the code of a file uses of the workspace, for questions about the whole
//! project: what nothing uses, and which tests can notice a change.

use hir::{FileId, ItemLocation, Language, RootDatabase, SourceDatabase};
use syntax::TextRange;

use crate::goto_definition::{NameTarget, name_at};

/// Where a declaration has its name.
pub type Declared = (FileId, TextRange);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileUses {
    /// Names of the workspace's declarations, with what they mean. Not those of locals.
    pub uses: Vec<(TextRange, Declared)>,
    /// The file's members that override others; `None` for one of a library.
    pub overrides: Vec<(TextRange, Option<Declared>)>,
}

pub(crate) fn file_uses(db: &RootDatabase, file: FileId) -> FileUses {
    let mut found = FileUses::default();
    let Some(source) = db
        .source_file(file)
        .filter(|source| source.language(db) == Language::Kotlin)
    else {
        return found;
    };
    let parse = hir::parse(db, source);
    let mut nodes = vec![parse.root()];
    while let Some(node) = nodes.pop() {
        nodes.extend(syntax::named_children(node));
        if !matches!(
            node.kind(),
            "simple_identifier" | "interpolated_identifier" | "type_identifier"
        ) {
            continue;
        }
        let Some(name) = name_at(db, file, node.start_byte()) else {
            continue;
        };
        let NameTarget::Declarations(declarations) = name.target else {
            continue;
        };
        for target in declarations {
            match declared(db, target) {
                Some(at) if at != (file, name.range) => found.uses.push((name.range, at)),
                _ => {}
            }
        }
    }
    let inference = hir::infer_file(db, source);
    for call in inference.implicit_calls() {
        for target in call.functions {
            found
                .uses
                .extend(declared(db, *target).map(|at| (call.range, at)));
        }
    }
    found.uses.sort_by_key(|(range, _)| range.start);
    let tree = hir::file_item_tree(db, source);
    let source_map = hir::file_item_source_map(db, source);
    let members = tree
        .indexed_items()
        .filter(|(_, item)| item.parent.is_some())
        .flat_map(|(index, _)| {
            let range = source_map.ranges(index).name_range;
            let overridden = hir::overridden_directly(db, ItemLocation::in_file(source, index));
            overridden.into_iter().map(move |target| (range, target))
        });
    let of_locals = inference
        .local_overrides()
        .iter()
        .flat_map(|(range, targets)| targets.iter().map(|target| (*range, *target)));
    found.overrides = members
        .chain(of_locals)
        .map(|(range, target)| (range, declared(db, target)))
        .collect();
    found
}

fn declared(db: &RootDatabase, declaration: ItemLocation) -> Option<Declared> {
    let file = declaration.file()?;
    let range = hir::file_item_source_map(db, file)
        .ranges(declaration.item)
        .name_range;
    Some((file.file_id(db), range))
}

#[cfg(test)]
mod tests {
    use base_db::fixture::Fixture;

    use super::*;

    #[test]
    fn a_file_tells_what_it_uses() {
        let fixture = Fixture::with_mini_stdlib(
            r#"
//- /app/a/Shop.kt
package a
import a.Priced
class Shop(val fee: Int) : Priced {
    override fun price(): Int = fee
    override fun toString() = "$fee"
    fun other(count: Int): Priced {
        val twice = count
        return object : Priced { override fun price() = twice }
    }
}
fun Shop.more() = Shop(1).price() + this.fee$0
//- /app/a/Priced.kt
package a
interface Priced { fun price(): Int }
"#,
        );
        let (file, _) = fixture.cursor();
        let text = |(file, range): Declared| {
            let text = fixture.vfs.contents(file).unwrap();
            let line = text[..range.start as usize].matches('\n').count() + 1;
            format!("{}@{line}", &text[range.start as usize..range.end as usize])
        };
        let found = file_uses(&fixture.database, file);
        let uses: Vec<String> = found
            .uses
            .iter()
            .map(|(range, at)| format!("{} {}", text((file, *range)), text(*at)))
            .filter(|found| !found.starts_with("Int@"))
            .collect();
        assert_eq!(
            uses,
            [
                "Priced@2 Priced@2",
                "Priced@3 Priced@2",
                "fee@4 fee@3",
                "fee@5 fee@3",
                "Priced@6 Priced@2",
                "Priced@8 Priced@2",
                "Shop@11 Shop@3",
                "Shop@11 Shop@3",
                "price@11 price@4",
                "+@11 plus@18",
                "fee@11 fee@3",
            ]
        );
        let overrides: Vec<String> = found
            .overrides
            .iter()
            .map(|(range, at)| format!("{} {:?}", text((file, *range)), at.map(text)))
            .collect();
        assert_eq!(
            overrides,
            [
                "price@4 Some(\"price@2\")",
                "toString@5 Some(\"toString@3\")",
                "price@8 Some(\"price@2\")"
            ]
        );
    }
}
