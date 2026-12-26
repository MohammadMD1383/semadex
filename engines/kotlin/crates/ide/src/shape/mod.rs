//! semadex: code by its shape, with names that mean what they mean in the
//! project, and what the code would be with another shape.

mod imports;
mod pattern;
mod rewrite;
#[cfg(test)]
mod tests;

use hir::{
    ClassKind, FileId, ItemKind, ItemLocation, Language, Modifiers, RootDatabase, SourceDatabase,
    SourceFile, Ty,
};
use syntax::{SyntaxNode, TextRange};

use crate::TextEdit;
use crate::goto_definition::{NameTarget, name_at};
use pattern::{Capture, Match, Named, Pattern};

/// What is asked for.
pub struct Shape {
    pattern: Pattern,
    /// What replaces the code; an empty text takes it out.
    new: Option<New>,
    /// Placeholders and the types they have to have.
    types: Vec<(String, String)>,
    /// What the names of the pattern have to mean, where that is chosen.
    meanings: Vec<(String, String)>,
}

enum New {
    Nothing,
    Code(Pattern),
}

impl Shape {
    /// Says what is wrong with a pattern, its replacement or the placeholders
    /// in them.
    pub fn read(
        pattern: &str,
        new: Option<&str>,
        types: Vec<(String, String)>,
        meanings: Vec<(String, String)>,
    ) -> Result<Shape, String> {
        let pattern = Pattern::read(pattern)?;
        let known = pattern.placeholders();
        let new = match new.map(str::trim) {
            None => None,
            Some("") => Some(New::Nothing),
            Some(new) => Some(New::Code(Pattern::read_any(new)?)),
        };
        let used = match &new {
            Some(New::Code(new)) => new.placeholders(),
            _ => &[],
        };
        let of_types = types.iter().map(|(name, _)| (name.clone(), false));
        for one in used.iter().cloned().chain(of_types) {
            if !known.contains(&one) {
                let dollars = if one.1 { "$$$" } else { "$" };
                return Err(format!("the pattern has no `{dollars}{}`", one.0));
            }
        }
        Ok(Shape {
            pattern,
            new,
            types,
            meanings,
        })
    }
}

/// Code of the shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeHit {
    pub range: TextRange,
    /// The names of the pattern and what they mean here.
    pub meanings: Vec<(String, String)>,
}

/// What replacing would change in a file.
#[derive(Debug, Clone, Default)]
pub struct ShapeChange {
    pub edits: Vec<TextEdit>,
    /// Places and their new code.
    pub places: Vec<(TextRange, String)>,
    /// Places that stay as they are, and why.
    pub left: Vec<(TextRange, String)>,
    /// Names of the new code that nothing or several things have.
    pub unknown: Vec<String>,
}

/// Said of a variable, a parameter or the like.
const LOCAL: &str = "a local name";
const UNKNOWN: &str = "a name that isn't known";

pub(crate) fn find(db: &RootDatabase, file: FileId, shape: &Shape) -> Vec<ShapeHit> {
    let Some(source) = kotlin(db, file) else {
        return Vec::new();
    };
    if !shape.pattern.may_be_in(source.text(db)) {
        return Vec::new();
    }
    let parse = hir::parse(db, source);
    let found = matches(db, source, shape, parse.root());
    let hits = found.into_iter().map(|(found, meanings)| ShapeHit {
        range: found.range,
        meanings,
    });
    hits.collect()
}

