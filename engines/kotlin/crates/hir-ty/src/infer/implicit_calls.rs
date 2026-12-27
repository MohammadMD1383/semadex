//! semadex: calls of functions that the code doesn't name: `a + b`, `a[0]`, `x in many`, `for`,
//! `by`, `val (a, b) = pair`, `this(…)` and `super(…)`.

use hir_def::item_tree::{ItemKind, Modifiers};
use hir_def::{ItemContainer, ItemLocation};
use intern::Name;
use syntax::{SyntaxNode, TextRange, named_children, token};

use super::declarations::Inferrer;
use crate::ty::Ty;

/// A call that has a sign or a keyword, not the function's name.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ImplicitCall<'result> {
    /// The operator, `in`, `by`, the bracket, or the variable that a `componentN` gives.
    pub range: TextRange,
    pub name: Name,
    /// Several only when it isn't known which is called. Only the workspace's.
    pub functions: &'result [ItemLocation],
}

/// `a op= b`: the function of its own, and the one that is called when that is missing.
const ASSIGNING: [(&str, &str, &str); 5] = [
    ("+=", "plusAssign", "plus"),
    ("-=", "minusAssign", "minus"),
    ("*=", "timesAssign", "times"),
    ("/=", "divAssign", "div"),
    ("%=", "remAssign", "rem"),
];

/// What `a[i] = …` writes to.
pub(super) struct IndexedTarget {
    pub(super) receiver: Ty,
    pub(super) indices: Vec<Ty>,
    pub(super) range: TextRange,
}

impl Inferrer<'_> {
    /// Remembers which function of an interface a lambda is, or a function reference.
    pub(super) fn record_conversion(&mut self, node: SyntaxNode<'_>, expected: Option<&Ty>) {
        let range = TextRange::of(node);
        let own = expected
            .and_then(Ty::class)
            .map(|class| class.class)
            .filter(|class| matches!(class.container, ItemContainer::File(_)));
        let key = (range.start, range.end);
        // One that is inferred again can be something else.
        match own.and_then(|class| self.types.functional_method(class)) {
            Some(method) => self.result.converted.insert(key, method),
            None => self.result.converted.remove(&key),
        };
    }

    /// As `operator_result`, and remembers what the sign at `at` calls.
    pub(super) fn implicit_call(
        &mut self,
        at: Option<TextRange>,
        receiver: &Ty,
        name: &str,
        argument_types: Vec<Ty>,
    ) -> Option<Ty> {
        self.called.clear();
        let result = self.operator_result(receiver, name, argument_types);
        if let Some(at) = at {
            self.record_implicit_call(at, Name::new(name), result.is_some());
        }
        result
    }

    /// Takes what was called last as the function that `at` calls.
    pub(super) fn record_implicit_call(&mut self, at: TextRange, name: Name, is_found: bool) {
        let functions = std::mem::take(&mut self.called);
        self.set_implicit_call(at, name, if is_found { functions } else { Vec::new() });
    }

    /// Records `functions` as what `at` calls implicitly (or clears an earlier entry).
    pub(super) fn set_implicit_call(
        &mut self,
        at: TextRange,
        name: Name,
        mut functions: Vec<ItemLocation>,
    ) {
        let key = (at.start, at.end, name);
        functions.retain(|function| matches!(function.container, ItemContainer::File(_)));
        // A lambda inferred again overwrites what was said before.
        if functions.is_empty() {
            self.result.implicit_calls.remove(&key);
        } else {
            self.result
                .implicit_calls
                .insert(key, functions.into_boxed_slice());
        }
    }

    /// `a op= b`, `a[i] = b` and `a[i] op= b`.
    pub(super) fn record_assignment_calls(
        &mut self,
        node: SyntaxNode<'_>,
        target: &Ty,
        indexed: Option<IndexedTarget>,
        value: &Ty,
    ) {
        let compound = ASSIGNING
            .into_iter()
            .find_map(|(sign, own, plain)| Some((token(node, sign)?, own, plain)));
        let mut target = target.clone();
        if let (Some(indexed), Some(_)) = (&indexed, compound) {
            let indices = indexed.indices.clone();
            let element =
                self.implicit_call(Some(indexed.range), &indexed.receiver, "get", indices);
            target = element.unwrap_or(Ty::Unknown);
        }
        let mut written = value.clone();
        if let Some((sign, own, plain)) = compound {
            let at = Some(TextRange::of(sign));
            if self
                .implicit_call(at, &target, own, vec![value.clone()])
                .is_some()
            {
                return;
            }
            written = self
                .implicit_call(at, &target, plain, vec![value.clone()])
                .unwrap_or(Ty::Unknown);
        }
        if let Some(indexed) = indexed {
            let mut given = indexed.indices;
            given.push(written);
            self.implicit_call(Some(indexed.range), &indexed.receiver, "set", given);
        }
    }

    /// `property by delegate`.
    pub(super) fn record_delegate_calls(
        &mut self,
        delegate: SyntaxNode<'_>,
        given: &Ty,
        provider: &Ty,
    ) {
        let Some(at) = delegate
            .parent()
            .and_then(|node| token(node, "by"))
            .map(TextRange::of)
        else {
            return;
        };
        let property = delegate.parent().and_then(|node| node.parent());
        let is_changed = property.is_some_and(|property| {
            named_children(property)
                .filter(|child| child.kind() == "binding_pattern_kind")
                .any(|child| syntax::has_token(child, "var"))
                || syntax::has_token(property, "var")
        });
        self.implicit_call(Some(at), provider, "provideDelegate", vec![Ty::Unknown; 2]);
        self.implicit_call(Some(at), given, "getValue", vec![Ty::Unknown; 2]);
        if is_changed {
            self.implicit_call(Some(at), given, "setValue", vec![Ty::Unknown; 3]);
        }
    }

    /// `for (x in many)`.
    pub(super) fn record_iteration(&mut self, node: SyntaxNode<'_>, iterated: &Ty) {
        let Some(at) = token(node, "in").map(TextRange::of) else {
            return;
        };
        if let Some(iterator) = self.implicit_call(Some(at), iterated, "iterator", Vec::new()) {
            self.implicit_call(Some(at), &iterator, "hasNext", Vec::new());
            self.implicit_call(Some(at), &iterator, "next", Vec::new());
        }
    }

    /// `a == b`, when `a` is a class of the workspace.
    pub(super) fn record_equality(&mut self, node: SyntaxNode<'_>, left: &Ty, right: &Ty) {
        let sign = token(node, "==").or_else(|| token(node, "!="));
        let is_own = left
            .class()
            .is_some_and(|class| matches!(class.class.container, ItemContainer::File(_)));
        if let (Some(sign), true) = (sign, is_own) {
            let left = left.clone().non_null();
            let given = vec![right.clone()];
            self.implicit_call(Some(TextRange::of(sign)), &left, "equals", given);
        }
    }

    /// The constructor's property that `componentN()` of a data class gives.
    pub(super) fn constructor_property(
        &self,
        class: ItemLocation,
        name: Name,
    ) -> Option<ItemLocation> {
        let tree = hir_def::item_tree(self.db, class.container);
        let (item, _) = tree.indexed_items().find(|(_, item)| {
            item.parent == Some(class.item)
                && item.name == name
                && matches!(item.kind, ItemKind::Property { .. })
        })?;
        tree.item(class.item)
            .modifiers
            .contains(Modifiers::DATA)
            .then_some(ItemLocation {
                container: class.container,
                item,
            })
    }
}
