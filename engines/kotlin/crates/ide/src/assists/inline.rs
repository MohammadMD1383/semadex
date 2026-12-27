//! semadex: a variable, property or function replaced by what it is, everywhere.

use hir::{FileId, ItemKind, ItemLocation, LocalKind, Modifiers, Substitution, Ty, Types};
use syntax::ast::AstNode;
use syntax::ast::kotlin::{FunctionValueParameters, PropertyDeclaration};
use syntax::{SyntaxNode, TextRange};

use super::{
    Change, Changes, Context, Offer, ancestors, first_byte, insert, is_expression, is_name,
    is_unqualified, long_strings, names, not_in_java, overrides_unknown, reindented, replace,
    whole_lines,
};
use crate::diagnostics::TextEdit;
use crate::references::{FileRange, SourceChange, is_written, references};

const KIND: &str = "refactor.inline";

/// With more uses than this, whether each can be replaced is only found out when that is chosen.
const MANY: usize = 30;

pub(super) fn inline(context: &Context<'_>) -> Option<Offer> {
    let name = context.target_name()?;
    let (declared, file, title) = declared_at(context, name)?;
    // Another file is read as its own.
    let there = match file == context.file() {
        true => None,
        false => Some(Context {
            chosen: context.chosen,
            java: context.java.clone(),
            ..Context::new(context.db, file, declared, None)?
        }),
    };
    let there = there.as_ref().unwrap_or(context);
    let node = there.node_at(declared)?;
    let declaration = ancestors(node).find(|n| {
        matches!(
            n.kind(),
            "property_declaration" | "function_declaration" | "parameter"
        ) || matches!(
            n.kind(),
            "class_parameter" | "class_declaration" | "object_declaration"
        )
    })?;
    // semadex: a class in a body has no item, so not all uses of its members are known.
    let is_local = matches!(
        crate::goto_definition::name_at(context.db, context.file(), name.start_byte())?.target,
        crate::goto_definition::NameTarget::Local { .. }
    );
    let in_class = declaration
        .parent()
        .is_some_and(|around| around.kind() == "class_body");
    if is_local && in_class {
        return None;
    }
    let change = || match declaration.kind() {
        "property_declaration" => property(there, declaration, node),
        "function_declaration" => function(there, declaration, node),
        _ => Err("a parameter gets its value from the callers".to_owned()),
    };
    match declaration.kind() {
        "property_declaration" | "function_declaration" => {}
        _ => return None,
    }
    Some(Offer::new("inline", title, KIND, change()))
}

/// Where what a name means is declared.
fn declared_at(
    context: &Context<'_>,
    name: SyntaxNode<'_>,
) -> Option<(TextRange, FileId, &'static str)> {
    use crate::goto_definition::{NameTarget, name_at};
    match name_at(context.db, context.file(), name.start_byte())?.target {
        NameTarget::Local { local, .. } => match local.kind {
            LocalKind::Value | LocalKind::Variable | LocalKind::MemberVariable => {
                Some((local.name_range, context.file(), "Inline the variable"))
            }
            LocalKind::Function => Some((local.name_range, context.file(), "Inline the function")),
            _ => None,
        },
        NameTarget::Declarations(all) => {
            let [only] = all[..] else { return None };
            let file = only.file()?;
            if file.language(context.db) != hir::Language::Kotlin {
                return None;
            }
            let title = match hir::item_tree(context.db, only.container)
                .item(only.item)
                .kind
            {
                ItemKind::Property { .. } => "Inline the property",
                ItemKind::Function => "Inline the function",
                _ => return None,
            };
            let range = hir::file_item_source_map(context.db, file)
                .ranges(only.item)
                .name_range;
            Some((range, file.file_id(context.db), title))
        }
    }
}

/// Whether code gives the same value without parentheses wherever it is put.
fn is_atom(node: SyntaxNode<'_>) -> bool {
    matches!(
        node.kind(),
        "simple_identifier"
            | "call_expression"
            | "navigation_expression"
            | "this_expression"
            | "parenthesized_expression"
            | "indexing_expression"
            | "callable_reference"
    ) || node.kind().ends_with("_literal")
}

/// Whether code in place of `node` has to be in parentheses if it isn't an atom.
fn joins(node: SyntaxNode<'_>) -> bool {
    node.parent().is_some_and(|parent| {
        let is_receiver = parent.kind() == "navigation_expression";
        let kind = parent.kind();
        is_receiver
            || matches!(
                kind,
                "call_expression" | "indexing_expression" | "spread_expression"
            )
            || (kind.ends_with("_expression")
                && !matches!(
                    kind,
                    "parenthesized_expression"
                        | "interpolated_expression"
                        | "jump_expression"
                        | "if_expression"
                        | "when_expression"
                        | "try_expression"
                ))
    })
}

/// The edit that puts `code` where a name is used, which can be in a text.
fn put(name: SyntaxNode<'_>, code: &str, atom: bool) -> TextEdit {
    if name.kind() == "interpolated_identifier" {
        let start = name
            .prev_sibling()
            .map_or(name.start_byte(), |dollar| dollar.start_byte());
        let range = TextRange::new(start, name.end_byte());
        return TextEdit {
            range,
            new_text: format!("${{{code}}}"),
        };
    }
    match atom || !joins(name) {
        true => replace(name, code),
        false => replace(name, format!("({code})")),
    }
}

/// Whether evaluating it again, or somewhere else, can give something else or do something.
pub(super) fn has_effects(context: &Context<'_>, node: SyntaxNode<'_>) -> bool {
    syntax::descendants(node).any(|n| match n.kind() {
        "call_expression" | "object_literal" | "assignment" | "infix_expression" => true,
        "postfix_expression" | "prefix_expression" => {
            context.text(n).contains("++") || context.text(n).contains("--")
        }
        _ => false,
    })
}

