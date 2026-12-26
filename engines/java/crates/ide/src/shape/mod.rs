//! semadex: code by its shape, with names that mean what they mean in the project, and what the
//! code would be with another shape.

mod pattern;
#[cfg(test)]
mod tests;

use base_db::{Db, SourceFile};
use hir::{all_super_tys, class_data, Definition, Semantics};

use ide_db::{
    imports::{import_action, insert_imports, ImportAction},
    symbol_index::{binary_class_index, source_type_index},
    TextEdit,
};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize, T,
};

pub use pattern::Pattern;
use pattern::{
    sort_of, tokens, trimmed, without_parentheses, Capture, Match, Named, Reading, Sort,
};

/// What is asked for.
#[derive(Debug, Clone, Default)]
pub struct Shape {
    pub pattern: String,
    /// Placeholders and the types they have to have.
    pub types: Vec<(String, String)>,
    /// What the names of the pattern have to mean, where that is chosen.
    pub meanings: Vec<(String, String)>,
}

/// Code of the shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeHit {
    pub range: TextRange,
    /// The names of the pattern and what they mean here.
    pub meanings: Vec<(String, String)>,
}

/// What replacing would change in a file.
#[derive(Debug, Clone, Default)]
pub struct ShapeChange {
    pub edits: Vec<TextEdit>,
    /// Places and their new code.
    pub places: Vec<(TextRange, String)>,
    /// Places that stay as they are, and why.
    pub left: Vec<(TextRange, String)>,
    /// Names of the new code that nothing or several things have.
    pub unknown: Vec<String>,
}

/// Said of a variable or type parameter.
const LOCAL: &str = "a local name";
const UNKNOWN: &str = "a name that isn't known";

/// Checks the pattern and what replaces it, which may be nothing.
pub fn check(pattern: &str, new: Option<&str>) -> Result<Vec<String>, String> {
    let pattern = Pattern::read(pattern)?;
    let known = pattern.placeholders();
    if let Some(new) = new.filter(|new| !new.trim().is_empty()) {
        for (name, many) in Pattern::read_any(new)?.placeholders() {
            if !known.contains(&(name.clone(), many)) {
                let dollars = if many { "$$$" } else { "$" };
                return Err(format!("the pattern has no `{dollars}{name}`"));
            }
        }
    }
    let single = known.into_iter().filter(|(_, many)| !many);
    Ok(single.map(|(name, _)| name).collect())
}

pub(crate) fn find(db: &dyn Db, file: SourceFile, shape: &Shape) -> Vec<ShapeHit> {
    let found = matches(db, file, shape);
    let hits = found.into_iter().map(|(found, meanings)| ShapeHit {
        range: found.range,
        meanings,
    });
    hits.collect()
}

fn matches(db: &dyn Db, file: SourceFile, shape: &Shape) -> Vec<(Match, Vec<(String, String)>)> {
    let Ok(pattern) = Pattern::known(&shape.pattern) else {
        return Vec::new();
    };
    let text: &str = file.text(db);
    if !pattern.may_be_in(text) {
        return Vec::new();
    }
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let mut kept = Vec::new();
    for found in pattern.find(&root) {
        let mut meanings: Vec<(String, String)> = Vec::new();
        let is_meant = found.names.iter().all(|named| {
            let Some(meaning) = meaning(&sema, file, named) else {
                return false;
            };
            meanings.push((named.name.clone(), meaning));
            true
        });
        meanings.sort();
        meanings.dedup();
        let is_chosen = shape.meanings.iter().all(|(name, chosen)| {
            let mut own = meanings.iter().filter(|(own, _)| own == name);
            own.all(|(_, meaning)| meaning == chosen)
        });
        let has_types = shape.types.iter().all(|(name, wanted)| {
            let capture = found.captures.iter().find(|capture| capture.name == *name);
            capture.is_some_and(|capture| has_type(&sema, file, capture, wanted))
        });
        if is_meant && is_chosen && has_types {
            kept.push((found, meanings));
        }
    }
    kept
}

