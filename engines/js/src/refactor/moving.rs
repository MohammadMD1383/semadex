//! Move declarations to another file, after TypeScript 6 (`services/refactors/moveToFile.ts`).
//! Imports follow in every file that can be changed safely. For the others, such as those with
//! `import * as x` or `export *`, the old file goes on exporting what was moved.

use super::extract::{above, begins_line, first_overload, gives_property};
use super::scope::{self, Facts, Picked, Selection};
use super::{Edit, File, Refactoring, Refusal, bytes, changes, requires, with_file};
use crate::{Answer, Engine, failure, text};
use serde_json::{Value, json};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, SourceFile, Symbol, SymbolFlags};
use tsrs_core::P;

pub const ID: &str = "move";

struct Name {
    name: &'static str,
    symbol: P<Symbol>,
    exported: bool,
}

impl Name {
    fn is_value(&self) -> bool {
        self.symbol.flags().intersects(SymbolFlags::Value)
    }

    fn specifier(&self) -> String {
        if self.is_value() { self.name.into() } else { format!("type {}", self.name) }
    }
}

struct Moved {
    /// In their order, not always side by side: `Menu.Item = Item` comes along with `Menu`.
    statements: Vec<P<Node>>,
    names: Vec<Name>,
}

/// Offered for declarations at the top of a file: whole ones, or one whose name is at the place.
pub fn offered(f: &mut File, range: &Range<usize>) -> Option<Refactoring> {
    if !is_module(f.file) && requires::is_commonjs(Path::new(f.file.file_name()), f.text) {
        return requires::offered(Path::new(f.file.file_name()), f.text, range);
    }
    let moved = selected(f, range)?;
    let first = moved.first().and_then(|s| declared_names(*s).first().map(|n| n.text())).unwrap_or("moved");
    let old = PathBuf::from(f.file.file_name());
    let extension = old.extension().and_then(|e| e.to_str()).unwrap_or("ts");
    let taken = |n: &str| old.with_file_name(format!("{n}.{extension}")).exists();
    let base = (0..).map(|i| if i == 0 { first.to_owned() } else { format!("{first}{i}") }).find(|n| !taken(n))?;
    Some(Refactoring {
        title: "Move to another file".into(),
        kind: "refactor.move",
        id: ID.into(),
        new_name: Some(format!("{base}.{extension}")),
        outcome: check(f, moved).map(|_| Vec::new()),
    })
}

fn selected(f: &mut File, range: &Range<usize>) -> Option<Vec<P<Node>>> {
    let all = f.statements();
    let picked = match Selection::of(f, range.clone()) {
        Ok(Some(Selection { picked: Picked::Statements(s), .. })) => s,
        _ => {
            let named = |s: &&P<Node>| declared_names(**s).iter().any(|n| f.start(*n) <= range.start && range.end <= f.end(*n));
            vec![*all.iter().find(named)?]
        }
    };
    if !picked.iter().all(|s| all.contains(s)) || picked.iter().all(|s| declared_names(*s).is_empty()) {
        return None;
    }
    // Overloads stay together.
    let from = all.iter().position(|s| *s == first_overload(picked[0]))?;
    let mut to = all.iter().position(|s| Some(s) == picked.last())?;
    while all.get(to + 1).is_some_and(|n| n.kind() == Kind::FunctionDeclaration && first_overload(*n) == first_overload(all[to])) {
        to += 1;
    }
    let mut out = all[from..=to].to_vec();
    for s in all {
        if !out.contains(&s) && gives_property(f, s).is_some_and(|(_, d, _)| out.iter().any(|o| o.contains(Some(d)))) {
            out.push(s);
        }
    }
    out.sort_by_key(|s| s.pos());
    Some(out)
}

/// The first and last of each group of statements that stand side by side.
fn groups(f: &File, statements: &[P<Node>]) -> Vec<(P<Node>, P<Node>)> {
    let all = f.statements();
    let place = |s: P<Node>| all.iter().position(|o| *o == s);
    let mut out: Vec<(P<Node>, P<Node>)> = Vec::new();
    for &s in statements {
        match out.last_mut() {
            Some((_, last)) if place(*last).map(|i| i + 1) == place(s) => *last = s,
            _ => out.push((s, s)),
        }
    }
    out
}

/// The names a statement declares.
pub fn declared_names(s: P<Node>) -> Vec<P<Node>> {
    use Kind::*;
    let mut out = Vec::new();
    match s.kind() {
        FunctionDeclaration | ClassDeclaration | InterfaceDeclaration | TypeAliasDeclaration | EnumDeclaration | ModuleDeclaration => {
            out.extend(s.name().filter(|n| n.kind() == Identifier));
        }
        VariableStatement => scope::walk(s, &mut |n| {
            if matches!(n.kind(), VariableDeclaration | BindingElement) {
                out.extend(n.name().filter(|n| n.kind() == Identifier));
            }
            matches!(n.kind(), VariableStatement | VariableDeclarationList | VariableDeclaration | BindingElement | ObjectBindingPattern | ArrayBindingPattern)
        }),
        _ => {}
    }
    out
}

pub fn is_module(file: P<SourceFile>) -> bool {
    file.external_module_indicator().is_some() && file.common_js_module_indicator().is_none()
}

fn check(f: &mut File, statements: Vec<P<Node>>) -> Result<Moved, Refusal> {
    if !is_module(f.file) {
        return Err("the file has no `import` or `export`, so other files see its names in another way".into());
    }
    let mut names: Vec<Name> = Vec::new();
    for &s in &statements {
        let declared = declared_names(s);
        if declared.is_empty() && !gives_property(f, s).is_some_and(|(_, d, _)| statements.iter().any(|o| o.contains(Some(d)))) {
            return Err(format!("only declarations can be moved, and line {} is none", f.line(f.start(s))));
        }
        if s.modifier_flags().intersects(ModifierFlags::Default) {
            return Err("a default export can't be moved; give it a name first".into());
        }
        let exported = s.modifier_flags().intersects(ModifierFlags::Export);
        for n in declared {
            let Some(symbol) = f.checker.get_symbol_at_location_exported(n) else { continue };
            if symbol.declarations().iter().any(|d| !statements.iter().any(|s| s.contains(Some(*d)))) {
                return Err(format!("`{}` has other declarations outside the range", n.text()));
            }
            if !names.iter().any(|o| o.name == n.text()) {
                names.push(Name { name: n.text(), symbol, exported });
            }
        }
    }
    let moved = |n: P<Node>| statements.iter().any(|s| s.contains(Some(n)));
    for n in &names {
        let used = f.checker.get_references_to_symbol_in_file(f.file, n.symbol);
        if let Some(w) = used.into_iter().find(|&u| !moved(u) && ast::is_write_access(u)) {
            return Err(format!("line {} assigns `{}`, which only works in its own file", f.line(f.start(w)), n.name));
        }
    }
    Ok(Moved { statements, names })
}