/// Functions of the library that only give a value, by the package they are in.
const PURE: &[(&str, &[&str])] = &[
    (
        "kotlin",
        &[
            "to",
            "and",
            "or",
            "xor",
            "shl",
            "shr",
            "ushr",
            "inv",
            "not",
            "plus",
            "minus",
            "times",
            "div",
            "rem",
            "toString",
            "equals",
            "compareTo",
            "hashCode",
            "toInt",
            "toLong",
            "toDouble",
            "toFloat",
            "toShort",
            "toByte",
            "toChar",
            "get",
            "subSequence",
            "Pair",
            "Triple",
            "arrayOf",
            "emptyArray",
            "intArrayOf",
            "longArrayOf",
            "doubleArrayOf",
            "charArrayOf",
        ],
    ),
    (
        "kotlin.ranges",
        &[
            "until",
            "downTo",
            "step",
            "coerceIn",
            "coerceAtLeast",
            "coerceAtMost",
        ],
    ),
    (
        "kotlin.math",
        &["abs", "min", "max", "sqrt", "pow", "floor", "ceil", "round"],
    ),
    ("kotlin.comparisons", &["minOf", "maxOf"]),
    (
        "kotlin.collections",
        &[
            "listOf",
            "setOf",
            "mapOf",
            "emptyList",
            "emptySet",
            "emptyMap",
            "listOfNotNull",
            "mutableListOf",
            "mutableSetOf",
            "mutableMapOf",
            "arrayListOf",
            "hashMapOf",
            "hashSetOf",
        ],
    ),
    (
        "kotlin.text",
        &[
            "trim",
            "trimStart",
            "trimEnd",
            "trimIndent",
            "trimMargin",
            "uppercase",
            "lowercase",
            "substring",
            "startsWith",
            "endsWith",
            "contains",
            "indexOf",
            "lastIndexOf",
            "replace",
            "split",
            "isEmpty",
            "isBlank",
            "isNotEmpty",
            "isNotBlank",
            "removePrefix",
            "removeSuffix",
            "padStart",
            "padEnd",
            "repeat",
            "toInt",
            "toIntOrNull",
            "toLong",
            "substringBefore",
            "substringAfter",
            "substringBeforeLast",
            "substringAfterLast",
        ],
    ),
];

/// Whether a call or a read of a property can do something, or give something else each time.
pub(super) fn acts(context: &Context<'_>, node: SyntaxNode<'_>) -> bool {
    match node.kind() {
        "object_literal" | "assignment" => true,
        "postfix_expression" | "prefix_expression" => {
            context.text(node).contains("++") || context.text(node).contains("--")
        }
        "call_expression" | "infix_expression" => {
            let mut parts = syntax::named_children(node);
            let called = match node.kind() {
                "infix_expression" => parts.nth(1),
                _ => parts.next().and_then(|callee| match callee.kind() {
                    "navigation_expression" => syntax::named_children(callee)
                        .last()
                        .and_then(|suffix| syntax::named_children(suffix).last()),
                    _ => Some(callee),
                }),
            };
            let Some(declaration) = called.and_then(|name| context.declaration(name)) else {
                return true;
            };
            let tree = hir::item_tree(context.db, declaration.container);
            let package = tree.package.to_string();
            let name = tree.item(declaration.item).name;
            let is_pure = PURE
                .iter()
                .any(|(of, names)| *of == package && names.contains(&name.as_str()));
            declaration.file().is_some() || !is_pure
        }
        "simple_identifier" => context
            .declaration(node)
            .is_some_and(|property| is_computed(context, property)),
        _ => false,
    }
}

/// Whether reading a property runs code that does something, as far as its own code tells.
fn is_computed(context: &Context<'_>, property: ItemLocation) -> bool {
    let Some(file) = property.file() else {
        return false;
    };
    let tree = hir::item_tree(context.db, property.container);
    let item = tree.item(property.item);
    if !matches!(item.kind, ItemKind::Property { .. })
        || file.language(context.db) != hir::Language::Kotlin
    {
        return false;
    }
    let range = hir::file_item_source_map(context.db, file)
        .ranges(property.item)
        .range;
    let parse = hir::parse(context.db, file);
    let node = parse
        .root()
        .descendant_for_byte_range(range.start as usize, range.end as usize);
    let node = node.into_iter().flat_map(ancestors);
    let Some(code) = node.into_iter().find_map(PropertyDeclaration::cast) else {
        return false;
    };
    let getters = code.accessors().into_iter();
    let delegate = syntax::named_children(code.syntax()).find(|n| n.kind() == "property_delegate");
    let is_lazy = |n: SyntaxNode<'_>| {
        parse
            .text_of(n)
            .trim_start_matches("by")
            .trim()
            .starts_with("lazy")
    };
    delegate.is_some_and(|it| !is_lazy(it))
        || getters.filter(|n| n.kind() == "getter").any(|getter| {
            syntax::descendants(getter).any(|n| {
                matches!(
                    n.kind(),
                    "call_expression" | "assignment" | "object_literal" | "postfix_expression"
                )
            })
        })
}

/// Whether something happens between a declaration and the place of a use, in the order in which
/// the code runs.
fn acts_between(context: &Context<'_>, declaration: SyntaxNode<'_>, used: SyntaxNode<'_>) -> bool {
    let within = declaration.parent().unwrap_or(declaration);
    syntax::descendants(within).any(|n| {
        n.start_byte() >= declaration.end_byte()
            && n.end_byte() <= used.start_byte()
            && acts(context, n)
            // Code that is only written there runs when it's called.
            && !ancestors(n)
                .take_while(|it| *it != within)
                .any(|it| it.kind() == "function_declaration" || it.kind() == "class_declaration")
    })
}

/// Whether the code at a use runs only sometimes, where a declaration always runs.
fn runs_sometimes(used: SyntaxNode<'_>, declaration: SyntaxNode<'_>) -> bool {
    let around = declaration.parent();
    let mut inner = used;
    for node in ancestors(used).skip(1).take_while(|n| Some(*n) != around) {
        let is_first = syntax::named_children(node).next() == Some(inner);
        let sometimes = match node.kind() {
            "control_structure_body" => node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "if_expression" | "when_entry")),
            "when_condition" | "catch_block" => true,
            "elvis_expression" | "conjunction_expression" | "disjunction_expression" => !is_first,
            _ => false,
        };
        if sometimes {
            return true;
        }
        inner = node;
    }
    false
}

fn uses(context: &Context<'_>, name: SyntaxNode<'_>) -> Vec<FileRange> {
    references(context.db, context.file(), name.start_byte(), false)
}