/// What a name stands for; `None` when the pattern means something else.
fn meaning(sema: &Semantics<'_>, file: SourceFile, named: &Named) -> Option<String> {
    let db = sema.db;
    let name = named.at.parent().and_then(ast::NameRef::cast);
    let found = name.and_then(|name| sema.classify_name_ref(file, &name));
    if named.is_member {
        let Some(Definition::Method(method)) = found else {
            return None;
        };
        let class = dotted(db, method.class);
        let data = class_data(db, method.class)?;
        let is_static = data
            .methods
            .get(method.idx as usize)
            .is_some_and(|method| method.flags.is_static());
        return (is_static && is_named(&class, named)).then_some(class);
    }
    let shown = match &found {
        Some(Definition::Local(_) | Definition::TypeParam(_)) => LOCAL.to_owned(),
        Some(Definition::Package(package)) => package.replace('/', "."),
        Some(Definition::Field(field)) => {
            format!("{}.{}", dotted(db, field.class), named.name)
        }
        Some(Definition::Method(method)) => {
            let is_constructor = class_data(db, method.class)
                .and_then(|data| Some(data.methods.get(method.idx as usize)?.is_constructor))
                .unwrap_or(false);
            let class = dotted(db, method.class);
            if is_constructor {
                class
            } else {
                format!("{class}.{}", named.name)
            }
        }
        Some(Definition::Class(class)) => dotted(db, *class),
        None => UNKNOWN.to_owned(),
    };
    let is_same = named.package.is_none() || is_named(&shown, named);
    is_same.then_some(shown)
}

/// Whether `class`, with its package, is the one that the pattern names.
fn is_named(class: &str, named: &Named) -> bool {
    match &named.package {
        Some(package) => class == format!("{package}.{}", named.name),
        None => class.rsplit('.').next() == Some(&named.name),
    }
}

fn dotted(db: &dyn Db, class: hir::ClassId) -> String {
    class.binary_name(db).replace(['/', '$'], ".")
}

/// Whether the code has a type that is written or named like this, or builds on one.
fn has_type(sema: &Semantics<'_>, file: SourceFile, capture: &Capture, wanted: &str) -> bool {
    let db = sema.db;
    let Some(node) = capture.nodes.first() else {
        return false;
    };
    let ty = match ast::Expr::cast(node.clone()) {
        Some(expr) => sema.type_of_expr(file, &expr),
        None => ast::Type::cast(node.clone()).map(|ty| sema.resolve_type(file, &ty)),
    };
    let Some(ty) = ty else {
        return false;
    };
    let plain = |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };
    let wanted = plain(wanted);
    let platform = hir::Platform::of_file(db, file);
    let is_wanted = |ty: &hir::Ty| {
        [ty.display(db), ty.display_qualified(db)]
            .iter()
            .any(|own| {
                let own = plain(own);
                own == wanted || own.split('<').next() == Some(&wanted)
            })
    };
    let supers = || all_super_tys(db, platform, &ty);
    is_wanted(&ty) || ty.is_reference() && supers().iter().any(is_wanted)
}

/// Replaces code of the shape by `new`; an empty one takes statements and members out.
pub(crate) fn replace(
    db: &dyn Db,
    file: SourceFile,
    shape: &Shape,
    new: &str,
) -> Result<ShapeChange, String> {
    let new_text = new.trim();
    let new = match new_text {
        "" => None,
        text => Some(Pattern::known(text)?),
    };
    let text: &str = file.text(db);
    let mut change = ShapeChange::default();
    let mut rewriter = Rewriter {
        text,
        matches: Vec::new(),
        new: new.as_deref(),
        new_text,
    };
    for (found, _) in matches(db, file, shape) {
        match rewriter.obstacle(&found)? {
            Some(why) => change.left.push((found.range, why)),
            None => rewriter.matches.push(found),
        }
    }
    let mut end = TextSize::new(0);
    for (at, found) in rewriter.matches.iter().enumerate() {
        if found.range.start() < end {
            continue;
        }
        end = found.range.end();
        let new_text = rewriter.rewrite(at);
        change.places.push((found.range, new_text.clone()));
        let range = match new_text.is_empty() {
            true => rewriter.with_its_line(found.range),
            false => found.range,
        };
        change.edits.push(TextEdit { range, new_text });
    }
    if !change.edits.is_empty() {
        imports(db, file, &rewriter, &mut change);
    }
    Ok(change)
}

