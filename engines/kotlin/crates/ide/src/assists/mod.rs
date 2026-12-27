//! semadex: refactorings and conversions of Kotlin code, for `textDocument/codeAction`.
//!
//! An assist looks at the selected code and says what it would do, or why it can't. It is made
//! again with the name that was chosen when it is resolved.

mod convert;
pub(crate) mod extract;
mod hierarchy;
mod inline;
mod java;
mod members;
mod quickfix;
mod relocate;
mod restructure;
mod signature;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use hir::{
    FileId, InferenceResult, ItemLocation, Language, Local, LocalId, Reference, RootDatabase,
    SourceDatabase, SourceFile, Ty,
};
use syntax::{Parse, SyntaxNode, TextRange};

use crate::diagnostics::TextEdit;
use crate::diagnostics::imports::ImportPlacement;
use crate::references::SourceChange;
use java::not_in_java;
pub use java::{FromJava, InJava, JavaChange, JavaParameter};
pub(crate) use signature::follow_java;

/// What can be done with the selected code.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Assist {
    /// To ask for its change.
    pub id: &'static str,
    pub title: String,
    /// As LSP names it, such as `refactor.extract`.
    pub kind: &'static str,
    /// The name it gives to something new, which can be another one.
    pub new_name: Option<String>,
    /// Why it can't be done here.
    pub disabled: Option<String>,
}

/// An assist with what it changes.
struct Offer {
    assist: Assist,
    change: SourceChange,
}

type Change = Result<SourceChange, String>;

impl Offer {
    fn new(id: &'static str, title: &str, kind: &'static str, change: Change) -> Offer {
        // A type that isn't known has no way to be written.
        let change = change.and_then(|change| {
            let mut edits = change.edits.iter().flat_map(|(_, edits)| edits);
            match edits.any(|edit| edit.new_text.contains("{error}")) {
                true => Err("a type it has to write isn't known".to_owned()),
                false => Ok(change),
            }
        });
        let (change, disabled) = match change {
            Ok(change) => (change, None),
            Err(why) => (SourceChange::default(), Some(why)),
        };
        Offer {
            assist: Assist {
                id,
                title: title.to_owned(),
                kind,
                new_name: None,
                disabled,
            },
            change,
        }
    }

    fn named(mut self, name: &str) -> Offer {
        self.assist.new_name = Some(name.to_owned());
        self
    }
}

/// The selected code, and everything to answer questions about it.
struct Context<'db> {
    db: &'db RootDatabase,
    source: SourceFile,
    parse: Arc<Parse>,
    inference: Arc<InferenceResult>,
    /// Without the space around it.
    range: TextRange,
    /// The name that was chosen.
    name: Option<String>,
    /// Whether the change is wanted, not only what there is to choose from.
    chosen: bool,
    /// Takes what Java code needs, if the client sees to that.
    java: Option<java::Sink>,
}