/// Replaces code of the shape by the new one.
pub(crate) fn replace(
    db: &RootDatabase,
    file: FileId,
    shape: &Shape,
) -> Result<ShapeChange, String> {
    let new = match &shape.new {
        Some(New::Code(new)) => Some(new),
        _ => None,
    };
    let mut change = ShapeChange::default();
    let Some(source) = kotlin(db, file).filter(|file| shape.pattern.may_be_in(file.text(db)))
    else {
        return Ok(change);
    };
    let parse = hir::parse(db, source);
    let mut found = Vec::new();
    for (one, _) in matches(db, source, shape, parse.root()) {
        match rewrite::obstacle(parse.text(), new, &one)? {
            Some(why) => change.left.push((one.range, why)),
            None => found.push(one),
        }
    }
    let rewriter = rewrite::Rewriter {
        text: parse.text(),
        matches: found,
        new,
    };
    rewriter.write(&mut change);
    if !change.edits.is_empty() {
        imports::follow(db, source, &parse, &rewriter, &mut change);
    }
    Ok(change)
}

fn kotlin(db: &RootDatabase, file: FileId) -> Option<SourceFile> {
    db.source_file(file)
        .filter(|source| source.language(db) == Language::Kotlin)
}

type Meanings = Vec<(String, String)>;

fn matches<'t>(
    db: &'t RootDatabase,
    file: SourceFile,
    shape: &Shape,
    root: SyntaxNode<'t>,
) -> Vec<(Match<'t>, Meanings)> {
    let text: &'t str = file.text(db);
    let mut kept = Vec::new();
    for found in shape.pattern.find(text, root) {
        let mut meanings: Meanings = Vec::new();
        let is_meant = found.names.iter().all(|named| {
            let meaning = meaning(db, file, named);
            meanings.extend(meaning.clone().map(|meaning| (named.name.clone(), meaning)));
            meaning.is_some()
        });
        meanings.sort();
        meanings.dedup();
        let is_chosen = shape.meanings.iter().all(|(name, chosen)| {
            let mut own = meanings.iter().filter(|(own, _)| own == name);
            own.all(|(_, meaning)| meaning == chosen)
        });
        let has_types = || {
            shape.types.iter().all(|(name, wanted)| {
                let capture = found.capture(name);
                capture.is_some_and(|capture| has_type(db, file, capture, wanted))
            })
        };
        if is_meant && is_chosen && has_types() {
            kept.push((found, meanings));
        }
    }
    kept
}

/// What a name stands for; `None` when the pattern means something else.
fn meaning(db: &RootDatabase, file: SourceFile, named: &Named<'_>) -> Option<String> {
    let found = name_at(db, file.file_id(db), named.at.start_byte());
    let declarations = match found.map(|name| name.target) {
        Some(NameTarget::Declarations(declarations)) => declarations,
        Some(NameTarget::Local { .. }) => {
            let is_same = named.package.is_none() && !named.is_member;
            return is_same.then(|| LOCAL.to_owned());
        }
        None => Vec::new(),
    };
    let Some(first) = declarations.first() else {
        let is_same = named.package.is_none() && !named.is_member;
        return is_same.then(|| UNKNOWN.to_owned());
    };
    let is_named = |shown: &str| match &named.package {
        Some(package) => shown == format!("{package}.{}", named.name),
        None => true,
    };
    if named.is_member {
        let class = declarations
            .iter()
            .find_map(|one| class_of_static(db, *one))?;
        let is_same = class.rsplit('.').next() == Some(&named.name) && is_named(&class);
        return is_same.then_some(class);
    }
    let mut shown: Vec<String> = declarations
        .iter()
        .map(|one| qualified_name(db, *one))
        .collect();
    shown.sort();
    shown.dedup();
    let shown = match &shown[..] {
        [_] => shown.remove(0),
        // Overloads from several places: the first, unless the pattern says.
        _ => {
            let chosen = shown
                .iter()
                .find(|one| named.package.is_some() && is_named(one));
            chosen
                .cloned()
                .unwrap_or_else(|| qualified_name(db, *first))
        }
    };
    is_named(&shown).then_some(shown)
}

