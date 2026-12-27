//! Usages of exports in Vue, Svelte, Astro and MDX files, which TypeScript does not read. Those of
//! members need types, so they are not found.

use crate::graph::{Graph, Wanted, script_ranges};
use crate::text::{self, is_name_char, mentions};
use crate::{Engine, commonjs};
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// A place that uses the name, and what a rename has to write around the new one.
#[derive(Debug, PartialEq)]
struct Use {
    at: Range<usize>,
    before: String,
    after: String,
}

impl Use {
    fn plain(start: usize, len: usize) -> Use {
        Use { at: start..start + len, before: String::new(), after: String::new() }
    }

    /// `{ name }`, which stays the name of the property.
    fn short(start: usize, name: &str, store: &str) -> Use {
        Use { at: start..start + name.len(), before: format!("{name}: {store}"), after: String::new() }
    }
}

/// How a file calls what it imports.
struct Local<'n> {
    name: &'n str,
    /// The member of a namespace that is meant, for `import * as name`.
    member: Option<&'n str>,
}

struct Uses<'n> {
    local: &'n Local<'n>,
    offset: usize,
    out: Vec<Use>,
    /// Something else has the same name.
    hidden: bool,
}

impl Uses<'_> {
    fn add(&mut self, s: Span) {
        self.out.push(Use::plain(self.offset + s.start as usize, s.size() as usize));
    }

    fn member(&mut self, object: &str, property: &str, s: Span) {
        if self.local.member == Some(property) && self.local.name == object {
            self.add(s);
        }
    }

    /// `$count` is the value of the store `count` in Svelte.
    fn is_store(&self, name: &str) -> bool {
        name.strip_prefix('$') == Some(self.local.name)
    }
}

impl<'a> Visit<'a> for Uses<'_> {
    fn visit_import_declaration(&mut self, _: &ImportDeclaration<'a>) {}

    fn visit_binding_identifier(&mut self, b: &BindingIdentifier<'a>) {
        self.hidden |= b.name == self.local.name;
    }

    fn visit_identifier_reference(&mut self, i: &IdentifierReference<'a>) {
        if self.local.member.is_some() {
            return;
        }
        if i.name == self.local.name {
            self.add(i.span);
        } else if self.is_store(&i.name) {
            self.add(Span::new(i.span.start + 1, i.span.end));
        }
    }

    fn visit_object_property(&mut self, p: &ObjectProperty<'a>) {
        if p.shorthand && self.local.member.is_none() && let Expression::Identifier(i) = &p.value {
            let store = self.is_store(&i.name);
            if store || i.name == self.local.name {
                let start = self.offset + i.span.start as usize;
                self.out.push(Use::short(start, &i.name, if store { "$" } else { "" }));
            }
            return;
        }
        walk::walk_object_property(self, p);
    }

    fn visit_export_named_declaration(&mut self, d: &ExportNamedDeclaration<'a>) {
        for s in &d.specifiers {
            if s.local.name() == self.local.name && self.local.member.is_none() {
                let mut u = Use::plain(self.offset + s.local.span().start as usize, self.local.name.len());
                if s.span == s.local.span() || s.exported.span() == s.local.span() {
                    u.after = format!(" as {}", self.local.name);
                }
                self.out.push(u);
            }
        }
    }

    fn visit_static_member_expression(&mut self, m: &StaticMemberExpression<'a>) {
        if let Expression::Identifier(o) = &m.object {
            self.member(&o.name, &m.property.name, m.property.span);
        }
        walk::walk_static_member_expression(self, m);
    }

    fn visit_ts_qualified_name(&mut self, q: &TSQualifiedName<'a>) {
        if let TSTypeName::IdentifierReference(o) = &q.left {
            self.member(&o.name, &q.right.name, q.right.span);
        }
        walk::walk_ts_qualified_name(self, q);
    }

    fn visit_jsx_member_expression(&mut self, m: &JSXMemberExpression<'a>) {
        if let JSXMemberExpressionObject::IdentifierReference(o) = &m.object {
            self.member(&o.name, &m.property.name, m.property.span);
        }
        walk::walk_jsx_member_expression(self, m);
    }
}

/// The uses in some code, and whether something else there has the same name.
fn in_script(code: &str, offset: usize, local: &Local) -> (Vec<Use>, bool) {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::ts()).parse();
    let mut v = Uses { local, offset, out: Vec::new(), hidden: false };
    v.visit_program(&parsed.program);
    (v.out, v.hidden)
}