fn property(context: &Context<'_>, declaration: SyntaxNode<'_>, name: SyntaxNode<'_>) -> Change {
    let property = PropertyDeclaration::cast(declaration).ok_or("it isn't a property")?;
    let variable = property.variable().ok_or("it takes a value apart")?;
    if property.is_delegated() || !property.accessors().is_empty() {
        return Err("it has code of its own: a getter, a setter or a delegate".to_owned());
    }
    let modifiers = property
        .modifiers()
        .map_or("", |m| context.text(m.syntax()));
    if ["override", "open", "abstract", "expect", "actual"]
        .iter()
        .any(|w| modifiers.contains(w))
    {
        return Err("other declarations override it or are overridden by it".to_owned());
    }
    let map = hir::file_item_source_map(context.db, context.source);
    if let Some(item) = map.item_at(TextRange::of(declaration)) {
        not_in_java(context, item)?;
    }
    let value = syntax::next_named_sibling(variable.syntax()).ok_or("it has no value")?;
    let uses = uses(context, name);
    if uses.len() > MANY && !context.chosen {
        return Ok(SourceChange::default());
    }
    let mut changes = Changes::new(context);
    let own = context.file();
    let effects =
        has_effects(context, value) || syntax::descendants(value).any(|n| acts(context, n));
    // Whether it's another value once something has happened: a `var`, or what a list has.
    let can_change = syntax::descendants(value).any(|n| {
        n.kind() == "indexing_expression"
            || n.kind() == "simple_identifier"
                && context.declaration(n).is_some_and(|it| {
                    let tree = hir::item_tree(context.db, it.container);
                    matches!(
                        tree.item(it.item).kind,
                        ItemKind::Property { mutable: true }
                    )
                })
    });
    let is_local = map.item_at(TextRange::of(declaration)).is_none();
    if effects && uses.len() > 1 {
        let n = uses.len();
        return Err(format!(
            "its value is computed by a call, which would then happen {n} times"
        ));
    }
    if uses.is_empty() && effects {
        return Err("nothing uses it, but computing its value may do something".to_owned());
    }
    // A value read from a variable is another one after an assignment to that.
    let within = ancestors(declaration)
        .find(|n| n.kind() == "function_declaration")
        .unwrap_or(declaration);
    for part in names(value) {
        let Some((id, local)) = context.local(part) else {
            let text = context.text(part);
            let changed = context.declaration(part).is_some()
                && names(within).any(|n| {
                    n.start_byte() > declaration.end_byte()
                        && context.text(n) == text
                        && is_written(&context.parse, TextRange::of(n))
                });
            if changed {
                return Err(format!(
                    "its value comes from `{text}`, which changes later"
                ));
            }
            continue;
        };
        let root = context.parse.root();
        let changed = matches!(local.kind, LocalKind::Variable | LocalKind::MemberVariable)
            && names(root).any(|n| {
                n.start_byte() > declaration.end_byte()
                    && context.local(n).is_some_and(|(used, _)| used == id)
                    && is_written(&context.parse, TextRange::of(n))
            });
        if changed {
            return Err(format!(
                "its value comes from `{}`, which changes later",
                local.name
            ));
        }
    }
    // Only what is read from a plain name is known to be the same the next time.
    let is_plain = names(value).count() <= 1
        && names(value).all(|n| {
            // A property of the class can change, or be computed, so a check of it doesn't last.
            let is_fixed = context.declaration(n).is_none_or(|d| {
                let tree = hir::item_tree(context.db, d.container);
                let item = tree.item(d.item);
                !matches!(item.kind, ItemKind::Property { mutable: true })
                    && !item.modifiers.contains(Modifiers::OPEN)
            });
            is_unqualified(n) && is_fixed
        });
    if uses.len() > 1
        && !is_plain
        && context
            .type_of(value)
            .is_none_or(|ty| context.written(&ty).0.ends_with('?'))
    {
        return Err(
            "it is compared with `null` or could be, which holds for a variable only".to_owned(),
        );
    }
    let code = context.text(value);
    for used in &uses {
        let there = changes.context(used.file)?;
        let node = there
            .node_at(used.range)
            .ok_or("a use of it wasn't found")?;
        if ancestors(node).any(|n| n.kind() == "import_header") {
            changes.remove_line(used.file, used.range)?;
            continue;
        }
        if is_written(&there.parse, used.range) {
            return Err("it is assigned again".to_owned());
        }
        if node
            .parent()
            .is_some_and(|p| p.kind() == "callable_reference")
        {
            return Err("a reference with `::` needs it".to_owned());
        }
        if !same_this(context, value, &there, node) {
            return Err("its value uses `this`, which is another object at a use".to_owned());
        }
        let seen = there.scope_at(node).unwrap_or_default().locals;
        for part in names(value) {
            let Some((_, local)) = context.local(part) else {
                continue;
            };
            let is_own = value
                .byte_range()
                .contains(&(local.name_range.start as usize));
            let is_seen = seen.iter().any(|l| l.name_range == local.name_range);
            // `class A(val end: Int)`: inside of the class it's the property of that name.
            let is_property = is_unqualified(node)
                && ancestors(part).any(|n| {
                    n.kind() == "class_declaration"
                        && n.byte_range().contains(&(used.range.start as usize))
                        && has_unchanging_property(n, local.name_range)
                })
                && seen.iter().all(|l| l.name != local.name);
            if !is_own && used.file == own && is_property {
                continue;
            }
            if !is_own && !(is_seen && used.file == own) {
                return Err(format!(
                    "it uses `{}`, which isn't known at a use",
                    local.name
                ));
            }
        }
        if effects && runs_apart(node, declaration) {
            let why = "its value is computed by a call, which would then happen at another time";
            return Err(why.to_owned());
        }
        if is_local && effects && runs_sometimes(node, declaration) {
            let why = "its value is computed by a call, which would then not always happen";
            return Err(why.to_owned());
        }
        if is_local && (effects || can_change) && acts_between(context, declaration, node) {
            let why = match effects {
                true => "its value is computed by a call, which would then happen after others",
                false => "its value can change by what happens before it's used",
            };
            return Err(why.to_owned());
        }
        seen_from(context, [value], &there, node)?;
        let edit = put(node, code, is_atom(value));
        // `x.name` goes as a whole: the value doesn't need the object any more.
        let edit = match is_unqualified(node) {
            true => edit,
            false => {
                let chain = node
                    .parent()
                    .and_then(|p| p.parent())
                    .ok_or("a use isn't readable")?;
                let object = syntax::named_children(chain)
                    .next()
                    .map_or("", |n| there.text(n));
                if object != "this" && names(value).any(|n| context.declaration(n).is_some()) {
                    return Err("its value uses members of an object it is read from".to_owned());
                }
                replace(
                    chain,
                    if is_atom(value) {
                        code.to_owned()
                    } else {
                        format!("({code})")
                    },
                )
            }
        };
        if used.file != own {
            changes.import_for(context, value, used.file)?;
        }
        changes.edit(used.file, edit);
    }
    changes.edit(own, removed(context, declaration));
    Ok(changes.finish())
}

/// Whether the constructor parameter with its name there is a `val` too.
fn has_unchanging_property(class: SyntaxNode<'_>, name: TextRange) -> bool {
    let constructor = syntax::named_children(class).find(|n| n.kind() == "primary_constructor");
    let parameter = constructor
        .into_iter()
        .flat_map(syntax::descendants)
        .filter(|n| n.kind() == "class_parameter")
        .find(|n| n.byte_range().contains(&(name.start as usize)));
    parameter
        .into_iter()
        .flat_map(syntax::named_children)
        .any(|n| n.kind() == "binding_pattern_kind" && syntax::has_token(n, "val"))
}