// Paths

#[derive(Clone, Copy, PartialEq)]
pub enum Style {
    Bare,
    /// `./a.js` for `a.ts`.
    Js,
    Ts,
}

/// The style of most of its imports.
fn style_of(file: P<SourceFile>) -> Style {
    let mut counts = [0; 3];
    for t in file.imports().iter().map(|i| i.text()).filter(|t| t.starts_with('.') && !t.ends_with(".d.ts")) {
        let style = match Path::new(t).extension().and_then(|e| e.to_str()) {
            Some("js" | "mjs" | "cjs" | "jsx") => Style::Js,
            Some("ts" | "mts" | "cts" | "tsx") => Style::Ts,
            // Says nothing about code.
            Some("json" | "css" | "scss" | "sass" | "less" | "svg" | "png") => continue,
            _ => Style::Bare,
        };
        counts[style as usize] += 1;
    }
    [Style::Js, Style::Ts, Style::Bare].into_iter().max_by_key(|s| counts[*s as usize]).unwrap_or(Style::Bare)
}

fn has_relative(file: P<SourceFile>) -> bool {
    file.imports().iter().any(|i| i.text().starts_with('.'))
}

/// `react` or `@types/react` of an import that names a package.
pub fn package(module: &str) -> Option<&str> {
    if module.starts_with(['.', '/', '#']) {
        return None;
    }
    let end = module.match_indices('/').nth(usize::from(module.starts_with('@'))).map_or(module.len(), |(i, _)| i);
    Some(&module[..end])
}

/// In a repository of several packages, one may have what another has not.
pub fn has_package(file: &Path, name: &str) -> bool {
    file.ancestors().skip(1).any(|d| crate::pnp::real(&d.join("node_modules").join(name)).exists())
}

/// How files here write the names of their neighbours.
pub fn style(f: &File) -> Style {
    if has_relative(f.file) {
        return style_of(f.file);
    }
    let here = Path::new(f.file.file_name());
    let near = |s: &P<SourceFile>| here.components().zip(Path::new(s.file_name()).components()).take_while(|(a, b)| a == b).count();
    let own = f.program.source_files().iter().copied().filter(|s| !s.is_declaration_file() && !s.file_name().contains("/node_modules/") && has_relative(*s));
    own.max_by_key(near).map_or(Style::Bare, style_of)
}

