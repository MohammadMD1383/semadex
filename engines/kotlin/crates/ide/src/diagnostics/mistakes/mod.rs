//! semadex: code that compiles and doesn't do what it says: a value nobody
//! uses, an element removed in the loop over its list, a pattern that throws.
//! Names mean what inference recorded; where that isn't known, nothing is said.

mod control;
mod declarations;
mod formats;
mod regexes;
#[cfg(test)]
mod tests;
mod values;

use hir::{
    InferenceResult, ItemKind, ItemLocation, Reference, ResolvedName, RootDatabase, SourceFile, Ty,
};
use rustc_hash::FxHashMap;
use syntax::{Parse, SyntaxNode, TextRange, named_children};

use super::{Check, Diagnostic, DiagnosticsConfig, Fix};

pub(super) fn diagnostics(
    db: &RootDatabase,
    file: SourceFile,
    parse: &Parse,
    config: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    let inference = hir::infer_file(db, file);
    let mut context = Context {
        db,
        file,
        parse,
        inference: &inference,
        on_jvm: hir::sees_jdk_from(db, file),
        words: words(parse.text()),
        found: Vec::new(),
    };
    for node in syntax::descendants(parse.root()) {
        control::check(&mut context, node);
        declarations::check(&mut context, node);
        values::check(&mut context, node);
    }
    let mut found = context.found;
    found.retain(|diagnostic| config.runs(diagnostic.check));
    found
}

struct Context<'a> {
    db: &'a RootDatabase,
    file: SourceFile,
    parse: &'a Parse,
    inference: &'a InferenceResult,
    on_jvm: bool,
    /// How often each word is in the text, comments and strings too.
    words: FxHashMap<&'a str, u32>,
    found: Vec<Diagnostic>,
}

type Node<'a> = SyntaxNode<'a>;

impl<'a> Context<'a> {
    fn report(&mut self, check: Check, node: Node<'_>, message: impl Into<String>) {
        self.report_at(check, TextRange::of(node), message, Vec::new());
    }

    fn report_at(
        &mut self,
        check: Check,
        range: TextRange,
        message: impl Into<String>,
        fixes: Vec<Fix>,
    ) {
        self.found.push(Diagnostic {
            check,
            severity: check.severity(),
            range,
            message: message.into(),
            fixes,
        });
    }

