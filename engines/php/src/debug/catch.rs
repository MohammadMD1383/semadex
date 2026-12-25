//! Which `try` blocks catch what is thrown on a line. Xdebug says only that something was thrown.

use std::borrow::Cow;

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_names::ResolvedNames;
use mago_names::resolver::NameResolver;
use mago_span::HasSpan;
use mago_syntax::cst::*;
use mago_syntax::parser::parse_file;
use mago_syntax::walker::MutWalker;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Body {
    File,
    Function,
    Closure,
}

/// The first and last line, from 1.
type Lines = (usize, usize);

/// The `try` blocks of a file.
#[derive(Default)]
pub struct Tries {
    functions: Vec<(Lines, Body)>,
    /// The function a block is in, its lines, and the classes it catches.
    blocks: Vec<(Option<usize>, Lines, Vec<String>)>,
}

impl Tries {
    pub fn of(source: &str) -> Self {
        let arena = LocalArena::new();
        let file = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(source.as_bytes().to_vec()));
        let program = parse_file(&arena, &file);
        let names = NameResolver::new(&arena).resolve(program);
        let starts = std::iter::once(0).chain(source.match_indices('\n').map(|(i, _)| i + 1)).collect();
        let mut finder = Finder { names: &names, starts, inside: Vec::new(), found: Self::default() };
        finder.walk_program(program, &mut ());
        finder.found
    }

    /// The classes caught around a line of a function's own code.
    pub fn around(&self, line: usize, body: Body) -> impl Iterator<Item = &str> {
        let holds = move |l: &Lines| l.0 <= line && line <= l.1;
        // Of those that hold the line, the one that begins last is the innermost.
        let function = self.functions.iter().rposition(|(l, b)| *b == body && holds(l));
        let blocks = self.blocks.iter().filter(move |(f, l, _)| *f == function && holds(l));
        blocks.flat_map(|(_, _, names)| names).map(String::as_str)
    }
}

struct Finder<'a, 'arena> {
    names: &'a ResolvedNames<'arena>,
    starts: Vec<usize>,
    inside: Vec<usize>,
    found: Tries,
}

impl Finder<'_, '_> {
    fn lines(&self, node: &impl HasSpan) -> Lines {
        let span = node.span();
        let line = |offset: u32| self.starts.partition_point(|s| *s <= offset as usize);
        (line(span.start.offset), line(span.end.offset.saturating_sub(1)))
    }

    fn enter(&mut self, node: &impl HasSpan, body: Body) {
        self.inside.push(self.found.functions.len());
        let lines = self.lines(node);
        self.found.functions.push((lines, body));
    }

    fn classes(&self, hint: &Hint<'_>, out: &mut Vec<String>) {
        match hint {
            Hint::Identifier(name) => out.push(String::from_utf8_lossy(self.names.get(name)).into_owned()),
            Hint::Parenthesized(p) => self.classes(p.hint, out),
            Hint::Union(u) => {
                self.classes(u.left, out);
                self.classes(u.right, out);
            }
            _ => {}
        }
    }
}

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Finder<'_, 'arena> {
    fn walk_in_try(&mut self, t: &'ast Try<'arena>, _: &mut ()) {
        let mut names = Vec::new();
        for c in t.catch_clauses.iter() {
            self.classes(&c.hint, &mut names);
        }
        let lines = self.lines(&t.block);
        self.found.blocks.push((self.inside.last().copied(), lines, names));
    }

    fn walk_in_function(&mut self, f: &'ast Function<'arena>, _: &mut ()) {
        self.enter(f, Body::Function);
    }
    fn walk_out_function(&mut self, _: &'ast Function<'arena>, _: &mut ()) {
        self.inside.pop();
    }
    fn walk_in_method(&mut self, m: &'ast Method<'arena>, _: &mut ()) {
        self.enter(m, Body::Function);
    }
    fn walk_out_method(&mut self, _: &'ast Method<'arena>, _: &mut ()) {
        self.inside.pop();
    }
    fn walk_in_property_hook(&mut self, h: &'ast PropertyHook<'arena>, _: &mut ()) {
        self.enter(h, Body::Function);
    }
    fn walk_out_property_hook(&mut self, _: &'ast PropertyHook<'arena>, _: &mut ()) {
        self.inside.pop();
    }
    fn walk_in_closure(&mut self, c: &'ast Closure<'arena>, _: &mut ()) {
        self.enter(c, Body::Closure);
    }
    fn walk_out_closure(&mut self, _: &'ast Closure<'arena>, _: &mut ()) {
        self.inside.pop();
    }
    fn walk_in_arrow_function(&mut self, f: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.enter(f, Body::Closure);
    }
    fn walk_out_arrow_function(&mut self, _: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.inside.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_try_belongs_to_the_function_it_is_in() {
        let t = Tries::of(
            "<?php
namespace App;
use Lib\\Broken;
function a() {
    try {
        b(fn() => c());
        $f = function () {
            c();
        };
    } catch (Broken | \\TypeError $e) {
        d();
    } finally {
        d();
    }
}
try { a(); } catch (Mine) {}
",
        );
        let at = |line, body| t.around(line, body).collect::<Vec<_>>();
        assert_eq!(at(6, Body::Function), ["Lib\\Broken", "TypeError"]);
        assert_eq!(at(8, Body::Function), ["Lib\\Broken", "TypeError"]);
        assert!(at(6, Body::Closure).is_empty());
        assert!(at(8, Body::Closure).is_empty());
        assert!(at(11, Body::Function).is_empty());
        assert!(at(13, Body::Function).is_empty());
        assert_eq!(at(16, Body::File), ["App\\Mine"]);
    }
}