pub fn specifier(from: &Path, to: &Path, style: Style) -> String {
    let base: Vec<_> = from.parent().into_iter().flat_map(Path::components).collect();
    let target: Vec<_> = to.components().collect();
    let same = base.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let up = base.len() - same;
    let mut parts: Vec<String> = vec![if up == 0 { ".".into() } else { vec![".."; up].join("/") }];
    parts.extend(target[same..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    let whole = parts.join("/");
    let (stem, extension) = whole.rsplit_once('.').unwrap_or((&whole, ""));
    match style {
        Style::Ts => whole.clone(),
        Style::Js => format!("{stem}.{}", match extension {
            "mts" | "mjs" => "mjs",
            "cts" | "cjs" => "cjs",
            _ => "js",
        }),
        Style::Bare if matches!(extension, "mts" | "mjs") => format!("{stem}.mjs"),
        Style::Bare => stem.strip_suffix("/index").filter(|s| !s.is_empty()).unwrap_or(stem).to_owned(),
    }
}

/// What a relative path means, whichever way it is written.
pub fn canonical(folder: &Path, module: &str) -> PathBuf {
    let whole = normal(&folder.join(module));
    let source = whole.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" | "cts" | "cjs"));
    let bare = if source { whole.with_extension("") } else { whole };
    if bare.ends_with("index") { bare.parent().unwrap_or(&bare).to_owned() } else { bare }
}

/// `a/b/../c` without the detour.
pub fn normal(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn quote(f: &File) -> char {
    if f.text.matches('\'').count() > f.text.matches('"').count() { '\'' } else { '"' }
}

fn quoted(f: &File, s: &str) -> String {
    let q = quote(f);
    format!("{q}{s}{q}")
}

/// `import { a, type B } from "./c"`, with `type` in front when there are only types.
pub fn line(f: &File, keyword: &str, specifiers: &[String], module: &str) -> String {
    let types = specifiers.iter().all(|s| s.starts_with("type "));
    let list: Vec<&str> = specifiers.iter().map(|s| if types { &s[5..] } else { s.as_str() }).collect();
    format!("{keyword}{} {} from {}{}", if types { " type" } else { "" }, braces(f, &list.join(", ")), quoted(f, module), f.semi)
}

/// `{ a, b }`, or `{a, b}` where the file writes that.
fn braces(f: &File, names: &str) -> String {
    let tight = f.text.lines().filter(|l| l.starts_with("import ")).filter_map(|l| l.split_once('{')).find(|(_, l)| !l.is_empty()).is_some_and(|(_, l)| !l.starts_with(' '));
    if tight { format!("{{{names}}}") } else { format!("{{ {names} }}") }
}

// Imports

pub fn resolves_to(f: &File, module: P<Node>, file: &Path) -> bool {
    let found = f.program.get_resolved_module_from_module_specifier(f.file, module).map_or("", |r| r.resolved_file_name);
    if !found.is_empty() || !module.text().starts_with('.') {
        return Path::new(found) == file;
    }
    // A file of two projects can be open in the one with other rules for paths.
    let here = Path::new(f.file.file_name());
    let wanted = normal(&here.parent().unwrap_or(here).join(module.text()));
    let bare = |p: &Path| p.with_extension("");
    wanted == bare(file) || wanted.extension().is_some_and(|e| e.to_str().is_some_and(|e| matches!(e, "js" | "mjs" | "cjs" | "jsx" | "ts"))) && bare(&wanted) == bare(file) || file.file_stem().is_some_and(|s| s == "index") && Some(wanted.as_path()) == file.parent()
}

/// The names in braces of an import or export.
pub fn specifiers(s: P<Node>) -> &'static [P<Node>] {
    let list = match s.kind() {
        Kind::ImportDeclaration => clause_of(s).and_then(|c| c.as_import_clause().named_bindings).filter(|b| b.kind() == Kind::NamedImports),
        Kind::ExportDeclaration => s.as_export_declaration().export_clause.filter(|c| c.kind() == Kind::NamedExports),
        _ => None,
    };
    list.map_or(&[], |l| l.elements())
}

/// What an import statement brings in. Other statements have no clause.
pub fn clause_of(s: P<Node>) -> Option<P<Node>> {
    if s.kind() == Kind::ImportDeclaration { s.import_clause() } else { None }
}

pub fn imported_name(s: P<Node>) -> &'static str {
    s.property_name().or(s.name()).map_or("", |n| n.text())
}

/// All of an import statement but some names, or `None` when nothing is left.
pub fn without(f: &File, s: P<Node>, gone: &[P<Node>]) -> Option<String> {
    let kept: Vec<P<Node>> = specifiers(s).iter().copied().filter(|e| !gone.contains(e)).collect();
    let clause = clause_of(s);
    let default = clause.and_then(|c| c.name()).filter(|_| !clause.is_some_and(|c| gone.contains(&c)));
    let bindings = clause.and_then(|c| c.as_import_clause().named_bindings).filter(|b| b.kind() == Kind::NamespaceImport && !gone.contains(b));
    if kept.is_empty() && default.is_none() && bindings.is_none() {
        return None;
    }
    let mut parts: Vec<String> = default.or(bindings).into_iter().map(|n| f.slice(n).to_owned()).collect();
    if default.is_some() {
        parts.extend(bindings.map(|n| f.slice(n).to_owned()));
    }
    if let (Some(&first), Some(&last)) = (kept.first(), kept.last()) {
        let several = f.line(f.start(first)) != f.line(f.start(s)) && f.line(f.start(last)) != f.line(f.start(s));
        let names: Vec<&str> = kept.iter().map(|e| f.slice(*e)).collect();
        parts.push(match several {
            true => format!("{{\n{0}{1},\n}}", f.unit, names.join(&format!(",\n{}", f.unit))),
            false => braces(f, &names.join(", ")),
        });
    }
    let type_ = if f.slice(s).trim_start_matches("import").trim_start_matches("export").trim_start().starts_with("type ") { " type" } else { "" };
    let keyword = if s.kind() == Kind::ImportDeclaration { "import" } else { "export" };
    // From the module's name on, with `with { ... }`.
    let module = module_of(s)?;
    Some(format!("{keyword}{type_} {} from {}", parts.join(", "), &f.text[f.start(module)..f.end(s)]))
}

pub fn module_of(s: P<Node>) -> Option<P<Node>> {
    match s.kind() {
        Kind::ImportDeclaration => Some(s.as_import_declaration().module_specifier),
        Kind::ExportDeclaration => s.as_export_declaration().module_specifier,
        _ => None,
    }
}

/// Takes whole lines out, with one of the empty lines around them.
pub fn removal(f: &File, first: P<Node>, last: P<Node>) -> Edit {
    let (start, end) = (f.start(first), f.end(last));
    if !begins_line(f, start) || !f.text[end..f.line_end(end)].trim().is_empty() {
        return Edit { at: start..end, text: String::new() };
    }
    let from = above(f, first);
    let next = f.text[end..].find('\n').map_or(f.text.len(), |i| end + i + 1);
    let gap = |t: &str| t.starts_with('\n') || t.starts_with("\r\n");
    let alone = from == 0 || f.text[..from].ends_with("\n\n") || f.text[..from].ends_with("\r\n\r\n");
    let to = if alone && gap(&f.text[next..]) { next + f.text[next..].find('\n').map_or(0, |i| i + 1) } else { next };
    Edit { at: from..to, text: String::new() }
}

// The other files

#[derive(Default)]
struct Others {
    edits: Vec<(String, Value)>,
    /// Some file has to find the names where they were.
    keep: bool,
}

/// Changes the imports of one file. The answer says whether it still needs the old file to have
/// the names, and whether it was changed.
fn importer(f: &mut File, names: &[(String, bool)], old: &Path, new: &Path, others: &[PathBuf]) -> (bool, Vec<Edit>) {
    let (mut keep, mut edits) = (false, Vec::new());
    let mut style_here = None;
    for &module in f.file.imports() {
        let Some(s) = ast::find_ancestor(module, |n| n.parent() == Some(f.file.as_node())) else { continue };
        let plain = module_of(s) == Some(module);
        if !resolves_to(f, module, old) {
            // Through another file, which gets them from the old one.
            let through = plain && specifiers(s).iter().any(|e| names.iter().any(|(n, _)| n == imported_name(*e)));
            let changed = others.iter().any(|o| resolves_to(f, module, o));
            keep |= through && !changed;
            continue;
        }
        let gone: Vec<P<Node>> = specifiers(s).iter().copied().filter(|e| names.iter().any(|(n, _)| n == imported_name(*e))).collect();
        if !plain || specifiers(s).is_empty() {
            // Not `import "./a"` or a default import, which need none of the names.
            let clause = clause_of(s).map(|c| c.as_import_clause().named_bindings.is_some());
            keep |= !plain || s.kind() == Kind::ExportDeclaration || clause == Some(true);
            continue;
        }
        if gone.is_empty() {
            continue;
        }
        if new == Path::new(f.file.file_name()) {
            // The names arrive here themselves.
            edits.push(match without(f, s, &gone) {
                Some(text) => Edit { at: f.start(s)..f.end(s), text },
                None => removal(f, s, s),
            });
            keep |= gone.iter().any(|g| g.property_name().is_some()) || s.kind() == Kind::ExportDeclaration;
            continue;
        }
        let old_text = module.text();
        let style = *style_here.get_or_insert_with(|| {
            let own = old_text.starts_with('.').then(|| style_of(f.file));
            own.unwrap_or_else(|| style(f))
        });
        let types = f.slice(s).split_whitespace().nth(1) == Some("type");
        let list: Vec<String> = gone.iter().map(|g| f.slice(*g)).map(|t| if types { format!("type {t}") } else { t.to_owned() }).collect();
        let to = specifier(Path::new(f.file.file_name()), new, style);
        let added = line(f, if s.kind() == Kind::ImportDeclaration { "import" } else { "export" }, &list, &to);
        let text = without(f, s, &gone).map_or(added.clone(), |rest| format!("{rest}\n{added}"));
        edits.push(Edit { at: f.start(s)..f.end(s), text });
    }
    (keep, edits)
}

fn others(e: &Engine, names: &[(String, bool)], old: &Path, new: &Path) -> Result<Others, Value> {
    let mut out = Others::default();
    let mut files: Vec<PathBuf> = Vec::new();
    for (n, _) in names.iter().filter(|(_, exported)| *exported) {
        e.load_projects_with(n, true);
        for file in e.files_mentioning(n) {
            let source = file.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"));
            if source && file != old && !files.contains(&file) {
                files.push(file);
            }
        }
    }
    let exported: Vec<(String, bool)> = names.iter().filter(|(_, exported)| *exported).cloned().collect();
    // First which files change, because others can get the names through them.
    let mut changed: Vec<PathBuf> = Vec::new();
    for file in &files {
        if !with_file(e, &text::uri(file), |f| importer(f, &exported, old, new, &[]).1)?.is_empty() {
            changed.push(file.clone());
        }
    }
    for file in &files {
        let uri = text::uri(file);
        let (keep, edits) = with_file(e, &uri, |f| {
            let (keep, edits) = importer(f, &exported, old, new, &changed);
            (keep, if edits.is_empty() || file == new { Value::Null } else { changes(f, &uri, edits)["changes"][&uri].take() })
        })?;
        out.keep |= keep;
        if !edits.is_null() {
            out.edits.push((uri, edits));
        }
    }
    // Nobody here imports them, so somebody else may.
    out.keep |= !exported.is_empty() && changed.is_empty();
    Ok(out)
}

// The two files

/// The names in this code, by the symbol or, in an `export { a }`, by their text.
pub fn uses(f: &mut File, statements: &[P<Node>]) -> (Facts, Vec<&'static str>) {
    let mut listed = Vec::new();
    for &s in statements.iter().filter(|s| s.kind() == Kind::ExportDeclaration && s.as_export_declaration().module_specifier.is_none()) {
        listed.extend(specifiers(s).iter().map(|e| imported_name(*e)));
    }
    (Facts::of(f, statements), listed)
}

/// Whether the code reads a variable or class while its file is being loaded.
fn when_loaded(facts: &Facts, statements: &[P<Node>], symbol: P<Symbol>) -> bool {
    let lazy = symbol.flags().intersects(SymbolFlags::Function) || !symbol.flags().intersects(SymbolFlags::Value);
    !lazy && is_early(facts, statements, symbol)
}

fn is_early(facts: &Facts, statements: &[P<Node>], symbol: P<Symbol>) -> bool {
    let extended = |n: P<Node>| {
        let base = |c: P<Node>| ast::is_class_like(c) && statements.contains(&c) && ast::get_class_extends_heritage_element(c).is_some_and(|b| b.contains(Some(n)));
        ast::find_ancestor(n, base).is_some()
    };
    facts.of_symbol(symbol).any(|u| (!u.nested || extended(u.node)) && !ast::is_part_of_type_node(u.node))
}

struct Files {
    new_file: String,
    old: Vec<Edit>,
    /// Imports that the new file needs, and the code.
    imports: Vec<String>,
    code: String,
    /// Names in it that mean something global.
    global: Vec<&'static str>,
}

/// The names that mean something global here.
fn global(f: &File, facts: &Facts) -> Vec<&'static str> {
    facts.uses.iter().filter(|u| u.node.kind() == Kind::Identifier && scope::declarations(f, u.symbol).next().is_none()).map(|u| u.node.text()).collect()
}

