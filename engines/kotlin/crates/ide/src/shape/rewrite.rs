//! semadex: puts other code in the place of what a pattern found.

use syntax::{SyntaxNode, TextRange};

use super::ShapeChange;
use super::pattern::{
    Capture, Gap, Match, Pattern, Reading, Sort, is_expression, is_statement, leaves, sort_of,
    trimmed, without_parentheses,
};
use crate::TextEdit;

/// Why a place can't be rewritten without losing something. An error when
/// it is so for every place.
pub(super) fn obstacle(
    text: &str,
    new: Option<&Pattern>,
    found: &Match<'_>,
) -> Result<Option<String>, String> {
    let Some(new) = new else {
        let is_member = found
            .node
            .parent()
            .is_some_and(|parent| matches!(parent.kind(), "class_body" | "source_file"));
        if sort_of(found.node) == Sort::Annotation {
            return Ok(None);
        }
        let has_accessor = syntax::next_named_sibling(found.node)
            .is_some_and(|next| matches!(next.kind(), "getter" | "setter"));
        let why = if !is_member && (!is_statement(found.node) || is_value(found.node)) {
            Some("its value is used, so it can't be taken out")
        } else if has_accessor {
            Some("it has a getter or setter")
        } else {
            None
        };
        let why = why.map(str::to_owned);
        return Ok(why.or_else(|| lost_comment(text, found, None)));
    };
    let Some(reading) = new.reading_for(found.node) else {
        let sort = match sort_of(found.node) {
            Sort::Code => "an expression or statement",
            Sort::Type => "a type",
            Sort::Annotation => "an annotation",
        };
        let other = new.readings.first().map_or("", |reading| &reading.text);
        let other = without_marks(other);
        return Err(format!("the code found is {sort}, and `{other}` is not"));
    };
    let roots = reading.roots();
    let is_value_of_one = matches!(roots[..], [root] if is_expression(root));
    if sort_of(found.node) == Sort::Code && !is_value_of_one && !is_statement(found.node) {
        return Ok(Some("only an expression can stand here".to_owned()));
    }
    Ok(lost_comment(text, found, Some(reading)))
}

fn without_marks(text: &str) -> String {
    text.replace("__many_", "$$$").replace("__one_", "$")
}

/// Whether something may use the value of a statement: it is the last of a
/// lambda, or of an `if` that is a value.
fn is_value(node: SyntaxNode<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    match parent.kind() {
        "source_file" | "class_body" => false,
        "statements" => {
            let is_last = syntax::next_named_sibling(node).is_none();
            is_last
                && parent.parent().is_some_and(|above| match above.kind() {
                    "lambda_literal" => true,
                    "control_structure_body" => is_value(above),
                    "try_expression" | "catch_block" => is_value(above),
                    _ => false,
                })
        }
        "control_structure_body" => is_value(parent),
        "for_statement" | "while_statement" | "do_while_statement" => false,
        "when_entry" | "catch_block" => is_value(parent),
        "if_expression" | "when_expression" | "try_expression" => is_value(parent),
        _ => true,
    }
}

fn lost_comment(text: &str, found: &Match<'_>, reading: Option<&Reading>) -> Option<String> {
    let mut kept: Vec<TextRange> = found.captures.iter().map(|own| own.range).collect();
    let lambdas = found.captures.iter().filter_map(|own| own.lambda);
    kept.extend(lambdas.map(TextRange::of));
    if let Some(reading) = reading {
        kept.extend(unchanged(text, found, reading).into_iter().flatten());
    }
    let top = found.node.parent().unwrap_or(found.node);
    let is_lost = syntax::descendants(top)
        .filter(|node| node.kind().ends_with("comment"))
        .map(TextRange::of)
        .any(|own| {
            found.range.contains_range(own) && !kept.iter().any(|kept| kept.contains_range(own))
        });
    is_lost.then(|| "there is a comment in it, which would be lost".to_owned())
}