/// Whether the code at a use runs at another time than a declaration, or more than once: in a
/// function, a lambda or a loop that doesn't have the declaration.
fn runs_apart(used: SyntaxNode<'_>, declaration: SyntaxNode<'_>) -> bool {
    let around = declaration.parent();
    ancestors(used).take_while(|n| Some(*n) != around).any(|n| {
        matches!(
            n.kind(),
            "function_declaration"
                | "anonymous_function"
                | "lambda_literal"
                | "getter"
                | "setter"
                | "secondary_constructor"
                | "for_statement"
                | "while_statement"
                | "do_while_statement"
        )
    })
}

/// Whether a `this` in the code means the same object where it goes.
fn same_this(
    context: &Context<'_>,
    code: SyntaxNode<'_>,
    there: &Context<'_>,
    place: SyntaxNode<'_>,
) -> bool {
    let innermost = |context: &Context<'_>, node: SyntaxNode<'_>| {
        let scope = context.scope_at(node).unwrap_or_default();
        let class = scope.receivers.first().and_then(|ty| ty.class());
        class.map(|class| class.class)
    };
    let mut parts = syntax::descendants(code);
    let this = parts.find(|n| n.kind() == "this_expression" && context.text(*n) == "this");
    this.is_none_or(|this| innermost(context, this) == innermost(there, place))
}

/// The edit that takes a declaration away, with its comments and the empty line before.
pub(super) fn removed(context: &Context<'_>, declaration: SyntaxNode<'_>) -> TextEdit {
    let text = context.parse.text();
    let start = first_byte(context, declaration);
    let mut end = super::whole_range(declaration).end as usize;
    // `fun a() {}; fun b() {}` in one line.
    let rest = text[end..].trim_start_matches([' ', '\t']);
    if let Some(rest) = rest.strip_prefix(';') {
        let rest = rest.trim_start_matches([' ', '\t']);
        end = text.len() - rest.len();
    }
    let mut range = whole_lines(text, TextRange::new(start, end));
    let before = &text[..range.start as usize];
    let after = &text[range.end as usize..];
    let is_first = before.trim_end().ends_with('{') || before.trim().is_empty();
    if before.ends_with("\n\n")
        && (after.starts_with('\n') || after.trim_start().starts_with('}') || after.is_empty())
    {
        range.start -= 1;
    } else if is_first && after.starts_with('\n') {
        range.end += 1;
    }
    TextEdit {
        range,
        new_text: String::new(),
    }
}

/// A function as what it does: statements, and the value it returns.
struct Body<'tree> {
    statements: Vec<SyntaxNode<'tree>>,
    value: Option<SyntaxNode<'tree>>,
}

fn body<'tree>(context: &Context<'_>, function: SyntaxNode<'tree>) -> Result<Body<'tree>, String> {
    let body = syntax::named_children(function).find(|n| n.kind() == "function_body");
    let body = body.ok_or("it has no body")?;
    if syntax::has_token(body, "=") {
        let value = syntax::named_children(body).last();
        return Ok(Body {
            statements: Vec::new(),
            value,
        });
    }
    let block = syntax::named_children(body).find(|n| n.kind() == "statements");
    let mut statements: Vec<_> = block.map_or(Vec::new(), |b| syntax::named_children(b).collect());
    let is_return = |n: &SyntaxNode<'_>| {
        n.kind() == "jump_expression" && context.text(*n).starts_with("return")
    };
    let mut value = None;
    if let Some(last) = statements.last().copied().filter(|n| is_return(n)) {
        statements.pop();
        value = syntax::named_children(last).next();
    }
    let mut left = statements.iter().copied().chain(value);
    if left.any(|n| syntax::descendants(n).any(|n| is_return(&n))) {
        return Err("it returns in the middle".to_owned());
    }
    Ok(Body { statements, value })
}

fn function(context: &Context<'_>, declaration: SyntaxNode<'_>, name: SyntaxNode<'_>) -> Change {
    let map = hir::file_item_source_map(context.db, context.source);
    let tree = hir::file_item_tree(context.db, context.source);
    let item = map.item_at(TextRange::of(declaration));
    let location = item.map(|item| ItemLocation::in_file(context.source, item));
    if let Some(location) = location {
        not_in_java(context, location.item)?;
        overrides_unknown(context, location.item)?;
        let modifiers = tree.item(location.item).modifiers;
        let bound = [
            Modifiers::EXPECT,
            Modifiers::ACTUAL,
            Modifiers::OPERATOR,
            Modifiers::INFIX,
        ];
        if super::is_overridden(context, location) || bound.iter().any(|m| modifiers.contains(*m)) {
            return Err(
                "it is more than one function: overridden, `expect`, `operator` or `infix`"
                    .to_owned(),
            );
        }
    }
    let body = body(context, declaration)?;
    if body.statements.is_empty() && body.value.is_none() {
        return Err("it does nothing; delete it instead".to_owned());
    }
    let own = context.file();
    let own_range = TextRange::of(declaration);
    let uses = uses(context, name);
    if uses
        .iter()
        .any(|u| u.file == own && own_range.contains_range(u.range))
    {
        return Err("it calls itself".to_owned());
    }
    if uses.is_empty() {
        return Err("nothing uses it".to_owned());
    }
    if uses.len() > MANY && !context.chosen {
        return Ok(SourceChange::default());
    }
    let parameters = syntax::named_children(declaration)
        .find_map(FunctionValueParameters::cast)
        .ok_or("its parameters aren't readable")?;
    let mut changes = Changes::new(context);
    for used in &uses {
        let there = changes.context(used.file)?;
        let node = there
            .node_at(used.range)
            .ok_or("a use of it wasn't found")?;
        if ancestors(node).any(|n| n.kind() == "import_header") {
            // The import can be for others of the same name too.
            let text = there.text(node);
            let is_shared = names(there.parse.root()).any(|n| {
                there.text(n) == text
                    && !ancestors(n).any(|above| above.kind() == "import_header")
                    && !uses
                        .iter()
                        .any(|u| u.file == used.file && u.range == TextRange::of(n))
            });
            if !is_shared {
                changes.remove_line(used.file, used.range)?;
            }
            continue;
        }
        super::is_settled(&there, node)?;
        for part in body.statements.iter().copied().chain(body.value) {
            if used.file != own {
                changes.import_for(context, part, used.file)?;
            }
        }
        let parts = body.statements.iter().copied().chain(body.value);
        seen_from(context, parts, &there, node)?;
        let mut outside = beside_object(context, &body, &there, node, &mut changes)?;
        outside.extend(type_arguments(
            context,
            declaration,
            &body,
            &there,
            node,
            &mut changes,
        )?);
        let edits = call(context, &there, &body, parameters, node, outside)?;
        edits
            .into_iter()
            .for_each(|edit| changes.edit(used.file, edit));
    }
    changes.edit(own, removed(context, declaration));
    Ok(changes.finish())
}