/// Adds `export` to declarations that have none.
pub fn exports(f: &File, statements: &[P<Node>], names: &[&str]) -> Vec<Edit> {
    let mut out = Vec::new();
    for &s in statements {
        let wanted = declared_names(s).iter().any(|n| names.contains(&n.text())) && !s.modifier_flags().intersects(ModifierFlags::Export);
        if wanted {
            let decorator = s.modifiers().and_then(|m| m.nodes().iter().copied().rfind(|m| m.kind() == Kind::Decorator));
            let at = decorator.map_or(f.start(s), |d| tsrs_scanner::skip_trivia(f.text, f.end(d) as u32) as usize);
            out.push(Edit { at: at..at, text: "export ".into() });
        }
    }
    out
}

pub fn has_jsx(nodes: &[P<Node>]) -> bool {
    let mut found = false;
    for &s in nodes {
        scope::walk(s, &mut |n| {
            found |= matches!(n.kind(), Kind::JsxElement | Kind::JsxSelfClosingElement | Kind::JsxFragment);
            !found
        });
    }
    found
}

/// Code that goes to the file `new`, and what stays.
pub struct Leaving<'a> {
    pub inside: &'a Facts,
    pub outside: &'a Facts,
    /// Names in an `export { a }`.
    pub listed: &'a [&'static str],
    pub jsx: bool,
    pub new: &'a Path,
}

pub struct Taken {
    /// Imports that only the leaving code used are removed.
    pub edits: Vec<Edit>,
    /// Imports that the leaving code needs.
    pub imports: Vec<String>,
    /// The last import that stays.
    kept: Option<P<Node>>,
    first: Option<P<Node>>,
}