fn in_expression(code: &str, offset: usize, local: &Local, out: &mut Vec<Use>) {
    if mentions(code, local.name).next().is_none() && !code.contains('$') {
        return;
    }
    let allocator = Allocator::default();
    let wrapped = format!("({code}\n)");
    let parsed = Parser::new(&allocator, &wrapped, SourceType::tsx()).parse();
    if parsed.diagnostics.is_empty() {
        let mut v = Uses { local, offset: 0, out: Vec::new(), hidden: false };
        v.visit_program(&parsed.program);
        out.extend(v.out.into_iter().map(|u| Use { at: u.at.start - 1 + offset..u.at.end - 1 + offset, ..u }));
        return;
    }
    // `item in items`, `#each items as item`, `a = 1; b()`: not one expression.
    let mut quote = None;
    let mut last = 0;
    let mut plain = |r: Range<usize>| {
        let part = &code[r.clone()];
        for i in mentions(part, local.name) {
            let (before, after) = (part[..i].trim_end(), part[i + local.name.len()..].trim_start());
            let key = before.ends_with(['{', ',']) && after.starts_with(':');
            let member = before.ends_with('.') && !before.ends_with("...");
            let at = offset + r.start + i;
            match local.member {
                None if !key && !member => out.push(Use::plain(at, local.name.len())),
                Some(m) if !member && after.strip_prefix('.').is_some_and(|a| a.starts_with(m) && !a[m.len()..].starts_with(is_name_char)) => {
                    let gap = part.len() - after.len() + 1;
                    out.push(Use::plain(offset + r.start + gap, m.len()));
                }
                _ => {}
            }
        }
    };
    for (i, c) in code.char_indices() {
        match quote {
            None if matches!(c, '\'' | '"' | '`') => {
                plain(last..i);
                quote = Some(c);
            }
            Some(q) if q == c => {
                quote = None;
                last = i + 1;
            }
            _ => {}
        }
    }
    if quote.is_none() {
        plain(last..code.len());
    }
}