/// Fails when the code names something private that can't be used at `place`.
fn seen_from<'a>(
    context: &Context<'_>,
    parts: impl IntoIterator<Item = SyntaxNode<'a>>,
    there: &Context<'_>,
    place: SyntaxNode<'_>,
) -> Result<(), String> {
    let map = hir::file_item_source_map(context.db, context.source);
    let tree = hir::file_item_tree(context.db, context.source);
    let is_own = there.file() == context.file();
    for name in parts.into_iter().flat_map(names) {
        let own = |d: &ItemLocation| d.file() == Some(context.source);
        let Some(declaration) = context.declaration(name).filter(own) else {
            continue;
        };
        let item = tree.item(declaration.item);
        if item.visibility != hir::Visibility::Private {
            continue;
        }
        let is_seen = item.parent.is_none_or(|class| {
            let range = map.ranges(class).range;
            range.contains_range(TextRange::of(place))
        });
        if !is_own || !is_seen {
            let name = item.name;
            return Err(format!(
                "it uses `{name}`, which is private, and is used where that can't be seen"
            ));
        }
    }
    Ok(())
}

/// What the body names of an object it is in, with the name of the object where the call is
/// outside of that.
fn beside_object(
    context: &Context<'_>,
    body: &Body<'_>,
    there: &Context<'_>,
    place: SyntaxNode<'_>,
    changes: &mut Changes<'_>,
) -> Result<Vec<(TextRange, String)>, String> {
    use hir::ClassKind::{CompanionObject, Object};
    let map = hir::file_item_source_map(context.db, context.source);
    let tree = hir::file_item_tree(context.db, context.source);
    let mut out = Vec::new();
    let parts = body.statements.iter().copied().chain(body.value);
    for n in parts.flat_map(names).filter(|n| is_unqualified(*n)) {
        let declaration = context.declaration(n);
        let is_declared = declaration.is_some_and(|d| {
            let tree = hir::item_tree(context.db, d.container);
            tree.item(d.item).name.to_string() == context.text(n)
        });
        if !is_declared && ["values", "valueOf", "entries"].contains(&context.text(n)) {
            // What every enum has is known by its name inside of the enum only.
            let around = ancestors(n).find(|above| {
                syntax::named_children(*above).any(|c| c.kind() == "enum_class_body")
            });
            let range = around.map(TextRange::of);
            let is_inside = there.file() == context.file()
                && range.is_some_and(|r| r.contains_range(TextRange::of(place)));
            if range.is_some() && !is_inside && context.local(n).is_none() {
                return Err(format!(
                    "it uses `{}` of the enum it is in; write the name of the enum before it first",
                    context.text(n)
                ));
            }
        }
        let Some(declaration) = declaration.filter(|d| d.file() == Some(context.source)) else {
            continue;
        };
        let item = tree.item(declaration.item);
        let object = item.parent.filter(|p| {
            let kind = tree.item(*p).kind;
            matches!(kind, ItemKind::Class(Object | CompanionObject))
        });
        let Some(object) = object else {
            continue;
        };
        let range = map.ranges(object).range;
        let is_inside =
            there.file() == context.file() && range.contains_range(TextRange::of(place));
        // Named from outside, it has an import that goes along.
        if is_inside || !range.contains_range(TextRange::of(n)) {
            continue;
        }
        let text = context.text(n);
        if item.visibility == hir::Visibility::Private {
            return Err(format!("it uses `{text}`, which is private to its object"));
        }
        let mut path = vec![text.to_owned()];
        let mut above = Some(object);
        while let Some(class) = above {
            let class = tree.item(class);
            if !matches!(class.kind, ItemKind::Class(CompanionObject)) {
                path.insert(0, class.name.to_string());
            }
            above = class.parent;
        }
        let edit = put(n, &path.join("."), true);
        out.push((edit.range, edit.new_text));
        if let Some(import) = there.import_of(declaration) {
            changes.import(there.file(), import);
        }
    }
    Ok(out)
}

/// What each type parameter that the body names is where it is called.
fn type_arguments(
    context: &Context<'_>,
    declaration: SyntaxNode<'_>,
    body: &Body<'_>,
    there: &Context<'_>,
    place: SyntaxNode<'_>,
    changes: &mut Changes<'_>,
) -> Result<Vec<(TextRange, String)>, String> {
    use crate::type_parameters;
    let line = there.parse.text()[..place.start_byte()]
        .matches('\n')
        .count()
        + 1;
    let mut out = Vec::new();
    let mut known: Option<Substitution> = None;
    let parts = body.statements.iter().copied().chain(body.value);
    let identifiers = parts
        .flat_map(syntax::descendants)
        .filter(|n| matches!(n.kind(), "type_identifier" | "simple_identifier"));
    for named in identifiers {
        let Some(parameter) = type_parameters::at(&context.parse, named) else {
            continue;
        };
        let declared = context
            .node_at(parameter.name_range)
            .ok_or("it isn't readable")?;
        let owner = ancestors(declared)
            .find(|above| above.kind().ends_with("_declaration"))
            .ok_or("its type parameters aren't readable")?;
        let is_in_body = TextRange::of(declaration).contains_range(TextRange::of(owner));
        if is_in_body && owner != declaration {
            continue;
        }
        let name = context.text(named);
        let is_same_file = there.file() == context.file();
        let seen_there = type_parameters::seen_from(&there.parse, place, name);
        let means_it = is_same_file
            && seen_there.as_ref().map(|seen| seen.name_range) == Some(parameter.name_range);
        let unknown = || format!("the use in line {line} is where it isn't known what `{name}` is");
        let map = hir::file_item_source_map(context.db, context.source);
        let Some(item) = map.item_at(TextRange::of(owner)) else {
            // Of a function that both are in.
            match means_it {
                true => continue,
                false => return Err(unknown()),
            }
        };
        let owner_location = ItemLocation::in_file(context.source, item);
        let tree = hir::file_item_tree(context.db, context.source);
        let mut all = tree.item(item).type_parameters.iter();
        let index = all
            .position(|own| own.name == parameter.name)
            .ok_or_else(unknown)?;
        let id = hir::TypeParameterId {
            owner: owner_location,
            index: index as u32,
        };
        let written = written_types(place);
        let written = written.get(index).filter(|_| owner == declaration);
        let (mut text, is_function) = match written {
            Some(written) => (
                there.text(*written).to_owned(),
                written.kind() == "function_type",
            ),
            None => {
                let substitution =
                    known.get_or_insert_with(|| types_at(context, declaration, there, place));
                let ty = match substitution.get(id) {
                    Some(ty) => ty.clone(),
                    None if means_it => continue,
                    None => return Err(unknown()),
                };
                if ty.has_unknown_part() || ty.is_error() {
                    return Err(unknown());
                }
                let (text, imports) = there.written(&ty);
                if means_it && text == name {
                    continue;
                }
                for import in imports {
                    changes.import(there.file(), import);
                }
                (text, matches!(ty, Ty::Function(_)))
            }
        };
        let after = &context.parse.text()[named.end_byte()..];
        if after.starts_with("::") && text.contains(['<', '?', '>']) {
            return Err(unknown());
        }
        if after.starts_with('?') {
            text = match text.strip_suffix('?') {
                Some(short) => short.to_owned(),
                None if is_function => format!("({text})"),
                None => text,
            };
        }
        out.push((TextRange::of(named), text));
    }
    Ok(out)
}

