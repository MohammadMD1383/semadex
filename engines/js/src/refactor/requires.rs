//! Move declarations between CommonJS files, those with `require` and `module.exports`.
//!
//! Unlike `import`, `require` gives what the other file has exported so far. So the two files must
//! never need each other: where they would, nothing is moved.

use super::moving::{self, Style, has_package, moved_specifier, normal, package, specifier};
use super::{Edit, Refactoring, Refusal};
use crate::{Answer, Engine, failure, text};
use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType, Span};
use serde_json::{Value, json};
use std::ops::Range;
use std::path::{Path, PathBuf};

/// A name that `require` gives: all of a module, or `b` as `c` from `{ b: c }`.
pub struct Bound {
    pub symbol: SymbolId,
    pub local: String,
    pub imported: Option<String>,
}

impl Bound {
    fn write(&self) -> String {
        match &self.imported {
            Some(i) if *i != self.local => format!("{i}: {}", self.local),
            _ => self.local.clone(),
        }
    }
}

fn pattern(names: &[&Bound]) -> String {
    format!("{{ {} }}", names.iter().map(|b| b.write()).collect::<Vec<_>>().join(", "))
}

/// `const { a } = require('./b')`, with what follows the call, as in `require('./b').c`.
pub struct Require {
    pub keyword: &'static str,
    pub module: String,
    pub module_at: Range<usize>,
    pub value_at: Range<usize>,
    /// The statement, if it declares nothing else.
    pub alone: bool,
    /// `{ a, b }` without defaults, `...rest` and patterns inside.
    pub simple: bool,
    pub whole: bool,
    pub names: Vec<Bound>,
    pub pattern_at: Range<usize>,
}

/// `exports.a = b`, or `a: b` in `module.exports = { ... }`.
pub struct Export {
    pub name: String,
    /// The top-level name it gives, if it is just one.
    pub of: Option<SymbolId>,
    /// Its place in the object.
    pub entry: Option<usize>,
}

pub struct Top {
    pub at: Range<usize>,
    pub declares: Vec<(SymbolId, String)>,
    pub requires: Vec<Require>,
    pub exports: Vec<Export>,
    /// `Shop.prototype.open = ...` belongs to `Shop`.
    pub adds_to: Option<SymbolId>,
}

/// A CommonJS file.
pub struct Module<'a> {
    pub text: &'a str,
    pub path: &'a Path,
    pub semantic: Semantic<'a>,
    pub top: Vec<Top>,
    /// The `{ ... }` of `module.exports = { ... }`, and what is in it.
    pub object: Option<Range<usize>>,
    pub entries: Vec<Range<usize>>,
    /// It exports one thing, or in another way than those known here.
    pub odd: Option<String>,
    /// `exports.a = ...`, as the file writes `exports`.
    pub each: Option<&'static str>,
    pub prologue: Vec<String>,
}

pub fn value<'b>(s: &'b StringLiteral) -> &'b str {
    s.value.as_str().unwrap_or("")
}

pub fn range(s: Span) -> Range<usize> {
    s.start as usize..s.end as usize
}

/// `exports` or `module.exports`.
pub fn is_exports(e: &Expression) -> Option<&'static str> {
    match e {
        Expression::Identifier(i) if i.name == "exports" => Some("exports"),
        Expression::StaticMemberExpression(m) if m.property.name == "exports" && matches!(&m.object, Expression::Identifier(i) if i.name == "module") => Some("module.exports"),
        _ => None,
    }
}

/// The call in `require('./a')`, `require('./a').b` and `require('debug')('app')`.
fn required<'b>(e: &'b Expression<'b>) -> Option<&'b StringLiteral<'b>> {
    match e {
        Expression::CallExpression(c) => match (&c.callee, c.arguments.as_slice()) {
            (Expression::Identifier(f), [Argument::StringLiteral(s)]) if f.name == "require" => Some(s),
            // Another logger of the same name is as good. Other calls may make things that must be one.
            (f @ Expression::CallExpression(_), [Argument::StringLiteral(_)]) => required(f).filter(|s| s.value == "debug"),
            _ => None,
        },
        Expression::StaticMemberExpression(m) => required(&m.object),
        _ => None,
    }
}

fn leftmost<'b>(mut e: &'b Expression<'b>) -> &'b Expression<'b> {
    loop {
        e = match e {
            Expression::StaticMemberExpression(m) => &m.object,
            Expression::ComputedMemberExpression(m) => &m.object,
            e => return e,
        }
    }
}

