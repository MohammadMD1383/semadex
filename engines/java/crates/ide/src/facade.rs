//! semadex: a static member that another engine moves to another class: the functions of a Kotlin
//! file are in a class with the name of the file. The class doesn't have to be there yet, and
//! only what uses the member changes.

use base_db::Db;
use hir::{class_data, resolve_simple_type, ClassId, Definition, Modifiers, Semantics, TypeNs};
use ide_db::{
    imports::{insert_import, insert_static_import},
    search::find_references,
    TextEdit,
};
use rustc_hash::FxHashMap;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize,
};

use crate::{assists::group_edits, rename::SourceChange, FileId, FilePosition};

/// The uses of one file.
#[derive(Default)]
struct Uses {
    /// The names in the code.
    names: Vec<TextRange>,
    /// The names in `import static a.Old.name`.
    imports: Vec<TextRange>,
}

/// Changes what uses the static member at `position` to find it in the class `to`.
pub(crate) fn change(
    db: &dyn Db,
    position: FilePosition,
    to: &str,
) -> Result<SourceChange, String> {
    let sema = Semantics::new(db);
    let unknown = "there is no static member";
    let file = base_db::source_file(db, position.file_id).ok_or(unknown)?;
    let root = base_db::parse(db, file).syntax_node();
    let name = syntax::algo::pick_ident_token(&root, position.offset)
        .and_then(|token| token.parent())
        .and_then(ast::Name::cast)
        .ok_or(unknown)?;
    let member = name.text().to_string();
    let definition = sema.classify_name(file, &name).ok_or(unknown)?;
    let class = match &definition {
        Definition::Method(method) => method.class,
        Definition::Field(field) => field.class,
        _ => return Err(unknown.to_owned()),
    };
    let data = class_data(db, class).ok_or(unknown)?;
    let of_the_name = data.methods.iter().filter(|m| m.name == member).count()
        + data.fields.iter().filter(|f| f.name == member).count();
    let visible = data.methods.iter().filter(|m| {
        !m.is_constructor
            && !m.flags.contains(Modifiers::PRIVATE)
            && !m.flags.contains(Modifiers::SYNTHETIC)
    });
    let is_last = visible.count() + data.fields.len() == 1;

    let mut all: FxHashMap<FileId, Uses> = FxHashMap::default();
    for used in find_references(db, &definition) {
        let uses = all.entry(used.file_id).or_default();
        let list = match in_import(db, used.file_id, used.range) {
            Some(_) => &mut uses.imports,
            None => &mut uses.names,
        };
        list.push(used.range);
    }
    let mut edits = Vec::new();
    let (package, simple) = to.rsplit_once('.').unwrap_or(("", to));
    for (file_id, uses) in &all {
        let file = base_db::source_file(db, *file_id).ok_or(unknown)?;
        let root = base_db::parse(db, file).syntax_node();
        let mut add = |edit| edits.push((*file_id, edit));
        for range in &uses.imports {
            if of_the_name > 1 {
                // The others of the name stay where they are.
                add(insert_static_import(db, file, &format!("{to}.{member}")));
                continue;
            }
            let import = in_import(db, *file_id, *range).and_then(|import| import.name());
            let path = import.ok_or("an import isn't readable")?;
            let range = path.syntax().text_range();
            add(TextEdit::replace(range, format!("{to}.{member}")));
        }
        let mut replaced = Vec::new();
        for range in &uses.names {
            let token = syntax::algo::token_at_offset(&root, range.start())
                .right_biased()
                .ok_or("a use isn't readable")?;
            let owner = owner_of(&token);
            if owner.is_none() && !uses.imports.is_empty() {
                continue;
            }
            let node = token.parent().ok_or("a use isn't readable")?;
            let own_package = package_of(&root);
            let class = match resolve_simple_type(db, &sema.type_scope(file, &node), simple) {
                None if own_package == package => simple,
                None => {
                    add(insert_import(db, file, to));
                    simple
                }
                Some(TypeNs::Class(found))
                    if class_data(db, found)
                        .is_some_and(|data| data.binary_name.replace('/', ".") == to) =>
                {
                    simple
                }
                Some(_) => to,
            };
            match owner {
                Some(owner) => {
                    add(TextEdit::replace(owner, class.to_owned()));
                    replaced.push(owner);
                }
                None => add(TextEdit::replace(*range, format!("{class}.{member}"))),
            }
        }
        for range in unneeded_imports(db, class, *file_id, &replaced, is_last) {
            add(TextEdit::replace(range, String::new()));
        }
    }
    edits.sort_by_key(|(file, edit)| (*file, edit.range.start(), edit.range.end()));
    edits.dedup_by(|a, b| a.0 == b.0 && a.1.range == b.1.range && a.1.new_text == b.1.new_text);
    Ok(group_edits(edits))
}

fn package_of(root: &SyntaxNode) -> String {
    ast::CompilationUnit::cast(root.clone())
        .and_then(|unit| unit.package()?.name())
        .map(|name| name.text().to_string())
        .unwrap_or_default()
}

fn in_import(db: &dyn Db, file: FileId, range: TextRange) -> Option<ast::ImportDecl> {
    let file = base_db::source_file(db, file)?;
    let root = base_db::parse(db, file).syntax_node();
    let token = syntax::algo::token_at_offset(&root, range.start()).right_biased()?;
    token.parent_ancestors().find_map(ast::ImportDecl::cast)
}

/// `a.Old` for the name in `a.Old.name` and `a.Old::name`.
fn owner_of(name: &SyntaxToken) -> Option<TextRange> {
    let before = |token: &SyntaxToken| {
        std::iter::successors(token.prev_token(), SyntaxToken::prev_token)
            .find(|token| !token.kind().is_trivia())
    };
    let dot = before(name).filter(|token| matches!(token.text(), "." | "::"))?;
    let end = before(&dot)?.text_range().end();
    let node = dot.parent()?;
    Some(TextRange::new(node.text_range().start(), end))
}

/// The imports of `class` in a file where nothing else needs them any more.
fn unneeded_imports(
    db: &dyn Db,
    class: ClassId,
    file: FileId,
    replaced: &[TextRange],
    is_gone: bool,
) -> Vec<TextRange> {
    let mut lines = Vec::new();
    let mut is_used = false;
    for used in find_references(db, &Definition::Class(class)) {
        if used.file_id != file {
            continue;
        }
        let Some(import) = in_import(db, file, used.range) else {
            is_used |= !replaced.iter().any(|r| r.contains_range(used.range));
            continue;
        };
        let is_static = import
            .syntax()
            .children_with_tokens()
            .any(|part| part.kind() == SyntaxKind::STATIC_KW);
        // One of a member goes along with the member.
        let is_whole = !is_static || import.is_on_demand();
        if is_whole {
            lines.push((is_static, import.syntax().text_range()));
        }
    }
    let Some(file) = base_db::source_file(db, file) else {
        return Vec::new();
    };
    let text = file.text(db);
    lines.retain(|(is_static, _)| match is_static {
        // What else it is for isn't known, but it can't be of a class that is gone.
        true => is_gone,
        false => !is_used && !replaced.is_empty(),
    });
    let line = |(_, range): (bool, TextRange)| {
        let end = usize::from(range.end());
        let break_ = text[end..].starts_with('\n');
        TextRange::new(
            range.start(),
            range.end() + TextSize::from(u32::from(break_)),
        )
    };
    lines.into_iter().map(line).collect()
}