/// `Int` and `String` of the call `name<Int, String>()`.
fn written_types(name: SyntaxNode<'_>) -> Vec<SyntaxNode<'_>> {
    let suffix = name
        .parent()
        .filter(|parent| parent.kind() == "navigation_suffix");
    let callee = suffix.and_then(|suffix| suffix.parent()).unwrap_or(name);
    callee
        .parent()
        .and_then(|call| syntax::named_children(call).last())
        .into_iter()
        .flat_map(syntax::named_children)
        .filter(|part| part.kind() == "type_arguments")
        .flat_map(syntax::named_children)
        .filter_map(|projection| syntax::named_children(projection).last())
        .collect()
}

/// The types that the call of a function gives to its type parameters and to those of its class.
fn types_at(
    context: &Context<'_>,
    declaration: SyntaxNode<'_>,
    there: &Context<'_>,
    name: SyntaxNode<'_>,
) -> Substitution {
    let mut out = Substitution::default();
    let map = hir::file_item_source_map(context.db, context.source);
    let Some(item) = map.item_at(TextRange::of(declaration)) else {
        return out;
    };
    let tree = hir::file_item_tree(context.db, context.source);
    let function = ItemLocation::in_file(context.source, item);
    let types = Types::new(there.db, there.source);
    let suffix = name
        .parent()
        .filter(|parent| parent.kind() == "navigation_suffix");
    let chain = suffix.and_then(|suffix| suffix.parent());
    let object = chain.and_then(|chain| syntax::named_children(chain).next());
    let receivers: Vec<Ty> = match object {
        Some(object) => there.type_of(object).into_iter().collect(),
        None => there.scope_at(name).unwrap_or_default().receivers,
    };
    if let Some(class) = tree.item(item).parent {
        let class = ItemLocation::in_file(context.source, class);
        let found = receivers
            .iter()
            .filter_map(|receiver| receiver.class())
            .flat_map(|receiver| types.all_supertypes(receiver))
            .find(|supertype| supertype.class == class);
        if let Some(found) = found {
            out = hir::class_substitution(&found);
        }
    }
    let count = tree.item(item).type_parameters.len();
    if count == 0 {
        return out;
    }
    let own: Vec<hir::TypeParameterId> = (0..count as u32)
        .map(|index| hir::TypeParameterId {
            owner: function,
            index,
        })
        .collect();
    let callee = chain.unwrap_or(name);
    let call_suffix = callee
        .parent()
        .and_then(|call| syntax::named_children(call).last())
        .filter(|suffix| suffix.kind() == "call_suffix");
    let Some(signature) = types.signature(hir::Callable::Function(function)) else {
        return out;
    };
    if let (Some(expected), Some(given)) = (&signature.receiver, receivers.first()) {
        types.unify(expected, given, &own, &mut out);
    }
    let arguments = call_suffix
        .into_iter()
        .flat_map(syntax::named_children)
        .filter(|part| part.kind() == "value_arguments")
        .flat_map(syntax::named_children)
        .filter(|part| part.kind() == "value_argument");
    for (position, argument) in arguments.enumerate() {
        let mut children = syntax::named_children(argument);
        let first = children.next();
        let (parameter, value) = match syntax::has_token(argument, "=") {
            true => {
                let name = first.map(|name| there.text(name));
                let mut all = signature.parameters.iter();
                (
                    all.find(|parameter| Some(parameter.name.as_str()) == name),
                    children.last(),
                )
            }
            false => (signature.parameters.get(position), first),
        };
        if let (Some(parameter), Some(ty)) =
            (parameter, value.and_then(|value| there.type_of(value)))
        {
            types.unify(&parameter.ty, &ty, &own, &mut out);
        }
    }
    out
}

/// A lambda put where the function uses it: the code of the lambda, where the function calls it.
fn lambda_at(
    context: &Context<'_>,
    there: &Context<'_>,
    lambda: SyntaxNode<'_>,
    used: SyntaxNode<'_>,
) -> Result<TextEdit, String> {
    let parent = used.parent().ok_or("isn't readable")?;
    let is_called =
        parent.kind() == "call_expression" && syntax::named_children(parent).next() == Some(used);
    let head = syntax::named_children(lambda).find(|n| n.kind() == "lambda_parameters");
    if !is_called {
        // Its types come from what it is given to, or it says them itself.
        let has_types = head.is_some_and(|head| {
            let declared = syntax::named_children(head);
            declared.count() == there.text(head).matches(':').count()
        });
        return match parent.kind() == "value_argument" || has_types {
            true => Ok(put(used, there.text(lambda), true)),
            false => Err("passes a lambda whose types wouldn't be known any more".to_owned()),
        };
    }
    let suffix = syntax::named_children(parent).last();
    let given: Vec<SyntaxNode<'_>> = suffix
        .into_iter()
        .flat_map(syntax::named_children)
        .flat_map(|n| match n.kind() {
            "value_arguments" => syntax::named_children(n).collect(),
            _ => vec![n],
        })
        .filter_map(|n| match n.kind() {
            "value_argument" => syntax::named_children(n).last(),
            _ => Some(n),
        })
        .collect();
    let statements = syntax::named_children(lambda).find(|n| n.kind() == "statements");
    let mut statements = statements.into_iter().flat_map(syntax::named_children);
    let only = statements.next().filter(|_| statements.next().is_none());
    let labels =
        |n: SyntaxNode<'_>| n.kind() == "jump_expression" && there.text(n).contains("return@");
    let only = only.filter(|n| is_expression(*n) && !syntax::descendants(*n).any(labels));
    let is_own = |n: SyntaxNode<'_>| {
        let local = context.local(n);
        local.is_none_or(|(_, local)| local.kind != LocalKind::Parameter)
    };
    // What it is given goes to where the lambda uses it, so it has to be a name or a number.
    let simple = given.iter().all(|n| {
        let is_name = is_name(*n) && is_own(*n);
        is_name || (n.kind().ends_with("_literal") && n.named_child_count() == 0)
    });
    let Some(only) = only.filter(|_| simple) else {
        return match given.is_empty() {
            true => Ok(put(used, there.text(lambda), true)),
            false => Err("passes a lambda that is called with something else".to_owned()),
        };
    };
    let declared: Vec<Option<u32>> = match head {
        Some(head) => syntax::named_children(head)
            .map(|n| {
                let name = syntax::named_children(n).find(|n| is_name(*n));
                name.filter(|_| n.kind() == "variable_declaration")
                    .map(|name| name.start_byte() as u32)
            })
            .collect(),
        None => given
            .iter()
            .map(|_| Some(lambda.start_byte() as u32))
            .collect(),
    };
    if declared.len() != given.len() || declared.contains(&None) {
        return Err("passes a lambda that takes something apart".to_owned());
    }
    let mut code = there.text(only).to_owned();
    let mut inside: Vec<SyntaxNode<'_>> = names(only).collect();
    inside.sort_by_key(|n| std::cmp::Reverse(n.start_byte()));
    for n in inside {
        let Some((_, local)) = there.local(n) else {
            continue;
        };
        let at = Some(local.name_range.start);
        let Some(index) = declared.iter().position(|start| *start == at) else {
            continue;
        };
        let edit = put(n, context.text(given[index]), true);
        let start = edit.range.start as usize - only.start_byte();
        let end = edit.range.end as usize - only.start_byte();
        code.replace_range(start..end, &edit.new_text);
    }
    Ok(put(parent, &code, is_atom(only)))
}