impl<'a> Module<'a> {
    pub fn read(allocator: &'a Allocator, path: &'a Path, text: &'a str) -> Option<Module<'a>> {
        let kind = if crate::flow::is_translated(text) {
            SourceType::tsx()
        } else {
            let k = SourceType::from_path(path).unwrap_or_default();
            if k.is_typescript() { k } else { k.with_jsx(true).with_module(false).with_commonjs(true) }
        };
        let parsed = Parser::new(allocator, text, kind).parse();
        if parsed.fatal_error {
            return None;
        }
        let program: &'a Program<'a> = allocator.alloc(parsed.program);
        let semantic = SemanticBuilder::new().with_build_nodes(true).build(program).semantic;
        let mut m = Module { text, path, semantic, top: Vec::new(), object: None, entries: Vec::new(), odd: None, each: None, prologue: Vec::new() };
        m.prologue = program.directives.iter().map(|d| text[range(d.span)].to_owned()).collect();
        for s in &program.body {
            m.add(s);
        }
        // `var app = exports = module.exports = {}`, or one in an `if`.
        let whole = m.semantic.nodes().iter().filter(|n| match n.kind() {
            AstKind::AssignmentExpression(a) => match &a.left {
                AssignmentTarget::AssignmentTargetIdentifier(i) => i.name == "exports",
                AssignmentTarget::StaticMemberExpression(e) => e.property.name == "exports" && matches!(&e.object, Expression::Identifier(i) if i.name == "module"),
                _ => false,
            },
            _ => false,
        });
        if whole.count() > usize::from(m.object.is_some()) && m.odd.is_none() {
            m.odd = Some("it sets `module.exports` in a way of its own".into());
        }
        Some(m)
    }

    fn symbol_of(&self, i: &IdentifierReference) -> Option<SymbolId> {
        let s = self.semantic.scoping().get_reference(i.reference_id.get()?).symbol_id()?;
        let scoping = self.semantic.scoping();
        (scoping.symbol_scope_id(s) == scoping.root_scope_id()).then_some(s)
    }

    fn add(&mut self, s: &'a Statement<'a>) {
        let mut top = Top { at: range(s.span()), declares: Vec::new(), requires: Vec::new(), exports: Vec::new(), adds_to: None };
        match s {
            Statement::FunctionDeclaration(f) => top.declares.extend(f.id.as_ref().map(|i| (i.symbol_id(), i.name.to_string()))),
            Statement::ClassDeclaration(c) => top.declares.extend(c.id.as_ref().map(|i| (i.symbol_id(), i.name.to_string()))),
            Statement::VariableDeclaration(v) => {
                for d in &v.declarations {
                    match d.init.as_ref().and_then(|i| required(i)) {
                        Some(module) => top.requires.push(self.require(v, d, module)),
                        None => top.declares.extend(d.id.get_binding_identifiers().iter().map(|i| (i.symbol_id(), i.name.to_string()))),
                    }
                }
            }
            Statement::ExpressionStatement(e) => match &e.expression {
                Expression::AssignmentExpression(a) if a.operator == AssignmentOperator::Assign => self.assigned(a, &mut top),
                _ => {}
            },
            _ => {}
        }
        self.top.push(top);
    }

    fn require(&self, v: &VariableDeclaration<'a>, d: &VariableDeclarator<'a>, module: &StringLiteral<'a>) -> Require {
        let mut names = Vec::new();
        let (mut simple, mut whole) = (true, false);
        match &d.id {
            BindingPattern::BindingIdentifier(i) => {
                whole = true;
                names.push(Bound { symbol: i.symbol_id(), local: i.name.to_string(), imported: None });
            }
            BindingPattern::ObjectPattern(o) => {
                simple = o.rest.is_none();
                for p in &o.properties {
                    match (&p.key, &p.value) {
                        (PropertyKey::StaticIdentifier(k), BindingPattern::BindingIdentifier(i)) => {
                            names.push(Bound { symbol: i.symbol_id(), local: i.name.to_string(), imported: Some(k.name.to_string()) });
                        }
                        _ => simple = false,
                    }
                }
            }
            _ => simple = false,
        }
        if !simple {
            names = d.id.get_binding_identifiers().iter().map(|i| Bound { symbol: i.symbol_id(), local: i.name.to_string(), imported: Some(i.name.to_string()) }).collect();
        }
        Require {
            keyword: v.kind.as_str(),
            module: value(module).to_owned(),
            module_at: range(module.span),
            value_at: range(d.init.as_ref().expect("it has the call").span()),
            alone: v.declarations.len() == 1,
            simple,
            whole,
            names,
            pattern_at: range(d.id.span()),
        }
    }

    fn assigned(&mut self, a: &'a AssignmentExpression<'a>, top: &mut Top) {
        let value = |m: &Self, e: &Expression<'a>| if let Expression::Identifier(i) = e { m.symbol_of(i) } else { None };
        match &a.left {
            AssignmentTarget::StaticMemberExpression(m) => {
                if let Some(how) = is_exports(&m.object) {
                    self.each = self.each.or(Some(how));
                    top.exports.push(Export { name: m.property.name.to_string(), of: value(self, &a.right), entry: None });
                } else if m.property.name == "exports" && matches!(&m.object, Expression::Identifier(i) if i.name == "module") {
                    self.exported(&a.right, top);
                } else if let Expression::Identifier(i) = leftmost(&m.object) {
                    top.adds_to = self.symbol_of(i);
                }
            }
            AssignmentTarget::AssignmentTargetIdentifier(i) if i.name == "exports" => self.odd = Some("it gives `exports` another value".into()),
            _ => {}
        }
    }

    /// What `module.exports` becomes.
    fn exported(&mut self, e: &'a Expression<'a>, top: &mut Top) {
        let Expression::ObjectExpression(o) = e else {
            self.odd = Some(match e {
                Expression::Identifier(i) => format!("`{}` is all that the file exports", i.name),
                _ => "its `module.exports` is no list of names".into(),
            });
            return;
        };
        self.object = Some(range(o.span));
        self.entries = o.properties.iter().map(|p| range(p.span())).collect();
        for (i, p) in o.properties.iter().enumerate() {
            let ObjectPropertyKind::ObjectProperty(p) = p else { continue };
            let Some(name) = p.key.static_name() else { continue };
            let of = if let Expression::Identifier(v) = &p.value { self.symbol_of(v) } else { None };
            top.exports.push(Export { name: name.as_str().unwrap_or("").to_owned(), of, entry: Some(i) });
        }
    }

    /// Takes entries out of the object, each with its comma.
    fn without(&self, gone: &[usize]) -> Vec<Edit> {
        let Some(o) = &self.object else { return Vec::new() };
        let all = &self.entries;
        let mut out = Vec::new();
        let mut i = 0;
        while i < all.len() {
            let from = i;
            while gone.contains(&i) {
                i += 1;
            }
            if i > from {
                let at = match (from.checked_sub(1), all.get(i)) {
                    (_, Some(next)) => all[from].start..next.start,
                    (Some(before), None) => all[before].end..all[i - 1].end,
                    (None, None) => o.start + 1..o.end - 1,
                };
                out.push(Edit { at, text: String::new() });
            }
            i += 1;
        }
        out
    }

    /// Where a symbol is used, and whether it gets another value there.
    pub fn uses(&self, s: SymbolId) -> Vec<(usize, bool)> {
        self.semantic.symbol_references(s).map(|r| (self.semantic.reference_span(r).start as usize, r.is_write())).collect()
    }

    /// Whether a variable gets another value after the file has loaded. Who takes it with
    /// `require` keeps the value that it had then.
    fn changes_later(&self, s: SymbolId) -> bool {
        self.semantic.symbol_references(s).filter(|r| r.is_write()).any(|r| {
            self.semantic.nodes().ancestor_kinds(r.node_id()).any(|k| matches!(k, AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)))
        })
    }