/// `package.Outer.name`; of a constructor its class.
fn qualified_name(db: &RootDatabase, declaration: ItemLocation) -> String {
    let tree = hir::item_tree(db, declaration.container);
    let mut names = Vec::new();
    let mut next = Some(declaration.item);
    while let Some(id) = next {
        let item = tree.item(id);
        if item.kind != ItemKind::Constructor {
            names.push(item.name.to_string());
        }
        next = item.parent;
    }
    if !tree.package.is_root() {
        names.push(tree.package.to_string());
    }
    names.reverse();
    names.join(".")
}

/// The class before the `.` of `Shop.open`, which is an object, has `open`
/// in its companion or is of Java.
fn class_of_static(db: &RootDatabase, declaration: ItemLocation) -> Option<String> {
    let tree = hir::item_tree(db, declaration.container);
    let item = tree.item(declaration.item);
    let mut class = item.parent?;
    let kind = tree.item(class).kind;
    let is_static = item.modifiers.contains(Modifiers::STATIC)
        || item.kind == ItemKind::EnumEntry
        || item.kind.is_classifier()
        || matches!(
            kind,
            ItemKind::Class(ClassKind::Object | ClassKind::CompanionObject)
        );
    if !is_static {
        return None;
    }
    if kind == ItemKind::Class(ClassKind::CompanionObject) {
        class = tree.item(class).parent?;
    }
    let item = class;
    Some(qualified_name(
        db,
        ItemLocation {
            item,
            ..declaration
        },
    ))
}

/// The type of an expression that a gap stands for.
fn type_of(db: &RootDatabase, file: SourceFile, capture: &Capture<'_>) -> Option<Ty> {
    let node = *capture.nodes.first()?;
    let range = node.byte_range();
    pattern::is_expression(node)
        .then(|| hir::expression_type(db, file, file.text(db), range))
        .flatten()
}

/// Whether the code has a type that is written or named like this, or
/// builds on one. What may be `null` is only `String?`.
fn has_type(db: &RootDatabase, file: SourceFile, capture: &Capture<'_>, wanted: &str) -> bool {
    let plain = |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };
    let wanted = plain(wanted);
    let (wanted, may_be_null) = match wanted.strip_suffix('?') {
        Some(wanted) => (wanted, true),
        None => (&wanted[..], false),
    };
    let is_wanted = |shown: &str, class: Option<ItemLocation>| {
        let shown = plain(shown);
        let is_class = |class| {
            let full = qualified_name(db, class);
            full == wanted || full.rsplit('.').next() == Some(wanted)
        };
        shown == wanted || class.is_some_and(is_class)
    };
    let Some(node) = capture.nodes.first() else {
        return false;
    };
    if pattern::sort_of(*node) == pattern::Sort::Type {
        let text = &file.text(db)[node.byte_range()];
        let is_nullable = text.ends_with('?');
        let last = pattern::leaves(*node)
            .filter(|leaf| leaf.kind() == "type_identifier")
            .last();
        let class = last
            .and_then(|name| name_at(db, file.file_id(db), name.start_byte()))
            .and_then(|name| match name.target {
                NameTarget::Declarations(declarations) => declarations.first().copied(),
                NameTarget::Local { .. } => None,
            })
            .filter(|_| node.kind() == "user_type" && !text.contains('<'));
        return (!is_nullable || may_be_null) && is_wanted(text.trim_end_matches('?'), class);
    }
    let Some(ty) = type_of(db, file, capture) else {
        return false;
    };
    let shown = hir::display_type(db, &ty);
    if shown.ends_with('?') && !may_be_null {
        return false;
    }
    let types = hir::Types::new(db, file);
    let ty = ty.non_null();
    let shown = hir::display_type(db, &ty);
    is_wanted(&shown, None)
        || types.member_holders(&ty).iter().any(|holder| {
            let supers = types.all_supertypes(holder).into_iter();
            [holder.clone()].into_iter().chain(supers).any(|class| {
                let location = class.class;
                is_wanted(&hir::display_type(db, &Ty::Class(class)), Some(location))
            })
        })
}
