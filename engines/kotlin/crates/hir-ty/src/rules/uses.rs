//! Uses of what is declared elsewhere: of what isn't visible, of a class
//! that can't be made, of a suspending function outside a coroutine, of a
//! label nothing has.

use base_db::{SourceDatabase, SourceFile};
use hir_def::item_tree::{ClassKind, Item, ItemKind, Modifiers, Visibility};
use hir_def::{ItemContainer, ItemId, ItemLocation, file_item_tree, item_source_map, item_tree};
use syntax::ast::AstNode;
use syntax::ast::kotlin::{ClassDeclaration, PropertyDeclaration};
use syntax::{Parse, SyntaxNode, TextRange, has_token, named_children};

use super::{Findings, Rule, class_of, is_multiplatform, node_at, says};
use crate::infer::{InferenceResult, LocalId, LocalKind, Reference, infer_file};
use crate::members::{Types, is_java};
use crate::ty::Ty;
use rustc_hash::FxHashSet;

pub(super) fn check(db: &dyn SourceDatabase, file: SourceFile, found: &mut Findings) {
    let parse = base_db::parse(db, file);
    labels(&parse, found);
    instances(&parse, found);
    let inference = infer_file(db, file);
    uninitialized(&parse, &inference, found);
    let uses = Uses {
        db,
        file,
        parse: &parse,
        types: Types::new(db, file),
        sees_invisible: parse.text().contains("\"INVISIBLE_"),
    };
    let with_value = with_value(&parse, &inference);
    for (resolved_start, resolved) in inference.names() {
        let start = resolved_start as usize;
        let Some(name) = parse
            .root()
            .named_descendant_for_byte_range(start, start + 1)
            .filter(|name| name.start_byte() == start)
        else {
            continue;
        };
        let declaration = match resolved.reference {
            Reference::Declaration(_) if inference.is_uncertain(resolved_start) => continue,
            Reference::Declaration(declaration) => declaration,
            Reference::Local(local) => {
                // The others are `local_findings`' (`ide`).
                let adds = !is_stepped(name) && !is_assigned(name);
                if adds
                    && with_value.contains(&local)
                    && is_changed(name, &resolved.ty, &uses.types)
                {
                    found.add(
                        Rule::ValReassignment,
                        TextRange::of(name),
                        format!("`{}` is a `val` and can't be assigned", parse.text_of(name)),
                    );
                }
                continue;
            }
            _ => continue,
        };
        uses.used(name, declaration, &resolved.ty, found);
    }
}

/// The locals that have their one value from the start: a `val x = 1`, a
/// parameter, a loop's variable.
fn with_value(parse: &Parse, inference: &InferenceResult) -> FxHashSet<LocalId> {
    inference
        .locals()
        .filter(|(_, local)| match local.kind {
            LocalKind::Parameter | LocalKind::LambdaParameter | LocalKind::ImplicitIt => true,
            LocalKind::Value => parse
                .root()
                .named_descendant_for_byte_range(
                    local.name_range.start as usize,
                    local.name_range.end as usize,
                )
                .and_then(|name| name.parent())
                .and_then(|variable| variable.parent())
                .is_none_or(|property| {
                    property.kind() != "property_declaration"
                        || crate::infer::initializer_of(property).is_some()
                }),
            _ => false,
        })
        .map(|(id, _)| id)
        .collect()
}

