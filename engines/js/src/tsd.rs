//! Tests of types for `tsd` and its relatives: what stands in `expectError(..)` is wrong on purpose.

use crate::{compat, text};
use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{CallExpression, Expression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use serde_json::Value;
use std::path::Path;

#[derive(Default)]
struct Expected(Vec<Span>);

impl<'a> Visit<'a> for Expected {
    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        if matches!(&c.callee, Expression::Identifier(i) if i.name == "expectError") {
            self.0.push(c.span);
        } else {
            walk::walk_call_expression(self, c);
        }
    }
}

pub fn leave_out_expected(file: &Path, source: Option<String>, problems: &mut Vec<Value>) {
    let Some(source) = source.filter(|s| s.contains("expectError") && (file.to_string_lossy().contains("test-d") || ["'tsd'", "\"tsd\"", "'tsd-lite'", "\"tsd-lite\""].iter().any(|n| s.contains(n)))) else { return };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &source, SourceType::from_path(file).unwrap_or_else(|_| SourceType::ts())).parse();
    let mut expected = Expected::default();
    expected.visit_program(&parsed.program);
    problems.retain(|d| {
        let at = text::offset(&source, &d["range"]["start"]);
        !expected.0.iter().any(|s| (s.start as usize..s.end as usize).contains(&at))
    });
}

/// The code that begins at an offset, as far as it goes.
struct From(usize, usize);

impl<'a> Visit<'a> for From {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        let span = kind.span();
        if span.start as usize == self.0 && !matches!(kind, AstKind::Program(_)) {
            self.1 = self.1.max(span.end as usize);
        }
    }
}

/// `// @ts-expect-error` is about the next line. That a call fits no overload was said at its start
/// before TypeScript 7, which says it at the argument, maybe lines below.
pub fn join_expected_calls(file: &Path, source: Option<String>, problems: &mut Vec<Value>) {
    let has = |code: i64| problems.iter().any(|d| d["code"] == code);
    if !has(2578) || !has(2769) || compat::version(file).is_none_or(|v| v >= 7) {
        return;
    }
    let Some(source) = source else { return };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &source, SourceType::from_path(file).unwrap_or_else(|_| SourceType::ts())).parse();
    let start = |d: &Value| text::offset(&source, &d["range"]["start"]);
    let mut gone = Vec::new();
    for (i, unused) in problems.iter().enumerate().filter(|(_, d)| d["code"] == 2578) {
        // Other comments may stand between.
        let mut at = start(unused);
        at += source[at..].find('\n').unwrap_or(source.len() - at);
        while let Some(l) = source[at..].strip_prefix('\n').and_then(|s| s.split_inclusive('\n').next()).filter(|l| l.trim().is_empty() || l.trim_start().starts_with("//")) {
            at += l.trim_end_matches('\n').len() + 1;
        }
        at += source[at..].len() - source[at..].trim_start().len();
        let mut code = From(at, at);
        code.visit_program(&parsed.program);
        let calls: Vec<usize> = problems.iter().enumerate().filter(|(_, d)| d["code"] == 2769 && (code.0..code.1).contains(&start(d))).map(|(i, _)| i).collect();
        if !calls.is_empty() {
            gone.push(i);
            gone.extend(calls);
        }
    }
    let mut i = 0..;
    problems.retain(|_| !gone.contains(&i.next().unwrap_or(0)));
}