    /// Where a symbol is used outside of functions.
    fn uses_at_once(&self, s: SymbolId) -> Vec<usize> {
        let nested = |r: &&oxc_semantic::Reference| self.semantic.nodes().ancestor_kinds(r.node_id()).any(|k| matches!(k, AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)));
        self.semantic.symbol_references(s).filter(|r| !nested(r)).map(|r| self.semantic.reference_span(r).start as usize).collect()
    }

    /// From the comments above a statement, if they touch it, to its end.
    pub fn with_comments(&self, at: &Range<usize>) -> Range<usize> {
        let mut start = at.start;
        for c in self.semantic.comments().iter().rev().map(|c| range(c.span)).filter(|c| c.end <= at.start) {
            let between = &self.text[c.end..start];
            let line = self.text[..c.start].rfind('\n').map_or(0, |i| i + 1);
            if !between.trim().is_empty() || between.matches('\n').count() > 1 || !self.text[line..c.start].trim().is_empty() || self.text[c.clone()].starts_with("#!") {
                break;
            }
            start = c.start;
        }
        start..at.end
    }

    /// Takes whole lines out, with one of the empty lines around them.
    fn removal(&self, at: &Range<usize>) -> Edit {
        self.lines_out(self.with_comments(at))
    }

    pub fn lines_out(&self, at: Range<usize>) -> Edit {
        let line = self.text[..at.start].rfind('\n').map_or(0, |i| i + 1);
        let end = self.text[at.end..].find('\n').map_or(self.text.len(), |i| at.end + i + 1);
        if !self.text[line..at.start].trim().is_empty() || !self.text[at.end..end].trim().is_empty() {
            return Edit { at, text: String::new() };
        }
        if self.text[end..].trim().is_empty() {
            // The last in the file: the empty line above goes.
            return Edit { at: self.text[..line].trim_end().len()..self.text.trim_end().len(), text: String::new() };
        }
        Edit { at: line..end, text: String::new() }
    }

    pub fn line(&self, at: usize) -> usize {
        self.text[..at].matches('\n').count() + 1
    }

    fn semicolon(&self) -> &'static str {
        let ends = self.top.iter().map(|t| &self.text[t.at.clone()]).filter(|t| ["var ", "let ", "const ", "module.", "exports."].iter().any(|w| t.starts_with(w)));
        let (with, without): (Vec<&str>, Vec<&str>) = ends.partition(|t| t.ends_with(';'));
        if without.len() > with.len() { "" } else { ";" }
    }

    pub fn quoted(&self, s: &str) -> String {
        let q = if self.text.matches('"').count() > self.text.matches('\'').count() { '"' } else { '\'' };
        format!("{q}{s}{q}")
    }

    fn keyword(&self) -> &'static str {
        self.top.iter().flat_map(|t| &t.requires).map(|r| r.keyword).next().unwrap_or("const")
    }

    /// `./a` or `./a.js`, as the file writes others, seen from a file.
    fn path_from(&self, from: &Path, to: &Path) -> String {
        let mut own = self.top.iter().flat_map(|t| &t.requires).map(|r| r.module.as_str()).filter(|m| m.starts_with('.')).peekable();
        let full = own.peek().is_some() && own.all(|m| m.ends_with("js"));
        let style = if full || to.extension().is_some_and(|e| e != "js") { Style::Ts } else { Style::Bare };
        specifier(from, to, style)
    }

    fn path_to(&self, to: &Path) -> String {
        self.path_from(self.path, to)
    }

    /// `const { a, b } = require('./c');`
    fn require_line(&self, names: &[String], path: &str) -> String {
        format!("{} {{ {} }} = require({}){}", self.keyword(), names.join(", "), self.quoted(path), self.semicolon())
    }

    /// Where another `require` goes: after the last of those at the top, else before the code.
    pub fn after_requires(&self) -> (usize, bool) {
        let first = self.top.iter().take_while(|t| self.text[t.at.clone()].starts_with(['v', 'c', 'l']) && !self.text[t.at.clone()].starts_with("class"));
        match first.filter(|t| !t.requires.is_empty()).last() {
            Some(t) => (t.at.end, true),
            None => (self.top.first().map_or(self.text.trim_end().len(), |t| self.with_comments(&t.at).start), false),
        }
    }

    fn add_requires(&self, edits: &mut Vec<Edit>, lines: &str) {
        let (at, after) = self.after_requires();
        let taken = edits.iter_mut().find(|e| e.at.start < at && at <= e.at.end && e.text.is_empty());
        match taken.filter(|_| after) {
            Some(e) => {
                // In the place of the last one, which goes.
                e.at.end = at;
                e.text = lines.to_owned();
            }
            None => edits.push(Edit { at: at..at, text: if after { format!("\n{lines}") } else if self.top.is_empty() { format!("\n\n{lines}") } else { format!("{lines}\n\n") } }),
        }
    }

    pub fn has_name(&self, name: &str) -> bool {
        self.semantic.scoping().symbol_names().any(|n| n == name)
    }
}

/// Whether a relative path in a file means another.
pub fn leads_to(from: &Path, module: &str, to: &Path) -> bool {
    if !module.starts_with('.') {
        return false;
    }
    let at = normal(&from.parent().unwrap_or(from).join(module));
    let with = |x: &str| PathBuf::from(format!("{}.{x}", at.display())) == to;
    at == to || with("js") || with("cjs") || with("jsx") || at.join("index.js") == to || at.join("index.cjs") == to
}

pub fn is_commonjs(path: &Path, text: &str) -> bool {
    if !matches!(path.extension().and_then(|e| e.to_str()), Some("js" | "cjs" | "jsx")) || !["require(", "exports"].iter().any(|w| text.contains(w)) {
        return false;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, SourceType::unambiguous().with_jsx(true)).parse();
    !parsed.program.body.iter().any(|s| s.is_module_declaration())
}

/// What is to be moved.
struct Moved {
    statements: Vec<usize>,
    symbols: Vec<SymbolId>,
    /// By the name others know them under.
    names: Vec<String>,
}

fn select(m: &Module, wanted: &Range<usize>) -> Option<Result<Moved, Refusal>> {
    let own_name = |t: &Top| {
        let named = t.declares.iter().any(|(s, _)| {
            let at = range(m.semantic.scoping().symbol_span(*s));
            at.start <= wanted.start && wanted.end <= at.end
        });
        // `exports.a = function`: up to the `=`.
        named || t.exports.iter().any(|e| e.entry.is_none() && e.of.is_none()) && t.at.start <= wanted.start && wanted.end <= t.at.start + m.text[t.at.clone()].find('=').unwrap_or(0)
    };
    let mut picked: Vec<usize> = (0..m.top.len()).filter(|i| own_name(&m.top[*i])).take(1).collect();
    if picked.is_empty() && !wanted.is_empty() {
        let text = &m.text[wanted.clone()];
        let from = wanted.start + text.len() - text.trim_start().len();
        let to = wanted.start + text.trim_end().len();
        let touched: Vec<usize> = (0..m.top.len()).filter(|i| m.top[*i].at.start < to && from < m.top[*i].at.end).collect();
        let whole = |i: &usize| from <= m.top[*i].at.start && m.top[*i].at.end <= to.max(m.top[*i].at.end.saturating_sub(1)) + 1;
        if touched.iter().all(whole) {
            picked = touched;
        }
    }
    let is_one = |t: &Top| !t.declares.is_empty() || t.exports.iter().any(|e| e.entry.is_none() && e.of.is_none());
    if !picked.iter().any(|i| is_one(&m.top[*i])) {
        return None;
    }
    let symbols: Vec<SymbolId> = picked.iter().flat_map(|i| m.top[*i].declares.iter().map(|d| d.0)).collect();
    // `Shop.prototype.open = ...` comes along, and so does `exports.a = a` in a way of its own.
    for (i, t) in m.top.iter().enumerate() {
        if !picked.contains(&i) && t.adds_to.is_some_and(|s| symbols.contains(&s)) {
            picked.push(i);
        }
    }
    picked.sort_unstable();
    Some(check(m, picked, symbols))
}

fn check(m: &Module, statements: Vec<usize>, symbols: Vec<SymbolId>) -> Result<Moved, Refusal> {
    let inside = |at: usize| statements.iter().any(|i| m.top[*i].at.contains(&at));
    let scoping = m.semantic.scoping();
    let mut names = Vec::new();
    for &i in &statements {
        let t = &m.top[i];
        let line = m.line(t.at.start);
        if !t.requires.is_empty() {
            return Err(format!("line {line} loads a module; what is moved gets its own `require` by itself"));
        }
        if let Some(e) = t.exports.iter().find(|e| e.entry.is_some()) {
            return Err(format!("line {line} exports `{}` with others; select only the declarations", e.name));
        }
        if t.declares.is_empty() && t.exports.is_empty() && t.adds_to.is_none_or(|s| !symbols.contains(&s)) {
            return Err(format!("only declarations can be moved, and line {line} is none"));
        }
        names.extend(t.exports.iter().map(|e| e.name.clone()));
    }
    for &s in &symbols {
        let name = scoping.symbol_name(s);
        if scoping.symbol_redeclarations(s).iter().any(|r| !inside(r.span.start as usize)) {
            return Err(format!("`{name}` has other declarations outside the range"));
        }
        if let Some((at, _)) = m.uses(s).into_iter().find(|(at, write)| *write && !inside(*at)) {
            return Err(format!("line {} assigns `{name}`, which only works in its own file", m.line(at)));
        }
        names.push(name.to_owned());
    }
    // What means this file.
    let heads: Vec<usize> = statements.iter().filter(|i| !m.top[**i].exports.is_empty()).map(|i| m.top[*i].at.start).collect();
    for word in ["exports", "module"] {
        let used = scoping.root_unresolved_references().iter().filter(|(n, _)| n.as_str() == word).flat_map(|(_, r)| r.iter());
        for r in used {
            let at = m.semantic.reference_span(scoping.get_reference(*r)).start as usize;
            if inside(at) && !heads.contains(&at) {
                return Err(format!("it uses `{word}` in line {}, which is another one in another file", m.line(at)));
            }
        }
    }
    names.sort();
    names.dedup();
    Ok(Moved { statements, symbols, names })
}

