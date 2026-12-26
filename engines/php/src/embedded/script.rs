//! JavaScript in `<script>`, in attributes such as `onclick`, and in heredocs.

use super::{BRANCH, Mistake, PRINTED, Piece, mistake};
use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use tower_lsp_server::gen_lsp_types::DiagnosticSeverity as Severity;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Script,
    Module,
    /// A heredoc, which can be for any of the others.
    Any,
    /// The value of `onclick` and the like, which is the body of a function.
    Handler,
}

/// The first mistake that the browser would stop at.
pub fn check(p: &Piece, kind: Kind) -> Option<Mistake> {
    // Code that only comes in some cases can't be put together.
    if p.has(BRANCH) {
        return None;
    }
    let fills: [(&[u8], u8); 5] = [(b"a", b'a'), (b" ", b' '), (b"1", b'1'), (b"{}", b' '), (b"a;", b' ')];
    let found = p.certain(&fills, |code| {
        let code = code.replace("<!--", "//--").replace("<![CDATA[", "         ").replace("]]>", "   ");
        let arena = Allocator::default();
        let source = match kind {
            Kind::Module => SourceType::mjs(),
            Kind::Any => SourceType::unambiguous(),
            _ => SourceType::script(),
        };
        let options = ParseOptions { allow_return_outside_function: matches!(kind, Kind::Handler | Kind::Any), ..ParseOptions::default() };
        let parsed = Parser::new(&arena, &code, source).with_options(options).parse();
        let first = parsed.diagnostics.first()?;
        let (at, length) = first.labels.first().map_or((0, 0), |l| (l.offset() as usize, l.len() as usize));
        Some((at, length, format!("JavaScript: {}", first.message)))
    })?;
    // Without PHP in it the browser reads just this.
    Some(mistake(found, if p.has(PRINTED) { Severity::Warning } else { Severity::Error }))
}