/// `MyButton` as Vue's templates may also write it.
fn kebab(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('-');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// The end of the `{ .. }` that opens at the start of a text.
fn closing(t: &str) -> Option<usize> {
    let (mut depth, mut quote) = (0, None);
    for (i, c) in t.char_indices() {
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '{') => depth += 1,
            (None, '}') => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

struct Markup<'t> {
    text: &'t str,
    vue: bool,
    mdx: bool,
    local: &'t Local<'t>,
    out: Vec<Use>,
}

impl Markup<'_> {
    /// The expressions in braces of a range.
    fn braces(&mut self, r: Range<usize>) {
        let mut at = r.start;
        while let Some(i) = self.text[at..r.end].find(if self.vue { "{{" } else { "{" }) {
            let open = at + i;
            let end = if self.vue { self.text[open..r.end].find("}}") } else { closing(&self.text[open..r.end]) };
            let Some(end) = end.map(|n| open + n) else { return };
            let mut begin = open + if self.vue { 2 } else { 1 };
            // `{#if a}`, `{:else if a}`, `{@html a}`
            if self.text[begin..end].starts_with(['#', ':', '@']) {
                begin += self.text[begin..end].find(char::is_whitespace).unwrap_or(end - begin);
            }
            in_expression(&self.text[begin..end], begin, self.local, &mut self.out);
            at = end + 1;
        }
    }

    fn tag(&mut self, start: usize) {
        let name = &self.text[start..];
        let name = &name[..name.find(|c: char| !(is_name_char(c) || matches!(c, '.' | '-' | ':'))).unwrap_or(name.len())];
        let (first, rest) = name.split_once('.').map_or((name, None), |(a, b)| (a, Some(b)));
        match self.local.member {
            Some(m) if first == self.local.name && rest == Some(m) => self.out.push(Use::plain(start + first.len() + 1, m.len())),
            None if first == self.local.name => self.out.push(Use::plain(start, first.len())),
            _ => {}
        }
    }

    /// From after a tag's name to its end.
    fn attributes(&mut self, mut at: usize) -> usize {
        let t = self.text;
        while let Some(c) = t[at..].chars().next() {
            if c == '>' {
                return at + 1;
            }
            if c == '{' {
                // `{...props}`, and `{name}` for `name={name}`.
                let Some(end) = closing(&t[at..]).map(|n| at + n) else { return t.len() };
                let inner = t[at + 1..end].trim();
                if inner == self.local.name && self.local.member.is_none() {
                    self.out.push(Use { at: at..end + 1, before: format!("{inner}={{"), after: "}".into() });
                } else {
                    let code = &t[at + 1..end];
                    let spread = code.trim_start().strip_prefix("...");
                    let begin = spread.map_or(at + 1, |s| end - s.len());
                    in_expression(&t[begin..end], begin, self.local, &mut self.out);
                }
                at = end + 1;
                continue;
            }
            if c.is_whitespace() || c == '/' {
                at += c.len_utf8();
                continue;
            }
            let name = &t[at..at + t[at..].find(|c: char| c.is_whitespace() || matches!(c, '=' | '>' | '{')).unwrap_or(t.len() - at)];
            // `use:action`, `transition:fade|local`
            if !self.vue && self.local.member.is_none() && let Some((kind, what)) = name.split_once(':')
                && ["use", "transition", "in", "out", "animate"].contains(&kind)
                && what.split(['|', '.']).next() == Some(self.local.name)
            {
                self.out.push(Use::plain(at + kind.len() + 1, self.local.name.len()));
            }
            let code = self.vue && name.starts_with([':', '@', '#', 'v']) && (!name.starts_with('v') || name.starts_with("v-"));
            at += name.len().max(1);
            if !t[at..].starts_with('=') {
                continue;
            }
            at += 1;
            match t[at..].chars().next() {
                Some(q @ ('"' | '\'')) => {
                    let end = t[at + 1..].find(q).map_or(t.len(), |n| at + 1 + n);
                    if code {
                        in_expression(&t[at + 1..end], at + 1, self.local, &mut self.out);
                    } else if !self.vue {
                        self.braces(at + 1..end);
                    }
                    at = (end + 1).min(t.len());
                }
                Some('{') if !self.vue => {
                    let Some(end) = closing(&t[at..]).map(|n| at + n) else { return t.len() };
                    in_expression(&t[at + 1..end], at + 1, self.local, &mut self.out);
                    at = end + 1;
                }
                _ => {}
            }
        }
        t.len()
    }

    /// Reads a part of the file that is markup.
    fn read(&mut self, r: Range<usize>) {
        let t = self.text;
        let mut at = r.start;
        while at < r.end {
            let next = t[at..r.end].find(|c| c == '<' || (c == '{' && !self.vue) || (c == '`' && self.mdx)).map_or(r.end, |i| at + i);
            if self.vue {
                self.braces(at..next);
            }
            let rest = &t[next..r.end];
            at = if rest.starts_with("<!--") {
                rest.find("-->").map_or(r.end, |i| next + i + 3)
            } else if rest.starts_with('`') {
                let ticks = &rest[..rest.find(|c| c != '`').unwrap_or(rest.len())];
                rest[ticks.len()..].find(ticks).map_or(next + ticks.len(), |i| next + 2 * ticks.len() + i)
            } else if rest.starts_with('{') {
                let end = closing(rest).map_or(r.end, |i| next + i + 1);
                self.braces(next..end);
                end
            } else if let Some(tag) = rest.strip_prefix("</") {
                self.tag(next + 2);
                next + 2 + tag.find('>').unwrap_or(tag.len())
            } else if rest.starts_with('<') && rest[1..].starts_with(|c: char| c.is_ascii_alphabetic()) {
                self.tag(next + 1);
                let name = rest[1..].find(|c: char| c.is_whitespace() || matches!(c, '>' | '/')).unwrap_or(rest.len() - 1);
                let end = self.attributes(next + 1 + name);
                if rest.starts_with("<style") { t[end..].find("</style").map_or(r.end, |i| end + i) } else { end }
            } else {
                next + rest.chars().next().map_or(1, char::len_utf8)
            };
        }
    }
}

/// All uses in a file, besides the import itself.
fn uses(path: &Path, text: &str, local: &Local) -> (Vec<Use>, bool) {
    let kind = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let scripts = script_ranges(path, text);
    let (mut out, mut hidden) = (Vec::new(), false);
    for r in &scripts {
        let (found, other) = in_script(&text[r.clone()], r.start, local);
        out.extend(found);
        hidden |= other;
    }
    let vue = kind == "vue";
    // Without `setup`, a template sees what the component returns and not what the file imports.
    let setup = scripts.iter().any(|r| text[..r.start].rfind("<script").is_some_and(|o| text[o..r.start].contains(" setup")));
    if vue && !setup {
        return (out, hidden);
    }
    let mut m = Markup { text, vue, mdx: kind == "mdx", local, out: Vec::new() };
    let mut at = 0;
    for r in scripts.iter().cloned().chain(std::iter::once(text.len()..text.len())) {
        m.read(at.min(r.start)..r.start);
        at = r.end;
    }
    out.append(&mut m.out);
    let other = kebab(local.name);
    if vue && other.contains('-') && local.member.is_none() {
        for open in ["<", "</"] {
            let tags = text.match_indices(&format!("{open}{other}")).map(|(i, m)| i + m.len()).collect::<Vec<_>>();
            let whole = tags.into_iter().filter(|e| !text[*e..].starts_with(|c| is_name_char(c) || c == '-'));
            out.extend(whole.map(|e| Use::plain(e - other.len(), other.len())));
        }
    }
    out.sort_by_key(|u| u.at.start);
    out.dedup();
    (out, hidden)
}

