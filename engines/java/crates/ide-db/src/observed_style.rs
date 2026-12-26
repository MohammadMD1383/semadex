//! semadex: the style that the project's own files show, for what no setting says: the order
//! of imports, how far a `case` and a continued line are indented, spaces, and blank lines.
//!
//! The answer has the form of an `.editorconfig`, under the keys of IntelliJ.

use std::collections::BTreeMap;

use base_db::Db;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, SyntaxToken,
};

use crate::imports::ImportLayout;

/// So many files are read, spread over the project.
const FILES: usize = 40;
/// Larger ones say no more than others and take long.
const LARGEST: usize = 200_000;

/// How often each value was seen for a setting.
#[derive(Default)]
struct Votes(
    BTreeMap<&'static str, BTreeMap<String, usize>>,
    /// Lines that are left as they are where some look like this: how many do, and do not.
    BTreeMap<&'static str, (usize, usize)>,
);

impl Votes {
    fn add(&mut self, key: &'static str, value: impl ToString) {
        *self
            .0
            .entry(key)
            .or_default()
            .entry(value.to_string())
            .or_default() += 1;
    }

    fn some(&mut self, key: &'static str, does: bool) {
        let (yes, no) = self.1.entry(key).or_default();
        *(if does { yes } else { no }) += 1;
    }

    /// What most cases agree on, if there are enough of them.
    fn result(self) -> Vec<(String, String)> {
        let clear = |values: BTreeMap<String, usize>| {
            let all: usize = values.values().sum();
            let (value, count) = values.into_iter().max_by_key(|(_, count)| *count)?;
            (all >= 3 && count * 3 >= all * 2).then_some(value)
        };
        let kept = self
            .1
            .into_iter()
            .filter(|(_, (yes, no))| yes * 10 >= yes + no && *yes > 0)
            .map(|(key, _)| (key.to_owned(), "true".to_owned()));
        self.0
            .into_iter()
            .filter_map(|(key, values)| Some((key.to_owned(), clear(values)?)))
            .chain(kept)
            .collect()
    }
}

pub(crate) fn observe(db: &dyn Db, ws: base_db::Workspace) -> Vec<(String, String)> {
    let files = ws.files(db).workspace_files();
    let step = files.len().div_ceil(FILES).max(1);
    let mut votes = Votes::default();
    let mut imports = Vec::new();
    let mut read = 0;
    for (_, file) in files.into_iter().step_by(step) {
        let text = file.text(db);
        if text.len() > LARGEST || text.contains("@Generated") {
            continue;
        }
        read += 1;
        let parse = base_db::parse(db, file);
        let root = parse.syntax_node();
        look_at(&root, text, &mut votes);
        imports.extend(ImportBlock::of(&parse.tree(), text));
    }
    // One or two files are no style.
    if read < 3 {
        return Vec::new();
    }
    let mut result = votes.result();
    if let Some(layout) = import_layout(&imports) {
        result.push(("ij_java_imports_layout".to_owned(), layout));
    }
    result
}