/// `/** @import { A } from "./a" */` for the types that the comments of the moved code name.
fn types_of_comments(f: &File, code: &str, old: &Path, new: &Path) -> Option<String> {
    let there = std::fs::read_to_string(new).unwrap_or_default();
    let mut lines = Vec::new();
    for &s in f.file.statements().nodes().iter().filter(|s| f.js && s.flags().intersects(ast::NodeFlags::Reparsed) && matches!(s.kind(), Kind::ImportDeclaration | Kind::JSImportDeclaration)) {
        let declaration = s.as_import_declaration();
        let list = declaration.import_clause.and_then(|c| c.as_import_clause().named_bindings).filter(|b| b.kind() == Kind::NamedImports);
        let names = list.map_or(&[][..], |l| l.elements()).iter().filter(|e| e.name().is_some_and(|n| text::mentions(code, n.text()).next().is_some() && text::mentions(&there, n.text()).next().is_none()));
        let names: Vec<&str> = names.map(|e| f.slice(*e)).collect();
        if !names.is_empty() {
            let module = declaration.module_specifier.text();
            let module = if module.starts_with('.') && old.parent() != new.parent() { moved_specifier(old, new, module) } else { module.to_owned() };
            lines.push(format!("@import {} from {}", braces(f, &names.join(", ")), quoted(f, &module)));
        }
    }
    match lines.len() {
        0 => None,
        1 => Some(format!("/** {} */", lines[0])),
        _ => Some(format!("/**\n{}\n */", lines.iter().map(|l| format!(" * {l}")).collect::<Vec<_>>().join("\n"))),
    }
}

pub fn take_imports(f: &mut File, statements: &[P<Node>], l: &Leaving) -> Result<Taken, Refusal> {
    let old = PathBuf::from(f.file.file_name());
    let elsewhere = old.parent() != l.new.parent();
    let mut edits: Vec<Edit> = Vec::new();
    let mut imports: Vec<String> = Vec::new();
    let mut kept_import = None;
    let mut first_import = None;
    for &s in statements.iter().filter(|s| matches!(s.kind(), Kind::ImportDeclaration | Kind::ImportEqualsDeclaration)) {
        first_import = first_import.or(Some(s));
        if s.kind() == Kind::ImportEqualsDeclaration {
            if s.name().and_then(|n| f.checker.get_symbol_at_location_exported(n)).is_some_and(|x| l.inside.of_symbol(x).next().is_some()) {
                return Err("it uses an `import x = ...`".into());
            }
            kept_import = Some(s);
            continue;
        }
        let clause = clause_of(s);
        let mut all: Vec<P<Node>> = clause.filter(|c| c.name().is_some()).into_iter().collect();
        all.extend(clause.and_then(|c| c.as_import_clause().named_bindings).filter(|b| b.kind() == Kind::NamespaceImport));
        all.extend(specifiers(s));
        let (mut unneeded, mut unused) = (Vec::new(), Vec::new());
        for &i in &all {
            let Some(n) = i.name() else { continue };
            let Some(symbol) = f.checker.get_symbol_at_location_exported(n) else { continue };
            let react = n.text() == "React";
            let needed = l.inside.of_symbol(symbol).next().is_some() || react && l.jsx;
            // By way of a file that passes it on: the code comes to where it is declared.
            let declared = f.checker.skip_alias(symbol);
            let home = needed
                && declared.name() == n.text()
                && declared.declarations().first().and_then(|d| ast::get_source_file_of_node(*d)).is_some_and(|x| Path::new(x.file_name()) == l.new)
                && !resolves_to(f, s.as_import_declaration().module_specifier, l.new);
            if home && !f.js && !l.listed.contains(&n.text()) && l.outside.of_symbol(symbol).next().is_none() {
                unused.push(i);
            }
            if home || !needed {
                unneeded.push(i);
            } else if !f.js && !react && !l.listed.contains(&n.text()) && l.outside.of_symbol(symbol).next().is_none() {
                unused.push(i);
            }
        }
        let module = s.as_import_declaration().module_specifier;
        if unneeded.len() < all.len()
            && let Some(mut text) = without(f, s, &unneeded)
        {
            if resolves_to(f, module, l.new) {
                // It comes home.
                if all.iter().any(|i| !unneeded.contains(i) && (i.property_name().is_some() || i.kind() != Kind::ImportSpecifier)) {
                    return Err("it uses names of the other file under other names".into());
                }
                // Unless that file only passes it on.
                for i in all.iter().filter(|i| !unneeded.contains(i)) {
                    let Some(symbol) = i.name().and_then(|n| f.checker.get_symbol_at_location_exported(n)).map(|s| f.checker.skip_alias(s)) else { continue };
                    let homes: Vec<PathBuf> = symbol.declarations().iter().filter_map(|d| ast::get_source_file_of_node(*d)).map(|s| PathBuf::from(s.file_name())).collect();
                    let Some(home) = homes.first().filter(|_| !homes.iter().any(|h| h == l.new)) else { continue };
                    if symbol.name() != imported_name(*i) || home.components().any(|c| c.as_os_str() == "node_modules") {
                        return Err(format!("it uses `{}`, which that file only passes on", imported_name(*i)));
                    }
                    let types = text.starts_with("import type ") || f.slice(*i).starts_with("type ");
                    let name = if types { format!("type {}", imported_name(*i)) } else { imported_name(*i).to_owned() };
                    imports.push(line(f, "import", &[name], &specifier(l.new, home, style(f))));
                }
            } else {
                let name = package(module.text());
                if let Some(name) = name.filter(|n| has_package(&old, n) && !has_package(l.new, n)) {
                    return Err(format!("it uses `{name}`, which is not installed for that file's package"));
                }
                if elsewhere && module.text().starts_with('.') {
                    text = text.replacen(f.slice(module), &quoted(f, &moved_specifier(&old, l.new, module.text())), 1);
                }
                imports.push(text);
            }
        }
        if unused.is_empty() {
            kept_import = Some(s);
            continue;
        }
        match without(f, s, &unused) {
            Some(text) => {
                kept_import = Some(s);
                edits.push(Edit { at: f.start(s)..f.end(s), text });
            }
            None => edits.push(removal(f, s, s)),
        }
    }
    Ok(Taken { edits, imports, kept: kept_import, first: first_import })
}