pub fn offered(path: &Path, text: &str, wanted: &Range<usize>) -> Option<Refactoring> {
    let allocator = Allocator::default();
    let m = Module::read(&allocator, path, text)?;
    let moved = select(&m, wanted)?;
    let first = moved.as_ref().ok().and_then(|x| x.names.first().cloned()).unwrap_or_else(|| "moved".into());
    let first = moved.as_ref().ok().and_then(|x| Some(m.top[*x.statements.first()?].declares.first()?.1.clone())).unwrap_or(first);
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("js");
    let base = (0..).map(|i| if i == 0 { first.clone() } else { format!("{first}{i}") }).find(|n| !path.with_file_name(format!("{n}.{extension}")).exists())?;
    Some(Refactoring { title: "Move to another file".into(), kind: "refactor.move", id: moving::ID.into(), new_name: Some(format!("{base}.{extension}")), outcome: moved.map(|_| Vec::new()) })
}

/// Whether functions rely on being called on what the file exports: `lib.a()` is not `a()` then.
fn uses_this(m: &Module, moved: &Moved) -> bool {
    m.semantic.nodes().iter().any(|n| {
        let at = n.kind().span().start as usize;
        let here = |i: &usize| m.top[*i].at.contains(&at);
        if !matches!(n.kind(), AstKind::ThisExpression(_)) || !moved.statements.iter().any(|i| here(i) && m.top[*i].adds_to.is_none()) {
            return false;
        }
        !m.semantic.nodes().ancestor_kinds(n.id()).any(|k| matches!(k, AstKind::Class(_)))
    })
}

#[derive(Default)]
struct Importer {
    edits: Vec<Edit>,
    /// It needs the names where they were.
    keep: bool,
    /// It may put others in their place there, for a test.
    replaces: bool,
}

/// A `require` that nothing is left of. The new one takes the place of the first.
fn goes(m: &Module, at: &Range<usize>, line_at: &mut Option<Range<usize>>, edits: &mut Vec<Edit>) {
    if line_at.as_ref().is_none_or(Range::is_empty) {
        *line_at = Some(at.clone());
    } else {
        edits.push(m.lines_out(at.clone()));
    }
}

/// Changes a file that loads the old one.
fn importer(m: &Module, moved: &[String], this: bool, old: &Path, new: &Path) -> Importer {
    let mut out = Importer::default();
    let mut known: Vec<usize> = Vec::new();
    let mut needed: Vec<String> = Vec::new();
    let home = m.path == new;
    let mut line_at: Option<Range<usize>> = None;
    for t in &m.top {
        for r in t.requires.iter().filter(|r| leads_to(m.path, &r.module, old)) {
            known.push(r.module_at.start);
            let after = &m.text[r.module_at.end..r.value_at.end];
            if after.trim_start().starts_with(')') && after.trim() != ")" {
                // `require('./old').a`
                let part = after.trim().trim_start_matches(')').trim_start_matches('.');
                match (moved.iter().any(|n| n == part), home) {
                    (true, false) => out.edits.push(Edit { at: r.module_at.clone(), text: m.quoted(&m.path_to(new)) }),
                    (true, true) => out.keep = true,
                    // `require('./old').a.b`, or a call.
                    _ => out.keep |= moved.iter().any(|n| part.starts_with(n.as_str())),
                }
                continue;
            }
            if !r.simple {
                out.keep = true;
                continue;
            }
            if r.whole {
                let name = &r.names[0];
                let nodes = m.semantic.nodes();
                let mut found: Vec<(Range<usize>, String)> = Vec::new();
                let mut plain = true;
                for reference in m.semantic.symbol_references(name.symbol) {
                    let parent = nodes.parent_kind(reference.node_id());
                    let AstKind::StaticMemberExpression(e) = parent else {
                        plain = false;
                        continue;
                    };
                    let above = nodes.parent_kind(nodes.parent_id(reference.node_id()));
                    let written = matches!(above, AstKind::AssignmentExpression(a) if a.left.span() == e.span) || matches!(above, AstKind::UpdateExpression(_));
                    plain &= !written;
                    found.push((range(e.span), e.property.name.to_string()));
                }
                out.replaces |= !plain;
                let ours: Vec<&(Range<usize>, String)> = found.iter().filter(|(_, n)| moved.contains(n)).collect();
                if !plain || this && !ours.is_empty() || home && !ours.is_empty() || ours.iter().any(|(_, n)| m.has_name(n)) {
                    out.keep = true;
                    continue;
                }
                if ours.is_empty() {
                    continue;
                }
                for (at, n) in &ours {
                    out.edits.push(Edit { at: at.clone(), text: n.clone() });
                    if !needed.contains(n) {
                        needed.push(n.clone());
                    }
                }
                if ours.len() == found.len() && r.alone {
                    goes(m, &t.at, &mut line_at, &mut out.edits);
                } else {
                    line_at = line_at.or(Some(t.at.end..t.at.end));
                }
                continue;
            }
            let (ours, rest): (Vec<&Bound>, Vec<&Bound>) = r.names.iter().partition(|b| b.imported.as_ref().is_some_and(|n| moved.contains(n)));
            if ours.is_empty() {
                continue;
            }
            if home {
                if ours.iter().any(|b| b.imported.as_deref() != Some(b.local.as_str())) || rest.is_empty() && !r.alone {
                    out.keep = true;
                    continue;
                }
            } else {
                needed.extend(ours.iter().map(|b| b.write()));
            }
            if rest.is_empty() && r.alone {
                if home {
                    out.edits.push(m.lines_out(t.at.clone()));
                } else {
                    goes(m, &t.at, &mut line_at, &mut out.edits);
                }
            } else if rest.is_empty() {
                // One of several declarations in a statement: only its path changes.
                needed.truncate(needed.len() - ours.len());
                out.edits.push(Edit { at: r.module_at.clone(), text: m.quoted(&m.path_to(new)) });
            } else {
                out.edits.push(Edit { at: r.pattern_at.clone(), text: pattern(&rest) });
                line_at = line_at.or(Some(t.at.end..t.at.end));
            }
        }
    }
    if let Some(at) = line_at.filter(|_| !needed.is_empty()) {
        // Joined with a `require` of the same file, so that all load in the order they had.
        let there = m.top.iter().find_map(|t| Some((t, t.requires.iter().find(|r| r.simple && !r.whole && !r.names.is_empty() && leads_to(m.path, &r.module, new))?)));
        let near = |t: &Top| m.top.iter().filter(|b| b.at.start >= at.start && b.at.end <= t.at.start).all(|b| !b.requires.is_empty() && b.declares.is_empty());
        if let Some((_, r)) = there.filter(|(t, r)| near(t) && !m.text[r.pattern_at.clone()].contains('\n')) {
            let now = m.text[r.pattern_at.clone()].trim_end_matches('}').trim_end().trim_end_matches(',');
            out.edits.push(Edit { at: r.pattern_at.clone(), text: format!("{now}, {} }}", needed.join(", ")) });
            if !at.is_empty() {
                out.edits.push(m.lines_out(at));
            }
        } else {
            let line = m.require_line(&needed, &m.path_to(new));
            let text = if at.is_empty() { format!("\n{line}") } else { line };
            out.edits.push(Edit { at, text });
        }
    }
    // `require('./old')` in other places, `import`, mocks, and whatever else names the file.
    for n in m.semantic.nodes().iter() {
        let AstKind::StringLiteral(s) = n.kind() else { continue };
        if known.contains(&(s.span.start as usize)) || !leads_to(m.path, value(s), old) {
            continue;
        }
        let nodes = m.semantic.nodes();
        let call = nodes.parent_id(n.id());
        let loads = matches!(nodes.kind(call), AstKind::CallExpression(c) if matches!(&c.callee, Expression::Identifier(f) if f.name == "require"));
        match nodes.parent_kind(call) {
            AstKind::StaticMemberExpression(e) if loads => {
                if moved.contains(&e.property.name.to_string()) {
                    if this || home {
                        out.keep = true;
                    } else {
                        out.edits.push(Edit { at: range(s.span), text: m.quoted(&m.path_to(new)) });
                    }
                }
            }
            // `require('./old')` for what it does.
            AstKind::ExpressionStatement(_) if loads => {}
            _ => {
                out.keep = true;
                out.replaces = true;
            }
        }
    }
    out
}

