//! semadex: `object : Base { … }` and classes written in a function against
//! what they inherit. They have no items of their own, so
//! `declaration_checks` doesn't see them.

use intern::Name;
use syntax::{SyntaxNode, TextRange, has_token, named_children};

use super::declarations::Inferrer;
use crate::declaration_checks::{ANONYMOUS, DeclarationFinding};
use crate::members::local_classes::{
    Completeness, LocalClassFinding, LocalMember, LocalMemberKind,
};
use crate::ty::{ClassType, Ty};

impl Inferrer<'_> {
    pub(super) fn check_local_class(&mut self, node: SyntaxNode<'_>) {
        let is_judged = hir_def::def_map::classpath_complete(self.db, self.file)
            && hir_def::def_map::sees_jdk_from(self.db, self.file);
        let named = match node.kind() {
            "object_literal" => syntax::token(node, "object"),
            _ => named_children(node).find(|child| child.kind() == "type_identifier"),
        };
        let Some(supertypes) = self.written_supertypes(node) else {
            return;
        };
        let (members, places) = self.local_members(node);
        let overridden = self.types.overridden_by_local(&supertypes, &members);
        for (name, overridden) in places.iter().zip(overridden) {
            self.record_local_override(*name, overridden);
        }
        let (true, Some(named)) = (is_judged, named) else {
            return;
        };
        let completeness = completeness(node);
        let findings = self
            .types
            .judge_local_class(&supertypes, &members, completeness);
        let class = match node.kind() {
            "object_literal" => Name::new(ANONYMOUS),
            _ => self.name(named),
        };
        for finding in findings {
            let placed = match finding {
                LocalClassFinding::NothingToOverride { member } => {
                    DeclarationFinding::NothingToOverride {
                        name: places[member],
                        member: members[member].name,
                    }
                }
                LocalClassFinding::HiddenMember { member, hidden } => {
                    DeclarationFinding::HiddenMember {
                        name: places[member],
                        member: members[member].name,
                        owner: crate::declaration_checks::owner_name(self.db, hidden),
                    }
                }
                LocalClassFinding::NotImplemented { missing } => {
                    DeclarationFinding::NotImplemented {
                        name: TextRange::of(named),
                        class,
                        member: hir_def::item_tree(self.db, missing.container)
                            .item(missing.item)
                            .name,
                        owner: crate::declaration_checks::owner_name(self.db, missing),
                    }
                }
            };
            self.record_local_class_finding(placed);
        }
    }

    /// `None` when one isn't a class that is known.
    fn written_supertypes(&mut self, node: SyntaxNode<'_>) -> Option<Vec<ClassType>> {
        let written: Vec<SyntaxNode<'_>> = specifiers(node).collect();
        let mut supertypes = Vec::with_capacity(written.len());
        for specifier in written {
            let written = syntax::descendants(specifier).find(|part| part.kind() == "user_type")?;
            match self.written_type(written) {
                Ty::Class(class) => supertypes.push(class),
                _ => return None,
            }
        }
        Some(supertypes)
    }

    /// What the class declares, and where each is named.
    fn local_members(&mut self, node: SyntaxNode<'_>) -> (Vec<LocalMember>, Vec<TextRange>) {
        let properties = named_children(node)
            .filter(|child| child.kind() == "primary_constructor")
            .flat_map(named_children)
            .filter(|parameter| {
                named_children(*parameter).any(|child| child.kind() == "binding_pattern_kind")
            });
        let declared = named_children(node)
            .filter(|child| child.kind() == "class_body")
            .flat_map(named_children);
        let mut members = Vec::new();
        let mut places = Vec::new();
        for declaration in properties.chain(declared) {
            let kind = match declaration.kind() {
                "class_parameter" | "property_declaration" => LocalMemberKind::Property,
                "function_declaration" => self.function_member(declaration),
                _ => continue,
            };
            let named = named_children(declaration)
                .find(|child| child.kind() == "variable_declaration")
                .unwrap_or(declaration);
            let Some(name) =
                named_children(named).find(|child| child.kind() == "simple_identifier")
            else {
                continue;
            };
            let receiver = named_children(declaration)
                .find(|child| child.kind() == "receiver_type")
                .map(|receiver| match named_children(receiver).last() {
                    Some(written) => self.written_type(written),
                    None => Ty::Unknown,
                });
            members.push(LocalMember {
                name: self.name(name),
                kind,
                receiver,
                says_override: has_modifier(self, declaration, "override"),
            });
            places.push(TextRange::of(name));
        }
        (members, places)
    }

    fn function_member(&mut self, declaration: SyntaxNode<'_>) -> LocalMemberKind {
        let parts: Vec<SyntaxNode<'_>> = named_children(declaration)
            .filter(|child| child.kind() == "function_value_parameters")
            .flat_map(named_children)
            .collect();
        let has_vararg = parts
            .iter()
            .filter(|part| part.kind() == "parameter_modifiers")
            .any(|part| self.text(*part).contains("vararg"));
        let is_generic = named_children(declaration).any(|child| child.kind() == "type_parameters");
        let mut parameters = Vec::new();
        for parameter in parts.iter().filter(|part| part.kind() == "parameter") {
            let written = self.type_child(*parameter);
            parameters.push(match written {
                Some(written) => self.written_type(written),
                None => Ty::Unknown,
            });
        }
        LocalMemberKind::Function {
            parameters,
            comparable: !has_vararg && !is_generic,
        }
    }
}

fn has_modifier(inferrer: &Inferrer<'_>, declaration: SyntaxNode<'_>, wanted: &str) -> bool {
    named_children(declaration)
        .filter(|part| part.kind() == "modifiers")
        .flat_map(named_children)
        .any(|modifier| inferrer.text(modifier) == wanted)
}

fn completeness(node: SyntaxNode<'_>) -> Completeness {
    let is_open_ended = named_children(node)
        .filter(|part| part.kind() == "modifiers")
        .flat_map(named_children)
        .any(|modifier| {
            ["abstract", "sealed", "enum", "annotation"]
                .iter()
                .any(|word| has_token(modifier, word))
        });
    let delegates = specifiers(node)
        .flat_map(named_children)
        .any(|part| part.kind() == "explicit_delegation");
    if is_open_ended || delegates || has_token(node, "interface") {
        Completeness::Open
    } else {
        Completeness::Complete
    }
}

fn specifiers(node: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    named_children(node)
        .flat_map(|child| match child.kind() {
            "delegation_specifiers" => named_children(child).collect(),
            _ => vec![child],
        })
        .filter(|child| child.kind() == "delegation_specifier")
}