type Make = fn(&Context<'_>) -> Vec<Offer>;

/// What makes offers, with how their ids start.
const ASSISTS: [(&[&str], Make); 13] = [
    (&["fix.", "create."], quickfix::offers),
    (&["implement", "override"], members::offers),
    (
        &[
            "extract.interface",
            "extract.superclass",
            "pull.up",
            "push.down",
        ],
        hierarchy::offers,
    ),
    (&["extract.variable"], |c| {
        extract::variable(c).into_iter().collect()
    }),
    (&["extract.typealias"], |c| {
        restructure::type_alias(c).into_iter().collect()
    }),
    (&["invert"], |c| {
        restructure::invert(c).into_iter().collect()
    }),
    (&["parameter.object"], |c| {
        restructure::parameter_object(c).into_iter().collect()
    }),
    (&["extract.constant"], |c| {
        extract::constant(c).into_iter().collect()
    }),
    (&["extract.function"], |c| {
        extract::function(c).into_iter().collect()
    }),
    (&["inline"], |c| inline::inline(c).into_iter().collect()),
    (&["signature"], |c| {
        signature::change(c).into_iter().collect()
    }),
    (&["delete"], |c| signature::delete(c).into_iter().collect()),
    (&[""], convert::offers),
];

/// What can be done with the code in `range` of `file`.
pub(crate) fn assists(
    db: &RootDatabase,
    file: FileId,
    range: TextRange,
    changes_java: bool,
) -> Vec<Assist> {
    let Some(mut context) = Context::new(db, file, range, None) else {
        return Vec::new();
    };
    context.java = changes_java.then(java::Sink::default);
    let offers = ASSISTS.iter().flat_map(|(_, make)| make(&context));
    offers.map(|offer| offer.assist).collect()
}

/// The change of the assist `id`, with the name that was chosen, and what Java code needs then
/// if `changes_java` says that the client sees to it.
pub(crate) fn resolve(
    db: &RootDatabase,
    file: FileId,
    range: TextRange,
    id: &str,
    name: Option<&str>,
    changes_java: bool,
) -> Result<(SourceChange, Vec<InJava>), String> {
    let context = Context::new(db, file, range, name.map(str::to_owned));
    let mut context = context.ok_or("not a Kotlin file of the project without syntax errors")?;
    context.chosen = true;
    context.java = changes_java.then(java::Sink::default);
    let mut makers = ASSISTS.iter();
    let maker = makers.find(|(ids, _)| ids.iter().any(|start| id.starts_with(start)));
    let offers = maker.map_or_else(Vec::new, |(_, make)| make(&context));
    let offer = offers.into_iter().find(|offer| offer.assist.id == id);
    let offer = offer.ok_or("the code has changed; ask for the fixes again")?;
    match offer.assist.disabled {
        Some(why) => Err(why),
        None => {
            let mut change = offer.change;
            said_public(db, &mut change);
            Ok((change, context.for_java()))
        }
    }
}

/// Writes `public` in front of what a change adds to a library in explicit API mode.
fn said_public(db: &RootDatabase, change: &mut SourceChange) {
    for (file, edits) in &mut change.edits {
        let Some(source) = db.source_file(*file) else {
            continue;
        };
        if hir::compiler_options(db, source).explicit_api == hir::WarningLevel::Disabled {
            continue;
        }
        edits.sort_by_key(|edit| edit.range.start);
        let old = hir::parse(db, source);
        let mut text = String::new();
        let mut at = 0;
        // Where the text of each edit is afterwards.
        let mut places = Vec::new();
        for edit in edits.iter() {
            let Some(kept) = old.text().get(at..edit.range.start as usize) else {
                return;
            };
            text.push_str(kept);
            places.push(text.len());
            text.push_str(&edit.new_text);
            at = edit.range.end as usize;
        }
        text.push_str(&old.text()[at..]);
        let new = syntax::parse(text.as_str().into(), Language::Kotlin);
        for start in crate::diagnostics::explicit_api::unsaid(&new)
            .into_iter()
            .rev()
        {
            let index = places.partition_point(|place| *place <= start);
            let Some(index) = index.checked_sub(1) else {
                continue;
            };
            let within = start - places[index];
            if within < edits[index].new_text.len() {
                edits[index].new_text.insert_str(within, "public ");
            }
        }
    }
}

impl<'db> Context<'db> {
    fn new(
        db: &'db RootDatabase,
        file: FileId,
        range: TextRange,
        name: Option<String>,
    ) -> Option<Context<'db>> {
        let source = db.source_file(file)?;
        let parse = hir::parse(db, source);
        if source.language(db) != Language::Kotlin || !parse.errors().is_empty() {
            return None;
        }
        let text = parse.text().get(range.as_range())?;
        let start = range.start as usize + (text.len() - text.trim_start().len());
        let end = (range.end as usize - (text.len() - text.trim_end().len())).max(start);
        let start = if text.trim().is_empty() {
            range.start as usize
        } else {
            start
        };
        Some(Context {
            db,
            source,
            inference: hir::infer_file(db, source),
            range: TextRange::new(start, end.max(start)),
            parse,
            name,
            chosen: false,
            java: None,
        })
    }

    fn for_java(&self) -> Vec<InJava> {
        self.java
            .as_ref()
            .map_or_else(Vec::new, |java| java.borrow().clone())
    }

    fn text(&self, node: SyntaxNode<'_>) -> &str {
        self.parse.text_of(node)
    }

    /// The outermost node that is exactly the selected code.
    fn selected(&self) -> Option<SyntaxNode<'_>> {
        let (start, end) = (self.range.start as usize, self.range.end as usize);
        let mut node = self
            .parse
            .root()
            .named_descendant_for_byte_range(start, end)?;
        if TextRange::of(node) != self.range {
            return None;
        }
        while let Some(parent) = node.parent().filter(|p| TextRange::of(*p) == self.range) {
            node = parent;
        }
        Some(node)
    }

    fn file(&self) -> FileId {
        self.source.file_id(self.db)
    }

    fn change(&self, edits: Vec<TextEdit>) -> SourceChange {
        SourceChange {
            edits: vec![(self.file(), edits)],
            created: Vec::new(),
        }
    }

    /// The chosen name if it can be one.
    fn name_or(&self, suggested: &str) -> Result<String, String> {
        let Some(name) = &self.name else {
            return Ok(suggested.to_owned());
        };
        match syntax::names::is_plain_identifier(name) {
            true => Ok(name.clone()),
            false => Err(format!("`{name}` isn't a valid Kotlin name")),
        }
    }

    /// The node of a name.
    fn node_at(&self, range: TextRange) -> Option<SyntaxNode<'_>> {
        let (start, end) = (range.start as usize, range.end as usize);
        self.parse
            .root()
            .named_descendant_for_byte_range(start, end)
    }

    /// The name the selection is about: the one there, or that of the declaration that is
    /// selected or starts in its line.
    fn target_name(&self) -> Option<SyntaxNode<'_>> {
        let start = self.range.start as usize;
        let end = (self.range.end as usize)
            .max(start + 1)
            .min(self.parse.text().len());
        let there = self
            .parse
            .root()
            .named_descendant_for_byte_range(start, end)?;
        let is_word = |n: SyntaxNode<'_>| is_name(n) || n.kind() == "type_identifier";
        if is_word(there) {
            return Some(there);
        }
        let first = self
            .parse
            .root()
            .named_descendant_for_byte_range(start, start + 1)?;
        let mut around = ancestors(first).filter(|n| n.start_byte() == start);
        let declaration = around.find(|n| n.kind().ends_with("_declaration"))?;
        if declaration.end_byte() < self.range.end as usize {
            return None;
        }
        let variable =
            syntax::named_children(declaration).find(|n| n.kind() == "variable_declaration");
        syntax::named_children(variable.unwrap_or(declaration)).find(|n| is_word(*n))
    }

    /// The type of an expression, with the smart casts there.
    fn type_of(&self, expression: SyntaxNode<'_>) -> Option<Ty> {
        let range = TextRange::of(expression).as_range();
        hir::expression_type(self.db, self.source, self.parse.text(), range)
    }

    /// What is visible at a name: the locals with their smart casts, and the receivers.
    fn scope_at(&self, name: SyntaxNode<'_>) -> Option<hir::CompletionScope> {
        let text = self.parse.shared_text().clone();
        hir::completion_scope(self.db, self.source, text, name.start_byte() as u32, false)
    }

    /// A type as it is written in this file, and what has to be imported for it.
    fn written(&self, ty: &Ty) -> (String, Vec<String>) {
        let mut text = String::new();
        let mut imports = Vec::new();
        for part in hir::display_type_parts(self.db, ty) {
            if let Some(package) = part.class.and_then(|class| self.package_to_say(class)) {
                text.push_str(&format!("{package}.{}", part.text));
                continue;
            }
            text.push_str(&part.text);
            if let Some(import) = part.class.and_then(|class| self.import_of(class)) {
                imports.push(import);
            }
        }
        // `T!`, a type of Java, can't be written.
        (text.replace('!', ""), imports)
    }

    /// The package of a class whose name means another one here, so an import would change what
    /// is written already.
    fn package_to_say(&self, class: ItemLocation) -> Option<String> {
        let tree = hir::item_tree(self.db, class.container);
        let mut item = class.item;
        while let Some(parent) = tree.item(item).parent {
            item = parent;
        }
        let path = hir::Path::new([tree.item(item).name]);
        match hir::resolve_type_path(self.db, self.source, &path, self.range.start as usize) {
            hir::Resolution::Declaration(found)
                if found.item != item || found.container != class.container =>
            {
                let there = hir::item_tree(self.db, found.container);
                // A class of the default imports gives way to an import.
                let is_default = hir::DEFAULT_IMPORT_PACKAGES
                    .iter()
                    .chain(hir::PLATFORM_DEFAULT_IMPORT_PACKAGES)
                    .any(|package| *package == there.package.to_string());
                (!is_default && !tree.package.is_root()).then(|| tree.package.to_string())
            }
            _ => None,
        }
    }

    /// What to import to name a top-level declaration here, unless that is possible already.
    fn import_of(&self, declaration: ItemLocation) -> Option<String> {
        let tree = hir::item_tree(self.db, declaration.container);
        let mut item = declaration.item;
        while let Some(parent) = tree.item(item).parent {
            item = parent;
        }
        let name = tree.item(item).name;
        let path = hir::Path::new([name]);
        let there = hir::resolve_type_path(self.db, self.source, &path, self.range.start as usize);
        let outer = ItemLocation {
            item,
            ..declaration
        };
        let known = match there {
            hir::Resolution::Declaration(found) => {
                found == outer || self.is_same_by_default(found, outer)
            }
            _ => false,
        };
        let package = tree.package.to_string();
        (!known && !package.is_empty()).then(|| format!("{package}.{name}"))
    }

    /// `kotlin.text.StringBuilder` is `java.lang.StringBuilder` by another name, which common code
    /// has too.
    fn is_same_by_default(&self, found: ItemLocation, class: ItemLocation) -> bool {
        let there = hir::item_tree(self.db, found.container);
        let package = there.package.to_string();
        let own = hir::item_tree(self.db, class.container).package.to_string();
        let item = there.item(found.item);
        let is_alias = item.kind == hir::ItemKind::TypeAlias
            || item.modifiers.contains(hir::Modifiers::EXPECT);
        is_alias
            && hir::DEFAULT_IMPORT_PACKAGES.contains(&package.as_str())
            && own.starts_with("java.")
    }

    fn import_edits(&self, mut imports: Vec<String>) -> Vec<TextEdit> {
        imports.sort();
        imports.dedup();
        if imports.is_empty() {
            return Vec::new();
        }
        vec![ImportPlacement::of(&self.parse).edit_all(&imports)]
    }

    /// The local that a name in a body means.
    fn local(&self, name: SyntaxNode<'_>) -> Option<(LocalId, &Local)> {
        match self.inference.name_at(name.start_byte() as u32)?.reference {
            Reference::Local(id) => Some((id, self.inference.local(id))),
            _ => None,
        }
    }

    fn declaration(&self, name: SyntaxNode<'_>) -> Option<ItemLocation> {
        match self.inference.name_at(name.start_byte() as u32)?.reference {
            Reference::Declaration(location) => Some(location),
            _ => None,
        }
    }

    /// One of the functions of a package that a name can mean, when which isn't known.
    fn any_of_package(&self, name: SyntaxNode<'_>) -> Option<ItemLocation> {
        let found = self.inference.name_at(name.start_byte() as u32)?;
        let Reference::Candidates(all) = &found.reference else {
            return None;
        };
        let package = |location: &ItemLocation| {
            let tree = hir::item_tree(self.db, location.container);
            let is_top = tree.item(location.item).parent.is_none();
            is_top.then(|| tree.package.to_string())
        };
        let first = package(all.first()?)?;
        let same = all.iter().all(|one| package(one).as_ref() == Some(&first));
        same.then(|| all[0])
    }

    /// The space a line starts with.
    fn indent(&self, offset: usize) -> &str {
        let text = self.parse.text();
        let start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line = &text[start..];
        &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
    }
}