struct Parts {
    old: Vec<Edit>,
    requires: Vec<(Vec<String>, String)>,
    code: String,
    /// What the new file has to export, and does not by its own code.
    exports: Vec<String>,
    /// Names that it had from the file it goes to.
    home: Vec<String>,
    needs_old: bool,
    /// Only functions, which are there before anything runs.
    lazy: bool,
    /// The code has `exports.a = ...` in it.
    own: bool,
}

/// `./a` as seen from another folder.
fn seen_from(old: &Path, new: &Path, module: &str) -> String {
    if !module.starts_with('.') || old.parent() == new.parent() {
        return module.to_owned();
    }
    moved_specifier(old, new, module)
}

fn split(m: &Module, moved: &Moved, keep: bool, new: &Path) -> Result<Parts, Refusal> {
    let old = m.path;
    let elsewhere = old.parent() != new.parent();
    let inside = |at: usize| moved.statements.iter().any(|i| m.top[*i].at.contains(&at));
    let scoping = m.semantic.scoping();
    let mut edits: Vec<Edit> = Vec::new();
    let mut requires: Vec<(Vec<String>, String)> = Vec::new();
    let mut from_old: Vec<(SymbolId, String)> = Vec::new();
    let mut home: Vec<String> = Vec::new();

    for (i, t) in m.top.iter().enumerate().filter(|(i, _)| !moved.statements.contains(i)) {
        for r in &t.requires {
            let used: Vec<&Bound> = r.names.iter().filter(|b| m.uses(b.symbol).iter().any(|(at, _)| inside(*at))).collect();
            if used.is_empty() {
                continue;
            }
            if used.iter().any(|b| m.uses(b.symbol).iter().any(|(at, write)| *write && inside(*at))) {
                return Err(format!("it assigns `{}`, which only works in its own file", used[0].local));
            }
            // What only the moved code used goes with it.
            let gone = |b: &Bound| used.iter().any(|u| u.symbol == b.symbol) && m.uses(b.symbol).iter().all(|(at, _)| inside(*at));
            let left: Vec<&Bound> = r.names.iter().filter(|b| !gone(b)).collect();
            if left.is_empty() && r.alone {
                edits.push(m.lines_out(t.at.clone()));
            } else if left.len() < r.names.len() && !left.is_empty() && r.simple {
                edits.push(Edit { at: r.pattern_at.clone(), text: pattern(&left) });
            }
            let locals: Vec<String> = used.iter().map(|b| b.local.clone()).collect();
            if leads_to(old, &r.module, new) {
                // It comes home.
                if used.iter().any(|b| b.imported.as_deref() != Some(b.local.as_str())) {
                    return Err("it uses names of the other file under other names".into());
                }
                home.extend(locals);
                continue;
            }
            if let Some(name) = package(&r.module).filter(|n| has_package(old, n) && !has_package(new, n)) {
                return Err(format!("it uses `{name}`, which is not installed for that file's package"));
            }
            let pattern = if r.whole || !r.simple { m.text[r.pattern_at.clone()].to_owned() } else { pattern(&used) };
            let mut value = m.text[r.value_at.clone()].to_owned();
            value.replace_range(r.module_at.start - r.value_at.start..r.module_at.end - r.value_at.start, &m.quoted(&seen_from(old, new, &r.module)));
            requires.push((locals, format!("{} {pattern} = {value}{}", r.keyword, m.semicolon())));
        }
        for (s, name) in &m.top[i].declares {
            let uses = m.uses(*s);
            if uses.iter().any(|(at, write)| *write && inside(*at)) {
                return Err(format!("it assigns `{name}`, which only works in its own file"));
            }
            if uses.iter().any(|(at, _)| inside(*at)) {
                if m.changes_later(*s) {
                    return Err(format!("it uses `{name}`, which changes, and with `require` another file only sees its first value"));
                }
                from_old.push((*s, name.clone()));
            }
        }
    }

    // What the old file still needs.
    let mut entries: Vec<&Export> = Vec::new();
    let mut whole: Vec<&Top> = Vec::new();
    let mut own_exports: Vec<String> = Vec::new();
    for (i, t) in m.top.iter().enumerate() {
        for e in &t.exports {
            if moved.statements.contains(&i) {
                own_exports.push(e.name.clone());
            } else if e.of.is_some_and(|s| moved.symbols.contains(&s) && scoping.symbol_name(s) == e.name) {
                entries.push(e);
                if e.entry.is_none() {
                    whole.push(t);
                }
            }
        }
    }
    let is_entry = |at: usize| {
        entries.iter().any(|e| e.entry.is_some_and(|i| m.entries[i].contains(&at))) || whole.iter().any(|t| t.at.contains(&at))
    };
    let public: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
    let mut to_old: Vec<String> = Vec::new();
    for &s in &moved.symbols {
        let name = scoping.symbol_name(s);
        let used = m.uses(s).iter().any(|(at, _)| !inside(*at) && !is_entry(*at));
        if used && m.changes_later(s) {
            return Err(format!("`{name}` changes, and with `require` the rest of this file would only see its first value"));
        }
        if used || keep && public.iter().any(|p| p == name) {
            to_old.push(name.to_owned());
        }
    }
    // `exports.a(...)` elsewhere in the old file.
    let mut again: Vec<String> = Vec::new();
    for n in &own_exports {
        let used = m.semantic.nodes().iter().any(|x| matches!(x.kind(), AstKind::StaticMemberExpression(e) if e.property.name == n.as_str() && is_exports(&e.object).is_some()) && !inside(x.kind().span().start as usize));
        if keep || used {
            again.push(n.clone());
        }
    }
    if !from_old.is_empty() && (!to_old.is_empty() || !again.is_empty()) {
        let (what, why) = (&from_old[0].1, to_old.first().or(again.first()).expect("one of them"));
        let who = if keep { "the old file still has to export" } else { "the old file still uses" };
        return Err(format!("the two files would need each other while they load: it uses `{what}`, and {who} `{why}`. Move `{what}` first, or with it"));
    }

    for &i in &moved.statements {
        let t = &m.top[i];
        match t.exports.first().filter(|e| again.contains(&e.name)) {
            Some(e) => {
                let at = m.with_comments(&t.at);
                let how = m.each.unwrap_or("exports");
                edits.push(Edit { at, text: format!("{how}.{0} = require({1}).{0}{2}", e.name, m.quoted(&m.path_to(new)), m.semicolon()) });
            }
            None => edits.push(m.removal(&t.at)),
        }
    }
    if !keep {
        edits.extend(m.without(&entries.iter().filter_map(|e| e.entry).collect::<Vec<_>>()));
        edits.extend(whole.iter().map(|t| m.removal(&t.at)));
    }
    if !to_old.is_empty() {
        let has: Vec<&Bound> = m.top.iter().flat_map(|t| &t.requires).filter(|r| leads_to(old, &r.module, new)).flat_map(|r| &r.names).collect();
        to_old.retain(|n| !has.iter().any(|b| b.local == *n));
        let line = m.require_line(&to_old, &m.path_to(new));
        m.add_requires(&mut edits, &line);
    }
    let needs_old = !from_old.is_empty();
    if needs_old {
        let missing: Vec<&String> = from_old.iter().filter(|(s, n)| !m.top.iter().flat_map(|t| &t.exports).any(|e| e.name == *n && e.of == Some(*s))).map(|(_, n)| n).collect();
        if m.top.iter().flat_map(|t| &t.exports).any(|e| missing.iter().any(|n| **n == e.name)) {
            return Err(format!("the file exports something else as `{}`", missing[0]));
        }
        for more in export_more(m, &missing.into_iter().cloned().collect::<Vec<_>>())? {
            // All of `{ a }` went away, and this takes its place.
            match edits.iter_mut().find(|e| e.text.is_empty() && m.object.as_ref().is_some_and(|o| e.at == (o.start + 1..o.end - 1)) && e.at.contains(&more.at.start)) {
                Some(e) => {
                    let list = more.text.trim_start_matches(',').trim_end();
                    e.text = if list.contains('\n') { format!("{list}\n") } else { format!(" {} ", list.trim_start()) };
                }
                None => edits.push(more),
            }
        }
        let names: Vec<String> = from_old.iter().map(|(_, n)| n.clone()).collect();
        let line = m.require_line(&names, &m.path_from(new, old));
        requires.push((names, line));
    }

    // The code, with paths as seen from its new place.
    let mut pieces: Vec<String> = Vec::new();
    for &i in &moved.statements {
        let at = m.with_comments(&m.top[i].at);
        let mut piece = m.text[at.clone()].to_owned();
        if elsewhere {
            let mut paths: Vec<(Range<usize>, String)> = Vec::new();
            for n in m.semantic.nodes().iter() {
                if let AstKind::CallExpression(c) = n.kind()
                    && let (Expression::Identifier(f), Some(Argument::StringLiteral(s))) = (&c.callee, c.arguments.first())
                    && f.name == "require"
                    && at.contains(&(s.span.start as usize))
                {
                    paths.push((range(s.span), m.quoted(&seen_from(old, new, value(s)))));
                }
            }
            paths.sort_by_key(|p| std::cmp::Reverse(p.0.start));
            for (r, t) in paths {
                piece.replace_range(r.start - at.start..r.end - at.start, &t);
            }
        }
        pieces.push(piece);
    }
    let mut code = String::new();
    for (n, p) in pieces.iter().enumerate() {
        if n > 0 {
            // As they stood: together or apart.
            let (a, b) = (moved.statements[n - 1], moved.statements[n]);
            let gap = &m.text[m.top[a].at.end..m.with_comments(&m.top[b].at).start];
            code += if b == a + 1 && gap.matches('\n').count() == 1 { "\n" } else { "\n\n" };
        }
        code += p;
    }
    let lazy = moved.statements.iter().all(|i| ["function", "async function"].iter().any(|w| m.text[m.top[*i].at.clone()].starts_with(w)));
    if elsewhere && ["__dirname", "__filename"].iter().any(|w| code.contains(w)) {
        return Err("it uses the place of its own file".into());
    }
    let mut exports: Vec<String> = moved.symbols.iter().map(|s| scoping.symbol_name(*s).to_owned()).filter(|n| public.contains(n) || to_old.contains(n)).collect();
    exports.retain(|n| !own_exports.contains(n));
    Ok(Parts { old: edits, requires, code, exports, home, needs_old, lazy, own: !own_exports.is_empty() })
}

