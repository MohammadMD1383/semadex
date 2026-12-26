//! A declaration on its own, among its siblings, and against the members
//! it overrides.

use base_db::{SourceDatabase, SourceFile};
use hir_def::item_tree::{ClassKind, Item, ItemKind, ItemTree, Modifiers, Signature, Visibility};
use hir_def::{ItemContainer, ItemId, ItemLocation, file_item_tree, item_source_map, item_tree};
use rustc_hash::FxHashMap;
use syntax::ast::AstNode;
use syntax::ast::kotlin::{
    ClassDeclaration, FunctionDeclaration, ParameterBinding, PropertyDeclaration,
};
use syntax::{SyntaxNode, TextRange, named_children};

use super::{
    Findings, Rule, class_of, is_annotated, is_multiplatform, is_workspace, node_at, says,
};
use crate::infer::fit::Fit;
use crate::members::{Types, class_substitution, is_java};
use crate::signature::Callable;
use crate::ty::{Nullability, Ty};

pub(super) fn check(db: &dyn SourceDatabase, file: SourceFile, found: &mut Findings) {
    let parse = base_db::parse(db, file);
    let tree = file_item_tree(db, file);
    let source_map = item_source_map(db, ItemContainer::File(file));
    let types = Types::new(db, file);
    let check = Check {
        db,
        types,
        text: parse.text(),
        tree: &tree,
        file,
    };
    check.conflicts(None, &tree.top_level, found, &source_map);
    for (id, item) in tree.indexed_items() {
        let location = ItemLocation::in_file(file, id);
        let ranges = source_map.ranges(id);
        if is_multiplatform(db, location) {
            continue;
        }
        let Some(node) = node_at(parse.root(), ranges.range) else {
            continue;
        };
        let parent = item.parent.map(|parent| tree.item(parent));
        let name = ranges.name_range;
        match item.kind {
            ItemKind::Class(_) => {
                check.conflicts(Some(id), &item.children, found, &source_map);
                check.data_class(item, node, name, found);
                check.secondary_constructors(node, found);
            }
            ItemKind::Function => {
                check.function(item, parent, node, name, found);
                check.exposed(location, name, found);
                check.overriding(location, item, name, found);
            }
            ItemKind::Property { .. } => {
                // A constructor's `val x` has its value from the call.
                if node.kind() == "property_declaration" {
                    check.property(location, item, parent, node, name, found);
                }
                check.exposed(location, name, found);
                check.overriding(location, item, name, found);
            }
            _ => {}
        }
    }
}

struct Check<'a> {
    db: &'a dyn SourceDatabase,
    types: Types<'a>,
    text: &'a str,
    tree: &'a ItemTree,
    file: SourceFile,
}

const PRIMITIVES: [&str; 8] = [
    "Boolean", "Char", "Byte", "Short", "Int", "Long", "Float", "Double",
];

const CONSTANT_TYPES: [&str; 13] = [
    "Boolean", "Char", "Byte", "Short", "Int", "Long", "Float", "Double", "String", "UByte",
    "UShort", "UInt", "ULong",
];