fn insert(at: usize, text: impl Into<String>) -> TextEdit {
    TextEdit {
        range: TextRange::new(at, at),
        new_text: text.into(),
    }
}

fn replace(node: SyntaxNode<'_>, text: impl Into<String>) -> TextEdit {
    TextEdit {
        range: TextRange::of(node),
        new_text: text.into(),
    }
}

/// The node and what it is in, from the inside out.
fn ancestors(node: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    std::iter::successors(Some(node), |node| node.parent())
}

fn is_name(node: SyntaxNode<'_>) -> bool {
    matches!(node.kind(), "simple_identifier" | "interpolated_identifier")
}

/// Whether an assignment writes this variable, not only something in its value.
fn is_reassigned(context: &Context<'_>, node: SyntaxNode<'_>) -> bool {
    if node.next_named_sibling().is_some()
        || !crate::references::is_written(&context.parse, TextRange::of(node))
    {
        return false;
    }
    // `list += 1` for a `val list` changes the list.
    let is_val = context.local(node).is_some_and(|(_, local)| {
        !matches!(
            local.kind,
            hir::LocalKind::Variable | hir::LocalKind::MemberVariable
        )
    });
    let assignment = ancestors(node).find(|n| n.kind() == "assignment");
    !is_val || assignment.is_none_or(|it| syntax::has_token(it, "="))
}