fn split(f: &mut File, moved: &Moved, new: &Path, keep: bool, exists: bool) -> Result<Files, Refusal> {
    let old = PathBuf::from(f.file.file_name());
    let rest: Vec<P<Node>> = f.statements().iter().copied().filter(|s| !moved.statements.contains(s)).collect();
    let (inside, _) = uses(f, &moved.statements);
    let code_rest: Vec<P<Node>> = rest.iter().copied().filter(|s| s.kind() != Kind::ImportDeclaration).collect();
    let (outside, listed) = uses(f, &code_rest);
    let style = style(f);
    let moves_jsx = has_jsx(&moved.statements);
    if moves_jsx && new.extension().is_some_and(|e| matches!(e.to_str(), Some("ts" | "mts" | "cts"))) {
        return Err("it has JSX in it, which needs a `.tsx` file".into());
    }
    let elsewhere = old.parent() != new.parent();
    if inside.this.is_some() {
        return Err("`this` means the module here".into());
    }

    // What the moved code gets from the old file.
    let mut from_old: Vec<Name> = Vec::new();
    for &s in &code_rest {
        for n in declared_names(s) {
            let Some(symbol) = f.checker.get_symbol_at_location_exported(n) else { continue };
            let mut used = inside.of_symbol(symbol).peekable();
            if used.peek().is_none() || from_old.iter().any(|o| o.name == n.text()) {
                continue;
            }
            if used.any(|u| u.write) {
                return Err(format!("it assigns `{}`, which only works in its own file", n.text()));
            }
            if s.modifier_flags().intersects(ModifierFlags::Default) {
                return Err(format!("it uses `{}`, the default export of this file", n.text()));
            }
            from_old.push(Name { name: n.text(), symbol, exported: s.modifier_flags().intersects(ModifierFlags::Export) });
        }
    }
    // And the other way around.
    let to_old: Vec<&Name> = moved.names.iter().filter(|n| listed.contains(&n.name) || outside.of_symbol(n.symbol).next().is_some()).collect();
    if from_old.iter().any(Name::is_value) && to_old.iter().any(|n| n.is_value()) {
        let early = from_old.iter().find(|n| when_loaded(&inside, &moved.statements, n.symbol));
        let early = early.or_else(|| to_old.iter().copied().find(|n| when_loaded(&outside, &code_rest, n.symbol)));
        if let Some(n) = early {
            return Err(format!("the two files would need each other while they load, because of `{}`; move that too", n.name));
        }
    }

    let leaving = Leaving { inside: &inside, outside: &outside, listed: &listed, jsx: moves_jsx, new };
    let Taken { mut edits, mut imports, kept: kept_import, first: first_import } = take_imports(f, &rest, &leaving)?;
    if !from_old.is_empty() {
        let list: Vec<String> = from_old.iter().map(Name::specifier).collect();
        imports.push(line(f, "import", &list, &specifier(new, &old, style)));
        let private: Vec<&str> = from_old.iter().filter(|n| !n.exported).map(|n| n.name).collect();
        edits.extend(exports(f, &code_rest, &private));
    }

    // The old file imports what it still uses, and exports what others look for in it.
    let to = specifier(&old, new, style);
    let mut lines: Vec<String> = Vec::new();
    if !to_old.is_empty() {
        lines.push(line(f, "import", &to_old.iter().map(|n| n.specifier()).collect::<Vec<_>>(), &to));
    }
    let public: Vec<String> = moved.names.iter().filter(|n| keep && n.exported).map(Name::specifier).collect();
    if !public.is_empty() {
        lines.push(line(f, "export", &public, &to));
    }
    let groups = groups(f, &moved.statements);
    if !lines.is_empty() {
        let text = lines.join("\n");
        match (kept_import, first_import) {
            (Some(i), _) => match edits.iter_mut().find(|e| e.at.end == f.end(i)) {
                Some(e) => e.text += &format!("\n{text}"),
                None => edits.push(Edit { at: f.end(i)..f.end(i), text: format!("\n{text}") }),
            },
            // All imports go away: the new ones take their place.
            (None, Some(i)) => {
                if let Some(e) = edits.iter_mut().find(|e| e.at.contains(&f.start(i))) {
                    e.text = format!("{text}\n");
                }
            }
            (None, None) => {
                let first = f.statements().iter().copied().find(|s| !ast::is_prologue_directive(*s));
                let at = first.map_or(0, |s| above(f, s));
                // An `export` can go to the same place, after it.
                match edits.iter_mut().find(|e| e.at == (at..at)) {
                    Some(e) => e.text.insert_str(0, &format!("{text}\n\n")),
                    None => edits.push(Edit { at: at..at, text: format!("{text}\n{}", if code_rest.is_empty() { "" } else { "\n" }) }),
                }
            }
        }
    }
    for (first, last) in &groups {
        let mut gone = removal(f, *first, *last);
        // Nothing follows: the empty lines before it go too.
        let before = f.text[..gone.at.start].trim_end().len();
        let line = before + f.text[before..].find('\n').map_or(0, |i| i + 1);
        if gone.at.end == f.text.len() && before > 0 && !edits.iter().any(|e| e.at.end >= line) {
            gone.at.start = line;
        }
        edits.push(gone);
    }

    // The code, exported as far as it is used from outside.
    let needed: Vec<&str> = to_old.iter().map(|n| n.name).collect();
    let mut inner = exports(f, &moved.statements, &needed);
    for &module in f.file.imports() {
        let inside = moved.statements.iter().any(|s| s.contains(Some(module)));
        if inside && elsewhere && module.text().starts_with('.') {
            inner.push(Edit { at: f.start(module)..f.end(module), text: quoted(f, &moved_specifier(&old, new, module.text())) });
        }
    }
    // `{import("./a").A}` in comments.
    if elsewhere && f.js {
        for (i, _) in f.text.match_indices("import(") {
            let start = i + "import(".len();
            let Some(quote) = f.text[start..].chars().next().filter(|c| matches!(c, '"' | '\'')) else { continue };
            let Some(end) = f.text[start + 1..].find(quote).map(|e| start + 1 + e) else { continue };
            let module = &f.text[start + 1..end];
            if module.starts_with('.') && !module.contains('\n') && !inner.iter().any(|e| e.at.start <= start && start < e.at.end) {
                inner.push(Edit { at: start + 1..end, text: moved_specifier(&old, new, module) });
            }
        }
    }
    inner.sort_by_key(|e| e.at.start);
    let mut pieces: Vec<String> = Vec::new();
    for (first, last) in groups {
        let from = if begins_line(f, f.start(first)) { above(f, first) } else { f.start(first) };
        let mut piece = f.text[from..f.end(last)].to_owned();
        for e in inner.iter().rev().filter(|e| from <= e.at.start && e.at.end <= f.end(last)) {
            piece.replace_range(e.at.start - from..e.at.end - from, &e.text);
        }
        pieces.push(piece);
    }
    let mut code = pieces.join("\n\n");
    if let Some(types) = types_of_comments(f, &code, &old, new) {
        code = format!("{types}\n\n{code}");
    }
    if elsewhere && ["import.meta", "__dirname", "__filename"].iter().any(|w| code.contains(w)) {
        return Err("it uses the place of its own file".into());
    }
    let mut new_file = String::new();
    if !exists {
        for d in f.statements().iter().copied().take_while(|s| ast::is_prologue_directive(*s)) {
            new_file += &format!("{}\n\n", f.slice(d));
        }
        if !imports.is_empty() {
            new_file += &format!("{}\n\n", imports.join("\n"));
        }
        new_file += &format!("{}\n", code.trim_end());
    }
    Ok(Files { new_file, old: edits, imports, code, global: global(f, &inside) })
}