impl Check<'_> {
    /// Siblings that can't be told apart: two properties or two classes of
    /// one name, two functions of one name that take the same.
    fn conflicts(
        &self,
        _parent: Option<ItemId>,
        siblings: &[ItemId],
        found: &mut Findings,
        source_map: &hir_def::item_tree::ItemSourceMap,
    ) {
        let mut by_name: FxHashMap<_, Vec<ItemId>> = FxHashMap::default();
        for id in siblings {
            let item = self.tree.item(*id);
            let location = ItemLocation::in_file(self.file, *id);
            let left_out = item.modifiers.contains(Modifiers::DEPRECATED)
                || item.modifiers.contains(Modifiers::SYNTHESIZED)
                || is_multiplatform(self.db, location);
            if !left_out {
                by_name.entry(item.name).or_default().push(*id);
            }
        }
        for same_name in by_name.values().filter(|ids| ids.len() > 1) {
            for (index, one) in same_name.iter().enumerate() {
                let conflicting = same_name
                    .iter()
                    .enumerate()
                    .any(|(other, id)| other != index && self.conflict(*one, *id));
                if conflicting {
                    let item = self.tree.item(*one);
                    let what = match item.kind {
                        ItemKind::Function => "function of this name and parameters",
                        ItemKind::Constructor => "constructor with these parameters",
                        ItemKind::Property { .. } => "property of this name",
                        _ => "declaration of this name",
                    };
                    found.add(
                        Rule::ConflictingDeclarations,
                        source_map.ranges(*one).name_range,
                        format!("There is another {what}: `{}`", item.name),
                    );
                }
            }
        }
    }

    fn conflict(&self, one: ItemId, other: ItemId) -> bool {
        let (a, b) = (self.tree.item(one), self.tree.item(other));
        let is_class = |item: &Item| item.kind.is_classifier() || item.kind == ItemKind::EnumEntry;
        if is_class(a) && is_class(b) {
            return true;
        }
        match (&a.signature, &b.signature) {
            (
                Signature::Property { receiver: None, .. },
                Signature::Property { receiver: None, .. },
            ) => true,
            (Signature::Function { .. }, Signature::Function { .. }) if a.kind == b.kind => {
                self.same_parameters(one, other)
            }
            _ => false,
        }
    }

    fn same_parameters(&self, one: ItemId, other: ItemId) -> bool {
        let parts = |id: ItemId| {
            let item = self.tree.item(id);
            let generic = !item.type_parameters.is_empty();
            // `context(…)` parameters tell functions apart, and aren't kept.
            let range = item_source_map(self.db, ItemContainer::File(self.file))
                .ranges(id)
                .range;
            let head = &self.text[range.start as usize..range.end as usize];
            let head = &head[..head.find('(').unwrap_or(head.len())];
            if generic || head.contains("context") {
                return None;
            }
            let location = ItemLocation::in_file(self.file, id);
            let signature = self.types.signature(Callable::Function(location))?;
            let mut all: Vec<Ty> = signature
                .parameters
                .iter()
                .map(|parameter| parameter.ty.clone())
                .collect();
            let receiver = signature.receiver.clone();
            let varargs: Vec<bool> = signature.parameters.iter().map(|one| one.vararg).collect();
            let has_receiver = receiver.is_some();
            all.extend(receiver);
            all.iter()
                .all(is_plainly_known)
                .then_some((all, varargs, has_receiver))
        };
        matches!((parts(one), parts(other)), (Some(one), Some(other)) if one == other)
    }

    /// A constructor beside a primary one has to call it.
    fn secondary_constructors(&self, node: SyntaxNode<'_>, found: &mut Findings) {
        let Some(class) = ClassDeclaration::cast(node) else {
            return;
        };
        if class.primary_constructor().is_none() {
            return;
        }
        for member in class.members() {
            let constructor = member.syntax();
            let calls = named_children(constructor)
                .any(|part| part.kind() == "constructor_delegation_call");
            if constructor.kind() == "secondary_constructor" && !calls {
                let start = named_children(constructor)
                    .find(|part| part.kind() == "function_value_parameters")
                    .map_or(TextRange::of(constructor), TextRange::of);
                found.add(
                    Rule::InvalidDeclaration,
                    start,
                    "This constructor has to call the primary one: `: this(…)`",
                );
            }
        }
    }

    fn data_class(&self, item: &Item, node: SyntaxNode<'_>, name: TextRange, found: &mut Findings) {
        if !item.modifiers.contains(Modifiers::DATA)
            || item.kind != ItemKind::Class(ClassKind::Class)
        {
            return;
        }
        let Some(class) = ClassDeclaration::cast(node) else {
            return;
        };
        let parameters: Vec<_> = class
            .primary_constructor()
            .map(|constructor| constructor.parameters().collect())
            .unwrap_or_default();
        if parameters.is_empty() {
            found.add(
                Rule::InvalidDeclaration,
                name,
                "A data class needs a parameter in its primary constructor",
            );
        }
        for parameter in parameters {
            if parameter.binding() == ParameterBinding::None {
                found.add(
                    Rule::InvalidDeclaration,
                    TextRange::of(parameter.name().unwrap_or(parameter.syntax())),
                    "The parameters of a data class have to be properties: add `val` or `var`",
                );
            }
        }
    }

    fn function(
        &self,
        item: &Item,
        parent: Option<&Item>,
        node: SyntaxNode<'_>,
        name: TextRange,
        found: &mut Findings,
    ) {
        let Some(function) = FunctionDeclaration::cast(node) else {
            return;
        };
        let is_abstract = item.modifiers.contains(Modifiers::ABSTRACT);
        let private = says(self.text, node, "private");
        if is_abstract && private {
            found.add(
                Rule::InvalidDeclaration,
                name,
                format!("Function `{}` needs a body: it is private", item.name),
            );
            return;
        }
        if is_abstract {
            self.abstract_member(item, parent, name, found);
            if function.has_body() {
                found.add(
                    Rule::InvalidDeclaration,
                    name,
                    format!("Abstract function `{}` can't have a body", item.name),
                );
            }
            return;
        }
        let in_interface = parent.is_some_and(super::is_interface);
        let needs_body = !function.has_body() && !is_external(self.text, node);
        if needs_body && !in_interface {
            found.add(
                Rule::InvalidDeclaration,
                name,
                format!("Function `{}` needs a body, or to be abstract", item.name),
            );
        }
    }

    /// `abstract` in a class whose objects have to have everything.
    fn abstract_member(
        &self,
        item: &Item,
        parent: Option<&Item>,
        name: TextRange,
        found: &mut Findings,
    ) {
        let Some(parent) = parent else {
            return;
        };
        let concrete = matches!(
            parent.kind,
            ItemKind::Class(ClassKind::Class | ClassKind::Object | ClassKind::CompanionObject)
        ) && !parent.modifiers.contains(Modifiers::ABSTRACT)
            && !parent.modifiers.contains(Modifiers::SEALED);
        if concrete {
            found.add(
                Rule::InvalidDeclaration,
                name,
                format!(
                    "`{}` is abstract, but its class `{}` isn't",
                    item.name, parent.name
                ),
            );
        }
    }

    fn property(
        &self,
        location: ItemLocation,
        item: &Item,
        parent: Option<&Item>,
        node: SyntaxNode<'_>,
        name: TextRange,
        found: &mut Findings,
    ) {
        let property = PropertyDeclaration::new_unchecked(node);
        let modifiers = item.modifiers;
        let initialized = crate::infer::initializer_of(node).is_some();
        let ItemKind::Property { mutable } = item.kind else {
            return;
        };
        let setter = property
            .accessors()
            .into_iter()
            .find(|accessor| accessor.kind() == "setter");
        if let (false, Some(setter)) = (mutable, setter) {
            let message = format!("`{}` is a `val`: it can't have a setter", item.name);
            found.add(Rule::InvalidDeclaration, TextRange::of(setter), message);
        }
        let mut invalid = |message: String| found.add(Rule::InvalidDeclaration, name, message);
        let has_accessors = !property.accessors().is_empty();
        let delegated = property.is_delegated();
        if modifiers.contains(Modifiers::LATEINIT) {
            let ty = self.types.property_type(location);
            if !mutable {
                invalid(format!(
                    "`lateinit` property `{}` has to be a `var`",
                    item.name
                ));
            } else if self.is_one_of(&ty, &PRIMITIVES) && ty.nullability() == Nullability::NotNull {
                invalid("`lateinit` isn't allowed for primitive types".to_owned());
            } else if ty.nullability() == Nullability::Nullable {
                invalid("`lateinit` isn't allowed for a nullable type".to_owned());
            } else if initialized {
                invalid("A `lateinit` property can't have an initializer".to_owned());
            }
            return;
        }
        if modifiers.contains(Modifiers::CONST) {
            let ty = self.types.property_type(location);
            let is_known = matches!(ty, Ty::Class(_) | Ty::Function(_) | Ty::Nothing { .. });
            let at_top = parent.is_none_or(|parent| {
                matches!(
                    parent.kind,
                    ItemKind::Class(ClassKind::Object | ClassKind::CompanionObject)
                )
            });
            if mutable {
                invalid("`const` is for a `val`".to_owned());
            } else if !at_top {
                invalid("A `const val` can only be at the top level or in an object".to_owned());
            } else if !initialized {
                invalid(format!("Constant `{}` needs a value", item.name));
            } else if is_known
                && !self.types.builtin("String").is_unknown()
                && !self.is_one_of(&ty, &CONSTANT_TYPES)
            {
                invalid(format!(
                    "A constant can't be a `{}`: only primitive types and `String` are allowed",
                    crate::display(self.db, &ty)
                ));
            }
            return;
        }
        let is_abstract = modifiers.contains(Modifiers::ABSTRACT);
        if is_abstract && initialized {
            invalid(format!(
                "Abstract property `{}` can't have a value",
                item.name
            ));
        }
        if is_abstract && says(self.text, node, "private") {
            invalid(format!(
                "Abstract property `{}` can't be private",
                item.name
            ));
            return;
        }
        if is_abstract {
            self.abstract_member(item, parent, name, found);
            return;
        }
        if parent.is_some_and(super::is_interface) {
            if initialized {
                invalid("A property of an interface can't have an initializer".to_owned());
            }
            return;
        }
        let has_value = initialized
            || delegated
            || has_accessors
            || property.backing_field().is_some()
            || is_external(self.text, node)
            || property.receiver().is_some();
        if !has_value && !self.assigned_later(node, item) {
            invalid(format!(
                "Property `{}` needs a value{}",
                item.name,
                if parent.is_some() {
                    ", or to be abstract"
                } else {
                    ""
                }
            ));
        }
    }

    /// Whether an `init` block or a constructor gives the property a value
    /// (which way of several is not judged).
    fn assigned_later(&self, property: SyntaxNode<'_>, item: &Item) -> bool {
        let Some(body) = property
            .parent()
            .filter(|body| body.kind() != "source_file")
        else {
            return false;
        };
        let name = item.name.as_str();
        named_children(body)
            .filter(|member| {
                matches!(
                    member.kind(),
                    "anonymous_initializer" | "secondary_constructor" | "property_declaration"
                )
            })
            .flat_map(syntax::descendants)
            .filter(|node| node.kind() == "assignment")
            .filter_map(|assignment| named_children(assignment).next())
            .any(|target| {
                let written = self.text[target.byte_range()].replace('`', "");
                let written = written.trim();
                written == name
                    || written
                        .strip_prefix("this")
                        .is_some_and(|rest| rest.rsplit('.').next() == Some(name))
            })
    }

    fn is_one_of(&self, ty: &Ty, names: &[&str]) -> bool {
        let Ty::Class(class) = ty else {
            return false;
        };
        names.iter().any(
            |name| matches!(self.types.builtin(name), Ty::Class(one) if one.class == class.class),
        )
    }

    /// A declaration others see whose type they don't: `fun make(): Secret`
    /// of a `private class Secret`.
    fn exposed(&self, location: ItemLocation, name: TextRange, found: &mut Findings) {
        // The visibility of an override may be that of what it overrides.
        let item = self.tree.item(location.item);
        let own = self.reach(location, false);
        if own == Reach::Private || item.modifiers.contains(Modifiers::OVERRIDE) {
            return;
        }
        let mut types = Vec::new();
        match self.tree.item(location.item).kind {
            ItemKind::Function => {
                if let Some(signature) = self.types.signature(Callable::Function(location)) {
                    types.extend(signature.receiver.clone());
                    types.extend(signature.parameters.iter().map(|one| one.ty.clone()));
                    types.push(signature.result.clone());
                }
            }
            _ => types.push(self.types.property_type(location)),
        }
        let mut classes = Vec::new();
        for ty in &types {
            classes_in(ty, &mut classes);
        }
        for class in classes {
            if !is_workspace(class) || is_java(self.db, class) {
                continue;
            }
            let reach = self.reach(class, true);
            if reach < own {
                let tree = item_tree(self.db, class.container);
                found.add(
                    Rule::InvalidDeclaration,
                    name,
                    format!(
                        "`{}` is seen where its type `{}` isn't, which is {}",
                        self.tree.item(location.item).name,
                        tree.item(class.item).name,
                        match reach {
                            Reach::Private => "private",
                            _ => "internal",
                        },
                    ),
                );
                return;
            }
        }
    }

    /// From where `location` is seen, with all it is declared in.
    /// `published`: whether an annotated internal one may count as public.
    fn reach(&self, location: ItemLocation, published: bool) -> Reach {
        let tree = item_tree(self.db, location.container);
        let mut around = tree.ancestors(location.item);
        around.push(location.item);
        around
            .into_iter()
            .map(|id| match tree.item(id).visibility {
                Visibility::Private => Reach::Private,
                Visibility::Internal if published && self.is_published(location.container, id) => {
                    Reach::Public
                }
                Visibility::Internal => Reach::Internal,
                _ => Reach::Public,
            })
            .min()
            .unwrap_or(Reach::Public)
    }

    /// `@PublishedApi internal` counts as public.
    fn is_published(&self, container: ItemContainer, id: ItemId) -> bool {
        let ItemContainer::File(file) = container else {
            return true;
        };
        let parse = base_db::parse(self.db, file);
        let range = item_source_map(self.db, container).ranges(id).range;
        node_at(parse.root(), range).is_none_or(is_annotated)
    }

    /// `override` of a final member, with less visibility, or with a type
    /// that isn't the overridden one's.
    fn overriding(&self, member: ItemLocation, item: &Item, name: TextRange, found: &mut Findings) {
        if !item.modifiers.contains(Modifiers::OVERRIDE)
            || !hir_def::def_map::classpath_complete(self.db, self.file)
            || !self.types.signature_known(member)
        {
            return;
        }
        let overridden = self.types.overridden(member);
        let mut invalid = |message: String| found.add(Rule::InvalidOverride, name, message);
        for base in overridden {
            let tree = item_tree(self.db, base.container);
            let base_item = tree.item(base.item);
            let Some(owner) = class_of(self.db, base) else {
                continue;
            };
            if is_multiplatform(self.db, base) {
                continue;
            }
            let owner_item = tree.item(owner.item);
            let owner_name = owner_item.name;
            // Which of several generic overloads it overrides isn't told apart.
            let sure = item.type_parameters.is_empty() && base_item.type_parameters.is_empty();
            if sure && self.is_final(base, base_item, owner, owner_item) {
                invalid(format!(
                    "`{}` is final in `{owner_name}` and can't be overridden",
                    item.name
                ));
                return;
            }
            let narrower = match item.visibility {
                Visibility::Private => base_item.visibility != Visibility::Private,
                Visibility::Protected => base_item.visibility == Visibility::Public,
                Visibility::Internal => matches!(
                    base_item.visibility,
                    Visibility::Public | Visibility::Protected
                ),
                _ => false,
            };
            if narrower {
                invalid(format!(
                    "`{}` can't be less visible than in `{owner_name}`",
                    item.name
                ));
                return;
            }
            let java = is_java(self.db, base);
            if let (
                ItemKind::Property { mutable: false },
                ItemKind::Property { mutable: true },
                false,
            ) = (item.kind, base_item.kind, java)
            {
                invalid(format!(
                    "`{}` is a `var` in `{owner_name}` and can't be a `val` here",
                    item.name
                ));
                return;
            }
            if let Some((ours, theirs)) = self.result_mismatch(member, item, base, owner) {
                invalid(format!(
                    "`{}` gives a `{}`, but overrides one of `{owner_name}` that gives a `{}`",
                    item.name,
                    crate::display(self.db, &ours),
                    crate::display(self.db, &theirs),
                ));
                return;
            }
        }
    }

    fn is_final(
        &self,
        base: ItemLocation,
        base_item: &Item,
        owner: ItemLocation,
        owner_item: &Item,
    ) -> bool {
        if base_item.modifiers.contains(Modifiers::FINAL) {
            return true;
        }
        if !is_workspace(base) || is_java(self.db, base) || super::is_interface(owner_item) {
            return false;
        }
        let open = [Modifiers::OPEN, Modifiers::ABSTRACT, Modifiers::OVERRIDE]
            .into_iter()
            .any(|modifier| base_item.modifiers.contains(modifier));
        let ItemContainer::File(file) = owner.container else {
            return false;
        };
        let parse = base_db::parse(self.db, file);
        let range = item_source_map(self.db, owner.container)
            .ranges(owner.item)
            .range;
        !open && node_at(parse.root(), range).is_some_and(|class| !is_annotated(class))
    }

    /// The types two members give when the overriding one's surely isn't
    /// the overridden one's.
    fn result_mismatch(
        &self,
        member: ItemLocation,
        item: &Item,
        base: ItemLocation,
        owner: ItemLocation,
    ) -> Option<(Ty, Ty)> {
        let class = class_of(self.db, member)?;
        let own_class = Ty::Class(self.types.self_type(class));
        let as_base = self.types.as_supertype(&own_class, owner)?;
        let result = |location: ItemLocation| match item.kind {
            ItemKind::Function => {
                let tree = item_tree(self.db, location.container);
                let generic = !tree.item(location.item).type_parameters.is_empty();
                let signature = self.types.signature(Callable::Function(location))?;
                (!generic).then(|| signature.result.clone())
            }
            _ => Some(self.types.property_type(location)),
        };
        let ours = result(member)?;
        let theirs = result(base)?.substitute(&class_substitution(&as_base));
        let judged = |ty: &Ty| {
            matches!(ty, Ty::Class(_))
                && !ty.has_type_parameter()
                && ty.nullability() != Nullability::Platform
        };
        let read_only = theirs
            .class()
            .and_then(|class| self.types.read_only_collection(class))
            .is_some();
        let mismatch = judged(&ours)
            && judged(&theirs)
            && !read_only
            && self.types.fits(&ours, &theirs) == Fit::No;
        mismatch.then_some((ours, theirs))
    }
}

