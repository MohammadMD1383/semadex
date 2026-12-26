//! semadex: what Kotlin doesn't allow a declaration, or a use of one, to
//! be, whatever the types of the values in it: a private member used
//! outside its class, two declarations of one signature, a property
//! without a value, an override of what is final, a class that extends a
//! final one, too few type arguments, a suspending function called where
//! nothing suspends. Each is found from the declarations alone or from
//! what inference resolved a name to, and only where all it needs is known.

mod declarations;
mod supertypes;
mod uses;

use base_db::{SourceDatabase, SourceFile};
use hir_def::item_tree::{ClassKind, Item, ItemKind, Modifiers};
use hir_def::{ItemContainer, ItemLocation, item_tree};
use syntax::{SyntaxNode, TextRange, named_children};

/// Which rule a finding is about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rule {
    InvisibleMember,
    ConflictingDeclarations,
    InvalidDeclaration,
    InvalidOverride,
    InvalidSupertype,
    TypeArguments,
    SuspendCall,
    InvalidConstruction,
    UnresolvedLabel,
    ValReassignment,
    UninitializedVariable,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RuleFinding {
    pub rule: Rule,
    pub range: TextRange,
    pub message: String,
}

/// What `file` declares or uses against the rules, in text order.
pub fn rule_findings(db: &dyn SourceDatabase, file: SourceFile) -> Vec<RuleFinding> {
    if file.language(db) != syntax::Language::Kotlin {
        return Vec::new();
    }
    let mut found = Findings::default();
    declarations::check(db, file, &mut found);
    supertypes::check(db, file, &mut found);
    uses::check(db, file, &mut found);
    found.0.sort_by_key(|finding| finding.range.start);
    found.0
}

#[derive(Default)]
struct Findings(Vec<RuleFinding>);

impl Findings {
    fn add(&mut self, rule: Rule, range: TextRange, message: impl Into<String>) {
        self.0.push(RuleFinding {
            rule,
            range,
            message: message.into(),
        });
    }
}

/// The node of the declaration that spans `range`.
fn node_at<'tree>(root: SyntaxNode<'tree>, range: TextRange) -> Option<SyntaxNode<'tree>> {
    let mut node = root.descendant_for_byte_range(range.start as usize, range.end as usize)?;
    while TextRange::of(node) != range {
        node = node.parent()?;
    }
    Some(node)
}

/// Whether `declaration` has an annotation: a compiler plugin may change
/// what it is (`all-open` opens a class, `no-arg` gives it a constructor).
fn is_annotated(declaration: SyntaxNode<'_>) -> bool {
    named_children(declaration)
        .filter(|child| child.kind() == "modifiers")
        .flat_map(named_children)
        .any(|word| word.kind() == "annotation")
}

/// Whether `declaration` says `word` (`external`).
fn says(text: &str, declaration: SyntaxNode<'_>, word: &str) -> bool {
    named_children(declaration)
        .filter(|child| child.kind() == "modifiers")
        .flat_map(named_children)
        .any(|child| text[child.byte_range()].trim() == word)
}

/// An `expect` or `actual` declaration, or one inside such: its
/// counterparts complete it.
fn is_multiplatform(db: &dyn SourceDatabase, location: ItemLocation) -> bool {
    let tree = item_tree(db, location.container);
    let part = |item: &Item| {
        item.modifiers.contains(Modifiers::EXPECT) || item.modifiers.contains(Modifiers::ACTUAL)
    };
    part(tree.item(location.item))
        || tree
            .ancestors(location.item)
            .into_iter()
            .any(|around| part(tree.item(around)))
}

fn is_workspace(location: ItemLocation) -> bool {
    matches!(location.container, ItemContainer::File(_))
}

/// The class `member` is declared in.
fn class_of(db: &dyn SourceDatabase, member: ItemLocation) -> Option<ItemLocation> {
    let parent = item_tree(db, member.container).item(member.item).parent?;
    Some(ItemLocation {
        container: member.container,
        item: parent,
    })
}

fn is_interface(item: &Item) -> bool {
    item.kind == ItemKind::Class(ClassKind::Interface)
}