/// Whether the node gives a value where it is.
fn is_expression(node: SyntaxNode<'_>) -> bool {
    let kind = node.kind();
    let parent = node.parent().map_or("", |p| p.kind());
    match kind {
        "simple_identifier" => {
            let first = node.prev_named_sibling().is_none();
            match parent {
                "navigation_suffix"
                | "variable_declaration"
                | "parameter"
                | "class_parameter"
                | "function_declaration"
                | "identifier"
                | "callable_reference"
                | "import_header"
                | "directly_assignable_expression"
                | "catch_block"
                | "enum_entry" => false,
                // The name of a named argument.
                "value_argument" => {
                    !syntax::has_token(node.parent().unwrap_or(node), "=") || !first
                }
                "call_expression" => false,
                _ => true,
            }
        }
        "jump_expression" | "directly_assignable_expression" => false,
        "interpolated_expression" => false,
        "parenthesized_expression"
        | "string_literal"
        | "integer_literal"
        | "long_literal"
        | "hex_literal"
        | "bin_literal"
        | "unsigned_literal"
        | "real_literal"
        | "boolean_literal"
        | "character_literal"
        | "null_literal"
        | "lambda_literal"
        | "object_literal"
        | "callable_reference"
        | "collection_literal"
        | "anonymous_function" => true,
        _ => {
            // `x.name` of `x.name()` is no value.
            let is_called = parent == "call_expression" && node.prev_named_sibling().is_none();
            kind.ends_with("_expression")
                && parent != "directly_assignable_expression"
                && !(is_called && kind == "navigation_expression")
        }
    }
}

/// An `override` of something that isn't found, as the class above comes from a missing library.
fn overrides_unknown(context: &Context<'_>, item: hir::ItemId) -> Result<(), String> {
    let tree = hir::file_item_tree(context.db, context.source);
    let location = hir::ItemLocation::in_file(context.source, item);
    let says_so = tree.item(item).modifiers.contains(hir::Modifiers::OVERRIDE);
    if says_so && hir::overridden_directly(context.db, location).is_empty() {
        return Err("it overrides something that isn't found".to_owned());
    }
    Ok(())
}

/// Whether a member overrides another or is overridden.
fn is_overridden(context: &Context<'_>, member: ItemLocation) -> bool {
    let family = hir::override_family(context.db, member);
    let name = hir::item_tree(context.db, member.container)
        .item(member.item)
        .name;
    family.len() > 1
        || !crate::references::local_overrides(context.db, &family, name.as_str()).is_empty()
}