/// The code before, between and after the gaps of the new text, where it is
/// there already. Its lines and comments stay as they are.
fn unchanged(text: &str, found: &Match<'_>, reading: &Reading) -> Vec<Option<TextRange>> {
    let gaps = reading.gaps();
    let there = |at: usize| -> Option<TextRange> {
        let name = &gaps[at].name;
        let capture = found.capture(name)?;
        match gaps[..at].iter().filter(|gap| gap.name == *name).count() {
            0 => Some(capture.range),
            count => capture.again.get(count - 1).copied(),
        }
    };
    let words = |text: &str, node: SyntaxNode<'_>, inside: &dyn Fn(TextRange) -> bool| {
        leaves(node)
            .filter(|leaf| inside(TextRange::of(*leaf)))
            .map(|leaf| text[leaf.byte_range()].to_owned())
            .collect::<Vec<String>>()
    };
    let segment = |at: usize| -> Option<TextRange> {
        let before = at.checked_sub(1);
        let new = TextRange {
            start: before.map_or(0, |before| gaps[before].range.end),
            end: gaps
                .get(at)
                .map_or(reading.text.len() as u32, |gap| gap.range.start),
        };
        let old = TextRange {
            start: match before {
                Some(before) => there(before)?.end,
                None => found.range.start,
            },
            end: match at < gaps.len() {
                true => there(at)?.start,
                false => found.range.end,
            },
        };
        if old.start > old.end || new.start > new.end {
            return None;
        }
        let new_words: Vec<String> = reading
            .roots()
            .into_iter()
            .flat_map(|root| {
                words(reading.source(), root, &|range| {
                    new.contains_range(reading.place(range))
                })
            })
            .collect();
        let top = found.node.parent().unwrap_or(found.node);
        let old_words = words(text, top, &|range| old.contains_range(range));
        (new_words == old_words).then_some(old)
    };
    (0..=gaps.len()).map(segment).collect()
}

pub(super) struct Rewriter<'a, 't> {
    pub(super) text: &'t str,
    pub(super) matches: Vec<Match<'t>>,
    pub(super) new: Option<&'a Pattern>,
}

impl Rewriter<'_, '_> {
    pub(super) fn write(&self, change: &mut ShapeChange) {
        let mut end = 0;
        for (at, found) in self.matches.iter().enumerate() {
            if found.range.start < end {
                continue;
            }
            end = found.range.end;
            let new_text = self.rewrite(at);
            change.places.push((found.range, new_text.clone()));
            let range = match new_text.is_empty() {
                true => self.with_its_line(found.range),
                false => found.range,
            };
            change.edits.push(TextEdit { range, new_text });
        }
    }

    /// The range with the whole line, if nothing else is on it.
    pub(super) fn with_its_line(&self, range: TextRange) -> TextRange {
        let (start, end) = (range.start as usize, range.end as usize);
        let line = self.text[..start].rfind('\n').map_or(0, |at| at + 1);
        let after = &self.text[end..];
        let next = after.find('\n').map_or(self.text.len(), |at| end + at + 1);
        let is_alone = self.text[line..start].trim().is_empty()
            && matches!(self.text[end..next].trim(), "" | ";");
        match is_alone {
            true => TextRange::new(line, next),
            false => range,
        }
    }

    fn indent(&self, at: u32) -> &str {
        let before = &self.text[..at as usize];
        let line = &before[before.rfind('\n').map_or(0, |at| at + 1)..];
        &line[..line.len() - line.trim_start().len()]
    }

    /// Some code with every match in it replaced.
    fn filled(&self, range: TextRange) -> String {
        let mut out = String::new();
        let mut from = range.start;
        for (at, found) in self.matches.iter().enumerate() {
            if found.range.start >= from && found.range.end <= range.end {
                out += &self.text[from as usize..found.range.start as usize];
                out += &self.rewrite(at);
                from = found.range.end;
            }
        }
        out + &self.text[from as usize..range.end as usize]
    }