/// From where a declaration is seen.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    Private,
    Internal,
    Public,
}

fn classes_in(ty: &Ty, found: &mut Vec<ItemLocation>) {
    match ty {
        Ty::Class(class) => {
            found.push(class.class);
            for argument in class.arguments.iter() {
                classes_in(argument, found);
            }
        }
        Ty::Function(function) => {
            for part in function
                .receiver
                .iter()
                .chain(function.parameters.iter())
                .chain([&function.result])
            {
                classes_in(part, found);
            }
        }
        _ => {}
    }
}

/// Whether two types that are the same `Ty` are the same type.
fn is_plainly_known(ty: &Ty) -> bool {
    match ty {
        Ty::Class(class) => class.arguments.iter().all(is_plainly_known),
        Ty::Function(function) => {
            function.receiver.iter().all(is_plainly_known)
                && function.parameters.iter().all(is_plainly_known)
                && is_plainly_known(&function.result)
        }
        Ty::TypeParameter { .. } => true,
        Ty::Nothing { .. } => true,
        Ty::Unknown | Ty::Error => false,
    }
}

/// Whether a declaration or a class around it is written elsewhere:
/// `external class Dir { fun close() }`.
fn is_external(text: &str, node: SyntaxNode<'_>) -> bool {
    std::iter::successors(Some(node), |node| node.parent())
        .filter(|node| node.kind().ends_with("_declaration"))
        .any(|node| says(text, node, "external"))
}