/// One call replaced by what the function does.
fn call(
    context: &Context<'_>,
    there: &Context<'_>,
    body: &Body<'_>,
    parameters: FunctionValueParameters<'_>,
    name: SyntaxNode<'_>,
    outside: Vec<(TextRange, String)>,
) -> Result<Vec<TextEdit>, String> {
    let line = there.parse.text()[..name.start_byte()]
        .matches('\n')
        .count()
        + 1;
    let at = |why: &str| format!("the use in line {line} {why}");
    let (callee, object) = match name.parent().filter(|p| p.kind() == "navigation_suffix") {
        None => (name, None),
        Some(suffix) => {
            let chain = suffix.parent().ok_or_else(|| at("isn't readable"))?;
            if there.text(suffix).starts_with("?.") {
                return Err(at("is a call with `?.`"));
            }
            (chain, syntax::named_children(chain).next())
        }
    };
    let call = callee.parent().filter(|p| p.kind() == "call_expression");
    let call = call.filter(|c| syntax::named_children(*c).next() == Some(callee));
    let call = call.ok_or_else(|| at("is no call"))?;
    let suffix = syntax::named_children(call)
        .last()
        .ok_or_else(|| at("isn't readable"))?;

    // What each parameter is there.
    let entries = parameters.entries();
    if entries.iter().any(|e| e.vararg) {
        return Err("it takes any number of arguments".to_owned());
    }
    let mut values: Vec<Option<(String, bool, bool)>> = vec![None; entries.len()];
    let mut lambdas: Vec<Option<SyntaxNode<'_>>> = vec![None; entries.len()];
    let known = |name: &str| {
        let mut all = entries.iter();
        all.position(|e| e.parameter.name().is_some_and(|n| context.text(n) == name))
    };
    let mut position = 0;
    for part in syntax::named_children(suffix) {
        match part.kind() {
            "value_arguments" => {
                for argument in
                    syntax::named_children(part).filter(|n| n.kind() == "value_argument")
                {
                    let mut children = syntax::named_children(argument);
                    let first = children.next().ok_or_else(|| at("isn't readable"))?;
                    let (index, value) = match syntax::has_token(argument, "=") {
                        true => (known(there.text(first)), children.last().unwrap_or(first)),
                        false => (Some(position), first),
                    };
                    position += 1;
                    let slot = index
                        .and_then(|i| values.get_mut(i))
                        .ok_or_else(|| at("has other arguments"))?;
                    if let Some(index) = index.filter(|_| value.kind() == "lambda_literal") {
                        lambdas[index] = Some(value);
                    }
                    *slot = Some((
                        there.text(value).to_owned(),
                        is_atom(value),
                        has_effects(there, value),
                    ));
                }
            }
            "annotated_lambda" => {
                let slot = values.last_mut().ok_or_else(|| at("has other arguments"))?;
                *slot = Some((there.text(part).to_owned(), true, false));
                let mut parts = syntax::named_children(part);
                if let Some(last) = lambdas.last_mut() {
                    *last = parts.find(|n| n.kind() == "lambda_literal");
                }
            }
            _ => {}
        }
    }
    for (slot, entry) in values
        .iter_mut()
        .zip(&entries)
        .filter(|(slot, _)| slot.is_none())
    {
        let default = entry
            .has_default
            .then(|| syntax::next_named_sibling(entry.parameter.syntax()));
        let default = default
            .flatten()
            .ok_or_else(|| at("leaves an argument out"))?;
        *slot = Some((
            context.text(default).to_owned(),
            is_atom(default),
            has_effects(context, default),
        ));
    }

    // Statements need a place of their own.
    let statement = ancestors(call).find(|n| n.parent().is_some_and(|p| p.kind() == "statements"));
    let is_alone = statement == Some(call);
    let direct = statement.filter(|s| {
        let owner = call.parent();
        is_alone
            || (owner == Some(*s)
                && matches!(
                    s.kind(),
                    "property_declaration" | "assignment" | "jump_expression"
                ))
    });
    let mut before: Vec<String> = Vec::new();
    let parts: Vec<SyntaxNode<'_>> = body.statements.iter().copied().chain(body.value).collect();
    // Names mean members of the object first.
    let objects = parts.iter().flat_map(|p| syntax::descendants(*p));
    let makes_object = objects.filter(|n| n.kind() == "object_literal").count() > 0;
    if makes_object && !(entries.is_empty() && object.is_none()) {
        return Err("it makes an object, in which names would mean something else".to_owned());
    }
    let mut codes = outside;
    let values = values.into_iter().flatten().zip(lambdas);
    for (entry, (value, lambda)) in entries.iter().zip(values) {
        let (code, atom, effects) = value;
        let parameter = entry
            .parameter
            .name()
            .ok_or("its parameters aren't readable")?;
        let id = context
            .inference
            .local_declared_at(parameter.start_byte() as u32);
        let found: Vec<SyntaxNode<'_>> = parts
            .iter()
            .flat_map(|p| names(*p))
            .filter(|n| id.is_some() && context.local(*n).map(|(id, _)| id) == id)
            .collect();
        if let Some(lambda) = lambda {
            for n in found {
                let edit = lambda_at(context, there, lambda, n).map_err(|why| at(&why))?;
                codes.push((edit.range, edit.new_text));
            }
            continue;
        }
        // Code in a lambda or an object runs later, or more than once.
        let is_later = found.iter().any(|n| {
            ancestors(*n)
                .take_while(|above| !parts.contains(above))
                .any(|above| {
                    let kind = above.kind();
                    matches!(
                        kind,
                        "lambda_literal" | "anonymous_function" | "object_literal"
                    ) || kind.ends_with("_declaration")
                })
                || matches!(
                    parts.iter().find(|p| TextRange::of(**p).contains_range(TextRange::of(*n))),
                    Some(p) if p.kind() == "object_literal"
                )
        });
        if effects && is_later && direct.is_none() {
            let name = context.text(parameter);
            return Err(at(&format!(
                "passes something to compute for `{name}`, which would be computed later"
            )));
        }
        let simple = atom && !effects;
        if simple || (found.len() == 1 && !(effects && is_later)) || (found.is_empty() && !effects)
        {
            for n in found {
                let edit = put(n, &code, atom);
                codes.push((edit.range, edit.new_text));
            }
            continue;
        }
        if direct.is_none() {
            let name = context.text(parameter);
            return Err(at(&format!(
                "passes something to compute for `{name}`, which is used {} times",
                found.len()
            )));
        }
        before.push(format!("val {} = {code}", context.text(parameter)));
    }

    // The object it is called on is the one its members are of.
    let object = object.map(|o| {
        (
            there.text(o),
            matches!(o.kind(), "simple_identifier" | "this_expression"),
        )
    });
    let this = object.is_none_or(|(text, _)| text == "this");
    if this && !parts.iter().all(|p| same_this(context, *p, there, name)) {
        return Err(at("is where `this` is another object"));
    }
    if let Some((object, simple)) = object.filter(|(text, _)| *text != "this") {
        let mut count = 0;
        for n in parts.iter().flat_map(|p| syntax::descendants(*p)) {
            if n.kind() == "this_expression" {
                codes.push((TextRange::of(n), object.to_owned()));
                count += 1;
                continue;
            }
            if !is_name(n) || !is_unqualified(n) {
                continue;
            }
            let Some(d) = context.declaration(n) else {
                continue;
            };
            let tree = hir::item_tree(context.db, d.container);
            let item = tree.item(d.item);
            let is_member =
                item.parent.is_some_and(|p| {
                    use hir::ClassKind::{CompanionObject, Object};
                    !matches!(tree.item(p).kind, ItemKind::Class(Object | CompanionObject))
                }) && matches!(item.kind, ItemKind::Function | ItemKind::Property { .. });
            let extends = matches!(
                &item.signature,
                hir::Signature::Function {
                    receiver: Some(_),
                    ..
                } | hir::Signature::Property {
                    receiver: Some(_),
                    ..
                }
            );
            if is_member || extends {
                count += 1;
                let text = context.text(n);
                if n.kind() == "interpolated_identifier" {
                    let edit = put(n, &format!("{object}.{text}"), true);
                    codes.push((edit.range, edit.new_text));
                } else {
                    codes.push((TextRange::of(n), format!("{object}.{text}")));
                }
            }
        }
        if !simple && count != 1 {
            return Err(at(&format!(
                "is on `{object}`, which would be computed {count} times"
            )));
        }
    }

    // Locals come before what the names meant where the function is.
    let hiding = there.scope_at(name).unwrap_or_default().locals;
    for n in parts.iter().flat_map(|p| names(*p)) {
        let text = context.text(n);
        let is_kept = is_unqualified(n)
            && context.declaration(n).is_some()
            && !codes.iter().any(|(range, _)| *range == TextRange::of(n));
        if is_kept && hiding.iter().any(|local| local.name.to_string() == text) {
            return Err(at(&format!("is where `{text}` has another meaning")));
        }
    }

    let rewritten = |node: SyntaxNode<'_>| {
        let range = TextRange::of(node);
        let mut code = context.text(node).to_owned();
        let mut inside: Vec<_> = codes
            .iter()
            .filter(|(r, _)| range.contains_range(*r))
            .collect();
        inside.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
        for (r, text) in inside {
            let at = (r.start - range.start) as usize..(r.end - range.start) as usize;
            code.replace_range(at, text);
        }
        code
    };
    if body.statements.is_empty() && before.is_empty() {
        let value = body.value.ok_or("it has no body")?;
        let code = rewritten(value);
        return Ok(vec![match is_atom(value) || !joins(call) {
            true => replace(call, code),
            false => replace(call, format!("({code})")),
        }]);
    }
    let statement = direct
        .ok_or_else(|| at("is in the middle of an expression, and the function has statements"))?;
    // What the statements declare must be new there.
    let member = ancestors(statement)
        .find(|n| n.kind() == "function_declaration")
        .unwrap_or(statement);
    let here: Vec<&str> = names(member)
        .filter(|n| is_unqualified(*n))
        .map(|n| there.text(n))
        .collect();
    let declared = body.statements.iter().flat_map(|s| syntax::descendants(*s));
    let declared = declared.filter(|n| n.kind() == "variable_declaration");
    let mut declared = declared.filter_map(|n| syntax::named_children(n).find(|n| is_name(*n)));
    if let Some(taken) = declared.find(|n| here.contains(&context.text(*n))) {
        return Err(at(&format!(
            "is where `{}` has another meaning",
            context.text(taken)
        )));
    }
    let indent = there.indent(statement.start_byte());
    let mut lines = before;
    for s in &body.statements {
        let from = context.indent(s.start_byte());
        let literal = long_strings(context, *s);
        lines.push(reindented(
            &rewritten(*s),
            s.start_byte(),
            from,
            indent,
            &literal,
        ));
    }
    let text = lines.join(&format!("\n{indent}"));
    Ok(match body.value {
        None if is_alone => vec![replace(call, text)],
        None => return Err(at("takes a value that the function doesn't give")),
        // Nobody wanted the value, and computing it may do something.
        Some(value) if is_alone && !has_effects(context, value) => vec![replace(call, text)],
        Some(value) => vec![
            insert(statement.start_byte(), format!("{text}\n{indent}")),
            replace(call, rewritten(value)),
        ],
    })
}