/// `val x: Int; print(x)`: a local read before anything gives it a value.
fn uninitialized(parse: &Parse, inference: &InferenceResult, found: &mut Findings) {
    let mut without_value: Vec<(LocalId, u32)> = Vec::new();
    for (id, local) in inference.locals() {
        if !matches!(local.kind, LocalKind::Value | LocalKind::Variable) {
            continue;
        }
        let range = local.name_range;
        let property = parse
            .root()
            .named_descendant_for_byte_range(range.start as usize, range.end as usize)
            .and_then(|name| name.parent())
            .filter(|variable| variable.kind() == "variable_declaration")
            .and_then(|variable| variable.parent())
            .filter(|property| property.kind() == "property_declaration");
        let Some(property) = property else {
            continue;
        };
        let in_body = property
            .parent()
            .is_some_and(|parent| parent.kind() == "statements");
        let has_value = crate::infer::initializer_of(property).is_some()
            || named_children(property).any(|part| part.kind() == "property_delegate")
            || says(parse.text(), property, "lateinit");
        if in_body && !has_value {
            without_value.push((id, range.end));
        }
    }
    for (local, declared) in without_value {
        let mut uses: Vec<u32> = inference
            .names()
            .filter(|(start, name)| *start >= declared && name.reference == Reference::Local(local))
            .map(|(start, _)| start)
            .collect();
        uses.sort_unstable();
        // What is read first in the text is read without a value, unless a
        // loop comes back to it.
        let first = uses.first().and_then(|start| {
            let start = *start as usize;
            parse
                .root()
                .named_descendant_for_byte_range(start, start + 1)
        });
        let Some(name) = first.filter(|name| !is_assigned(*name)) else {
            continue;
        };
        let assigned_later =
            parse.text()[name.end_byte()..].contains(&format!("{} =", parse.text_of(name)));
        let in_loop = around(name)
            .take_while(|node| node.start_byte() as u32 >= declared)
            .any(|node| {
                matches!(
                    node.kind(),
                    "for_statement" | "while_statement" | "do_while_statement" | "lambda_literal"
                )
            });
        if !(assigned_later && in_loop) {
            found.add(
                Rule::UninitializedVariable,
                TextRange::of(name),
                format!("`{}` has no value yet", parse.text_of(name)),
            );
        }
    }
}

struct Uses<'a> {
    db: &'a dyn SourceDatabase,
    file: SourceFile,
    parse: &'a Parse,
    types: Types<'a>,
    sees_invisible: bool,
}