/// Exports more names in the way the file does it.
fn export_more(m: &Module, names: &[String]) -> Result<Vec<Edit>, Refusal> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(why) = &m.odd {
        return Err(format!("{why}, so it can't export `{}` as well", names[0]));
    }
    let end = m.text.trim_end().len();
    let gap = if end == 0 { "" } else { "\n\n" };
    let semi = m.semicolon();
    if let Some(o) = &m.object {
        let inside = &m.text[o.start + 1..o.end - 1];
        let body = inside.trim_end();
        let at = o.start + 1 + body.len();
        let comma = if body.trim().is_empty() || body.ends_with(',') { "" } else { "," };
        let several = body.contains('\n');
        let text = if several {
            let first = body.lines().find(|l| !l.trim().is_empty()).unwrap_or("  ");
            let indent = &first[..first.len() - first.trim_start().len()];
            let list: Vec<String> = names.iter().map(|n| format!("\n{indent}{n}")).collect();
            format!("{comma}{}{}", list.join(","), if body.ends_with(',') { "," } else { "" })
        } else {
            format!("{comma} {}{}", names.join(", "), if inside.ends_with(' ') { "" } else { " " })
        };
        return Ok(vec![Edit { at: at..at, text }]);
    }
    let text = match m.each {
        Some(how) => names.iter().map(|n| format!("{how}.{n} = {n}{semi}")).collect::<Vec<_>>().join("\n"),
        None => format!("module.exports = {{ {} }}{semi}", names.join(", ")),
    };
    Ok(vec![Edit { at: end..m.text.len(), text: format!("{gap}{text}\n") }])
}