/// Imports what the new code needs, and takes out imports that only the old code needed.
fn imports(db: &dyn Db, file: SourceFile, rewriter: &Rewriter<'_>, change: &mut ShapeChange) {
    let sema = Semantics::new(db);
    let platform = hir::Platform::of_file(db, file);
    let mut needed: Vec<String> = Vec::new();
    let mut names: Vec<(String, Option<String>)> = Vec::new();
    for found in &rewriter.matches {
        let reading = rewriter.new.and_then(|new| new.reading_for(&found.node));
        for root in reading.iter().flat_map(|reading| &reading.roots) {
            names.extend(pattern::classes(root));
        }
    }
    names.sort();
    names.dedup();
    let Some(first) = rewriter.matches.first() else {
        return;
    };
    for (name, package) in &names {
        let scope = sema.type_scope(file, &first.node);
        // Written in full it needs no import.
        if package.is_some() {
            continue;
        }
        if hir::resolve_simple_type(db, &scope, name).is_some() {
            continue;
        }
        let entries = source_type_index(db, platform).exact(name).into_iter();
        let libraries = binary_class_index(db, platform);
        let entries = entries.chain(libraries.exact(db, name));
        let mut found: Vec<(u8, String, hir::ClassId)> = Vec::new();
        for entry in entries {
            let Definition::Class(class) = &entry.def else {
                continue;
            };
            let seen = hir::lookup_class_from(db, Some(file), &class.binary_name(db));
            let is_public = |class: hir::ClassId| {
                class_data(db, class)
                    .is_some_and(|data| data.flags.contains(hir::Modifiers::PUBLIC))
            };
            let Some(class) = seen.filter(|class| is_public(*class)) else {
                continue;
            };
            if let Some(full) = ide_db::imports::importable_name(db, class) {
                found.push((rank(&full), full, class));
            }
        }
        found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        found.dedup_by(|a, b| a.1 == b.1);
        let best = found.first().map(|found| found.0);
        let mut best = found.iter().filter(|found| Some(found.0) == best);
        match (best.next(), best.next()) {
            (Some((_, full, class)), None) => match import_action(db, file, &scope, *class) {
                ImportAction::Add(_) => needed.push(full.clone()),
                ImportAction::None => {}
                ImportAction::Qualify => change.unknown.push(name.clone()),
            },
            _ => change.unknown.push(name.clone()),
        }
    }
    if !needed.is_empty() {
        change.edits.extend(insert_imports(db, file, &needed));
    }
    let kept: Vec<&String> = names.iter().map(|(name, _)| name).collect();
    unused_imports(db, file, rewriter, &kept, change);
}

/// The JDK first, then the project and its libraries, then nested classes and what no one should use.
fn rank(full: &str) -> u8 {
    let outer = full
        .rsplit('.')
        .nth(1)
        .is_some_and(|outer| outer.starts_with(|c: char| c.is_uppercase()));
    let internal = ["com.sun.", "sun.", "jdk."];
    if internal.iter().any(|prefix| full.starts_with(prefix)) {
        4
    } else if outer {
        3
    } else if full.starts_with("java.util.") {
        0
    } else if full.starts_with("java.") {
        1
    } else {
        2
    }
}

fn unused_imports(
    db: &dyn Db,
    file: SourceFile,
    rewriter: &Rewriter<'_>,
    kept: &[&String],
    change: &mut ShapeChange,
) {
    let unit = base_db::parse(db, file).tree();
    let is_gone = |token: &SyntaxToken| {
        let range = token.text_range();
        rewriter.matches.iter().any(|found| {
            let own = found.range.contains_range(range);
            own && !(found.captures.iter()).any(|capture| capture.range.contains_range(range))
        })
    };
    let words = rewriter.matches.iter().flat_map(|found| &found.names);
    let mut words: Vec<&str> = words.map(|named| named.at.text()).collect();
    words.sort_unstable();
    words.dedup();
    let root = unit.syntax().clone();
    for word in words {
        if kept.iter().any(|kept| *kept == word) {
            continue;
        }
        let imports: Vec<ast::ImportDecl> = unit
            .imports()
            .filter(|import| {
                let name = import.name().map(|name| name.text().to_string());
                !import.is_on_demand()
                    && name.is_some_and(|name| name.rsplit('.').next() == Some(word))
            })
            .collect();
        let [import] = &imports[..] else {
            continue;
        };
        let is_used = root
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .filter(|token| {
                !import
                    .syntax()
                    .text_range()
                    .contains_range(token.text_range())
            })
            .any(|token| match token.kind() {
                SyntaxKind::IDENT => token.text() == word && !is_gone(&token),
                SyntaxKind::DOC_COMMENT => token.text().contains(word),
                _ => false,
            });
        if !is_used {
            change.edits.push(TextEdit {
                range: rewriter.with_its_line(trimmed(import.syntax())),
                new_text: String::new(),
            });
        }
    }
}