/// `./a` as seen from another folder.
pub fn moved_specifier(old: &Path, new: &Path, module: &str) -> String {
    let target = normal(&old.parent().unwrap_or(old).join(module));
    let keep = target.to_string_lossy().into_owned();
    // The text after the last `/` stays as it was written.
    let full = specifier(new, Path::new(&format!("{keep}.x")), Style::Bare);
    if module.ends_with('/') { format!("{full}/") } else { full }
}

/// Adds the imports that the file does not have yet.
pub fn add_imports(f: &mut File, imports: &[String], edits: &mut Vec<Edit>) -> Result<(), Refusal> {
    let file = f.file.as_node();
    let own: Vec<P<Node>> = f.statements().to_vec();
    let mut lines: Vec<String> = Vec::new();
    for l in imports {
        // What it imports already is not imported again.
        let mut l = l.clone();
        let head = l.trim_start_matches("import").trim_start().trim_start_matches("type ");
        let whole = head.trim_start_matches("* as ").split([',', ' ']).next().filter(|n| !n.is_empty() && !n.starts_with(['{', '"', '\''])).map(str::to_owned);
        if let Some(name) = whole.filter(|n| !f.name_is_free(n, &[file])) {
            let module = |t: &str| t.rsplit_once(" from ").map(|(_, m)| m.trim_matches([';', '"', '\'', ' ']).to_owned());
            let same = own.iter().any(|s| {
                let clause = clause_of(*s);
                let names = clause.and_then(|c| c.name()).into_iter().chain(clause.and_then(|c| c.as_import_clause().named_bindings).filter(|b| b.kind() == Kind::NamespaceImport).and_then(|b| b.name()));
                names.into_iter().any(|n| n.text() == name) && module_of(*s).map(|m| m.text().to_owned()) == module(&l)
            });
            if !same {
                return Err(format!("`{name}` means something else in that file"));
            }
            match l.find('{') {
                Some(open) => l = format!("import {}", &l[open..]),
                None => continue,
            }
        }
        let (Some(open), Some(close)) = (l.find('{'), l.find('}')) else {
            if !f.text.contains(l.as_str()) {
                lines.push(l.clone());
            }
            continue;
        };
        let mut left = Vec::new();
        for s in l[open + 1..close].split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let local = s.rsplit(' ').next().unwrap_or(s);
            if f.name_is_free(local, &[file]) {
                left.push(s);
                continue;
            }
            let named = s.trim_start_matches("type ").split(' ').next().unwrap_or("");
            let same = own.iter().filter(|s| s.kind() == Kind::ImportDeclaration).flat_map(|s| specifiers(*s).iter().map(move |e| (*s, *e))).find(|(_, e)| e.name().is_some_and(|n| n.text() == local) && imported_name(*e) == named);
            // As a type only, while the code needs it when it runs.
            if let Some((statement, e)) = same.filter(|(_, e)| ast::is_type_only_import_declaration(*e))
                && !s.starts_with("type ")
                && !l[..open].contains("type")
                && !edits.iter().any(|x| x.at.start < f.end(statement) && f.start(statement) < x.at.end)
            {
                match without(f, statement, &[e]) {
                    Some(text) => edits.push(Edit { at: f.start(statement)..f.end(statement), text }),
                    None => edits.push(removal(f, statement, statement)),
                }
                left.push(s);
                continue;
            }
            if same.is_none() {
                return Err(format!("`{local}` means something else in that file"));
            }
        }
        if !left.is_empty() {
            let list = left.join(", ");
            let list = if l[open + 1..].starts_with(' ') { braces(f, &list) } else { format!("{{{list}}}") };
            lines.push(format!("{}{list}{}", &l[..open], &l[close + 1..]));
        }
    }
    if !lines.is_empty() {
        let text = lines.join("\n");
        let last = own.iter().copied().rfind(|s| s.kind() == Kind::ImportDeclaration);
        match last {
            Some(l) => match edits.iter_mut().find(|e| e.at.contains(&f.start(l))) {
                Some(e) => e.text = if e.text.is_empty() { format!("{text}\n") } else { format!("{}\n{text}", e.text) },
                None => edits.push(Edit { at: f.end(l)..f.end(l), text: format!("\n{text}") }),
            },
            None => {
                let at = own.first().map_or(0, |s| above(f, *s));
                edits.push(Edit { at: at..at, text: format!("{text}\n\n") });
            }
        }
    }
    Ok(())
}