/// More members at the end of a class body.
fn at_end(context: &Context<'_>, body: SyntaxNode<'_>, code: &str, indent: &str) -> TextEdit {
    let close = body.end_byte() - 1;
    let before = context.parse.text()[..close].trim_end();
    // The entries of an enum end with a `;` when there is more.
    let last = syntax::named_children(body).last();
    let ends_entries = body.kind() == "enum_class_body"
        && last.is_none_or(|n| n.kind() == "enum_entry")
        && !before.ends_with(';');
    let gap = match (ends_entries, before.ends_with('{')) {
        (true, _) => ";\n\n",
        (false, true) => "\n",
        (false, false) => "\n\n",
    };
    TextEdit {
        range: TextRange::new(before.len(), close),
        new_text: format!("{gap}{code}\n{indent}"),
    }
}

fn syntax_has(node: SyntaxNode<'_>, kind: &str) -> bool {
    syntax::descendants(node).any(|n| n.kind() == kind)
}

/// The names in a piece of code, those of declarations and arguments included.
fn names(node: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    // `name =` before an argument is no use of a value.
    let is_label = |n: SyntaxNode<'_>| {
        n.parent().is_some_and(|p| p.kind() == "value_argument")
            && n.next_sibling().is_some_and(|next| next.kind() == "=")
    };
    syntax::descendants(node).filter(move |n| is_name(*n) && !is_label(*n))
}

/// Whether a name is the start of a chain and not what comes after a dot.
fn is_unqualified(name: SyntaxNode<'_>) -> bool {
    name.parent()
        .is_none_or(|p| p.kind() != "navigation_suffix")
}

/// `orderTotal` for `order.getOrderTotal()`, or a name after the kind of value.
fn suggested_name(context: &Context<'_>, expression: SyntaxNode<'_>) -> String {
    let mut node = expression;
    let word = loop {
        let last = syntax::named_children(node).last();
        match (node.kind(), last) {
            ("call_expression", _)
            | ("postfix_expression", _)
            | ("as_expression", _)
            | ("indexing_expression", _) => match syntax::named_children(node).next() {
                Some(first) => node = first,
                None => break "",
            },
            (
                "navigation_expression" | "navigation_suffix" | "parenthesized_expression",
                Some(l),
            ) => {
                node = l;
            }
            ("simple_identifier", _) => break context.text(node),
            ("string_literal", _) => break "text",
            ("integer_literal" | "real_literal" | "long_literal", _) => break "number",
            ("equality_expression" | "comparison_expression" | "check_expression", _)
            | ("conjunction_expression" | "disjunction_expression" | "prefix_expression", _) => {
                break "condition";
            }
            ("lambda_literal", _) => break "block",
            ("collection_literal", _) => break "items",
            _ => break "",
        }
    };
    let word = ["get", "to", "as", "create", "build", "find", "load"]
        .iter()
        .find_map(|p| {
            word.strip_prefix(p)
                .filter(|r| r.starts_with(char::is_uppercase))
        })
        .unwrap_or(word);
    let mut letters = word.trim_matches('`').chars();
    let name = match letters.next() {
        Some(first) => first.to_lowercase().chain(letters).collect(),
        None => "value".to_owned(),
    };
    let name = match syntax::names::is_plain_identifier(&name) {
        true => name,
        false => "value".to_owned(),
    };
    // Nothing in the declaration around it may have that name already.
    let around = ancestors(expression)
        .filter(|n| n.kind().ends_with("_declaration"))
        .last();
    let around = around.unwrap_or(context.parse.root());
    let free = names(around).filter(|n| is_unqualified(*n));
    let taken: Vec<&str> = free.map(|n| context.text(n)).collect();
    unique(&name, |name| taken.contains(&name))
}

fn unique(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_owned();
    }
    let numbered = (2..).map(|n| format!("{name}{n}"));
    numbered.into_iter().find(|n| !taken(n)).unwrap_or_default()
}

/// `code` with the indentation `to` instead of `from`. `start` is where the code starts in its
/// file; the lines in `literal` stay as they are, because they are text.
fn reindented(code: &str, start: usize, from: &str, to: &str, literal: &[TextRange]) -> String {
    let mut out = String::with_capacity(code.len());
    let mut at = start;
    for (i, line) in code.split_inclusive('\n').enumerate() {
        let is_text = literal
            .iter()
            .any(|r| (r.start as usize) < at && at < r.end as usize);
        match line.strip_prefix(from) {
            Some(rest) if i > 0 && !is_text && !line.trim().is_empty() => {
                out.push_str(to);
                out.push_str(rest);
            }
            _ => out.push_str(line),
        }
        at += line.len();
    }
    out
}

/// The strings of a piece of code that go over several lines.
fn long_strings(context: &Context<'_>, node: SyntaxNode<'_>) -> Vec<TextRange> {
    with_accessors(node)
        .into_iter()
        .flat_map(syntax::descendants)
        .filter(|n| n.kind() == "string_literal" && context.text(*n).contains('\n'))
        .map(TextRange::of)
        .collect()
}

/// The lines that `range` is in, when nothing else is in them, with the last line break.
fn whole_lines(text: &str, range: TextRange) -> TextRange {
    let (start, end) = (range.start as usize, range.end as usize);
    let line = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let next = text[end..].find('\n').map_or(text.len(), |i| end + i + 1);
    match text[line..start].trim().is_empty() && text[end..next].trim().is_empty() {
        true => TextRange::new(line, next),
        false => range,
    }
}