impl Uses<'_> {
    fn used(&self, name: SyntaxNode<'_>, declaration: ItemLocation, ty: &Ty, found: &mut Findings) {
        // `f(name = 1)` names a parameter, which may be a private property too.
        let names_parameter = name.parent().is_some_and(|parent| {
            parent.kind() == "value_argument"
                && has_token(parent, "=")
                && named_children(parent).next() == Some(name)
        });
        if names_parameter || is_multiplatform(self.db, declaration) {
            return;
        }
        let tree = item_tree(self.db, declaration.container);
        let item = tree.item(declaration.item);
        let range = TextRange::of(name);
        // `source.buffer()` may call an extension of a library that is missing.
        let may_be_another = call_of(name).is_some()
            && matches!(item.kind, ItemKind::Property { .. })
            && !hir_def::def_map::classpath_complete(self.db, self.file);
        // `private var names` beside `override fun getNames()` of a Java class:
        // elsewhere `names` is the Java one.
        let is_getters_field = matches!(item.kind, ItemKind::Property { .. })
            && item.parent.is_some_and(|class| {
                let name = item.name.as_str();
                let mut rest = name.chars();
                let first = rest.next().map(|first| first.to_uppercase().to_string());
                let getter = format!("get{}{}", first.unwrap_or_default(), rest.as_str());
                tree.named(Some(class), intern::Name::new(&getter))
                    .iter()
                    .any(|getter| tree.item(*getter).modifiers.contains(Modifiers::OVERRIDE))
            });
        let judged = !self.sees_invisible && !may_be_another && !is_getters_field;
        if judged && !self.is_visible(name, declaration, item, item.visibility) {
            let owner = item
                .parent
                .map(|parent| format!(" in `{}`", tree.item(parent).name))
                .unwrap_or_default();
            found.add(
                Rule::InvisibleMember,
                range,
                format!("`{}` is {}{owner}", item.name, visibility(item.visibility)),
            );
            return;
        }
        let called = call_of(name);
        if called.is_some() {
            self.constructed(name, declaration, item, found);
            self.suspending(name, item, found);
            self.recursive(name, declaration, item, found);
        }
        if let ItemKind::Property { mutable } = item.kind
            && is_changed(name, ty, &self.types)
        {
            self.assigned(name, declaration, item, mutable, found);
        }
    }

    /// Whether `declaration`, of `level`, can be named at `name`.
    fn is_visible(
        &self,
        name: SyntaxNode<'_>,
        declaration: ItemLocation,
        item: &Item,
        level: Visibility,
    ) -> bool {
        if is_java(self.db, declaration) {
            // A Java field may stand for its getter here: left to the names.
            return true;
        }
        match level {
            Visibility::Private => {
                let ItemContainer::File(file) = declaration.container else {
                    return item.kind == ItemKind::Constructor;
                };
                if file != self.file {
                    return false;
                }
                let Some(owner) = item.parent else {
                    return true;
                };
                let ranges = item_source_map(self.db, declaration.container);
                // A companion's private members are its class's too.
                let owner_item = file_item_tree(self.db, file);
                let owner = match owner_item.item(owner) {
                    companion if companion.kind == ItemKind::Class(ClassKind::CompanionObject) => {
                        companion.parent.unwrap_or(owner)
                    }
                    _ => owner,
                };
                let around = ranges.ranges(owner).range;
                around.start <= name.start_byte() as u32 && name.end_byte() as u32 <= around.end
            }
            Visibility::Protected => {
                let Some(owner) = class_of(self.db, declaration) else {
                    return true;
                };
                let owner_tree = item_tree(self.db, owner.container);
                let owner = match owner_tree.item(owner.item) {
                    companion if companion.kind == ItemKind::Class(ClassKind::CompanionObject) => {
                        class_of(self.db, owner).unwrap_or(owner)
                    }
                    _ => owner,
                };
                // In an object made in place nothing is judged.
                if around(name).any(|node| node.kind() == "object_literal") {
                    return true;
                }
                self.classes_around(name).into_iter().any(|class| {
                    class == owner
                        || !self.types.hierarchy_complete(class)
                        || self
                            .types
                            .all_supertypes(&self.types.self_type(class))
                            .iter()
                            .any(|above| above.class == owner)
                })
            }
            _ => true,
        }
    }

    fn classes_around(&self, name: SyntaxNode<'_>) -> Vec<ItemLocation> {
        let tree = file_item_tree(self.db, self.file);
        let source_map = item_source_map(self.db, ItemContainer::File(self.file));
        let start = name.start_byte() as u32;
        let holds = |id: ItemId| {
            let range = source_map.ranges(id).range;
            range.start <= start && start < range.end
        };
        tree.indexed_items()
            .filter(|(id, item)| matches!(item.kind, ItemKind::Class(_)) && holds(*id))
            .map(|(id, _)| ItemLocation::in_file(self.file, id))
            .collect()
    }

    /// Whether what stands before `name`'s dot names a class and isn't a
    /// value: `Outer.Inner`.
    fn is_on_class(&self, name: SyntaxNode<'_>) -> bool {
        let Some(owner) = around(name)
            .take(3)
            .find(|node| node.kind() == "navigation_expression")
            .and_then(|navigation| named_children(navigation).next())
        else {
            return false;
        };
        let last = match owner.kind() {
            "simple_identifier" => owner,
            "navigation_expression" => match syntax::descendants(owner)
                .filter(|part| part.kind() == "simple_identifier")
                .last()
            {
                Some(last) => last,
                None => return false,
            },
            _ => return false,
        };
        let inference = infer_file(self.db, self.file);
        let is_class = |declaration: ItemLocation| {
            let tree = item_tree(self.db, declaration.container);
            matches!(
                tree.item(declaration.item).kind,
                ItemKind::Class(kind)
                    if !matches!(kind, ClassKind::Object | ClassKind::CompanionObject)
            )
        };
        inference.names().any(|(start, resolved)| {
            start == last.start_byte() as u32
                && matches!(resolved.reference, Reference::Declaration(declaration) if is_class(declaration))
        })
    }

    /// `Shape()` of an abstract class, `Color()` of an enum, `Outer.Inner()`,
    /// and the private constructor of another class.
    fn constructed(
        &self,
        name: SyntaxNode<'_>,
        declaration: ItemLocation,
        item: &Item,
        found: &mut Findings,
    ) {
        let class = match item.kind {
            ItemKind::Class(_) => declaration,
            ItemKind::Constructor => match class_of(self.db, declaration) {
                Some(class) => class,
                None => return,
            },
            _ => return,
        };
        let tree = item_tree(self.db, class.container);
        let class_item = tree.item(class.item);
        let ItemKind::Class(kind) = class_item.kind else {
            return;
        };
        // `Color.valueOf("RED")` means the class for the function it has.
        if self.parse.text_of(name).trim_matches('`') != class_item.name.as_str() {
            return;
        }
        let range = TextRange::of(name);
        // `Color.RED("…")` in the enum itself, `: Base()`.
        let is_supertype = around(name).take(4).any(|node| {
            matches!(
                node.kind(),
                "constructor_invocation" | "delegation_specifier" | "enum_entry"
            )
        });
        if is_supertype || is_supertype_in_arguments(name) {
            return;
        }
        // Called through its `invoke`, the name would mean that function.
        let is_object = matches!(kind, ClassKind::Object)
            && item.kind != ItemKind::Constructor
            && self.types.hierarchy_complete(class)
            && hir_def::def_map::classpath_complete(self.db, self.file);
        if is_object {
            found.add(
                Rule::InvalidConstruction,
                range,
                format!(
                    "`{}` is an object: it has no constructor and no `invoke()`",
                    class_item.name
                ),
            );
            return;
        }
        let abstract_class = kind == ClassKind::Class
            && (class_item.modifiers.contains(Modifiers::ABSTRACT)
                || class_item.modifiers.contains(Modifiers::SEALED));
        if abstract_class {
            found.add(
                Rule::InvalidConstruction,
                range,
                format!(
                    "`{}` is abstract: no instance of it can be made",
                    class_item.name
                ),
            );
            return;
        }
        if kind == ClassKind::Enum {
            found.add(
                Rule::InvalidConstruction,
                range,
                format!(
                    "`{}` is an enum: no instance of it can be made",
                    class_item.name
                ),
            );
            return;
        }
        let is_plain_interface = kind == ClassKind::Interface
            && !class_item.modifiers.contains(Modifiers::FUN_INTERFACE)
            && !is_java(self.db, class);
        if is_plain_interface {
            found.add(
                Rule::InvalidConstruction,
                range,
                format!(
                    "`{}` is an interface: it has no constructor",
                    class_item.name
                ),
            );
            return;
        }
        if class_item.modifiers.contains(Modifiers::INNER) && self.is_on_class(name) {
            found.add(
                Rule::InvalidConstruction,
                range,
                format!(
                    "`{}` is an inner class: it is made on an instance of the class around it",
                    class_item.name
                ),
            );
            return;
        }
        if item.kind == ItemKind::Constructor || self.sees_invisible {
            return;
        }
        let ItemContainer::File(file) = class.container else {
            return;
        };
        if file.language(self.db) != syntax::Language::Kotlin {
            return;
        }
        let parse = base_db::parse(self.db, file);
        let class_range = item_source_map(self.db, class.container)
            .ranges(class.item)
            .range;
        let is_private = node_at(parse.root(), class_range)
            .and_then(ClassDeclaration::cast)
            .and_then(|class| class.primary_constructor())
            .is_some_and(|constructor| says(parse.text(), constructor.syntax(), "private"));
        let inside =
            file == self.file && class_range.start <= range.start && range.end <= class_range.end;
        // Which one is called isn't always known.
        let has_others = class_item
            .children
            .iter()
            .any(|child| tree.item(*child).kind == ItemKind::Constructor);
        if is_private && !inside && !has_others {
            found.add(
                Rule::InvisibleMember,
                range,
                format!("The constructor of `{}` is private", class_item.name),
            );
        }
    }

    /// A suspending function called where the code around surely doesn't
    /// suspend: not in a lambda, which may be a coroutine's.
    /// `fun depth(n: Int) = depth(n - 1)`: a result that is only what the
    /// function itself gives has to be written.
    fn recursive(
        &self,
        name: SyntaxNode<'_>,
        declaration: ItemLocation,
        item: &Item,
        found: &mut Findings,
    ) {
        let hir_def::item_tree::Signature::Function {
            return_type: None, ..
        } = &item.signature
        else {
            return;
        };
        if declaration.container != ItemContainer::File(self.file) {
            return;
        }
        let Some(function) = around(name).find(|node| {
            matches!(
                node.kind(),
                "function_declaration" | "anonymous_function" | "class_body"
            )
        }) else {
            return;
        };
        let declared = item_source_map(self.db, declaration.container)
            .ranges(declaration.item)
            .range;
        let is_itself =
            function.kind() == "function_declaration" && TextRange::of(function) == declared;
        let gives_expression = named_children(function).any(|part| {
            part.kind() == "function_body" && self.parse.text_of(part).starts_with('=')
        });
        if is_itself && gives_expression && self.is_only_one(declaration, item) {
            found.add(
                Rule::InvalidDeclaration,
                TextRange::of(name),
                format!(
                    "`{}` calls itself: the type it returns has to be written",
                    item.name
                ),
            );
        }
    }

    /// Whether no other function has the name of `item` where it is declared or
    /// in what its class inherits: a call of the name is one of it.
    fn is_only_one(&self, declaration: ItemLocation, item: &Item) -> bool {
        let tree = item_tree(self.db, declaration.container);
        let is_other = |id: &ItemId| {
            let other = tree.item(*id);
            *id != declaration.item && other.name == item.name && other.kind == ItemKind::Function
        };
        let Some(parent) = item.parent else {
            return hir_def::def_map::classpath_complete(self.db, self.file)
                && hir_def::def_map::visible_top_level(
                    self.db,
                    self.file,
                    &tree.package,
                    item.name,
                )
                .into_iter()
                .all(|other| other == declaration);
        };
        let class = ItemLocation {
            container: declaration.container,
            item: parent,
        };
        !tree.item(parent).children.iter().any(is_other)
            && self.types.hierarchy_complete(class)
            && self
                .types
                .members_named(&Ty::Class(self.types.self_type(class)), item.name)
                .iter()
                .all(|member| member.location == declaration)
    }

    fn suspending(&self, name: SyntaxNode<'_>, item: &Item, found: &mut Findings) {
        if item.kind != ItemKind::Function || !item.modifiers.contains(Modifiers::SUSPEND) {
            return;
        }
        for node in around(name) {
            match node.kind() {
                "lambda_literal" | "anonymous_function" | "callable_reference" => return,
                "function_declaration" => {
                    if !says(self.parse.text(), node, "suspend") {
                        break;
                    }
                    return;
                }
                "source_file" if self.parse.text().starts_with("#!") => return,
                "getter" | "setter" | "anonymous_initializer" | "class_body" => break,
                _ => {}
            }
        }
        found.add(
            Rule::SuspendCall,
            TextRange::of(name),
            format!(
                "`{}` suspends: it can only be called from a coroutine or another `suspend` function",
                item.name
            ),
        );
    }

    /// Whether an object made in place around `name` overrides the property
    /// with a `var`: `object : Counter { override var value = 0 }`.
    fn is_var_of_object(&self, name: SyntaxNode<'_>) -> bool {
        let spelled = self.parse.text_of(name);
        around(name)
            .filter(|node| node.kind() == "object_literal")
            .filter_map(|object| named_children(object).find(|part| part.kind() == "class_body"))
            .flat_map(named_children)
            .filter_map(PropertyDeclaration::cast)
            .any(|property| {
                property.is_mutable()
                    && syntax::descendants(property.syntax())
                        .find(|part| part.kind() == "simple_identifier")
                        .is_some_and(|declared| self.parse.text_of(declared) == spelled)
            })
    }

    /// `x.name = …` of a `val`, or of a `var` whose setter isn't visible.
    fn assigned(
        &self,
        name: SyntaxNode<'_>,
        declaration: ItemLocation,
        item: &Item,
        mutable: bool,
        found: &mut Findings,
    ) {
        // The JDK's class behind a built-in one may have the setter.
        let built_in = item_tree(self.db, declaration.container)
            .package
            .segments()
            .first()
            .is_some_and(|first| first.as_str() == "kotlin");
        if is_java(self.db, declaration) || built_in {
            return;
        }
        let range = TextRange::of(name);
        if !mutable {
            // Its first value, given in an `init` or a constructor.
            let first = around(name).any(|node| {
                matches!(
                    node.kind(),
                    "anonymous_initializer" | "secondary_constructor"
                )
            }) && class_of(self.db, declaration)
                .is_some_and(|class| self.classes_around(name).contains(&class));
            if !first && !self.is_var_of_object(name) {
                found.add(
                    Rule::ValReassignment,
                    range,
                    format!("`{}` is a `val` and can't be assigned", item.name),
                );
            }
            return;
        }
        let ItemContainer::File(file) = declaration.container else {
            return;
        };
        let parse = base_db::parse(self.db, file);
        let declared = item_source_map(self.db, declaration.container)
            .ranges(declaration.item)
            .range;
        let setter = node_at(parse.root(), declared)
            .and_then(PropertyDeclaration::cast)
            .and_then(|property| {
                property
                    .accessors()
                    .into_iter()
                    .find(|accessor| accessor.kind() == "setter")
            });
        let Some(setter) = setter else {
            return;
        };
        let level = if says(parse.text(), setter, "private") {
            Visibility::Private
        } else if says(parse.text(), setter, "protected") {
            Visibility::Protected
        } else {
            return;
        };
        if !self.sees_invisible && !self.is_visible(name, declaration, item, level) {
            found.add(
                Rule::InvisibleMember,
                range,
                format!("The setter of `{}` is {}", item.name, visibility(level)),
            );
        }
    }
}

