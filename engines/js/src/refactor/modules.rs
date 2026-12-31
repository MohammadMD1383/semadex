//! Turn `require` and `module.exports` into `import` and `export`.

use super::requires::{Module, is_exports, leads_to, range, value};
use super::{Edit, File};
use crate::{Engine, commonjs, text};
use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::*;
use oxc_span::GetSpan;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use tsrs_ast::{Kind, Node, Symbol};
use tsrs_core::{ModuleKind, P};

/// How the file gives things to others.
enum Whole {
    /// `export = a` or `export default a`, with the name that types can join.
    Name(String),
    None,
}

pub struct Imports {
    /// Names of the imports, which can be types too.
    pub names: HashSet<String>,
    /// The file has `export =`, which allows no other `export`.
    pub single: bool,
    /// It had one object with all names.
    pub list: bool,
    whole: Whole,
    /// The file adds to what it exports as a whole, and names that TypeScript has to be told of.
    joined: bool,
    more: Vec<String>,
    edits: Vec<Edit>,
    end: usize,
    semi: &'static str,
    gap: bool,
}

/// `lib` for `@me/lib.js`.
fn name_for(module: &str, m: &Module) -> String {
    let norm = module.replace('\\', "/");
    let last = norm.trim_end_matches(".js").trim_end_matches("/index").rsplit('/').find(|p| !p.starts_with('.')).unwrap_or("module");
    let mut name = String::new();
    let mut upper = false;
    for c in last.chars() {
        if text::is_name_char(c) {
            name.extend(if upper { c.to_uppercase().collect::<Vec<_>>() } else { vec![c] });
            upper = false;
        } else {
            upper = !name.is_empty();
        }
    }
    let free = |n: &str| super::is_identifier(n) && !m.has_name(n);
    if free(&name) { name } else { (1..).map(|i| format!("{name}Module{}", if i == 1 { String::new() } else { i.to_string() })).find(|n| free(n)).unwrap_or(name) }
}

/// What a module gives when it is loaded as a whole.
fn is_one_thing(f: &mut File, at: &Range<usize>, module: &str) -> bool {
    if module.starts_with("node:") || module.ends_with(".json") {
        return true;
    }
    let mut found: Option<P<Node>> = None;
    super::scope::walk(f.file.as_node(), &mut |n| {
        if n.kind() == Kind::StringLiteral && f.start(n) == at.start {
            found = Some(n);
        }
        found.is_none()
    });
    let symbol: Option<P<Symbol>> = found.and_then(|n| f.checker.get_symbol_at_location_exported(n));
    let Some(s) = symbol else { return true };
    let has = |n: &str| s.exports().is_some_and(|e| tsrs_ast::SymbolTable::get(&e, n).is_some());
    let own = s.declarations().iter().any(|d| tsrs_ast::get_source_file_of_node(*d).is_some_and(|f| f.file_name().contains("/@types/node/")));
    has("export=") || own && !has("default")
}

impl Imports {
    /// `Ok(None)` when there is nothing to change. With `named`, what is exported may become a
    /// constant.
    pub fn of(f: &mut File, path: &Path, paths: &[Edit], named: bool) -> Result<Option<Imports>, String> {
        let plain = Self::read(f, path, paths, false);
        if plain.is_err() && named { Self::read(f, path, paths, true).or(plain) } else { plain }
    }

