//! Compares a pattern with code.

use super::tree::{Leaf, Role, Tree};
use mago_syntax::cst::NodeKind;
use std::collections::BTreeMap;

/// What a hole stands for: one piece of code, or several beside each other.
#[derive(Debug, Clone)]
pub struct Bound<'t> {
    pub trees: Vec<&'t Tree>,
    /// Where it is empty, the place it would have.
    pub at: usize,
    /// All between the statements beside them, or the braces: with comments and layout.
    pub all: Option<(usize, usize)>,
}

impl Bound<'_> {
    pub fn range(&self) -> (usize, usize) {
        if let Some(all) = self.all {
            return all;
        }
        match (self.trees.first(), self.trees.last()) {
            (Some(a), Some(b)) => (a.from, b.to),
            _ => (self.at, self.at),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Bindings<'t> {
    pub holes: BTreeMap<String, Bound<'t>>,
    /// Where the member is named whose object a hole stands for.
    pub objects: BTreeMap<String, usize>,
    /// What the names of the pattern mean here.
    pub names: BTreeMap<(Role, String), String>,
    /// Where members are named that the pattern names too.
    pub members: Vec<usize>,
}

/// What a name in the code means: PHP takes a global function where a namespace has none.
pub type Meaning<'a> = &'a dyn Fn(&Tree) -> String;

pub struct Matcher<'a> {
    pub meaning: Meaning<'a>,
}

fn same_name(role: Role, wanted: &str, full: &str) -> bool {
    let (wanted, is_full) = wanted.strip_prefix('\\').map_or((wanted, false), |w| (w, true));
    let end = match full.len().checked_sub(wanted.len()) {
        Some(0) => full,
        Some(n) if !is_full && full.as_bytes()[n - 1] == b'\\' && full.is_char_boundary(n) => &full[n..],
        _ => return false,
    };
    if role == Role::Constant { end == wanted } else { end.eq_ignore_ascii_case(wanted) }
}

/// What is between the neighbors of the first `n` of `cs`, which are statements at the end of a block.
fn between(block: &Tree, cs: &[Tree], n: usize) -> Option<(usize, usize)> {
    let has_braces = block.kind == NodeKind::Block && block.kids.first().is_none_or(|k| k.from > block.from);
    let first = block.kids.len().checked_sub(cs.len()).filter(|_| has_braces)?;
    let from = if first == 0 { block.from + 1 } else { block.kids[first - 1].to };
    Some((from, block.kids.get(first + n).map_or(block.to.saturating_sub(1), |k| k.from)))
}