fn visibility(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Private => "private",
        Visibility::Protected => "protected",
        Visibility::Internal => "internal",
        _ => "not public",
    }
}

fn around(node: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    std::iter::successors(node.parent(), |node| node.parent())
}

/// The call `name` is the function of: `name(…)`, `x.name(…)`.
fn call_of(name: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let mut callee = name;
    let suffix = name.parent()?;
    if suffix.kind() == "navigation_suffix" {
        callee = suffix.parent()?;
    }
    let call = callee.parent()?;
    let is_callee = call.kind() == "call_expression" && named_children(call).next() == Some(callee);
    is_callee.then_some(call)
}

/// Whether `name` is what `name = …`, `x.name += …` assigns.
/// `name` with what it is a member of: `a.b` for `b`.
fn whole(name: SyntaxNode<'_>) -> SyntaxNode<'_> {
    let mut whole = name;
    while let Some(parent) = whole.parent().filter(|parent| {
        parent.kind() == "navigation_suffix"
            || parent.kind() == "navigation_expression"
                && named_children(*parent).last() == Some(whole)
    }) {
        whole = parent;
    }
    whole
}

/// `x++`, `--x`.
fn is_stepped(name: SyntaxNode<'_>) -> bool {
    whole(name).parent().is_some_and(|parent| {
        matches!(parent.kind(), "postfix_expression" | "prefix_expression")
            && (has_token(parent, "++") || has_token(parent, "--"))
    })
}

/// Whether `name`, of type `ty`, is given a value where it stands: `x++` and,
/// on what has no `plusAssign`, `x += 1` too.
fn is_changed(name: SyntaxNode<'_>, ty: &Ty, types: &Types<'_>) -> bool {
    if is_stepped(name) || is_assigned(name) {
        return true;
    }
    let whole = whole(name);
    let adds = whole
        .parent()
        .filter(|target| {
            target.kind() == "directly_assignable_expression"
                && named_children(*target).last() == Some(whole)
        })
        .and_then(|target| target.parent())
        .is_some_and(|assignment| {
            ["+=", "-=", "*=", "/=", "%="]
                .into_iter()
                .any(|token| has_token(assignment, token))
        });
    adds && !ty.is_unknown()
        && ["Int", "Long", "Double", "Float", "Short", "Byte", "String"]
            .into_iter()
            .any(|name| types.builtin(name) == *ty)
}

fn is_assigned(name: SyntaxNode<'_>) -> bool {
    let mut target = name;
    while let Some(parent) = target.parent() {
        match parent.kind() {
            "navigation_suffix" => target = parent,
            "directly_assignable_expression" if named_children(parent).last() == Some(target) => {
                return parent.parent().is_some_and(|assignment| {
                    assignment.kind() == "assignment"
                        && has_token(assignment, "=")
                        && named_children(assignment).next() == Some(parent)
                });
            }
            _ => return false,
        }
    }
    false
}

/// `private fun step() {}` in a body: who sees a local isn't written.
fn local_modifiers(parse: &Parse, local: SyntaxNode<'_>, found: &mut Findings) {
    let is_declaration = matches!(
        local.kind(),
        "function_declaration" | "property_declaration" | "class_declaration"
    );
    if !is_declaration {
        return;
    }
    let visibility = named_children(local)
        .filter(|part| part.kind() == "modifiers")
        .flat_map(named_children)
        .find(|modifier| modifier.kind() == "visibility_modifier");
    if let Some(visibility) = visibility {
        found.add(
            Rule::InvalidDeclaration,
            TextRange::of(visibility),
            format!(
                "What is local can't be `{}`",
                parse.text_of(visibility).trim()
            ),
        );
    }
}

/// `this` and `super` where nothing around is an instance: in a plain
/// function outside a class. A lambda may have a receiver, a script is one.
fn instances(parse: &Parse, found: &mut Findings) {
    let of_top_level = |declaration: SyntaxNode<'_>| {
        declaration
            .parent()
            .is_some_and(|parent| parent.kind() == "source_file")
    };
    for name in syntax::descendants(parse.root()) {
        if name
            .parent()
            .is_some_and(|parent| parent.kind() == "statements")
        {
            local_modifiers(parse, name, found);
        }
        let keyword = match name.kind() {
            "this_expression" => "this",
            "super_expression" => "super",
            _ => continue,
        };
        if parse.text_of(name) != keyword {
            continue;
        }
        let has_instance = around(name).any(|node| {
            matches!(
                node.kind(),
                "lambda_literal"
                    | "anonymous_function"
                    | "class_declaration"
                    | "object_declaration"
                    | "object_literal"
                    | "ERROR"
            ) || named_children(node).any(|part| part.kind() == "receiver_type")
        });
        let in_declaration = around(name).any(|node| {
            of_top_level(node)
                && matches!(node.kind(), "function_declaration" | "property_declaration")
        });
        if in_declaration && !has_instance {
            found.add(
                Rule::UnresolvedLabel,
                TextRange::of(name),
                format!("`{keyword}` has no instance to mean here"),
            );
        }
    }
}

