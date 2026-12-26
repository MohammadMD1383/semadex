//! `explicit-api`: what a library with `explicitApi()` makes public without saying so, or gives
//! without saying its type.

use hir::{ItemLocation, Modifiers, RootDatabase, SourceFile, Visibility, WarningLevel};
use syntax::{Parse, SyntaxNode as Node, TextRange, named_children};

use super::{Check, Diagnostic, Fix, Severity, TextEdit};

struct Search<'a> {
    text: &'a str,
    severity: Severity,
    found: Vec<Diagnostic>,
}

/// What a class around a declaration means for it.
#[derive(Clone, Copy, PartialEq)]
enum Around {
    Nothing,
    /// A `data class` or an annotation: its properties are public by what it is.
    Data,
}

pub(crate) fn diagnostics(db: &RootDatabase, file: SourceFile, parse: &Parse) -> Vec<Diagnostic> {
    let severity = match hir::compiler_options(db, file).explicit_api {
        WarningLevel::Disabled => return Vec::new(),
        WarningLevel::Warning => Severity::Warning,
        WarningLevel::Error => Severity::Error,
    };
    let mut search = Search {
        text: parse.text(),
        severity,
        found: Vec::new(),
    };
    search.members(parse.root(), Around::Nothing);
    let untyped = |found: &Diagnostic| found.fixes.is_empty();
    if search.found.iter().any(untyped) {
        let hidden = overrides_of_internal(db, file);
        search
            .found
            .retain(|found| !untyped(found) || !hidden.contains(&found.range));
    }
    search.found
}

/// The names of what overrides an `internal` member without a visibility of its own, and so is
/// `internal` as well.
fn overrides_of_internal(db: &RootDatabase, file: SourceFile) -> Vec<TextRange> {
    let tree = hir::file_item_tree(db, file);
    let map = hir::file_item_source_map(db, file);
    let overrides = tree
        .indexed_items()
        .filter(|(_, item)| item.modifiers.contains(Modifiers::OVERRIDE));
    let hidden = overrides.filter(|(id, _)| {
        let mut above = hir::overridden_directly(db, ItemLocation::in_file(file, *id));
        let mut seen = 0;
        while let Some(member) = above.get(seen).copied() {
            let tree = hir::item_tree(db, member.container);
            if tree.item(member.item).visibility == Visibility::Internal {
                return true;
            }
            for next in hir::overridden_directly(db, member) {
                if !above.contains(&next) {
                    above.push(next);
                }
            }
            seen += 1;
        }
        false
    });
    hidden.map(|(id, _)| map.ranges(id).name_range).collect()
}

/// Where `public` is missing in a file of a library.
pub(crate) fn unsaid(parse: &Parse) -> Vec<usize> {
    let mut search = Search {
        text: parse.text(),
        severity: Severity::Error,
        found: Vec::new(),
    };
    search.members(parse.root(), Around::Nothing);
    let fixes = search.found.iter().flat_map(|found| &found.fixes);
    let edits = fixes.flat_map(|fix| &fix.edits);
    edits.map(|edit| edit.range.start as usize).collect()
}

/// Whether a declaration can be used from outside of its module, by its own modifiers.
pub(crate) fn is_public(declaration: Node<'_>, text: &str) -> bool {
    let is_hidden = visibility(declaration)
        .is_some_and(|word| ["private", "internal"].contains(&&text[word.byte_range()]));
    !is_hidden || is_published(declaration, text)
}

/// `@PublishedApi internal`
fn is_published(declaration: Node<'_>, text: &str) -> bool {
    let list = modifiers(declaration);
    list.is_some_and(|list| text[list.byte_range()].contains("@PublishedApi"))
}

fn modifiers(declaration: Node<'_>) -> Option<Node<'_>> {
    named_children(declaration).find(|node| node.kind() == "modifiers")
}

fn visibility(declaration: Node<'_>) -> Option<Node<'_>> {
    named_children(modifiers(declaration)?).find(|node| node.kind() == "visibility_modifier")
}

impl Search<'_> {
    fn members(&mut self, body: Node<'_>, around: Around) {
        for node in named_children(body) {
            match node.kind() {
                // A script holds no API.
                "statements" => {}
                "class_declaration" | "object_declaration" | "companion_object" => self.class(node),
                "function_declaration" => {
                    let body = named_children(node).find(|node| node.kind() == "function_body");
                    let is_value = body.is_some_and(|body| syntax::has_token(body, "="));
                    let has_type =
                        !is_value || crate::assists::extract::written_result(node).is_some();
                    self.declaration(node, "simple_identifier", false, has_type);
                }
                "property_declaration" => {
                    let mut parts = named_children(node);
                    let variable = parts.find(|node| node.kind() == "variable_declaration");
                    let has_type = variable.is_none_or(|variable| {
                        named_children(variable).any(syntax::ast::kotlin::is_type)
                    });
                    self.declaration(
                        node,
                        "variable_declaration",
                        around == Around::Data,
                        has_type,
                    );
                }
                "type_alias" => self.declaration(node, "type_identifier", false, true),
                "secondary_constructor" => self.declaration(node, "", false, true),
                _ => {}
            }
        }
    }

    fn class(&mut self, node: Node<'_>) {
        if !is_public(node, self.text) {
            return;
        }
        self.declaration(node, "type_identifier", false, true);
        let words = modifiers(node).map_or("", |list| &self.text[list.byte_range()]);
        let mut words = words.split_whitespace();
        let around = match words.any(|word| word == "data" || word == "annotation") {
            true => Around::Data,
            false => Around::Nothing,
        };
        for part in named_children(node) {
            match part.kind() {
                "class_body" | "enum_class_body" => self.members(part, around),
                "primary_constructor" if around == Around::Nothing => {
                    let parameters = syntax::descendants(part);
                    for parameter in parameters.filter(|node| node.kind() == "class_parameter") {
                        let mut parts = named_children(parameter);
                        if parts.any(|node| node.kind() == "binding_pattern_kind") {
                            self.declaration(parameter, "simple_identifier", false, true);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn declaration(&mut self, node: Node<'_>, name: &str, is_public_by_kind: bool, typed: bool) {
        if !is_public(node, self.text) {
            return;
        }
        let list = modifiers(node);
        let overrides = list.is_some_and(|list| {
            let mut words = self.text[list.byte_range()].split_whitespace();
            words.any(|word| word == "override")
        });
        let mut after_annotations = list.into_iter().flat_map(named_children);
        let first = after_annotations.find(|node| node.kind() != "annotation");
        let start = first.or_else(|| {
            let mut parts = syntax::children(node);
            parts.find(|part| Some(*part) != list)
        });
        let name = named_children(node).find(|node| node.kind() == name);
        let start = start.unwrap_or(node).start_byte();
        let mut report = |range: TextRange, what: &str, fixes: Vec<Fix>| {
            self.found.push(Diagnostic {
                check: Check::ExplicitApi,
                severity: self.severity,
                range,
                message: format!("{what} must be specified in explicit API mode"),
                fixes,
            });
        };
        if visibility(node).is_none() && !overrides && !is_public_by_kind {
            let end = name.map_or(start + 1, |name| name.end_byte());
            let add = Fix {
                label: "Add `public`".to_owned(),
                edits: vec![TextEdit {
                    range: TextRange::new(start, start),
                    new_text: "public ".to_owned(),
                }],
            };
            report(
                TextRange::new(start, end.max(start + 1)),
                "Visibility",
                vec![add],
            );
        }
        if let Some(name) = name.filter(|_| !typed) {
            report(TextRange::of(name), "Return type", Vec::new());
        }
    }
}