impl<'a> Matcher<'a> {
    pub fn matches<'t>(&self, p: &Tree, c: &'t Tree, found: &mut Bindings<'t>) -> bool {
        if let Some(h) = p.hole.as_ref().filter(|h| !h.many) {
            let fits = if p.is_statement {
                c.is_statement
            } else if p.is_expression {
                c.is_expression
            } else if p.selects {
                c.selects
            } else {
                matches!(c.leaf, Leaf::Variable(_))
            };
            return fits && self.bind(&h.name, Bound { trees: vec![c], at: c.from, all: None }, found);
        }
        if p.kind != c.kind || p.hole.is_some() {
            return false;
        }
        match (&p.leaf, &c.leaf) {
            (Leaf::Name { role, written, .. }, Leaf::Name { role: other, .. }) => {
                let full = (self.meaning)(c);
                let same = role == other && same_name(*role, written, &full);
                if same {
                    found.names.insert((*role, written.clone()), full);
                }
                return same;
            }
            (a, b) if a != b => return false,
            _ => {}
        }
        if p.kind == NodeKind::StaticPropertyAccess
            || matches!(p.kind, NodeKind::MethodCall | NodeKind::NullSafeMethodCall | NodeKind::StaticMethodCall | NodeKind::PropertyAccess | NodeKind::NullSafePropertyAccess | NodeKind::ClassConstantAccess)
        {
            return self.member(p, c, found);
        }
        p.glue == c.glue && self.all(&p.kids, &c.kids, c, found)
    }

    /// An object or class, a member of it, and perhaps arguments.
    fn member<'t>(&self, p: &Tree, c: &'t Tree, found: &mut Bindings<'t>) -> bool {
        let ([object, name, ..], [ours, named, ..]) = (&p.kids[..], &c.kids[..]) else { return false };
        if p.glue != c.glue || p.kids.len() != c.kids.len() {
            return false;
        }
        if let Some(h) = object.hole.as_ref() {
            found.objects.insert(h.name.clone(), named.from);
        }
        let same = match (&name.leaf, &named.leaf) {
            _ if name.hole.is_some() => self.matches(name, named, found),
            (Leaf::Member(a), Leaf::Member(b)) => {
                found.members.push(named.from);
                let calls = matches!(p.kind, NodeKind::MethodCall | NodeKind::NullSafeMethodCall | NodeKind::StaticMethodCall);
                a == b || calls && a.eq_ignore_ascii_case(b)
            }
            _ => self.matches(name, named, found),
        };
        same && self.matches(object, ours, found) && self.all(&p.kids[2..], &c.kids[2..], c, found)
    }

    /// Children in order, where `...$rest` takes as few as it can.
    fn all<'t>(&self, ps: &[Tree], cs: &'t [Tree], around: &'t Tree, found: &mut Bindings<'t>) -> bool {
        if !ps.iter().any(|p| p.hole.as_ref().is_some_and(|h| h.many)) {
            return ps.len() == cs.len() && ps.iter().zip(cs).all(|(p, c)| self.matches(p, c, found));
        }
        self.some(ps, cs, around, found) == Some(cs.len())
    }

    /// How many of `cs` the whole of `ps` takes, starting with the first. All of them, where it can.
    fn some<'t>(&self, ps: &[Tree], cs: &'t [Tree], around: &'t Tree, found: &mut Bindings<'t>) -> Option<usize> {
        let Some((p, rest)) = ps.split_first() else { return Some(0) };
        let Some(h) = p.hole.as_ref().filter(|h| h.many) else {
            let (c, others) = cs.split_first()?;
            return if self.matches(p, c, found) { self.some(rest, others, around, found).map(|n| n + 1) } else { None };
        };
        let empty = cs.first().map_or(around.to.saturating_sub(1), |c| c.from);
        for n in 0..=cs.len() {
            // At the end it takes what is left.
            if rest.is_empty() && n < cs.len() {
                continue;
            }
            let mut tried = found.clone();
            let all = if p.is_statement { between(around, cs, n) } else { None };
            if self.bind(&h.name, Bound { trees: cs[..n].iter().collect(), at: empty, all }, &mut tried)
                && let Some(m) = self.some(rest, &cs[n..], around, &mut tried)
            {
                *found = tried;
                return Some(n + m);
            }
        }
        None
    }

    /// Statements that begin at the first of `cs`; gives how many.
    pub fn begins<'t>(&self, ps: &[Tree], cs: &'t [Tree], around: &'t Tree, found: &mut Bindings<'t>) -> Option<usize> {
        self.some(ps, cs, around, found).filter(|n| *n > 0)
    }

    fn bind<'t>(&self, name: &str, bound: Bound<'t>, found: &mut Bindings<'t>) -> bool {
        if let Some(known) = found.holes.get(name) {
            let known = known.trees.clone();
            return known.len() == bound.trees.len() && known.iter().zip(&bound.trees).all(|(a, b)| self.same(a, b));
        }
        found.holes.insert(name.to_owned(), bound);
        true
    }

    /// Whether two pieces of the same file are the same code.
    fn same(&self, a: &Tree, b: &Tree) -> bool {
        let leaves = match (&a.leaf, &b.leaf) {
            (Leaf::Name { role, full, .. }, Leaf::Name { role: other, full: theirs, .. }) => role == other && (full == theirs || *role != Role::Constant && full.eq_ignore_ascii_case(theirs)),
            (a, b) => a == b,
        };
        leaves && a.kind == b.kind && a.glue == b.glue && a.kids.len() == b.kids.len() && a.kids.iter().zip(&b.kids).all(|(a, b)| self.same(a, b))
    }
}