    fn read(f: &mut File, path: &Path, paths: &[Edit], named: bool) -> Result<Option<Imports>, String> {
        let allocator = Allocator::default();
        let source = f.text;
        let Some(m) = Module::read(&allocator, path, source) else { return Ok(None) };
        let format = f.program.get_emit_module_format_of_file(f.file);
        // What it becomes is loaded with `require` in the end.
        let common = format == ModuleKind::COMMON_JS || format == ModuleKind::NONE;
        let mut out = Imports { names: HashSet::new(), single: false, list: false, whole: Whole::None, joined: false, more: Vec::new(), edits: Vec::new(), end: source.trim_end().len(), semi: f.semi, gap: true };
        let semi = f.semi;
        let spec = |at: &Range<usize>| paths.iter().find(|p| p.at.start == at.start + 1 || p.at.start == at.start).map_or_else(|| source[at.clone()].to_owned(), |p| if p.at.start == at.start { p.text.clone() } else { m.quoted(&p.text) });
        let body = &m.semantic.nodes().program().body;
        // Places of `require`, `exports` and `module` that were dealt with.
        let mut done: Vec<Range<usize>> = Vec::new();

        for (t, s) in m.top.iter().zip(body) {
            if !t.requires.is_empty() {
                let Statement::VariableDeclaration(v) = s else { continue };
                if v.declarations.len() != t.requires.len() {
                    return Err(format!("line {} loads a module and declares other things too", m.line(t.at.start)));
                }
                let mut lines: Vec<String> = Vec::new();
                let mut later: Vec<String> = Vec::new();
                for r in &t.requires {
                    if let Some(b) = r.names.iter().find(|b| m.uses(b.symbol).iter().any(|u| u.1)) {
                        return Err(format!("`{}` gets another value later, which an import can't", b.local));
                    }
                    let from = spec(&r.module_at);
                    let attribute = if r.module.ends_with(".json") && !common { " with { type: \"json\" }" } else { "" };
                    let after = source[r.module_at.end..r.value_at.end].trim_start().trim_start_matches(')').trim();
                    let pattern = &source[r.pattern_at.clone()];
                    let one = |f: &mut File, name: &str| if is_one_thing(f, &r.module_at, &r.module) { format!("import {name} from {from}{attribute}{semi}") } else { format!("import * as {name} from {from}{semi}") };
                    let member = after.strip_prefix('.').filter(|n| super::is_identifier(n) || *n == "default");
                    if after.is_empty() && r.whole {
                        lines.push(one(f, &r.names[0].local));
                        out.names.insert(r.names[0].local.clone());
                    } else if after.is_empty() && r.simple && attribute.is_empty() && !r.names.is_empty() {
                        let list: Vec<String> = r.names.iter().map(|b| match &b.imported { Some(i) if *i != b.local => format!("{i} as {}", b.local), _ => b.local.clone() }).collect();
                        lines.push(format!("import {{ {} }} from {from}{semi}", list.join(", ")));
                        out.names.extend(r.names.iter().map(|b| b.local.clone()));
                    } else if let Some(member) = member.filter(|_| r.whole && attribute.is_empty()) {
                        let local = &r.names[0].local;
                        lines.push(format!("import {{ {} }} from {from}{semi}", if member == local { local.clone() } else { format!("{member} as {local}") }));
                        out.names.insert(local.clone());
                    } else {
                        let name = name_for(&r.module, &m);
                        lines.push(one(f, &name));
                        later.push(format!("{} {pattern} = {name}{after}{semi}", r.keyword));
                    }
                }
                done.push(t.at.clone());
                lines.extend(later);
                out.edits.push(Edit { at: t.at.clone(), text: lines.join("\n") });
            } else if let Statement::ExpressionStatement(e) = s
                && let Expression::CallExpression(c) = &e.expression
                && let (Expression::Identifier(i), [Argument::StringLiteral(module)]) = (&c.callee, c.arguments.as_slice())
                && i.name == "require"
            {
                done.push(t.at.clone());
                out.edits.push(Edit { at: t.at.clone(), text: format!("import {}{semi}", spec(&range(module.span))) });
            }
        }

        let name = (named && common).then(|| name_for(&path.with_extension("").display().to_string(), &m));
        out.exports(&m, common, name, &mut done)?;

        for (name, all) in m.semantic.scoping().root_unresolved_references() {
            if !matches!(name.as_str(), "require" | "module" | "exports") {
                continue;
            }
            for r in all {
                let at = m.semantic.reference_span(m.semantic.scoping().get_reference(*r)).start as usize;
                if done.iter().any(|d| d.contains(&at)) {
                    continue;
                }
                if name.as_str() == "exports" || source[at..].starts_with("module.exports") {
                    return Err(format!("line {} uses `{name}` in a way that `export` has nothing for", m.line(at)));
                }
                if !common {
                    return Err(format!("line {} uses `{name}`, which ES modules do not have", m.line(at)));
                }
            }
        }
        // ES modules are strict.
        for d in &m.semantic.nodes().program().directives {
            if d.directive == "use strict" {
                let e = m.lines_out(range(d.span));
                let end = source[e.at.end..].find(|c: char| !c.is_whitespace()).map_or(source.len(), |i| e.at.end + i);
                let line = source[..end].rfind('\n').map_or(end, |i| i + 1).max(e.at.end);
                out.edits.push(Edit { at: e.at.start..line, text: String::new() });
            }
        }
        Ok(Some(out))
    }