fn look_at(root: &SyntaxNode, text: &str, votes: &mut Votes) {
    let line_start = |offset: usize| text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let indent = |offset: usize| {
        text[line_start(offset)..]
            .chars()
            .take_while(|c| matches!(c, ' ' | '\t'))
            .fold(0, |cols, c| if c == '\t' { cols + 4 } else { cols + 1 })
    };
    let begins_line = |offset: usize| text[line_start(offset)..offset].trim().is_empty();
    for node in root.descendants() {
        let start = usize::from(node.text_range().start());
        match node.kind() {
            SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR => {
                let block = node
                    .children()
                    .find(|n| n.kind() == SyntaxKind::SWITCH_BLOCK);
                let first = block.and_then(|b| b.first_child());
                let Some(first) = first.map(|c| usize::from(first_token_at(&c))) else {
                    continue;
                };
                if begins_line(first) && begins_line(start) {
                    votes.add(
                        "ij_java_indent_case_from_switch",
                        indent(first) > indent(start),
                    );
                }
            }
            SyntaxKind::EXPR_STMT
            | SyntaxKind::LOCAL_VAR_DECL
            | SyntaxKind::RETURN_STMT
            | SyntaxKind::THROW_STMT
            | SyntaxKind::METHOD_DECL => {
                let start = usize::from(first_token_at(&node));
                if let Some(second) = second_line(&node, text, start).filter(|_| begins_line(start))
                {
                    let (own, continued) = (indent(start), indent(second));
                    if continued > own {
                        votes.add("ij_java_continuation_indent_size", continued - own);
                    }
                }
            }
            SyntaxKind::BLOCK => {
                let mut statements = node
                    .children()
                    .filter(|n| ast::Stmt::can_cast(n.kind()))
                    .collect::<Vec<_>>();
                let key = match node.parent().map(|p| p.kind()) {
                    Some(SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL) => {
                        "ij_java_keep_simple_methods_in_one_line"
                    }
                    Some(SyntaxKind::LAMBDA_EXPR) => "ij_java_keep_simple_lambdas_in_one_line",
                    _ => "ij_java_keep_simple_blocks_in_one_line",
                };
                if statements.len() == 1 && !text[statements[0].text_range()].contains('\n') {
                    votes.some(key, !text[node.text_range()].contains('\n'));
                }
                if !statements.is_empty() {
                    statements.remove(0);
                }
                for statement in statements {
                    votes.some(
                        "ij_java_keep_multiple_expressions_in_one_line",
                        !begins_line(usize::from(first_token_at(&statement))),
                    );
                }
            }
            SyntaxKind::MODIFIER_LIST => {
                let of_member = node.parent().is_some_and(|p| {
                    matches!(
                        p.kind(),
                        SyntaxKind::METHOD_DECL
                            | SyntaxKind::FIELD_DECL
                            | SyntaxKind::CONSTRUCTOR_DECL
                    )
                });
                let last = node
                    .children()
                    .filter(|n| n.kind() == SyntaxKind::ANNOTATION)
                    .last();
                let keyword = node
                    .children_with_tokens()
                    .filter_map(|e| e.into_token())
                    .find(|t| !t.kind().is_trivia());
                if let (true, Some(last), Some(keyword)) = (of_member, last, keyword) {
                    let (from, to) = (last.text_range().end(), keyword.text_range().start());
                    if from < to {
                        votes.some(
                            "ij_java_keep_annotations_in_one_line",
                            !text[from.into()..to.into()].contains('\n'),
                        );
                    }
                }
            }
            _ => {}
        }
        for token in node.children_with_tokens().filter_map(|e| e.into_token()) {
            if token.kind() == SyntaxKind::LINE_COMMENT {
                let at = usize::from(token.text_range().start());
                if begins_line(at) && node.kind() != SyntaxKind::COMPILATION_UNIT {
                    votes.some("ij_java_keep_first_column_comment", indent(at) == 0);
                }
            }
            look_at_spaces(&node, &token, votes);
        }
    }
}

/// Where the code of a node starts, after its documentation.
fn first_token_at(node: &SyntaxNode) -> syntax::TextSize {
    let mut tokens = node
        .descendants_with_tokens()
        .filter_map(|e| e.into_token());
    tokens
        .find(|t| !t.kind().is_trivia())
        .map_or(node.text_range().start(), |t| t.text_range().start())
}

/// The first token on the line after the one a statement starts on, if the statement only goes
/// on there: nothing is opened that has an indentation of its own.
fn second_line(node: &SyntaxNode, text: &str, start: usize) -> Option<usize> {
    let end = start + text[start..usize::from(node.text_range().end())].find('\n')?;
    let first_line = text[start..end].trim_end();
    if first_line.ends_with(['{', '}', '>', ':', ';']) || first_line.contains("//") {
        return None;
    }
    // A method's annotations are lines of their own.
    if node.kind() == SyntaxKind::METHOD_DECL && !first_line.ends_with(['(', ',']) {
        return None;
    }
    let rest = &text[end..];
    let second = end + (rest.len() - rest.trim_start().len());
    let is_code = second < usize::from(node.text_range().end())
        && !text[second..].starts_with(['/', '*', '"', '{', '}', ')']);
    is_code.then_some(second)
}