struct Rewriter<'a> {
    text: &'a str,
    matches: Vec<Match>,
    new: Option<&'a Pattern>,
    new_text: &'a str,
}

impl Rewriter<'_> {
    /// Why a place can't be rewritten without losing something.
    fn obstacle(&self, found: &Match) -> Result<Option<String>, String> {
        let sort = sort_of(&found.node);
        let Some(new) = self.new else {
            return match sort {
                Sort::Statement | Sort::Member | Sort::Annotation => Ok(self.lost_comment(found, None)),
                _ => Err("only statements, members and annotations can be taken out; write what replaces this".to_owned()),
            };
        };
        let Some(reading) = new.reading_for(&found.node) else {
            let sort = match sort {
                Sort::Expression => "an expression",
                Sort::Statement => "a statement, with its `;`",
                Sort::Type => "a type",
                Sort::Member => "a member of a class",
                Sort::Annotation => "an annotation",
            };
            return Err(format!(
                "the code found is {sort}, and `{}` is not",
                self.new_text
            ));
        };
        Ok(self.lost_comment(found, Some(reading)))
    }

    fn lost_comment(&self, found: &Match, reading: Option<&Reading>) -> Option<String> {
        let mut kept: Vec<TextRange> = found.captures.iter().map(|own| own.range).collect();
        if let Some(reading) = reading {
            kept.extend(self.unchanged(found, reading).into_iter().flatten());
        }
        let top = found.node.parent().unwrap_or_else(|| found.node.clone());
        let is_lost = top
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .filter(|token| token.kind().is_comment())
            .map(|token| token.text_range())
            .any(|own| {
                found.range.contains_range(own) && !kept.iter().any(|kept| kept.contains_range(own))
            });
        is_lost.then(|| "there is a comment in it, which would be lost".to_owned())
    }

    /// The code before, between and after the gaps of the new text, where it is there already. Its
    /// lines and comments stay as they are.
    fn unchanged(&self, found: &Match, reading: &Reading) -> Vec<Option<TextRange>> {
        let gaps = reading.gaps();
        let there = |at: usize| -> Option<TextRange> {
            let name = &gaps[at].name;
            let capture = found.captures.iter().find(|own| own.name == *name)?;
            match gaps[..at].iter().filter(|gap| gap.name == *name).count() {
                0 => Some(capture.range),
                count => capture.again.get(count - 1).copied(),
            }
        };
        let words = |root: &SyntaxNode, range: TextRange, moved: TextSize| -> Vec<String> {
            let inside = |token: &SyntaxToken| range.contains_range(token.text_range() - moved);
            let all = tokens(root).filter(|token| token.text_range().start() >= moved);
            all.filter(inside)
                .map(|token| token.text().to_owned())
                .collect()
        };
        let whole = TextRange::up_to(TextSize::of(self.new_text));
        let segment = |at: usize| -> Option<TextRange> {
            let new_start = at
                .checked_sub(1)
                .map_or(whole.start(), |before| gaps[before].range.end());
            let new_end = gaps.get(at).map_or(whole.end(), |gap| gap.range.start());
            let start = match at.checked_sub(1) {
                Some(before) => there(before)?.end(),
                None => found.range.start(),
            };
            let end = match at < gaps.len() {
                true => there(at)?.start(),
                false => found.range.end(),
            };
            if start > end || new_start > new_end {
                return None;
            }
            let new: Vec<String> = reading
                .roots
                .iter()
                .flat_map(|root| words(root, TextRange::new(new_start, new_end), reading.begin()))
                .collect();
            let top = found.node.parent().unwrap_or_else(|| found.node.clone());
            let old = words(&top, TextRange::new(start, end), TextSize::new(0));
            (new == old).then(|| TextRange::new(start, end))
        };
        (0..=gaps.len()).map(segment).collect()
    }

    /// The range with the whole line, if nothing else is on it.
    fn with_its_line(&self, range: TextRange) -> TextRange {
        let (start, end) = (usize::from(range.start()), usize::from(range.end()));
        let line = self.text[..start].rfind('\n').map_or(0, |at| at + 1);
        let after = &self.text[end..];
        let next = after.find('\n').map_or(self.text.len(), |at| end + at + 1);
        let is_alone =
            self.text[line..start].trim().is_empty() && self.text[end..next].trim().is_empty();
        if !is_alone {
            return range;
        }
        TextRange::new(TextSize::new(line as u32), TextSize::new(next as u32))
    }

    fn indent(&self, at: TextSize) -> &str {
        let before = &self.text[..usize::from(at)];
        let line = &before[before.rfind('\n').map_or(0, |at| at + 1)..];
        &line[..line.len() - line.trim_start().len()]
    }

    /// Some code with every match in it replaced.
    fn filled(&self, range: TextRange) -> String {
        let mut out = String::new();
        let mut from = range.start();
        for (at, found) in self.matches.iter().enumerate() {
            if found.range.start() >= from && found.range.end() <= range.end() {
                out += &self.text[TextRange::new(from, found.range.start())];
                out += &self.rewrite(at);
                from = found.range.end();
            }
        }
        out + &self.text[TextRange::new(from, range.end())]
    }

    fn rewrite(&self, at: usize) -> String {
        let found = &self.matches[at];
        let is_single = |out: &str| -> String {
            // A place for one statement only.
            let parent = found.node.parent().map(|parent| parent.kind());
            let is_body = sort_of(&found.node) == Sort::Statement
                && !matches!(parent, Some(SyntaxKind::BLOCK | SyntaxKind::SWITCH_CASE));
            match is_body {
                true => format!("{{ {out} }}").replace("{  }", "{}"),
                false => out.to_owned(),
            }
        };
        let Some(new) = self.new else {
            return is_single("");
        };
        let Some(reading) = new.reading_for(&found.node) else {
            return self.text[found.range].to_owned();
        };
        let gaps = reading.gaps();
        let unchanged = self.unchanged(found, reading);
        let between = |start: usize, end: usize, kept: Option<TextRange>| match kept {
            Some(range) => self.text[range].to_owned(),
            None => {
                let line = format!("\n{}", self.indent(found.range.start()));
                self.new_text[start.min(end)..end].replace('\n', &line)
            }
        };
        let mut out = String::new();
        let mut from = 0;
        for (gap, kept) in gaps.iter().zip(&unchanged) {
            let Some(capture) = found.captures.iter().find(|own| own.name == gap.name) else {
                continue;
            };
            let (mut start, mut end) =
                (usize::from(gap.range.start()), usize::from(gap.range.end()));
            if capture.nodes.is_empty() {
                // With the comma that parted it from what is there.
                let after = &self.new_text[end..];
                let before = self.new_text[..start].trim_end();
                if after.trim_start().starts_with(',') {
                    let rest = after.trim_start()[1..].trim_start();
                    end = self.new_text.len() - rest.len();
                } else if before.ends_with(',') {
                    start = before.len() - 1;
                }
            }
            out += &between(from, start, *kept);
            out += &self.captured(capture, &gap.node);
            from = end;
        }
        let last = unchanged.last().copied().flatten();
        out += &between(from, self.new_text.len(), last);
        if sort_of(&found.node) == Sort::Expression {
            let root = without_parentheses(reading.roots[0].clone());
            let lone = pattern::gap(&root).and_then(|(name, _)| {
                let capture = found.captures.iter().find(|own| own.name == name)?;
                Some(without_parentheses(capture.nodes.first()?.clone()))
            });
            if needs_parentheses(&found.node, &lone.unwrap_or(root)) {
                return format!("({out})");
            }
        }
        if reading.roots.len() > 1 {
            return is_single(&out);
        }
        out
    }

    fn captured(&self, capture: &Capture, at: &SyntaxNode) -> String {
        let [node] = &capture.nodes[..] else {
            return self.filled(capture.range);
        };
        if sort_of(node) != Sort::Expression {
            return self.filled(capture.range);
        }
        let bare = without_parentheses(node.clone());
        let parent = at.parent().map(|parent| parent.kind());
        // Between brackets and commas they aren't needed. Elsewhere someone wanted them.
        let is_apart = !matches!(parent, Some(kind) if ast::Expr::can_cast(kind));
        if bare != *node && !is_apart {
            return self.filled(capture.range);
        }
        let text = self.filled(trimmed(&bare));
        match needs_parentheses(at, &bare) {
            true => format!("({text})"),
            false => text,
        }
    }
}