/// Puts the code into a file that exists.
fn receive(m: &Module, moved: &[String], this: bool, old: &Path, parts: &Parts) -> Result<Vec<Edit>, Refusal> {
    let mut edits = importer(m, moved, this, old, m.path);
    if edits.keep {
        return Err("that file uses the names from here in a way that can't be changed".into());
    }
    if parts.own && (m.object.is_some() || m.odd.is_some()) {
        return Err("that file gives `module.exports` as a whole, which would undo `exports.name = ...`".into());
    }
    let mut lines: Vec<&str> = Vec::new();
    let scoping = m.semantic.scoping();
    let bound = |n: &str| scoping.symbol_ids().find(|s| scoping.symbol_name(*s) == n && scoping.symbol_scope_id(*s) == scoping.root_scope_id());
    let given = |n: &String| m.top.iter().flat_map(|t| &t.exports).filter(|x| x.name == *n).all(|x| x.of.is_some() && x.of == bound(n));
    if let Some(n) = parts.home.iter().find(|n| bound(n).is_none() || !given(n)) {
        return Err(format!("it uses `{n}`, which is no variable of that file, only something that it exports"));
    }
    if let Some(n) = parts.home.iter().find(|n| bound(n).is_some_and(|s| m.changes_later(s))) {
        return Err(format!("it uses the first value of `{n}`, which changes in that file"));
    }
    for n in moved {
        let from_old = m.top.iter().flat_map(|t| &t.requires).filter(|r| leads_to(m.path, &r.module, old)).flat_map(|r| &r.names).any(|b| b.local == *n);
        if bound(n).is_some() && !from_old {
            return Err(format!("that file already has a `{n}`"));
        }
        if m.top.iter().flat_map(|t| &t.exports).any(|e| e.name == *n && !from_old) {
            return Err(format!("that file already exports a `{n}`"));
        }
    }
    for (names, line) in &parts.requires {
        let value = |l: &str| l.split_once('=').map(|(_, v)| v.replace('"', "'").trim().trim_end_matches(';').to_owned());
        let there = |n: &String| m.top.iter().flat_map(|t| &t.requires).any(|r| r.names.iter().any(|b| b.local == *n) && value(&format!("={}", &m.text[r.value_at.clone()])) == value(line));
        if names.iter().all(there) {
            continue;
        }
        if let Some(n) = names.iter().find(|n| bound(n).is_some()) {
            return Err(format!("`{n}` means something else in that file"));
        }
        // `const { a } = require('./b')` is there already.
        let wanted = line.split_once(" = ").and_then(|(left, _)| left.split_once("{ ")?.1.strip_suffix(" }"));
        let same = m.top.iter().flat_map(|t| &t.requires).find(|r| r.simple && !r.whole && !r.names.is_empty() && !m.text[r.pattern_at.clone()].contains('\n') && value(&format!("={}", &m.text[r.value_at.clone()])) == value(line));
        if let (Some(names), Some(r)) = (wanted, same) {
            let at = &r.pattern_at;
            let add = |list: &str| format!("{}, {names} }}", list.trim_end_matches('}').trim_end().trim_end_matches(','));
            if let Some(e) = edits.edits.iter_mut().find(|e| e.at == *at && e.text.ends_with('}')) {
                e.text = add(&e.text);
                continue;
            }
            if !edits.edits.iter().any(|e| e.at.start < at.end && at.start < e.at.end) {
                edits.edits.push(Edit { at: at.clone(), text: add(&m.text[at.clone()]) });
                continue;
            }
        }
        lines.push(line);
    }
    if !lines.is_empty() {
        m.add_requires(&mut edits.edits, &lines.join("\n"));
    }
    let more = export_more(m, &parts.exports)?;
    // What needs it while the file loads comes after it.
    let early = m.top.iter().filter(|_| !parts.lazy && !parts.own).find(|t| {
        moved.iter().filter_map(|n| bound(n)).any(|s| m.uses_at_once(s).iter().any(|at| t.at.contains(at)))
    });
    let last = m.object.as_ref().and_then(|o| m.top.iter().find(|t| t.at.contains(&o.start)));
    let tight = |at: usize| if m.text[..at].ends_with('\n') && !m.text[..at].ends_with("\n\n") && !m.text[..at].ends_with("\n\r\n") { "\n" } else { "" };
    if let Some(t) = early.filter(|t| last.is_none_or(|l| l.at != t.at)) {
        let below = |n: &&String| m.top.iter().filter(|b| b.at.start >= t.at.start && !m.text[b.at.clone()].starts_with("function")).any(|b| b.declares.iter().any(|(_, d)| d == *n));
        if let Some(n) = parts.home.iter().find(below) {
            return Err(format!("line {} needs it while that file loads, and it needs `{n}`, which comes later", m.line(t.at.start)));
        }
        let at = m.with_comments(&t.at).start;
        edits.edits.push(Edit { at: at..at, text: format!("{}{}\n\n", tight(at), parts.code.trim_end()) });
        edits.edits.extend(more);
        return Ok(edits.edits);
    }
    // Before the list of exports.
    match last {
        Some(t) => {
            let at = m.with_comments(&t.at).start;
            edits.edits.push(Edit { at: at..at, text: format!("{}{}\n\n", tight(at), parts.code.trim_end()) });
        }
        None => {
            let end = m.text.trim_end().len();
            let gap = if end == 0 { "" } else { "\n\n" };
            let own = more.iter().find(|e| e.at.start == end).map_or(String::new(), |e| e.text.trim_end().to_owned());
            let keeps = more.iter().all(|e| e.at.start != end);
            edits.edits.push(Edit { at: end..m.text.len(), text: format!("{gap}{}{own}\n", parts.code.trim_end()) });
            if !keeps {
                return Ok(edits.edits);
            }
        }
    }
    edits.edits.extend(more);
    Ok(edits.edits)
}

/// The files of the project that one loads.
fn loads(e: &Engine, file: &Path, text: &str) -> Vec<PathBuf> {
    let all = crate::graph::parse::parse(file, text).imports;
    all.iter().filter(|i| i.from.starts_with('.')).filter_map(|i| crate::graph::resolve(e.root(), file.parent().unwrap_or(file), &i.from)).collect()
}

fn applied(text: &str, edits: &[Edit]) -> String {
    let mut sorted: Vec<&Edit> = edits.iter().collect();
    sorted.sort_by_key(|e| (e.at.start, e.at.end));
    let mut out = text.to_owned();
    for e in sorted.into_iter().rev() {
        out.replace_range(e.at.clone(), &e.text);
    }
    out
}

/// The first of some files that another loads, by way of others too.
fn loaded_by(e: &Engine, file: &Path, wanted: &[PathBuf]) -> Option<PathBuf> {
    let mut seen = std::collections::HashSet::from([file.to_owned()]);
    let mut open = vec![file.to_owned()];
    while let Some(f) = open.pop() {
        let Some(t) = e.text(&text::uri(&f)) else { continue };
        for to in loads(e, &f, &t) {
            if wanted.contains(&to) {
                return Some(to);
            }
            if seen.insert(to.clone()) {
                open.push(to);
            }
        }
    }
    None
}

fn edits_json(text: &str, mut edits: Vec<Edit>) -> Value {
    edits.sort_by_key(|e| (e.at.start, e.at.end));
    // Two that go side by side are one.
    edits.dedup_by(|b, a| {
        let both = a.text.is_empty() && b.text.is_empty() && b.at.start <= a.at.end;
        if both {
            a.at.end = a.at.end.max(b.at.end);
        }
        both
    });
    // Between two empty lines, one of them goes too.
    for i in 0..edits.len() {
        let at = edits[i].at.clone();
        let next = text[at.end..].find('\n').map_or(text.len(), |n| at.end + n + 1);
        let above = &text[..at.start];
        let empty = above.is_empty() || above.ends_with("\n\n") || above.ends_with("\n\r\n");
        if edits[i].text.is_empty() && at.len() > 1 && empty && text[..at.end].ends_with('\n') && text[at.end..next].trim().is_empty() && edits.get(i + 1).is_none_or(|e| e.at.start >= next) {
            edits[i].at.end = next;
        }
    }
    let crlf = text.contains("\r\n");
    let lines = |t: String| if crlf { t.replace("\r\n", "\n").replace('\n', "\r\n") } else { t };
    edits.into_iter().map(|e| json!({"range": text::range(text, e.at.start, e.at.end), "newText": lines(e.text)})).collect()
}