fn look_at_spaces(node: &SyntaxNode, token: &SyntaxToken, votes: &mut Votes) {
    let is_blank =
        |t: Option<syntax::SyntaxElement>| t.is_some_and(|t| t.kind() == SyntaxKind::WHITESPACE);
    match token.kind() {
        SyntaxKind::L_PAREN => {
            let key = match node.kind() {
                SyntaxKind::IF_STMT => "ij_java_space_before_if_parentheses",
                SyntaxKind::FOR_STMT | SyntaxKind::FOREACH_STMT => {
                    "ij_java_space_before_for_parentheses"
                }
                SyntaxKind::WHILE_STMT => "ij_java_space_before_while_parentheses",
                SyntaxKind::SWITCH_STMT => "ij_java_space_before_switch_parentheses",
                SyntaxKind::CATCH_CLAUSE => "ij_java_space_before_catch_parentheses",
                SyntaxKind::SYNCHRONIZED_STMT => "ij_java_space_before_synchronized_parentheses",
                _ => return,
            };
            votes.add(key, is_blank(token.prev_sibling_or_token()));
            let within = match node.kind() {
                SyntaxKind::IF_STMT => "ij_java_space_within_if_parentheses",
                SyntaxKind::FOR_STMT | SyntaxKind::FOREACH_STMT => {
                    "ij_java_space_within_for_parentheses"
                }
                SyntaxKind::WHILE_STMT => "ij_java_space_within_while_parentheses",
                _ => return,
            };
            votes.add(within, is_blank(token.next_sibling_or_token()));
        }
        SyntaxKind::R_PAREN if node.kind() == SyntaxKind::CAST_EXPR => votes.add(
            "ij_java_space_after_type_cast",
            is_blank(token.next_sibling_or_token()),
        ),
        SyntaxKind::COLON if node.kind() == SyntaxKind::FOREACH_STMT => votes.add(
            "ij_java_space_before_colon_in_foreach",
            is_blank(token.prev_sibling_or_token()),
        ),
        _ => {}
    }
}

/// The imports of a file as they stand.
struct ImportBlock {
    /// Name, whether it is static, and the text of each.
    imports: Vec<(String, bool, String)>,
    text: String,
    /// The first two parts of the file's own package.
    own: Option<String>,
}

impl ImportBlock {
    fn of(unit: &ast::CompilationUnit, text: &str) -> Option<ImportBlock> {
        let nodes: Vec<ast::ImportDecl> = unit.imports().collect();
        let range = nodes
            .first()?
            .syntax()
            .text_range()
            .cover(nodes.last()?.syntax().text_range());
        let block = text[range].replace("\r\n", "\n");
        // Comments between them have an order of their own.
        if nodes.len() < 3 || block.contains("//") || block.contains("/*") {
            return None;
        }
        let imports = nodes
            .iter()
            .map(|node| {
                let own = node.syntax().text().to_string();
                let name = own
                    .trim()
                    .strip_prefix("import")?
                    .trim()
                    .trim_end_matches(';');
                let (name, is_static) = match name.strip_prefix("static ") {
                    Some(name) => (name, true),
                    None => (name, false),
                };
                Some((name.trim().to_owned(), is_static, own))
            })
            .collect::<Option<_>>()?;
        let package = unit.package().and_then(|p| p.name()).map(|n| n.text());
        let own = package.map(|p| p.split('.').take(2).collect::<Vec<_>>().join("."));
        Some(ImportBlock {
            imports,
            text: block,
            own,
        })
    }
}

/// The layout that leaves the most files as they are.
fn import_layout(files: &[ImportBlock]) -> Option<String> {
    if files.len() < 3 {
        return None;
    }
    let mut owners: BTreeMap<&str, usize> = BTreeMap::new();
    for own in files.iter().filter_map(|f| f.own.as_deref()) {
        *owners.entry(own).or_default() += 1;
    }
    let own = owners
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(own, _)| own);
    // What follows what in a file, with or without a blank line between.
    let steps = |text: &str| -> Vec<String> {
        let lines: Vec<&str> = text.lines().collect();
        let filled: Vec<usize> = (0..lines.len())
            .filter(|&i| !lines[i].trim().is_empty())
            .collect();
        let pairs = filled.windows(2);
        pairs
            .map(|w| format!("{} {} {}", lines[w[0]], w[1] - w[0] > 1, lines[w[1]]))
            .collect()
    };
    let written: Vec<Vec<String>> = files.iter().map(|file| steps(&file.text)).collect();
    // How many percent of it stay, summed over the files.
    let kept = |layout: &str| {
        let layout = ImportLayout::parse(layout)?;
        let same = files.iter().zip(&written).map(|(file, written)| {
            let arranged = steps(&layout.arrange(Vec::new(), file.imports.clone()));
            let same = written
                .iter()
                .filter(|step| arranged.contains(step))
                .count();
            match written.len() {
                0 => 100,
                all => same * 100 / all,
            }
        });
        Some(same.sum::<usize>())
    };
    let usual = kept("*,|,$*")?;
    let mut best = (usual, None);
    for layout in candidates(own) {
        let count = kept(&layout).unwrap_or(0);
        if count > best.0 {
            best = (count, Some(layout));
        }
    }
    let (count, layout) = best;
    // Nobody keeps to an order that explains this little.
    layout.filter(|_| count >= files.len() * 50)
}