/// How tightly an expression holds together; more is tighter.
fn strength(node: &SyntaxNode) -> u8 {
    match node.kind() {
        SyntaxKind::LAMBDA_EXPR | SyntaxKind::ASSIGN_EXPR | SyntaxKind::SWITCH_EXPR => 0,
        SyntaxKind::CONDITIONAL_EXPR => 1,
        SyntaxKind::BINARY_EXPR => operator(node).map_or(2, |(_, strength)| strength),
        SyntaxKind::INSTANCEOF_EXPR => 8,
        SyntaxKind::UNARY_EXPR | SyntaxKind::CAST_EXPR => 13,
        SyntaxKind::POSTFIX_EXPR => 14,
        _ => 15,
    }
}

fn operator(node: &SyntaxNode) -> Option<(SyntaxKind, u8)> {
    let mut all = node
        .children_with_tokens()
        .filter_map(|item| item.into_token());
    all.find_map(|token| {
        let strength = match token.kind() {
            T![||] => 2,
            T![&&] => 3,
            T![|] => 4,
            T![^] => 5,
            T![&] => 6,
            T![==] | T![!=] => 7,
            T![<] | T![>] | T![<=] | T![>=] => 8,
            T![<<] | SyntaxKind::SHR | SyntaxKind::USHR => 9,
            T![+] | T![-] => 10,
            T![*] | T![/] | T![%] => 11,
            _ => return None,
        };
        Some((token.kind(), strength))
    })
}