struct Named {
    path: std::path::PathBuf,
    text: String,
    uses: Vec<Use>,
}

/// Every place outside TypeScript's sight that uses the export declared at a position. For a rename
/// only those that change with it.
fn everywhere(e: &Engine, p: &Value, rename: bool) -> Result<Vec<Named>, Value> {
    let Some(uri) = p["textDocument"]["uri"].as_str() else { return Ok(Vec::new()) };
    let Some(source) = e.text(uri) else { return Ok(Vec::new()) };
    let word = text::word_at(&source, text::offset(&source, &p["position"])).to_owned();
    if word.is_empty() || !e.has_components() {
        return Ok(Vec::new());
    }
    let mut declared = commonjs::definitions(e, uri, &p["position"])?;
    if declared.is_empty() {
        declared.push(json!({"uri": uri, "range": {"start": p["position"]}}));
    }
    let mut places: Vec<(PathBuf, usize)> = Vec::new();
    for d in &declared {
        let line = d["range"]["start"]["line"].as_u64().unwrap_or(0) as usize + 1;
        places.extend(d["uri"].as_str().and_then(text::path_of).map(|p| (p, line)));
    }
    // Most names are not exports, and to know all the project's imports takes a while.
    places.retain(|(p, line)| crate::graph::exports(p, *line, &word));
    if places.is_empty() {
        return Ok(Vec::new());
    }
    let g = e.graph();
    let mut wanted = Vec::new();
    for (path, line) in &places {
        let Some(file) = g.at(path) else { continue };
        wanted.extend(g.files[file].exports.iter().find(|x| x.is_at(*line, &word)).map(|x| (file, Wanted::Name(x.name.clone()))));
    }
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (i, f) in g.files.iter().enumerate().filter(|(_, f)| crate::graph::is_mixed(&f.path)) {
        let Ok(text) = std::fs::read_to_string(&f.path) else { continue };
        let uses = in_file(&g, i, &text, &wanted, rename.then_some(word.as_str()));
        if !uses.is_empty() {
            out.push(Named { path: f.path.clone(), text, uses });
        }
    }
    Ok(out)
}

fn in_file(g: &Graph, file: usize, text: &str, wanted: &[(usize, Wanted)], rename: Option<&str>) -> Vec<Use> {
    let f = &g.files[file];
    let links = |line: usize, name: &Wanted| f.links.iter().filter(|l| l.line == line && l.wanted.contains(name)).map(|l| l.target).collect::<Vec<_>>();
    let is_it = |line: usize, name: &str| {
        let name = Wanted::Name(name.to_owned());
        // A namespace leads to all that is in it.
        let one = |t: usize| {
            let found = g.find(t, &name);
            !found.iter().any(|x| x.wanted == Wanted::All) && found.iter().any(|x| wanted.contains(&(x.file, x.wanted.clone())))
        };
        links(line, &name).into_iter().any(one)
    };
    // The members of a namespace that are meant.
    let members = |module: usize, local: &str, out: &mut Vec<Use>| {
        let names: BTreeSet<String> = wanted.iter().flat_map(|w| g.names_for(module, w)).collect();
        for n in names.iter().filter(|n| rename.is_none_or(|w| w == *n)) {
            out.extend(uses(&f.path, text, &Local { name: local, member: Some(n) }).0);
        }
    };
    let mut out = Vec::new();
    for r in script_ranges(&f.path, text) {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &text[r.clone()], SourceType::ts()).parse();
        let at = |s: Span| r.start + s.start as usize;
        for s in &parsed.program.body {
            let Statement::ImportDeclaration(d) = s else { continue };
            let line = text[..at(d.span)].matches('\n').count() + 1;
            for s in d.specifiers.iter().flatten() {
                match s {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let name = s.imported.name();
                        for t in links(line, &Wanted::Name(name.to_string())) {
                            if let Some(module) = g.namespace(t, &name) {
                                members(module, &s.local.name, &mut out);
                            }
                        }
                        if !is_it(line, &name) || rename.is_some_and(|w| name != w) {
                            continue;
                        }
                        let whole = s.imported.span() == s.local.span;
                        let mut import = Use::plain(at(s.imported.span()), name.len());
                        if whole || rename.is_none() {
                            let (found, hidden) = uses(&f.path, text, &Local { name: &s.local.name, member: None });
                            if hidden && rename.is_some() {
                                // The safe way: only the import knows the new name.
                                import.after = format!(" as {name}");
                            } else {
                                out.extend(found);
                            }
                        }
                        out.push(import);
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                        if rename.is_none() && is_it(line, "default") {
                            out.push(Use::plain(at(s.local.span), s.local.name.len()));
                            out.extend(uses(&f.path, text, &Local { name: &s.local.name, member: None }).0);
                        }
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                        for t in links(line, &Wanted::All) {
                            members(t, &s.local.name, &mut out);
                        }
                    }
                }
            }
        }
    }
    out.sort_by_key(|u| u.at.start);
    out.dedup();
    out
}