/// Orders in use: IntelliJ's, Eclipse's, Spring's, Google's, and those with the own packages apart.
fn candidates(own: Option<&str>) -> Vec<String> {
    let own = own.map(|own| format!("{own}.**"));
    let java = "java.**";
    let javax = "javax.**,jakarta.**";
    let mut orders: Vec<Vec<&str>> = vec![
        vec!["*"],
        vec!["*", javax, java],
        vec!["*", java, javax],
        vec!["*", "jakarta.**,javax.**,java.**"],
        vec![java, "*"],
        vec![java, javax, "*"],
        vec![javax, java, "*"],
        vec!["*", java],
        vec![java, javax, "org.**", "com.**", "*"],
        vec![java, javax, "com.**", "org.**", "*"],
        vec!["com.**", "*", java, javax],
        vec!["com.**", "org.**", "*", java, javax],
    ];
    if let Some(own) = own.as_deref() {
        orders.extend([
            vec![java, javax, "*", own],
            vec![java, "*", own],
            vec![java, javax, own, "*"],
            vec![own, "*", java, javax],
            vec![own, "*"],
            vec!["*", own],
            vec!["*", own, java, javax],
            vec!["*", java, javax, own],
            vec!["*", java, own],
            vec![own, java, javax, "*"],
            vec![own, java, "*"],
        ]);
    }
    let mut layouts = Vec::new();
    for order in &orders {
        let mut joined = vec![order.join(",|,"), order.join(",")];
        joined.push(
            order
                .join(",|,")
                .replace("java.**,|,javax", "java.**,javax"),
        );
        joined.push(joined[0].replace("jakarta.**,|,java.**", "jakarta.**,java.**"));
        joined.dedup();
        for order in joined {
            layouts.extend([
                format!("{order},|,$*"),
                format!("$*,|,{order}"),
                format!("{order},$*"),
                format!("$*,{order}"),
            ]);
        }
    }
    layouts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(text: &str) -> ImportBlock {
        let unit = ast::CompilationUnit::parse(&format!("package org.acme.a;\n\n{text}\n")).tree();
        let text = unit.syntax().text().to_string();
        ImportBlock::of(&unit, &text).unwrap()
    }

    #[test]
    fn the_layout_is_the_one_most_files_have() {
        let one = "import static org.junit.Assert.assertTrue;\n\nimport java.io.File;\nimport java.util.List;\n\nimport org.acme.b.C;";
        let two = "import java.io.File;\nimport java.util.List;\n\nimport org.acme.b.C;\nimport org.junit.Test;";
        let files = [block(one), block(two), block(two)];
        let layout = import_layout(&files).unwrap();
        let layout = ImportLayout::parse(&layout).unwrap();
        for text in [one, two] {
            let file = block(text);
            assert_eq!(layout.arrange(Vec::new(), file.imports), text);
        }
        let usual = "import java.io.File;\nimport org.acme.b.C;\n\nimport static org.junit.Assert.assertTrue;";
        assert_eq!(
            import_layout(&[block(usual), block(usual), block(usual)]),
            None
        );
    }

    #[test]
    fn a_style_is_what_most_places_agree_on() {
        let text = "class A {\n    void f(int a) {\n        switch(a) {\n        case 1:\n            break;\n        }\n        g(a)\n          .h();\n        if(a == 1) return;\n    }\n\n    int x() { return 1; }\n}\n";
        let mut votes = Votes::default();
        let root = ast::CompilationUnit::parse(text).syntax_node();
        for _ in 0..3 {
            look_at(&root, text, &mut votes);
        }
        let result = votes.result();
        for (key, value) in [
            ("ij_java_indent_case_from_switch", "false"),
            ("ij_java_continuation_indent_size", "2"),
            ("ij_java_space_before_if_parentheses", "false"),
            ("ij_java_keep_simple_methods_in_one_line", "true"),
        ] {
            assert!(
                result.contains(&(key.to_owned(), value.to_owned())),
                "{key}: {result:?}"
            );
        }
        let split = "ij_java_keep_multiple_expressions_in_one_line";
        assert!(result.iter().all(|(key, _)| key != split));
    }
}