    fn exports(&mut self, m: &Module, common: bool, constant: Option<String>, done: &mut Vec<Range<usize>>) -> Result<(), String> {
        let source = m.text;
        let semi = self.semi;
        let nodes = m.semantic.nodes();
        let mut local: HashMap<String, String> = HashMap::new();
        let mut whole: Option<&Expression> = None;
        let mut last: Vec<String> = Vec::new();
        let body = &nodes.program().body;
        let is_module = |t: &AssignmentTarget| match t {
            AssignmentTarget::AssignmentTargetIdentifier(i) => i.name == "exports",
            AssignmentTarget::StaticMemberExpression(e) => e.property.name == "exports" && matches!(&e.object, Expression::Identifier(i) if i.name == "module"),
            _ => false,
        };
        // The whole first: it decides what the others become.
        for s in body {
            let Statement::ExpressionStatement(e) = s else { continue };
            let Expression::AssignmentExpression(a) = &e.expression else { continue };
            let mut a: &AssignmentExpression = a;
            if !is_module(&a.left) {
                continue;
            }
            // `exports = module.exports = a`
            while let Expression::AssignmentExpression(b) = &a.right {
                if !is_module(&b.left) {
                    return Err(format!("line {} gives `module.exports` another name as well", m.line(e.span.start as usize)));
                }
                a = b;
            }
            if whole.is_some() {
                return Err(format!("line {} sets `module.exports` once more", m.line(e.span.start as usize)));
            }
            whole = Some(&a.right);
            let at = range(e.span);
            let value = &a.right;
            let word = if common { "export =" } else { "export default" };
            done.push(at.start..value.span().start as usize);
            match (value, &constant) {
                // `exports = module.exports = {}` before `exports.a = b`.
                (Expression::ObjectExpression(o), _) if o.properties.is_empty() => {
                    let gone = m.lines_out(at);
                    self.edits.push(gone);
                    whole = None;
                    self.list = true;
                }
                (Expression::ObjectExpression(_), Some(name)) => {
                    self.single = true;
                    self.edits.push(Edit { at: at.start..value.span().start as usize, text: format!("const {name} = ") });
                    self.edits.push(Edit { at: self.end..self.end, text: format!("\n\n{word} {name}{semi}") });
                    self.whole = Whole::Name(name.clone());
                }
                (Expression::ObjectExpression(o), None) if self.is_list(m, o) => {
                    let mut lines: Vec<String> = Vec::new();
                    let mut names: Vec<String> = Vec::new();
                    for p in &o.properties {
                        match p {
                            ObjectPropertyKind::MethodProperty(_) => {}
                            ObjectPropertyKind::SpreadProperty(s) => {
                                let Expression::CallExpression(c) = &s.argument else { continue };
                                if let Some(Argument::StringLiteral(l)) = c.arguments.first() {
                                    lines.push(format!("export * from {}{semi}", &source[range(l.span)]));
                                    done.push(range(s.span));
                                }
                            }
                            ObjectPropertyKind::ObjectProperty(p) => {
                                let name = p.key.static_name().and_then(|n| n.as_str().map(str::to_owned)).unwrap_or_default();
                                let comment = m.with_comments(&range(p.span));
                                let comment = source[comment.start..p.span.start as usize].trim_end();
                                match &p.value {
                                    Expression::Identifier(i) => {
                                        names.push(if i.name == name.as_str() { name.clone() } else { format!("{} as {name}", i.name) });
                                        local.insert(name, i.name.to_string());
                                    }
                                    v => {
                                        let line = format!("export const {name} = {}{semi}", outdented(source, &range(v.span())));
                                        lines.push(if comment.is_empty() { line } else { format!("{comment}\n{line}") });
                                        local.insert(name.clone(), name);
                                    }
                                }
                            }
                        }
                    }
                    if !names.is_empty() {
                        let one = format!("export {{ {} }}{semi}", names.join(", "));
                        let several = source[range(o.span)].contains('\n') || one.len() > 100;
                        let indent = source[range(o.span)].lines().nth(1).map_or("  ", |l| &l[..l.len() - l.trim_start().len()]);
                        let indent = if indent.is_empty() { "  " } else { indent };
                        lines.push(if several { format!("export {{\n{indent}{}\n}}{semi}", names.join(&format!(",\n{indent}"))) } else { one });
                    }
                    self.list = true;
                    self.edits.push(Edit { at, text: lines.join("\n") });
                    for (n, l) in &local {
                        if n == l && !names.contains(n) {
                            self.names.remove(n);
                        }
                    }
                }
                (Expression::Identifier(i), _) => {
                    self.single = common;
                    self.whole = Whole::Name(i.name.to_string());
                    self.edits.push(Edit { at, text: format!("{word} {}{semi}", i.name) });
                }
                (Expression::ClassExpression(c), _) if c.id.as_ref().is_some_and(|i| m.semantic.scoping().symbol_names().filter(|n| *n == i.name).count() == 1) => {
                    let name = c.id.as_ref().expect("asked before").name.to_string();
                    self.single = common;
                    self.edits.push(Edit { at: at.start..c.span.start as usize, text: String::new() });
                    self.edits.push(Edit { at: c.span.end as usize..at.end, text: format!("\n\n{word} {name}{semi}") });
                    self.whole = Whole::Name(name);
                }
                _ => {
                    self.single = common;
                    self.whole = Whole::Name(String::new());
                    self.edits.push(Edit { at: at.start..value.span().start as usize, text: format!("{word} ") });
                }
            }
        }
        // `const a = exports = module.exports = b`
        for s in body {
            let Statement::VariableDeclaration(v) = s else { continue };
            let [d] = v.declarations.as_slice() else { continue };
            let (BindingPattern::BindingIdentifier(own), Some(Expression::AssignmentExpression(a))) = (&d.id, &d.init) else { continue };
            let (mut a, start): (&AssignmentExpression, _) = (a, a.span.start as usize);
            if !is_module(&a.left) || !matches!(self.whole, Whole::None) || whole.is_some() || self.list {
                continue;
            }
            while let Expression::AssignmentExpression(b) = &a.right && is_module(&b.left) {
                a = b;
            }
            let value = a.right.span().start as usize;
            done.push(start..value);
            self.edits.push(Edit { at: start..value, text: String::new() });
            if matches!(&a.right, Expression::ObjectExpression(o) if o.properties.is_empty()) {
                self.edits.push(Edit { at: own.span.end as usize..own.span.end as usize, text: OPEN.into() });
            }
            self.edits.push(Edit { at: self.end..self.end, text: format!("\n\n{} {}{semi}", if common { "export =" } else { "export default" }, own.name) });
            self.single = common;
            self.whole = Whole::Name(own.name.to_string());
        }
        // `const a = exports.a = b`
        for s in body {
            let Statement::VariableDeclaration(v) = s else { continue };
            for d in v.declarations.iter().filter(|_| matches!(self.whole, Whole::None)) {
                let (BindingPattern::BindingIdentifier(own), Some(Expression::AssignmentExpression(a))) = (&d.id, &d.init) else { continue };
                let AssignmentTarget::StaticMemberExpression(t) = &a.left else { continue };
                let name = t.property.name.to_string();
                if is_exports(&t.object).is_none() || local.contains_key(&name) {
                    continue;
                }
                done.push(range(a.left.span()));
                self.edits.push(Edit { at: a.span.start as usize..a.right.span().start as usize, text: String::new() });
                if is_open(&a.right) {
                    self.edits.push(Edit { at: own.span.end as usize..own.span.end as usize, text: OPEN.into() });
                }
                last.push(if own.name == name.as_str() { name.clone() } else { format!("{} as {name}", own.name) });
                local.insert(name, own.name.to_string());
            }
        }
        for s in body {
            let Statement::ExpressionStatement(e) = s else { continue };
            let Expression::AssignmentExpression(a) = &e.expression else { continue };
            let AssignmentTarget::StaticMemberExpression(t) = &a.left else { continue };
            if is_exports(&t.object).is_none() || is_module(&a.left) {
                continue;
            }
            let name = t.property.name.to_string();
            let left = range(a.left.span());
            if matches!(&a.right, Expression::AssignmentExpression(b) if matches!(&b.left, AssignmentTarget::StaticMemberExpression(t) if is_exports(&t.object).is_some())) {
                return Err(format!("line {} exports several names at once", m.line(left.start)));
            }
            done.push(left.clone());
            if let Whole::Name(w) = &self.whole {
                if w.is_empty() {
                    return Err(format!("line {} adds to `module.exports`, which has no name", m.line(left.start)));
                }
                self.joined = constant.is_none();
                let class = body.iter().any(|s| matches!(s, Statement::ClassDeclaration(c) if c.id.as_ref().is_some_and(|i| i.name == w.as_str())) || matches!(s, Statement::ExpressionStatement(e) if matches!(&e.expression, Expression::AssignmentExpression(a) if matches!(&a.right, Expression::ClassExpression(_)))));
                let same = matches!(&a.right, Expression::Identifier(i) if i.name == name.as_str());
                if class && common && (same || super::is_identifier(&name) && self.is_free(m, &name)) {
                    // TypeScript lets nobody add to a class with `=`.
                    let add = format!("Object.assign({w}, {{ {name} }}){semi}");
                    let at = range(e.span);
                    if same {
                        self.edits.push(Edit { at, text: add });
                    } else {
                        self.edits.push(Edit { at: left, text: format!("const {name}") });
                        self.edits.push(Edit { at: at.end..at.end, text: format!("\n{add}") });
                    }
                    self.more.push(name);
                    continue;
                }
                self.edits.push(Edit { at: range(t.object.span()), text: w.clone() });
                continue;
            }
            if local.contains_key(&name) {
                return Err(format!("line {} exports `{name}` once more", m.line(left.start)));
            }
            let at = range(e.span);
            match &a.right {
                Expression::Identifier(i) if m.has_name(&i.name) => {
                    last.push(if i.name == name.as_str() { name.clone() } else { format!("{} as {name}", i.name) });
                    local.insert(name, i.name.to_string());
                    let gone = m.lines_out(at);
                    self.edits.push(gone);
                }
                _ if super::is_identifier(&name) && self.is_free(m, &name) => {
                    self.edits.push(Edit { at: left, text: format!("export const {name}{}", if is_open(&a.right) { OPEN } else { "" }) });
                    local.insert(name.clone(), name);
                }
                _ => {
                    let own = (1..).map(|i| format!("{name}Value{}", if i == 1 { String::new() } else { i.to_string() })).find(|n| self.is_free(m, n)).unwrap_or_default();
                    self.edits.push(Edit { at: left, text: format!("const {own}") });
                    last.push(format!("{own} as {name}"));
                    local.insert(name, own);
                }
            }
        }
        // `exports.a()` in the rest of the file.
        for n in nodes.iter() {
            let AstKind::StaticMemberExpression(e) = n.kind() else { continue };
            let at = range(e.span);
            if is_exports(&e.object).is_none() || done.iter().any(|d| d.contains(&at.start)) {
                continue;
            }
            let to = match (&self.whole, local.get(e.property.name.as_str())) {
                (Whole::Name(w), _) if !w.is_empty() => format!("{w}.{}", e.property.name),
                (_, Some(l)) => l.clone(),
                _ => continue,
            };
            if constant.is_none() && matches!(nodes.parent_kind(n.id()), AstKind::AssignmentExpression(a) if a.left.span() == e.span) {
                return Err(format!("line {} sets `{}` later", m.line(at.start), e.property.name));
            }
            done.push(at.clone());
            self.edits.push(Edit { at, text: to });
        }
        if !last.is_empty() {
            self.edits.push(Edit { at: self.end..self.end, text: format!("\n\nexport {{ {} }}{semi}", last.join(", ")) });
            self.gap = false;
        }
        Ok(())
    }

