//! Tests of types for `tsd` and its relatives: what stands in `expectError(..)` is wrong on purpose.

use crate::text;
use oxc_allocator::Allocator;
use oxc_ast::ast::{CallExpression, Expression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{SourceType, Span};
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