/// `break` outside a loop, `break@name` and `return@name` for a label
/// nothing around has.
fn labels(parse: &Parse, found: &mut Findings) {
    for jump in syntax::descendants(parse.root()).filter(|node| node.kind() == "jump_expression") {
        let text = parse.text_of(jump);
        let keyword_end = text
            .find(|char: char| !char.is_ascii_alphabetic())
            .unwrap_or(text.len());
        let (keyword, rest) = text.split_at(keyword_end);
        let label = rest.strip_prefix('@').map(|rest| {
            let end = rest
                .find(|char: char| !(char.is_alphanumeric() || char == '_' || char == '`'))
                .unwrap_or(rest.len());
            rest[..end].trim_matches('`')
        });
        let range = TextRange::new(jump.start_byte(), jump.start_byte() + keyword_end);
        match (keyword, label) {
            ("break" | "continue", _) => {
                let mut in_loop = false;
                for node in around(jump) {
                    match node.kind() {
                        "for_statement" | "while_statement" | "do_while_statement" => {
                            in_loop = label.is_none_or(|label| has_label(parse, node, label));
                            if in_loop {
                                break;
                            }
                        }
                        "function_declaration" | "class_body" => break,
                        _ => {}
                    }
                }
                if !in_loop {
                    let message = match label {
                        Some(label) => format!("No loop around has the label `{label}`"),
                        None => format!("`{keyword}` is only for loops"),
                    };
                    found.add(Rule::UnresolvedLabel, range, message);
                }
            }
            ("return", Some(label)) => {
                let has = around(jump).any(|node| match node.kind() {
                    "lambda_literal" => {
                        has_label(parse, node, label) || is_passed_to(parse, node, label)
                    }
                    "function_declaration" => named_children(node).any(|child| {
                        child.kind() == "simple_identifier"
                            && parse.text_of(child).trim_matches('`') == label
                    }),
                    "anonymous_function" | "getter" | "setter" | "property_declaration" => {
                        parse.text_of(node).contains(label)
                    }
                    _ => false,
                });
                if !has {
                    found.add(
                        Rule::UnresolvedLabel,
                        range,
                        format!("Nothing around has the label `{label}`"),
                    );
                }
            }
            _ => {}
        }
    }
}

