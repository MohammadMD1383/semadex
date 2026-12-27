//! Checks whether a location in a JavaScript or TypeScript file is enclosed by a `try/catch`
//! (or, for promise rejections, a `.catch` / two-argument `.then` handler) within the same
//! function scope. Used to tell real user catches from Node's internal ES module loader.

use oxc_allocator::Allocator;
use oxc_ast::ast::{ArrowFunctionExpression, CallExpression, Function, MemberExpression, StaticBlock, TryStatement};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::scope::ScopeFlags;
use std::path::Path;

/// Whether the 0-based `(line, col)` (UTF-16 column) in `path` is handled by a `try/catch`
/// (or `.catch(...)` / `.then(_, ...)` when `check_promise` is true) in its own function scope.
pub fn is_caught(path: &Path, line: u32, col: u32, check_promise: bool) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    is_caught_in_text(path, &text, line, col, check_promise)
}

pub fn is_caught_in_text(path: &Path, text: &str, line: u32, col: u32, check_promise: bool) -> bool {
    let Some(offset) = byte_offset(text, line, col) else { return false };
    let allocator = Allocator::default();
    let kind = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs()).with_unambiguous(true);
    let parsed = Parser::new(&allocator, text, kind).parse();
    let mut visitor = Caught { offset, check_promise, caught: false };
    visitor.visit_program(&parsed.program);
    visitor.caught
}

fn contains(span: Span, offset: u32) -> bool {
    span.start <= offset && offset < span.end
}

fn byte_offset(text: &str, line: u32, col: u32) -> Option<u32> {
    let mut at = 0usize;
    for _ in 0..line {
        let nl = text[at..].find('\n')?;
        at += nl + 1;
    }
    let rest = text[at..].split('\n').next().unwrap_or("");
    let mut units = 0u32;
    for (i, c) in rest.char_indices() {
        if units >= col {
            return u32::try_from(at + i).ok();
        }
        units += c.len_utf16() as u32;
    }
    u32::try_from(at + rest.len()).ok()
}

struct Caught {
    offset: u32,
    check_promise: bool,
    caught: bool,
}

impl<'a> Visit<'a> for Caught {
    fn visit_function(&mut self, f: &Function<'a>, flags: ScopeFlags) {
        if !contains(f.span, self.offset) {
            return;
        }
        self.caught = false;
        walk::walk_function(self, f, flags);
    }

    fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
        if !contains(f.span, self.offset) {
            return;
        }
        self.caught = false;
        walk::walk_arrow_function_expression(self, f);
    }

    fn visit_static_block(&mut self, b: &StaticBlock<'a>) {
        if !contains(b.span, self.offset) {
            return;
        }
        self.caught = false;
        walk::walk_static_block(self, b);
    }

    fn visit_try_statement(&mut self, s: &TryStatement<'a>) {
        if !contains(s.span, self.offset) {
            return;
        }
        if s.handler.is_some() && contains(s.block.span, self.offset) {
            self.caught = true;
        }
        walk::walk_try_statement(self, s);
    }

    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        if !contains(c.span, self.offset) {
            return;
        }
        if self.check_promise
            && let Some(MemberExpression::StaticMemberExpression(m)) = c.callee.as_member_expression()
            && ((m.property.name == "catch" && !c.arguments.is_empty()) || (m.property.name == "then" && c.arguments.len() >= 2))
            && contains(m.object.span(), self.offset)
        {
            self.caught = true;
        }
        walk::walk_call_expression(self, c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(code: &str, needle: &str, check_promise: bool) -> bool {
        let byte = code.rfind(needle).expect("needle");
        let before = &code[..byte];
        let line = before.matches('\n').count() as u32;
        let col = before.rsplit('\n').next().unwrap_or("").encode_utf16().count() as u32;
        is_caught_in_text(Path::new("p.mts"), code, line, col, check_promise)
    }

    #[test]
    fn distinguishes_caught_from_uncaught_places() {
        assert!(!at("function main() {\n  const d = new Map()\n  console.log(d.get('z').length)\n}\nmain()\n", ".length", false));
        assert!(at("function main() {\n  try {\n    boom()\n  } catch (e) {}\n}\n", "boom", false));
        assert!(!at("function main() {\n  try {\n    boom()\n  } finally { cleanup() }\n}\n", "boom", false));
        assert!(!at("function main() {\n  try {\n    boom()\n  } catch (e) {\n    throw e\n  }\n}\n", "throw e", false));
        assert!(at("function main() {\n  try {\n    try { boom() } catch (e) { throw e }\n  } catch (outer) {}\n}\n", "throw e", false));
        assert!(!at("try {\n  const fn = () => { boom() }\n} catch (e) {}\n", "boom", false));
        assert!(at("async function f() {}\nf().catch(() => {})\n", "f()", true));
        assert!(at("async function f() {}\nf().then(x => x).catch(() => {})\n", "f()", true));
        assert!(at("async function f() {}\nf().then(x => x, () => {})\n", "f()", true));
        assert!(!at("async function f() {}\nf().then(x => x)\n", "f()", true));
        assert!(!at("async function f() {}\nf().catch(() => {})\n", "f()", false));
    }
}