pub fn resolve(e: &Engine, action: &Value, old: &Path, new: &Path) -> Answer {
    let data = &action["data"];
    let uri = data["uri"].as_str().unwrap_or("");
    let source = e.text(uri).ok_or_else(|| failure("the file is gone"))?;
    let gone = || failure("the code has changed since this was offered");
    let allocator = Allocator::default();
    let m = Module::read(&allocator, old, &source).ok_or_else(gone)?;
    let moved = select(&m, &super::bytes(&source, &data["range"])).ok_or_else(gone)?.map_err(failure)?;
    let this = uses_this(&m, &moved);
    let target = text::uri(new);
    let there = if new.exists() { Some(e.text(&target).ok_or_else(|| failure("that file can't be read"))?) } else { None };
    if new.extension().is_some_and(|x| x != "js" && x != "cjs" && x != "jsx") || there.as_ref().is_some_and(|t| !t.trim().is_empty() && !is_commonjs(new, t)) {
        return Err(failure("the code is CommonJS, with `require`, and that file is not"));
    }

    // Who loads the old file.
    let index = old.file_stem().is_some_and(|s| s == "index");
    let word = if index { old.parent().and_then(Path::file_name) } else { old.file_stem() }.and_then(|s| s.to_str()).unwrap_or("").to_owned();
    let exported: Vec<String> = m.top.iter().enumerate().flat_map(|(i, t)| t.exports.iter().map(move |x| (i, x))).filter(|(i, x)| moved.statements.contains(i) || x.of.is_some_and(|s| moved.symbols.contains(&s) && m.semantic.scoping().symbol_name(s) == x.name)).map(|(_, x)| x.name.clone()).collect();
    let mut files: Vec<PathBuf> = e.files_mentioning(&word);
    if index {
        // `require('.')` does not say the name.
        files.extend(e.files_mentioning("require").into_iter().filter(|f| f.starts_with(old.parent().unwrap_or(old))));
    }
    files.sort();
    files.dedup();
    let mut keep = index && !exported.is_empty();
    let mut changed = Vec::new();
    let mut paths = Vec::new();
    let mut replaces = false;
    for f in files.iter().filter(|f| *f != old && !exported.is_empty()) {
        if !f.extension().and_then(|x| x.to_str()).is_some_and(|x| crate::graph::SOURCES.contains(&x)) {
            continue;
        }
        let uri = text::uri(f);
        let Some(t) = e.text(&uri) else { continue };
        let allocator = Allocator::default();
        let Some(other) = Module::read(&allocator, f, &t) else { continue };
        let found = importer(&other, &exported, this, old, new);
        keep |= found.keep && f != new;
        replaces |= found.replaces && f != new;
        if !found.edits.is_empty() && f != new {
            changed.push((uri, edits_json(&t, found.edits)));
            paths.push(f.clone());
        }
    }
    if replaces {
        // Then all go on using the names from the old file, or they would miss what a test puts there.
        changed.clear();
        paths.clear();
    }
    // Nobody here loads them, so somebody else may.
    keep |= !exported.is_empty() && changed.is_empty();
    let parts = split(&m, &moved, keep, new).map_err(failure)?;
    if parts.needs_old && let Some(f) = loaded_by(e, old, &paths) {
        let f = f.strip_prefix(e.root()).unwrap_or(&f).display().to_string();
        return Err(failure(format!("the new file would need the old one, which loads `{f}`, which would need the new one")));
    }
    let blank = there.as_ref().is_none_or(|t| t.trim().is_empty());
    if let Some(t) = there.as_ref().filter(|_| !blank) {
        let allocator = Allocator::default();
        let other = Module::read(&allocator, new, t).ok_or_else(gone)?;
        let edits = receive(&other, &exported, this, old, &parts).map_err(failure)?;
        let after = applied(t, &edits);
        let mut now = parts.old.iter().any(|x| x.text.contains("require(")).then(|| old.to_owned()).into_iter().collect::<Vec<_>>();
        now.extend(changed.iter().filter_map(|(uri, _)| text::path_of(uri)));
        // What it loads must not need it in turn, neither what comes along nor what it had.
        let had = loads(e, new, t);
        for to in loads(e, new, &after) {
            let circle = if had.contains(&to) { to != old && now.contains(&to) || loaded_by(e, &to, &now).is_some() } else { loaded_by(e, &to, &[new.to_owned()]).is_some() };
            // It may have got nothing of the old file so far, without anybody noticing.
            let waits = to == old && (now.contains(&to) || parts.needs_old && loaded_by(e, old, &[new.to_owned()]).is_some());
            if circle || waits {
                let to = to.strip_prefix(e.root()).unwrap_or(&to).display().to_string();
                return Err(failure(format!("files would need each other while they load: that file loads `{to}`, which needs that file in turn")));
            }
        }
        changed.push((target.clone(), edits_json(t, edits)));
    }
    let mut out = Vec::new();
    if blank {
        if there.is_none() {
            out.push(json!({"kind": "create", "uri": target}));
        }
        let mut code = String::new();
        for d in &m.prologue {
            code += &format!("{d}\n\n");
        }
        if !parts.requires.is_empty() {
            code += &format!("{}\n\n", parts.requires.iter().map(|(_, l)| l.as_str()).collect::<Vec<_>>().join("\n"));
        }
        code += &format!("{}\n", parts.code.trim_end());
        if !parts.exports.is_empty() {
            // As the old file does it, unless the code brings its own.
            code += "\n";
            match m.each.filter(|_| m.object.is_none() || parts.own) {
                Some(how) => code.extend(parts.exports.iter().map(|n| format!("{how}.{n} = {n}{}\n", m.semicolon()))),
                None => code += &format!("module.exports = {{ {} }}{}\n", parts.exports.join(", "), m.semicolon()),
            }
        }
        if source.contains("\r\n") {
            code = code.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        let now = there.unwrap_or_default();
        changed.push((target, json!([{"range": text::range(&now, 0, now.len()), "newText": code}])));
    }
    changed.push((uri.to_owned(), edits_json(&source, parts.old)));
    let after: Vec<(PathBuf, String)> = changed.iter().filter_map(|(uri, edits)| {
        let now = e.text(uri).unwrap_or_default();
        Some((text::path_of(uri)?, super::loading::applied(&now, edits.as_array().map_or(&[], Vec::as_slice))))
    }).collect();
    if let Some((from, to)) = super::loading::other_order(e, &after) {
        let show = |p: &Path| p.strip_prefix(e.root()).unwrap_or(p).display().to_string();
        return Err(failure(format!("`{}` would load `{}` earlier than before, which is one of some files that load each other", show(&from), show(&to))));
    }
    out.extend(changed.into_iter().map(|(uri, edits)| json!({"textDocument": {"uri": uri, "version": null}, "edits": edits})));
    let mut action = action.clone();
    action["edit"] = json!({"documentChanges": out});
    Ok(action)
}
