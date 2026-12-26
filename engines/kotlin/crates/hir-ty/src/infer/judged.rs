//! semadex: whether the type of a call is certain depends on the values it is
//! given, and on what it is called on, which is asked in more than one way.
//! A long chain of calls would be gone through again and again, so what is
//! said of a part is kept until the whole is judged: later, more may be known.

use std::cell::{Cell, RefCell};

use rustc_hash::FxHashMap;
use syntax::SyntaxNode;

use super::narrowing::NullKnowledge;

#[derive(Default)]
pub(super) struct Judged {
    depth: Cell<u32>,
    /// By the node, and whether only the class was asked for.
    examinable: RefCell<FxHashMap<(usize, bool), bool>>,
    null_knowledge: RefCell<FxHashMap<usize, NullKnowledge>>,
}

impl Judged {
    pub(super) fn examinable(
        &self,
        node: SyntaxNode<'_>,
        class_only: bool,
        judge: impl FnOnce() -> bool,
    ) -> bool {
        let key = (node.id(), class_only);
        let known = self.examinable.borrow().get(&key).copied();
        known.unwrap_or_else(|| {
            let judged = self.within(judge);
            if self.depth.get() > 0 {
                self.examinable.borrow_mut().insert(key, judged);
            }
            judged
        })
    }

    pub(super) fn null_knowledge(
        &self,
        node: SyntaxNode<'_>,
        judge: impl FnOnce() -> NullKnowledge,
    ) -> NullKnowledge {
        let known = self.null_knowledge.borrow().get(&node.id()).copied();
        known.unwrap_or_else(|| {
            let judged = self.within(judge);
            if self.depth.get() > 0 {
                self.null_knowledge.borrow_mut().insert(node.id(), judged);
            }
            judged
        })
    }

    fn within<T>(&self, judge: impl FnOnce() -> T) -> T {
        self.depth.set(self.depth.get() + 1);
        let judged = judge();
        self.depth.set(self.depth.get() - 1);
        if self.depth.get() == 0 {
            self.examinable.borrow_mut().clear();
            self.null_knowledge.borrow_mut().clear();
        }
        judged
    }
}