    /// Whether `export` can say what is in an object.
    fn is_list(&self, m: &Module, o: &ObjectExpression) -> bool {
        !o.properties.is_empty() && o.properties.iter().all(|p| match p {
            ObjectPropertyKind::SpreadProperty(s) => matches!(&s.argument, Expression::CallExpression(c) if matches!(&c.callee, Expression::Identifier(i) if i.name == "require") && matches!(c.arguments.as_slice(), [Argument::StringLiteral(_)])),
            ObjectPropertyKind::MethodProperty(_) => false,
            ObjectPropertyKind::ObjectProperty(p) => {
                let name = p.key.static_name().and_then(|n| n.as_str().map(str::to_owned));
                name.is_some_and(|n| match &p.value {
                    Expression::Identifier(i) => m.has_name(&i.name),
                    _ => super::is_identifier(&n) && self.is_free(m, &n) && !m.text[range(p.value.span())].contains("this"),
                })
            }
        })
    }

    fn is_free(&self, m: &Module, name: &str) -> bool {
        !m.has_name(name) && !m.semantic.scoping().root_unresolved_references().keys().any(|k| k.as_str() == name)
    }

    /// `types` are those that comments declare, with whether an import says the same.
    pub fn finish(mut self, types: &[(String, bool)]) -> Vec<Edit> {
        let gap = if self.gap { "\n\n" } else { "\n" };
        let semi = self.semi;
        if self.single {
            // Types join what the file exports, since `export =` allows nothing beside it.
            let Whole::Name(w) = &self.whole else { return self.edits };
            let types: Vec<&str> = self.more.iter().map(String::as_str).chain(types.iter().map(|t| t.0.as_str()).filter(|t| t != w)).collect();
            if !types.is_empty() && !w.is_empty() {
                self.edits.push(Edit { at: self.end..self.end, text: format!("\n\ndeclare namespace {w} {{\n  export {{ {} }}{semi}\n}}", types.join(", ")) });
            }
            if types.is_empty() && self.joined {
                // Lets others import by name what was added.
                self.edits.push(Edit { at: self.end..self.end, text: format!("\n\ndeclare namespace {w} {{}}") });
            }
            return self.edits;
        }
        let known: Vec<&str> = types.iter().filter(|t| t.1).map(|t| t.0.as_str()).collect();
        if !known.is_empty() {
            self.edits.push(Edit { at: self.end..self.end, text: format!("{gap}export type {{ {} }}{semi}", known.join(", ")) });
        }
        self.edits
    }
}