/// Changes to several files.
struct Changes<'db> {
    db: &'db RootDatabase,
    contexts: Vec<(FileId, std::rc::Rc<Context<'db>>)>,
    edits: Vec<(FileId, Vec<TextEdit>)>,
    imports: Vec<(FileId, Vec<String>)>,
    created: Vec<(std::path::PathBuf, String)>,
    /// The code that a file has the imports for, by where it starts.
    imported: Vec<(FileId, usize)>,
    /// What goes along, so it can be private.
    moving: Vec<ItemLocation>,
}

impl<'db> Changes<'db> {
    fn new(from: &Context<'db>) -> Changes<'db> {
        Changes::of(from.db)
    }

    fn of(db: &'db RootDatabase) -> Changes<'db> {
        Changes {
            db,
            contexts: Vec::new(),
            edits: Vec::new(),
            imports: Vec::new(),
            created: Vec::new(),
            imported: Vec::new(),
            moving: Vec::new(),
        }
    }

    fn context(&mut self, file: FileId) -> Result<std::rc::Rc<Context<'db>>, String> {
        if let Some((_, known)) = self.contexts.iter().find(|(f, _)| *f == file) {
            return Ok(known.clone());
        }
        let range = TextRange::new(0, 0);
        let context = Context::new(self.db, file, range, None);
        let context = context.ok_or_else(|| {
            let source = self.db.source_file(file);
            let package = source.map(|source| {
                let tree = hir::file_item_tree(self.db, source);
                tree.package.to_string()
            });
            format!(
                "a file of `{}` uses it and has code that isn't understood",
                package.unwrap_or_default()
            )
        })?;
        self.contexts.push((file, std::rc::Rc::new(context)));
        Ok(self.contexts[self.contexts.len() - 1].1.clone())
    }

    fn edit(&mut self, file: FileId, edit: TextEdit) {
        match self.edits.iter_mut().find(|(f, _)| *f == file) {
            Some((_, edits)) => edits.push(edit),
            None => self.edits.push((file, vec![edit])),
        }
    }

    fn remove_line(&mut self, file: FileId, range: TextRange) -> Result<(), String> {
        let context = self.context(file)?;
        let text = context.parse.text();
        let start = text[..range.start as usize]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        let end = text[start..]
            .find('\n')
            .map_or(text.len(), |i| start + i + 1);
        let range = TextRange::new(start, end);
        let new_text = String::new();
        self.edit(file, TextEdit { range, new_text });
        Ok(())
    }

    /// Lets `file` use the names of `code`, which is moved there from `owner`.
    fn import_for(
        &mut self,
        owner: &Context<'_>,
        code: SyntaxNode<'_>,
        file: FileId,
    ) -> Result<(), String> {
        // Once is enough for all the uses in a file.
        let done = (file, code.start_byte());
        if self.imported.contains(&done) {
            return Ok(());
        }
        self.imported.push(done);
        let there = self.context(file)?;
        let package = hir::file_item_tree(there.db, there.source)
            .package
            .to_string();
        let known = imports_in(&there);
        let carried = carried_imports(owner, code);
        for declaration in names_beside(owner, code, &self.moving)? {
            let name = hir::item_tree(owner.db, declaration.container)
                .item(declaration.item)
                .name;
            if !hir::sees(owner.db, there.source, declaration) {
                return Err(format!(
                    "it uses `{name}`, which is in a module that can't be used there"
                ));
            }
            if carried.iter().any(|(word, _)| *word == name.to_string()) {
                continue;
            }
            let tree = hir::item_tree(owner.db, declaration.container);
            let import = there.import_of(declaration);
            means_the_same(
                &there,
                name.as_str(),
                &qualified(&tree.package.to_string(), name.as_str()),
                import.is_some(),
            )?;
            if let Some(import) = import {
                self.import(file, import);
            }
        }
        for (name, import) in carried {
            if !known.iter().any(|(_, k)| *k == import) {
                let is_new = !is_directly_in(&import, &package);
                let path = import.split(" as ").next().unwrap_or(&import).trim();
                means_the_same(&there, &name, path, is_new)?;
                if is_new {
                    self.import(file, import);
                }
            }
        }
        Ok(())
    }

    /// What a new file of `package` imports for `code`.
    fn imports_of(
        &self,
        owner: &Context<'_>,
        code: SyntaxNode<'_>,
        package: &str,
    ) -> Result<Vec<String>, String> {
        let carried = carried_imports(owner, code);
        let mut out = Vec::new();
        for declaration in names_of_others(owner, code)? {
            let tree = hir::item_tree(owner.db, declaration.container);
            let name = tree.item(declaration.item).name.to_string();
            let from = tree.package.to_string();
            let implied = hir::DEFAULT_IMPORT_PACKAGES.contains(&from.as_str())
                || hir::PLATFORM_DEFAULT_IMPORT_PACKAGES.contains(&from.as_str());
            let is_carried = carried.iter().any(|(word, _)| *word == name);
            if from != package && !from.is_empty() && !implied && !is_carried {
                out.push(format!("{from}.{name}"));
            }
        }
        let carried = carried.into_iter().map(|(_, import)| import);
        out.extend(carried.filter(|import| !is_directly_in(import, package)));
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn import(&mut self, file: FileId, import: String) {
        match self.imports.iter_mut().find(|(f, _)| *f == file) {
            Some((_, imports)) => imports.push(import),
            None => self.imports.push((file, vec![import])),
        }
    }

    fn create(&mut self, path: &std::path::Path, text: String) {
        self.created.push((path.to_owned(), text));
    }

    fn finish(mut self) -> SourceChange {
        for (file, imports) in std::mem::take(&mut self.imports) {
            if let Ok(context) = self.context(file) {
                for edit in context.import_edits(imports) {
                    self.edit(file, edit);
                }
            }
        }
        let (edits, created) = (self.edits, self.created);
        SourceChange { edits, created }
    }
}

/// A declaration with the accessors of a property that have lines of their own: they stand beside
/// it in the tree.
fn with_accessors(node: SyntaxNode<'_>) -> Vec<SyntaxNode<'_>> {
    let mut out = vec![node];
    let mut next = syntax::next_named_sibling(node);
    while let Some(accessor) = next
        .filter(|_| node.kind() == "property_declaration")
        .filter(|n| matches!(n.kind(), "getter" | "setter"))
    {
        out.push(accessor);
        next = syntax::next_named_sibling(accessor);
    }
    out
}

/// All that belongs to a declaration, but for the comments before it.
fn whole_range(node: SyntaxNode<'_>) -> TextRange {
    let end = with_accessors(node)
        .last()
        .map_or(node.end_byte(), |n| n.end_byte());
    TextRange::new(node.start_byte(), end)
}

/// Where a declaration starts, with the comments that belong to it.
fn first_byte(context: &Context<'_>, node: SyntaxNode<'_>) -> usize {
    let text = context.parse.text();
    let mut start = node;
    while let Some(before) = start
        .prev_sibling()
        .filter(|n| n.kind().ends_with("_comment"))
    {
        if text[before.end_byte()..start.start_byte()]
            .matches('\n')
            .count()
            != 1
        {
            break;
        }
        start = before;
    }
    start.start_byte()
}

/// What a file imports by name: the name it has there, and the import.
fn imports_in(context: &Context<'_>) -> Vec<(String, String)> {
    let headers = syntax::descendants(context.parse.root()).filter(|n| n.kind() == "import_header");
    let mut out = Vec::new();
    for header in headers {
        let import = context.text(header).trim_start_matches("import").trim();
        let import = import
            .lines()
            .next()
            .unwrap_or("")
            .trim_end_matches(';')
            .trim();
        let import = import.replace('`', "");
        let name = import.rsplit([' ', '.']).next().unwrap_or("").to_owned();
        if name != "*" {
            out.push((name, import));
        }
    }
    out
}

fn qualified(package: &str, name: &str) -> String {
    match package {
        "" => name.to_owned(),
        _ => format!("{package}.{name}"),
    }
}

/// Refuses a name that code moved to `there` has for `path` when it is something else in that
/// file: by an import there, or in code there that an import of `path` would give another meaning.
fn means_the_same(there: &Context<'_>, name: &str, path: &str, is_new: bool) -> Result<(), String> {
    let refused = |other: &str| {
        Err(format!(
            "it uses `{path}`, and `{name}` is `{other}` in that file; import one of them under another name first"
        ))
    };
    let known = imports_in(there);
    let other = known.iter().find(|(known, import)| {
        known == name
            && import
                .split(" as ")
                .next()
                .is_none_or(|it| it.trim() != path)
    });
    if let Some((_, other)) = other {
        return refused(other);
    }
    if !is_new {
        return Ok(());
    }
    let words = syntax::descendants(there.parse.root()).filter(|n| {
        (is_name(*n) || n.kind() == "type_identifier")
            && there.text(*n).trim_matches('`') == name
            && is_unqualified(*n)
    });
    for word in words {
        for found in crate::references::declared_at(there.db, there.file(), word.start_byte()) {
            let tree = hir::item_tree(there.db, found.container);
            let item = tree.item(found.item);
            let other = qualified(&tree.package.to_string(), item.name.as_str());
            if item.parent.is_none() && item.name.as_str() == name && other != path {
                return refused(&other);
            }
        }
    }
    Ok(())
}

/// The imports of `owner` that `code` needs.
fn carried_imports(owner: &Context<'_>, code: SyntaxNode<'_>) -> Vec<(String, String)> {
    let is_word = |n: &SyntaxNode<'_>| is_name(*n) || n.kind() == "type_identifier";
    let words = syntax::descendants(code).filter(is_word);
    let words: Vec<&str> = words.map(|n| owner.text(n).trim_matches('`')).collect();
    let mut out = imports_in(owner);
    out.retain(|(name, _)| words.contains(&name.as_str()));
    out
}

fn is_directly_in(import: &str, package: &str) -> bool {
    !import.contains(" as ") && import.rsplit_once('.').map_or("", |(from, _)| from) == package
}

/// The top-level declarations that `code` names and that are not in it.
fn names_of_others(owner: &Context<'_>, code: SyntaxNode<'_>) -> Result<Vec<ItemLocation>, String> {
    names_beside(owner, code, &[])
}

fn names_beside(
    owner: &Context<'_>,
    code: SyntaxNode<'_>,
    moving: &[ItemLocation],
) -> Result<Vec<ItemLocation>, String> {
    let map = hir::file_item_source_map(owner.db, owner.source);
    let mut out: Vec<ItemLocation> = Vec::new();
    for name in syntax::descendants(code) {
        let declaration = match name.kind() {
            // Only the first part of a path is looked up.
            "type_identifier" if name.prev_named_sibling().is_none() => {
                let path = hir::Path::new([hir::Name::new(owner.text(name))]);
                match hir::resolve_type_path(owner.db, owner.source, &path, name.start_byte()) {
                    hir::Resolution::Declaration(found) => Some(found),
                    _ => None,
                }
            }
            _ if is_name(name) => owner
                .declaration(name)
                .or_else(|| owner.any_of_package(name)),
            _ => None,
        };
        let Some(mut declaration) = declaration else {
            continue;
        };
        let tree = hir::item_tree(owner.db, declaration.container);
        // A constructor is called by the name of its class.
        if let (hir::ItemKind::Constructor, Some(class)) = (
            tree.item(declaration.item).kind,
            tree.item(declaration.item).parent,
        ) {
            declaration.item = class;
        }
        let item = tree.item(declaration.item);
        let own = declaration.file() == Some(owner.source);
        if moving.contains(&declaration) {
            continue;
        }
        if own && TextRange::of(code).contains_range(map.ranges(declaration.item).range) {
            continue;
        }
        if item.visibility == hir::Visibility::Private {
            let name = item.name;
            return Err(format!(
                "it uses `{name}`, which is private to its file or class"
            ));
        }
        if item.parent.is_none() && !out.contains(&declaration) {
            out.push(declaration);
        }
    }
    Ok(out)
}

/// The name of a file for the declaration that is selected, when it can be moved to another.
pub(crate) fn movable(db: &RootDatabase, file: FileId, range: TextRange) -> Option<String> {
    let context = Context::new(db, file, range, None)?;
    let (_, location) = relocate::declaration(&context)?;
    let tree = hir::file_item_tree(db, context.source);
    let name = tree.item(location.item).name.to_string();
    let first = name.chars().next()?;
    let rest = &name[first.len_utf8()..];
    Some(format!("{}{rest}.kt", first.to_uppercase()))
}

/// The declaration that is selected moved to the file at `path`; `to` when that is there already.
pub(crate) fn relocated(
    db: &RootDatabase,
    file: FileId,
    range: TextRange,
    from: &std::path::Path,
    path: &std::path::Path,
    to: Option<FileId>,
    changes_java: bool,
) -> Result<(SourceChange, Vec<InJava>), String> {
    let context = Context::new(db, file, range, None);
    let mut context = context.ok_or("not a Kotlin file of the project without syntax errors")?;
    context.java = changes_java.then(java::Sink::default);
    let change = relocate::relocate(&context, from, path, to)?;
    Ok((change, context.for_java()))
}

fn has_word(text: &str, name: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name)
        .any(|(i, _)| !text[..i].ends_with(is_word) && !text[i + name.len()..].starts_with(is_word))
}

/// Whether the declaration of a name says that it overrides another.
fn says_override(context: &Context<'_>, name: SyntaxNode<'_>) -> bool {
    ancestors(name)
        .take(3)
        .flat_map(syntax::named_children)
        .any(|n| n.kind() == "modifiers" && has_word(context.text(n), "override"))
}

/// Fails for a member of a class that each platform declares.
fn on_one_platform(context: &Context<'_>, member: ItemLocation) -> Result<(), String> {
    let shared = [hir::Modifiers::EXPECT, hir::Modifiers::ACTUAL];
    let there = hir::item_tree(context.db, member.container);
    let mut above = Some(member.item);
    while let Some(id) = above {
        let modifiers = there.item(id).modifiers;
        if shared.iter().any(|word| modifiers.contains(*word)) {
            return Err(
                "it is of a class that is `expect` or `actual`, and has to change on each platform"
                    .to_owned(),
            );
        }
        above = there.item(id).parent;
    }
    Ok(())
}

/// Fails for a use that can also be one of another declaration of the name.
fn is_settled(there: &Context<'_>, used: SyntaxNode<'_>) -> Result<(), String> {
    let found = there.inference.name_at(used.start_byte() as u32);
    if found.is_none_or(
        |found| !matches!(&found.reference, Reference::Candidates(all) if all.len() > 1),
    ) {
        return Ok(());
    }
    let before = &there.parse.text()[..used.start_byte()];
    Err(format!(
        "the use in line {} can be of another `{}`",
        before.matches('\n').count() + 1,
        there.text(used)
    ))
}