    fn rewrite(&self, at: usize) -> String {
        let found = &self.matches[at];
        // Such as the statement after `if (a)`.
        let is_single = found.node.parent().is_some_and(|parent| {
            parent.kind() == "control_structure_body" && !syntax::has_token(parent, "{")
        });
        let Some(new) = self.new else {
            return if is_single { "{}" } else { "" }.to_owned();
        };
        let Some(reading) = new.reading_for(found.node) else {
            return self.text[found.range.as_range()].to_owned();
        };
        let gaps = reading.gaps();
        let unchanged = unchanged(self.text, found, reading);
        let between = |start: usize, end: usize, kept: Option<TextRange>| match kept {
            Some(range) => self.text[range.as_range()].to_owned(),
            None => {
                let line = format!("\n{}", self.indent(found.range.start));
                reading.text[start.min(end)..end].replace('\n', &line)
            }
        };
        let mut out = String::new();
        let mut from = 0;
        for (gap, kept) in gaps.iter().zip(&unchanged) {
            let Some(capture) = found.capture(&gap.name) else {
                continue;
            };
            let (mut start, mut end) = (gap.range.start as usize, gap.range.end as usize);
            let lambda = capture.lambda.or_else(|| {
                let node = *capture.nodes.first()?;
                let is_after = node.parent()?.kind() == "annotated_lambda";
                is_after.then_some(node)
            });
            if capture.nodes.is_empty() && lambda.is_none() {
                // With the comma that parted it from what is there.
                let after = &reading.text[end..];
                let before = reading.text[..start].trim_end();
                if let Some(rest) = after.trim_start().strip_prefix(',') {
                    end = reading.text.len() - rest.trim_start().len();
                } else if before.ends_with(',') {
                    start = before.len() - 1;
                }
            }
            out += &between(from, start, *kept);
            from = end;
            let Some(lambda) = lambda else {
                out += &self.captured(capture, gap);
                continue;
            };
            let has_others = capture.lambda.is_some() && !capture.nodes.is_empty();
            if has_others {
                out += &self.filled(capture.range);
            }
            let lambda = self.filled(trimmed(self.text, lambda));
            let after = reading.text[from..].strip_prefix(')');
            match after.filter(|after| !after.trim_start().starts_with('{')) {
                // It stays after the parentheses, which only it needed.
                Some(_) if is_argument(gap) => {
                    from += 1;
                    let kept = out.trim_end().trim_end_matches(',');
                    match kept.strip_suffix('(') {
                        Some(before) => out = format!("{before} {lambda}"),
                        None => out = format!("{kept}) {lambda}"),
                    }
                }
                _ => out += &format!("{}{lambda}", if has_others { ", " } else { "" }),
            }
        }
        let last = unchanged.last().copied().flatten();
        // What follows a lambda isn't what the new text has there.
        let last = last.filter(|_| from == gaps.last().map_or(0, |gap| gap.range.end as usize));
        out += &between(from, reading.text.len(), last);
        let roots = reading.roots();
        if let [root] = roots[..] {
            let root = without_parentheses(root);
            let lone = gaps
                .first()
                .filter(|gap| gap.node.id() == root.id())
                .and_then(|gap| found.capture(&gap.name)?.nodes.first().copied())
                .map(without_parentheses);
            if needs_parentheses(found.node, lone.unwrap_or(root)) {
                return format!("({out})");
            }
        } else if is_single {
            return format!("{{ {out} }}");
        }
        out
    }

    fn captured(&self, capture: &Capture<'_>, gap: &Gap<'_>) -> String {
        let [node] = capture.nodes[..] else {
            return self.filled(capture.range);
        };
        let has_comments = capture.range != trimmed(self.text, node);
        if !is_expression(node) || has_comments {
            return self.filled(capture.range);
        }
        let bare = without_parentheses(node);
        // Between brackets and commas they aren't needed. Elsewhere someone
        // wanted them.
        let is_apart = !gap.node.parent().is_some_and(is_expression);
        if bare.id() != node.id() && !is_apart {
            return self.filled(capture.range);
        }
        let text = self.filled(trimmed(self.text, bare));
        match needs_parentheses(gap.node, bare) {
            true => format!("({text})"),
            false => text,
        }
    }
}

fn is_argument(gap: &Gap<'_>) -> bool {
    let is_one = |node: SyntaxNode<'_>| node.kind() == "value_argument";
    is_one(gap.node) || gap.node.parent().is_some_and(is_one)
}

/// How tightly an expression holds together; more is tighter.
fn strength(node: SyntaxNode<'_>) -> u8 {
    match node.kind() {
        "assignment" | "jump_expression" | "if_expression" | "anonymous_function" => 0,
        "disjunction_expression" => 3,
        "conjunction_expression" => 4,
        "equality_expression" => 5,
        "comparison_expression" => 6,
        "check_expression" => 7,
        "elvis_expression" => 8,
        "infix_expression" => 9,
        "range_expression" => 10,
        "additive_expression" => 11,
        "multiplicative_expression" => 12,
        "as_expression" => 13,
        "prefix_expression" | "callable_reference" => 14,
        _ => 15,
    }
}

/// Whether `node` needs parentheses in the place of `at`.
fn needs_parentheses(at: SyntaxNode<'_>, node: SyntaxNode<'_>) -> bool {
    let Some(parent) = at.parent().filter(|_| is_expression(node)) else {
        return false;
    };
    let is_first = syntax::named_children(parent)
        .next()
        .is_some_and(|first| first.id() == at.id());
    let own = strength(node);
    match parent.kind() {
        "navigation_expression" | "call_expression" | "indexing_expression" => is_first && own < 15,
        "postfix_expression" | "spread_expression" => own < 15,
        "prefix_expression" => own < 14 || node.kind() == "prefix_expression",
        "directly_assignable_expression" => own < 15,
        "disjunction_expression" | "conjunction_expression" | "elvis_expression" => {
            let goes_on = node.kind() == parent.kind() || node.kind() == "jump_expression";
            own < strength(parent) && (is_first || node.kind() != "jump_expression")
                || own == strength(parent) && !is_first && !goes_on
        }
        "equality_expression"
        | "comparison_expression"
        | "check_expression"
        | "infix_expression"
        | "range_expression"
        | "additive_expression"
        | "multiplicative_expression"
        | "as_expression" => own < strength(parent) || own == strength(parent) && !is_first,
        _ => false,
    }
}