    fn text(&self, node: Node<'_>) -> &'a str {
        self.parse.text_of(node)
    }

    /// The code without white space, to compare it and to show it.
    fn squeezed(&self, node: Node<'_>) -> String {
        let text = self.text(node);
        text.chars().filter(|c| !c.is_whitespace()).collect()
    }

    fn meaning(&self, expression: Node<'_>) -> Option<&'a ResolvedName> {
        self.inference
            .name_at(name_of(expression)?.start_byte() as u32)
    }

    /// The type of a name, a call or a literal, when all of it is known.
    fn type_of(&self, expression: Node<'_>) -> Option<Ty> {
        let expression = without_parentheses(expression);
        let builtin = |name| Some(hir::Types::new(self.db, self.file).builtin(name));
        match expression.kind() {
            "string_literal" => return builtin("String"),
            "integer_literal" => return builtin("Int"),
            "long_literal" => return builtin("Long"),
            "boolean_literal" => return builtin("Boolean"),
            "simple_identifier" | "navigation_expression" | "call_expression" => {}
            _ => return None,
        }
        let ty = self.meaning(expression)?.ty.clone();
        // Of `f()` this is what `f` gives, unless `f` is itself a value.
        let is_ambiguous = expression.kind() == "call_expression" && matches!(ty, Ty::Function(_));
        (!ty.is_unknown() && !is_ambiguous).then_some(ty)
    }

    /// `kotlin.collections.List` of what the expression gives.
    fn class_of(&self, expression: Node<'_>) -> Option<String> {
        self.class_name(&self.type_of(expression)?)
    }

    fn class_name(&self, ty: &Ty) -> Option<String> {
        Some(full_name(self.db, ty.class()?.class))
    }

    fn is_a(&self, ty: &Ty, names: &[&str]) -> bool {
        let Some(class) = ty.class() else {
            return false;
        };
        let is_named = |class| names.contains(&&*full_name(self.db, class));
        let types = hir::Types::new(self.db, self.file);
        is_named(class.class)
            || types
                .all_supertypes(class)
                .iter()
                .any(|one| is_named(one.class))
    }

    fn declaration(&self, expression: Node<'_>) -> Option<ItemLocation> {
        match self.meaning(expression)?.reference {
            Reference::Declaration(declaration) => Some(declaration),
            _ => None,
        }
    }

    /// `kotlin.text.trim` of a call, or of the property a name means. Of a
    /// constructor it is the class. Overloads that share it have it too.
    fn called(&self, expression: Node<'_>) -> Option<String> {
        match &self.meaning(expression)?.reference {
            Reference::Declaration(declaration) => Some(full_name(self.db, *declaration)),
            Reference::Candidates(candidates) => {
                let mut names = candidates.iter().map(|one| full_name(self.db, *one));
                let first = names.next()?;
                names.all(|name| name == first).then_some(first)
            }
            Reference::Local(_) => None,
        }
    }

    /// The value of a literal without anything put in.
    fn string(&self, expression: Node<'_>) -> Option<String> {
        let expression = without_parentheses(expression);
        if expression.kind() != "string_literal" {
            return None;
        }
        if named_children(expression).any(|part| part.kind() != "string_content") {
            return None;
        }
        let text = self.text(expression);
        if let Some(raw) = text.strip_prefix("\"\"\"") {
            return Some(raw.strip_suffix("\"\"\"")?.to_owned());
        }
        unescaped(text.strip_prefix('"')?.strip_suffix('"')?)
    }

    /// The value of a literal number, also a negative one.
    fn integer(&self, expression: Node<'_>) -> Option<i128> {
        let expression = without_parentheses(expression);
        match expression.kind() {
            "integer_literal" | "long_literal" => {
                let text = self.text(expression).replace('_', "");
                let digits = text.trim_end_matches(['L', 'l']);
                match digits.get(..2) {
                    Some("0x" | "0X") => i128::from_str_radix(&digits[2..], 16).ok(),
                    Some("0b" | "0B") => i128::from_str_radix(&digits[2..], 2).ok(),
                    _ => digits.parse().ok(),
                }
            }
            "prefix_expression" if self.text(expression).starts_with('-') => {
                Some(-self.integer(named_children(expression).last()?)?)
            }
            _ => None,
        }
    }

    /// Whether reading it again gives the same and does nothing else.
    fn is_plain(&self, expression: Node<'_>) -> bool {
        match expression.kind() {
            "simple_identifier" | "integer_literal" | "long_literal" | "real_literal"
            | "boolean_literal" | "character_literal" | "null_literal" | "this_expression" => true,
            "string_literal" => self.string(expression).is_some(),
            "navigation_suffix" | "indexing_suffix" | "user_type" | "nullable_type" => true,
            "navigation_expression"
            | "indexing_expression"
            | "parenthesized_expression"
            | "equality_expression"
            | "comparison_expression"
            | "conjunction_expression"
            | "disjunction_expression"
            | "check_expression" => named_children(expression).all(|part| self.is_plain(part)),
            "prefix_expression" => {
                let text = self.text(expression);
                !text.starts_with("++")
                    && !text.starts_with("--")
                    && !text.starts_with('@')
                    && named_children(expression).all(|part| self.is_plain(part))
            }
            _ => false,
        }
    }

    /// How often the word is in the code of `node`.
    fn mentions(&self, node: Node<'_>, word: &str) -> usize {
        words_of(self.text(node)).filter(|one| *one == word).count()
    }

    fn has_modifier(&self, declaration: Node<'_>, wanted: &[&str]) -> bool {
        modifiers(declaration).any(|one| wanted.contains(&self.text(one)))
    }
}

/// The modifiers of a declaration, without its annotations.
fn modifiers(declaration: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    named_children(declaration)
        .filter(|child| child.kind() == "modifiers")
        .flat_map(|modifiers| named_children(modifiers))
        .filter(|child| child.kind() != "annotation")
}

fn is_annotated(declaration: Node<'_>) -> bool {
    named_children(declaration)
        .filter(|child| child.kind() == "modifiers")
        .any(|modifiers| child(modifiers, "annotation").is_some())
}

fn child<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    named_children(node).find(|child| child.kind() == kind)
}

fn is_comment(node: Node<'_>) -> bool {
    node.kind().contains("comment")
}

/// The parts of `a + b`, without comments.
fn operands(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    let mut parts = named_children(node).filter(|child| !is_comment(*child));
    let left = parts.next()?;
    let right = parts.next()?;
    parts.next().is_none().then_some((left, right))
}

fn without_parentheses(node: Node<'_>) -> Node<'_> {
    let inside = (node.kind() == "parenthesized_expression")
        .then(|| named_children(node).find(|child| !is_comment(*child)))
        .flatten();
    inside.map_or(node, without_parentheses)
}

/// `c` of `a.b.c`, `a.c()` and `c { }`.
fn name_of(expression: Node<'_>) -> Option<Node<'_>> {
    match expression.kind() {
        "simple_identifier" => Some(expression),
        "navigation_expression" => {
            let suffix = named_children(expression).last()?;
            child(suffix, "simple_identifier")
        }
        "call_expression" => match named_children(expression).next()? {
            // `f(1) { }` and `f()()` call what a call gives.
            callee if callee.kind() == "call_expression" => None,
            callee => name_of(callee),
        },
        _ => None,
    }
}

/// `a.b` of `a.b.c` and of `a.b.c()`.
fn receiver_of(expression: Node<'_>) -> Option<Node<'_>> {
    match expression.kind() {
        "navigation_expression" => named_children(expression).next(),
        "call_expression" => {
            let callee = named_children(expression).next()?;
            (callee.kind() == "navigation_expression").then(|| receiver_of(callee))?
        }
        _ => None,
    }
}

/// The values in the parentheses of a call; none where one is named or
/// spread, since then the place says nothing.
fn arguments(call: Node<'_>) -> Option<Vec<Node<'_>>> {
    let suffix = child(call, "call_suffix")?;
    let Some(arguments) = child(suffix, "value_arguments") else {
        return Some(Vec::new());
    };
    let mut values = Vec::new();
    for argument in named_children(arguments).filter(|child| child.kind() == "value_argument") {
        if syntax::has_token(argument, "=") || child(argument, "spread_expression").is_some() {
            return None;
        }
        values.push(named_children(argument).find(|child| !is_comment(*child))?);
    }
    Some(values)
}

/// The function, lambda or initializer whose code `node` is part of.
fn body_around(node: Node<'_>) -> Option<Node<'_>> {
    let mut next = node.parent();
    while let Some(parent) = next {
        if is_body(parent) {
            return Some(parent);
        }
        next = parent.parent();
    }
    None
}

fn is_body(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "function_declaration"
            | "anonymous_function"
            | "lambda_literal"
            | "getter"
            | "setter"
            | "anonymous_initializer"
            | "secondary_constructor"
            | "class_body"
            | "enum_class_body"
            | "property_delegate"
    )
}

/// What is below `node` and runs when it does: not the code of lambdas and
/// classes in it.
fn runs_with(node: Node<'_>) -> Vec<Node<'_>> {
    let mut found = Vec::new();
    let mut open = vec![node];
    while let Some(node) = open.pop() {
        found.push(node);
        open.extend(named_children(node).filter(|child| !is_body(*child)));
    }
    found.sort_by_key(|node| (node.start_byte(), std::cmp::Reverse(node.end_byte())));
    found
}

/// `package.Outer.name`; of a constructor its class.
fn full_name(db: &RootDatabase, declaration: ItemLocation) -> String {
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

fn unescaped(text: &str) -> Option<String> {
    let mut value = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            value.push(c);
            continue;
        }
        value.push(match chars.next()? {
            't' => '\t',
            'b' => '\u{8}',
            'n' => '\n',
            'r' => '\r',
            'u' => {
                let digits: String = chars.by_ref().take(4).collect();
                char::from_u32(u32::from_str_radix(&digits, 16).ok()?)?
            }
            same @ ('\'' | '"' | '\\' | '$') => same,
            _ => return None,
        });
    }
    Some(value)
}

fn words_of(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
}

fn words(text: &str) -> FxHashMap<&str, u32> {
    let mut words = FxHashMap::default();
    for word in words_of(text) {
        *words.entry(word).or_default() += 1;
    }
    words
}