pub fn usages(e: &Engine, p: &Value, found: &mut Vec<Value>) -> Result<(), Value> {
    for f in everywhere(e, p, false)? {
        let uri = text::uri(&f.path);
        found.extend(f.uses.iter().map(|u| json!({"uri": uri, "range": text::range(&f.text, u.at.start, u.at.end)})));
    }
    Ok(())
}

/// Adds to an edit what a rename has to change in these files.
pub fn rename(e: &Engine, p: &Value, edit: &mut Value) -> Result<(), Value> {
    if edit.is_null() {
        return Ok(());
    }
    let new = p["newName"].as_str().unwrap_or("");
    for f in everywhere(e, p, true)? {
        let uri = text::uri(&f.path);
        for u in &f.uses {
            let old = &f.text[u.at.clone()];
            let name = if old.contains('-') { kebab(new) } else { new.to_owned() };
            commonjs::add_edit(edit, &uri, json!({"range": text::range(&f.text, u.at.start, u.at.end), "newText": format!("{}{name}{}", u.before, u.after)}));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renamed(file: &str, text: &str, name: &str, member: Option<&str>) -> String {
        let (found, _) = uses(Path::new(file), text, &Local { name, member });
        let mut out = text.to_owned();
        for u in found.iter().rev() {
            out.replace_range(u.at.clone(), &format!("{}N{}", u.before, u.after));
        }
        out
    }

    #[test]
    fn vue_templates() {
        let t = "<script setup lang=\"ts\">\nconst a = fmt(1), o = { fmt, b: x.fmt }\n</script>\n<template>\n  <p :a=\"fmt(b)\" b=\"fmt\" @c=\"d = fmt; e()\" v-for=\"x in fmt\">fmt {{ fmt(x.fmt, 'fmt') }}</p>\n</template>\n<style>fmt {}</style>";
        let want = "<script setup lang=\"ts\">\nconst a = N(1), o = { fmt: N, b: x.fmt }\n</script>\n<template>\n  <p :a=\"N(b)\" b=\"fmt\" @c=\"d = N; e()\" v-for=\"x in N\">fmt {{ N(x.fmt, 'fmt') }}</p>\n</template>\n<style>fmt {}</style>";
        assert_eq!(renamed("a.vue", t, "fmt", None), want);
        assert_eq!(renamed("a.vue", "<script setup></script><template><MyBox a><my-box/><my-box-b/></MyBox></template>", "MyBox", None), "<script setup></script><template><N a><N/><my-box-b/></N></template>");
        assert_eq!(renamed("a.vue", "<script></script><template>{{ fmt }}</template>", "fmt", None), "<script></script><template>{{ fmt }}</template>");
    }

    #[test]
    fn svelte_astro_and_mdx() {
        let t = "<script>\n$count += 1; count.set(2)\n</script>\n{#if $count > 1}<A {count} b={count} c=\"x {count}\" use:count>count</A>{/if}\n{#each count as c}{c.count}{/each}";
        let want = "<script>\n$N += 1; N.set(2)\n</script>\n{#if $N > 1}<A count={N} b={N} c=\"x {N}\" use:N>count</A>{/if}\n{#each N as c}{c.count}{/each}";
        assert_eq!(renamed("a.svelte", t, "count", None), want);
        assert_eq!(renamed("a.astro", "---\nui.Box; Box\n---\n<ui.Box a={ui.Box}>{x && <ui.Box>Box</ui.Box>}</ui.Box>", "ui", Some("Box")), "---\nui.N; Box\n---\n<ui.N a={ui.N}>{x && <ui.N>Box</ui.N>}</ui.N>");
        assert_eq!(renamed("a.mdx", "# Box\n\n`<Box>` <Box/>\n\n```\n<Box/>\n```\n{Box}", "Box", None), "# Box\n\n`<Box>` <N/>\n\n```\n<Box/>\n```\n{N}");
    }
}