/// Puts the code into a file that exists.
fn receive(f: &mut File, names: &[(String, bool)], old: &Path, parts: &Files) -> Result<Vec<Edit>, Refusal> {
    if f.file.external_module_indicator().is_none() && !f.text.trim().is_empty() {
        return Err("that file has no `import` or `export`".into());
    }
    let here = PathBuf::from(f.file.file_name());
    let (_, mut edits) = importer(f, names, old, &here, &[]);
    let file = f.file.as_node();
    let own: Vec<P<Node>> = f.statements().to_vec();
    for (n, _) in names {
        if own.iter().any(|s| declared_names(*s).iter().any(|d| d.text() == n)) {
            return Err(format!("that file already has a `{n}`"));
        }
        let imported = f.checker.resolve_name_exported(n, file, SymbolFlags::Value | SymbolFlags::Type | SymbolFlags::Alias, true);
        let from_old = own.iter().flat_map(|s| specifiers(*s).iter().map(move |e| (s, e))).any(|(s, e)| imported_name(*e) == n && module_of(*s).is_some_and(|m| resolves_to(f, m, old)));
        if imported.is_some() && !from_old {
            return Err(format!("`{n}` already means something in that file"));
        }
    }
    if let Some(n) = parts.global.iter().find(|n| !f.name_is_free(n, &[file])) {
        return Err(format!("`{n}` means something else in that file"));
    }
    let (here_used, _) = uses(f, &own);
    if let Some(n) = global(f, &here_used).into_iter().find(|n| names.iter().any(|(name, _)| name == n)) {
        return Err(format!("that file uses the `{n}` that is there everywhere"));
    }
    add_imports(f, &parts.imports, &mut edits)?;
    // `class A extends B` needs the `B` that comes to stand above it.
    let symbols: Vec<P<Symbol>> = own.iter().flat_map(|s| specifiers(*s)).filter(|e| names.iter().any(|(n, _)| n == imported_name(**e))).filter_map(|e| e.name()).filter_map(|n| f.checker.get_symbol_at_location_exported(n)).collect();
    let code: Vec<P<Node>> = own.iter().copied().filter(|s| s.kind() != Kind::ImportDeclaration).collect();
    let early = code.iter().copied().find(|s| {
        let (used, _) = uses(f, &[*s]);
        symbols.iter().any(|x| !f.checker.skip_alias(*x).flags().intersects(SymbolFlags::Function) && is_early(&used, &[*s], *x))
    });
    if let Some(s) = early {
        let at = above(f, s);
        edits.push(Edit { at: at..at, text: format!("{}\n\n", parts.code.trim_end()) });
        return Ok(edits);
    }
    let end = f.text.trim_end().len();
    let gap = if end == 0 { "" } else { "\n\n" };
    edits.push(Edit { at: end..f.text.len(), text: format!("{gap}{}\n", parts.code.trim_end()) });
    Ok(edits)
}

pub fn resolve(e: &Engine, action: &Value) -> Answer {
    let data = &action["data"];
    let uri = data["uri"].as_str().unwrap_or("");
    let old = text::path_of(uri).ok_or_else(|| failure("not a file"))?;
    let given = data["newName"].as_str().unwrap_or("");
    let beside = old.parent().unwrap_or(&old);
    // `src/a.ts` is usually meant from the top of the project, `./a.ts` and `a.ts` never.
    let folder = given.split_once('/').map(|(first, _)| first).filter(|first| !first.is_empty() && !first.starts_with('.'));
    let from_top = folder.is_some_and(|d| !beside.join(d).is_dir() && e.root().join(d).is_dir());
    let mut new = normal(&if from_top { e.root() } else { beside }.join(given));
    let known = |p: &Path| p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"));
    if given.is_empty() || given.ends_with('/') {
        return Err(failure("give the name of a file"));
    }
    if !known(&new) {
        let extension = old.extension().and_then(|e| e.to_str()).unwrap_or("ts");
        new = PathBuf::from(format!("{}.{extension}", new.display()));
    }
    if new == old {
        return Err(failure("the code is in that file already"));
    }
    if e.text(uri).is_some_and(|t| requires::is_commonjs(&old, &t)) {
        return requires::resolve(e, action, &old, &new);
    }
    let exists = new.exists();
    let gone = || failure("the code has changed since this was offered");
    let find = |f: &mut File| selected(f, &bytes(f.text, &data["range"])).ok_or_else(gone).and_then(|s| check(f, s).map_err(failure));
    let names: Vec<(String, bool)> = with_file(e, uri, |f| find(f).map(|m| m.names.iter().map(|n| (n.name.to_owned(), n.exported)).collect()))??;
    let mut others = others(e, &names, &old, &new)?;
    let index = old.file_stem().is_some_and(|s| s == "index");
    let (parts, old_edits) = with_file(e, uri, |f| {
        // `export *` files do not mention the names.
        let star = f.program.source_files().iter().any(|s| {
            s.imports().iter().any(|m| {
                let all = m.parent().is_some_and(|p| p.kind() == Kind::ExportDeclaration && p.as_export_declaration().export_clause.is_none());
                all && f.program.get_resolved_module_from_module_specifier(*s, *m).is_some_and(|r| Path::new(r.resolved_file_name) == old)
            })
        });
        // Nor do those that take the file as one value.
        let whole = names.iter().any(|(_, exported)| *exported) && crate::through::is_taken_whole(f, f.file.file_name());
        let moved = find(f)?;
        let mut parts = split(f, &moved, &new, others.keep || star || index || whole, exists).map_err(failure)?;
        let edits = changes(f, uri, std::mem::take(&mut parts.old));
        if f.text.contains("\r\n") {
            parts.new_file = parts.new_file.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        Ok::<_, Value>((parts, edits["changes"][uri].clone()))
    })??;
    let target = text::uri(&new);
    let mut out = Vec::new();
    if exists {
        let edits = with_file(e, &target, |f| receive(f, &names, &old, &parts).map(|edits| changes(f, &target, edits)))?.map_err(failure)?;
        others.edits.push((target.clone(), edits["changes"][&target].clone()));
    } else {
        out.push(json!({"kind": "create", "uri": target}));
        let start = json!({"line": 0, "character": 0});
        others.edits.push((target, json!([{"range": {"start": start, "end": start}, "newText": parts.new_file}])));
    }
    others.edits.push((uri.to_owned(), old_edits));
    out.extend(others.edits.into_iter().map(|(uri, edits)| json!({"textDocument": {"uri": uri, "version": null}, "edits": edits})));
    let mut action = action.clone();
    action["edit"] = json!({"documentChanges": out});
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specifiers_are_written_as_the_project_writes_them() {
        let s = |to: &str, style| specifier(Path::new("/p/src/a.ts"), Path::new(to), style);
        assert_eq!(s("/p/src/b.ts", Style::Bare), "./b");
        assert_eq!(s("/p/src/x/b.tsx", Style::Js), "./x/b.js");
        assert_eq!(s("/p/lib/b.ts", Style::Ts), "../lib/b.ts");
        assert_eq!(s("/p/lib/index.ts", Style::Bare), "../lib");
        assert_eq!(moved_specifier(Path::new("/p/src/a.ts"), Path::new("/p/src/x/b.ts"), "./c.js"), "../c.js");
        assert_eq!(moved_specifier(Path::new("/p/src/a.ts"), Path::new("/p/b.ts"), "../lib"), "./lib");
    }
}