/// `label@ for (…)`, `label@{ … }`: written just before.
fn has_label(parse: &Parse, node: SyntaxNode<'_>, label: &str) -> bool {
    let before = parse.text()[..node.start_byte()].trim_end();
    let own = parse.text_of(node);
    let marked = |text: &str| {
        text.trim_end()
            .strip_suffix('@')
            .is_some_and(|text| text.trim_end_matches('`').ends_with(label))
    };
    marked(before)
        || own
            .split_once('@')
            .is_some_and(|(first, _)| first.trim().trim_matches('`') == label)
}

/// `label { … }`, `x.label(1) { … }`: the function the lambda is passed to.
fn is_passed_to(parse: &Parse, lambda: SyntaxNode<'_>, label: &str) -> bool {
    let Some(call) = around(lambda).find(|node| node.kind() == "call_expression") else {
        // The grammar may read the call another way.
        return true;
    };
    let head = &parse.text()[call.start_byte()..lambda.start_byte()];
    head.contains(label)
}

/// Whether `name` is a supertype of an object that is an argument, which the
/// grammar takes for the next one: `f(object : A(), B { … })`.
fn is_supertype_in_arguments(name: SyntaxNode<'_>) -> bool {
    let Some(argument) = around(name).find(|node| node.kind() == "value_argument") else {
        return false;
    };
    std::iter::successors(syntax::previous_named_sibling(argument), |argument| {
        syntax::previous_named_sibling(*argument)
    })
    .any(|before| syntax::ast::kotlin::object_continued(before).contains(&argument))
}