/// Whether `node` needs parentheses in the place of `at`.
fn needs_parentheses(at: &SyntaxNode, node: &SyntaxNode) -> bool {
    let Some(parent) = at.parent() else {
        return false;
    };
    let is_first = parent.first_child().as_ref() == Some(at);
    let own = strength(node);
    let sign = |node: &SyntaxNode| {
        let first = tokens(node).next().map(|token| token.kind());
        let is_sign = matches!(
            first,
            Some(T![+] | T![-] | SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)
        );
        node.kind() == SyntaxKind::UNARY_EXPR && is_sign
    };
    match parent.kind() {
        SyntaxKind::FIELD_ACCESS | SyntaxKind::METHOD_CALL | SyntaxKind::METHOD_REF => {
            own < 15 || node.kind() == SyntaxKind::METHOD_REF
        }
        SyntaxKind::ARRAY_ACCESS => {
            is_first && (own < 15 || node.kind() == SyntaxKind::ARRAY_CREATION_EXPR)
        }
        SyntaxKind::POSTFIX_EXPR => own < 15,
        SyntaxKind::UNARY_EXPR => own < 13 || sign(node) && sign(&parent),
        SyntaxKind::CAST_EXPR => {
            let is_lambda = node.kind() == SyntaxKind::LAMBDA_EXPR;
            !is_lambda && (own < 13 || sign(node))
        }
        SyntaxKind::BINARY_EXPR => {
            let around = operator(&parent).map_or(12, |(_, strength)| strength);
            // `a && (b && c)` is the same without them.
            let same = |node: &SyntaxNode| operator(node).map(|(kind, _)| kind);
            let goes_on = node.kind() == SyntaxKind::BINARY_EXPR
                && matches!(same(node), Some(T![&&] | T![||]))
                && same(node) == same(&parent);
            own < around || own == around && !is_first && !goes_on
        }
        SyntaxKind::INSTANCEOF_EXPR => own < 9,
        SyntaxKind::CONDITIONAL_EXPR => {
            let is_last = parent.children().last().as_ref() == Some(at);
            let is_lambda = node.kind() == SyntaxKind::LAMBDA_EXPR;
            if is_first {
                own < 2
            } else {
                is_last && own < 1 && !is_lambda
            }
        }
        _ => false,
    }
}