/// The type of an object that others add to.
const OPEN: &str = ": Record<string, any>";

fn is_open(e: &Expression) -> bool {
    matches!(e, Expression::ObjectExpression(o) if o.properties.is_empty())
}

/// Code of an object's value as it stands at the start of a line.
fn outdented(source: &str, at: &Range<usize>) -> String {
    let line = &source[source[..at.start].rfind('\n').map_or(0, |i| i + 1)..];
    let indent = &line[..line.len() - line.trim_start().len()];
    source[at.clone()].replace(&format!("\n{indent}"), "\n")
}

/// `import a from "./a"` gets no `default` from a file that exports names now.
pub fn follow(e: &Engine, old: &Path, edit: &mut Value) {
    let word = old.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
    for f in e.files_mentioning(&word) {
        let uri = text::uri(&f);
        let Some(t) = e.text(&uri).filter(|t| t.contains("import ")) else { continue };
        let allocator = Allocator::default();
        let Some(m) = Module::read(&allocator, &f, &t) else { continue };
        for s in &m.semantic.nodes().program().body {
            let Statement::ImportDeclaration(i) = s else { continue };
            let Some([ImportDeclarationSpecifier::ImportDefaultSpecifier(d)]) = i.specifiers.as_ref().map(|s| s.as_slice()) else { continue };
            if leads_to(&f, value(&i.source), old) {
                let at = range(d.span);
                commonjs::add_edit(edit, &uri, json!({"range": text::range(&t, at.start, at.end), "newText": format!("* as {}", d.local.name)}));
            }
        }
    }
}
