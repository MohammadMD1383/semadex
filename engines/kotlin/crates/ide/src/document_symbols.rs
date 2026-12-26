//! `textDocument/documentSymbol`: the file's declarations as a tree.

use hir::{FileId, ItemId, ItemTree, RootDatabase, Signature, SourceDatabase};
use syntax::ast::AstNode;
use syntax::ast::kotlin::PropertyDeclaration;
use syntax::{SyntaxNode, TextRange};

use crate::SymbolKind;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DocumentSymbol {
    pub name: String,
    pub kind: SymbolKind,
    /// The signature, briefly: a type or a parameter list.
    pub detail: Option<String>,
    pub range: TextRange,
    pub selection_range: TextRange,
    pub deprecated: bool,
    pub children: Vec<DocumentSymbol>,
}

pub(crate) fn document_symbols(db: &RootDatabase, file: FileId) -> Vec<DocumentSymbol> {
    let Some(source) = db.source_file(file) else {
        return Vec::new();
    };
    let tree = hir::file_item_tree(db, source);
    let source_map = hir::file_item_source_map(db, source);
    let parse = hir::parse(db, source);
    tree.top_level
        .iter()
        .map(|index| symbol(&tree, &source_map, parse.root(), *index))
        .collect()
}

/// semadex: with the accessors of a property on lines of their own, which stand beside it in the
/// tree.
fn whole(root: SyntaxNode<'_>, range: TextRange) -> TextRange {
    let end = root
        .named_descendant_for_byte_range(range.start as usize, range.end as usize)
        .and_then(PropertyDeclaration::cast)
        .and_then(|property| Some(property.accessors().last()?.end_byte() as u32))
        .unwrap_or(range.end);
    TextRange {
        end: end.max(range.end),
        ..range
    }
}

fn symbol(
    tree: &ItemTree,
    source_map: &hir::ItemSourceMap,
    root: SyntaxNode<'_>,
    index: ItemId,
) -> DocumentSymbol {
    let item = tree.item(index);
    let ranges = source_map.ranges(index);
    DocumentSymbol {
        name: item.name.to_string(),
        kind: SymbolKind::of(item.kind, item.parent.is_some()),
        detail: detail(&item.signature),
        range: whole(root, ranges.range),
        selection_range: ranges.name_range,
        deprecated: item.modifiers.contains(hir::Modifiers::DEPRECATED),
        children: item
            .children
            .iter()
            .map(|child| symbol(tree, source_map, root, *child))
            .collect(),
    }
}

fn detail(signature: &Signature) -> Option<String> {
    match signature {
        Signature::Function {
            parameters,
            return_type,
            ..
        } => {
            let parameters: Vec<String> = parameters
                .iter()
                .map(|parameter| match &parameter.type_ref {
                    Some(type_ref) => {
                        format!("{}: {}", parameter.name, hir::type_ref_text(type_ref))
                    }
                    None => parameter.name.to_string(),
                })
                .collect();
            let result = return_type
                .as_ref()
                .map(|type_ref| format!(": {}", hir::type_ref_text(type_ref)))
                .unwrap_or_default();
            Some(format!("({}){result}", parameters.join(", ")))
        }
        Signature::Property {
            type_ref: Some(type_ref),
            ..
        } => Some(hir::type_ref_text(type_ref)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use base_db::fixture::Fixture;

    use super::*;

    #[test]
    fn a_property_ends_with_its_accessors() {
        let fixture = Fixture::parse(
            "\n//- /app/A.kt\nval a$0: Int\n    get() {\n        return 1\n    }\nval b = 1\nclass X {\n    var c = 0\n        private set\n}\n",
        );
        let (file, _) = fixture.cursor();
        let text = fixture.vfs.contents(file).unwrap();
        let symbols = document_symbols(&fixture.database, file);
        let shown = |symbol: &DocumentSymbol| {
            text[symbol.range.start as usize..symbol.range.end as usize].to_owned()
        };
        assert!(shown(&symbols[0]).ends_with("return 1\n    }"));
        assert_eq!(shown(&symbols[1]), "val b = 1");
        assert!(shown(&symbols[2].children[0]).ends_with("private set"));
    }
}
