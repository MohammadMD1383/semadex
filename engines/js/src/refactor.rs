//! Refactorings, which TypeScript 7 does not have. They read the syntax tree and the types of the
//! running tsrs session, and build their edits from the source text, so that comments and layout
//! stay as they were.

mod certain;
mod convert;
mod exports;
mod extract;
mod fixes;
mod hierarchy;
mod imports;
mod inline;
mod inline_function;
mod invert;
mod lint;
mod loading;
mod lower;
mod members;
mod modules;
mod moving;
pub use moving::{module_of, normal, package};
mod order;
mod overloads;
mod pattern;
pub mod plain;
mod project;
pub use plain::Words;
pub use project::own_parameters;
mod promises;
pub mod prototype;
mod repairs;
mod requires;
mod rewrite;
pub mod rules;
pub mod scope;
pub mod shape;
mod statics;
mod suspect;
mod types;
pub mod typescript;

use crate::{Answer, Engine, failure, pnp, text};
pub use fixes::at as node_at;
pub use scope::walk;
use scope::Selection;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ops::Range;
use std::sync::Arc;
use tsrs_ast::{Kind, Node, SourceFile, SymbolFlags};
use tsrs_checker::Checker;
use tsrs_core::{P, TextPos};
use tsrs_core::context::{CheckerLifetime, Context, with_checker_lifetime};
use tsrs_project::checkerpool::with_checker_data_lease;

/// Why a refactoring can't be done here. Shown to the user.
type Refusal = String;

struct Edit {
    at: Range<usize>,
    text: String,
}

struct Refactoring {
    title: String,
    kind: &'static str,
    /// Tells it from the others offered at the same place.
    id: String,
    /// The name it introduces, which the user may want to choose.
    new_name: Option<String>,
    outcome: Result<Vec<Edit>, Refusal>,
}

/// One file and what is needed to read and change it.
pub struct File<'a> {
    pub file: P<SourceFile>,
    pub text: &'static str,
    pub checker: &'a mut Checker,
    pub program: &'static tsrs_compiler::Program,
    js: bool,
    /// One level of indentation.
    unit: String,
    semi: &'static str,
}

impl File<'_> {
    pub fn js(&self) -> bool {
        self.js
    }

    /// The statements of the file, without those that JSDoc comments such as `@import` stand for.
    pub fn statements(&self) -> Vec<P<Node>> {
        self.file.statements().nodes().iter().copied().filter(|s| !s.flags().intersects(tsrs_ast::NodeFlags::Reparsed)).collect()
    }

    /// Where a node starts, after the space and comments before it.
    pub fn start(&self, n: P<Node>) -> usize {
        tsrs_astnav::get_start_of_node(n, self.file, false) as usize
    }

    pub fn end(&self, n: P<Node>) -> usize {
        offset(n.end())
    }

    pub fn slice(&self, n: P<Node>) -> &'static str {
        &self.text[self.start(n)..self.end(n)]
    }

    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self, at: usize) -> usize {
        let end = self.text[at..].find('\n').map_or(self.text.len(), |i| at + i);
        if self.text[at..end].ends_with('\r') { end - 1 } else { end }
    }

    fn line(&self, at: usize) -> usize {
        self.text[..at].matches('\n').count() + 1
    }

    /// The white space that begins the line of an offset.
    fn indent(&self, at: usize) -> &'static str {
        let line = &self.text[self.line_start(at)..];
        &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
    }

    /// Moves code to another indentation. The first line is taken to stand at `from` already.
    /// Lines inside template literals are text and stay.
    fn reindent(&self, code: &str, literal_lines: &[usize], from: &str, to: &str) -> String {
        let mut out = String::with_capacity(code.len());
        let mut at = 0;
        for (i, line) in code.split_inclusive('\n').enumerate() {
            if i > 0 && !literal_lines.contains(&at) && !line.trim().is_empty() {
                out += to;
                out += line.strip_prefix(from).unwrap_or_else(|| line.trim_start_matches([' ', '\t']));
            } else {
                out += line;
            }
            at += line.len();
        }
        out
    }

    /// Offsets of the lines in `range` that begin inside a template literal, counted from its start.
    fn literal_lines(&self, nodes: &[P<Node>], range: &Range<usize>) -> Vec<usize> {
        let mut out = Vec::new();
        for &n in nodes {
            scope::walk(n, &mut |n| {
                let literal = matches!(
                    n.kind(),
                    Kind::NoSubstitutionTemplateLiteral | Kind::TemplateHead | Kind::TemplateMiddle | Kind::TemplateTail
                );
                if literal {
                    let (s, e) = (self.start(n), self.end(n));
                    out.extend(self.text[s..e].match_indices('\n').map(|(i, _)| s + i + 1).filter(|i| range.contains(i)).map(|i| i - range.start));
                }
                true
            });
        }
        out
    }

    /// Code of some nodes, moved to another indentation.
    fn moved(&self, nodes: &[P<Node>], range: Range<usize>, to: &str) -> String {
        let literal = self.literal_lines(nodes, &range);
        self.reindent(&self.text[range.clone()], &literal, self.indent(range.start), to)
    }

    /// Without semicolons a line that begins with one of these goes on from the line above.
    fn semicolon_before(&self, n: P<Node>, code: &str) -> &'static str {
        let start = self.start(n);
        // After `if (a)` or `else` a semicolon would be the whole body.
        let in_list = |s: P<Node>| s.parent().is_some_and(|p| matches!(p.kind(), Kind::Block | Kind::SourceFile | Kind::ModuleBlock | Kind::CaseClause | Kind::DefaultClause));
        let begins = tsrs_ast::find_ancestor(n, |n| n.kind() == Kind::ExpressionStatement).is_some_and(|s| self.start(s) == start && in_list(s));
        let before = self.text[..start].trim_end();
        let open = !before.is_empty() && !before.ends_with([';', '{']);
        if begins && open && code.starts_with(['(', '[', '`', '/', '+', '-']) { ";" } else { "" }
    }

    fn name_is_known(&mut self, name: &str, at: P<Node>) -> bool {
        let found = self.checker.resolve_name_exported(name, at, SymbolFlags::Value | SymbolFlags::Type | SymbolFlags::Namespace | SymbolFlags::Alias, false);
        found.is_some_and(|s| is_named(s, name))
    }

    fn name_is_free(&mut self, name: &str, at: &[P<Node>]) -> bool {
        at.iter().all(|&n| self.checker.resolve_name_exported(name, n, SymbolFlags::Value | SymbolFlags::Type | SymbolFlags::Alias, true).is_none_or(|s| !is_named(s, name)))
    }
}

/// At the `require` of `require("a")` tsrs gives that for every name.
fn is_named(s: P<tsrs_ast::Symbol>, name: &str) -> bool {
    name == "require" || s.name() != "require"
}

pub fn offset(p: TextPos) -> usize {
    p.expect_source("a node of the file") as usize
}

fn indentation(source: &str) -> String {
    let mut spaces = usize::MAX;
    for l in source.lines().filter(|l| !l.trim_start().starts_with('*')) {
        if l.starts_with('\t') {
            return "\t".into();
        }
        let n = l.len() - l.trim_start_matches(' ').len();
        if n > 1 && n < l.len() {
            spaces = spaces.min(n);
        }
    }
    " ".repeat(if spaces > 8 { 4 } else { spaces })
}

fn semicolon(file: P<SourceFile>, source: &str) -> &'static str {
    let (mut with, mut without) = (0, 0);
    scope::walk(file.as_node(), &mut |n| {
        if matches!(n.kind(), Kind::VariableStatement | Kind::ExpressionStatement | Kind::ReturnStatement | Kind::ImportDeclaration | Kind::ExportDeclaration) {
            // The `;` of `;(a)` on the next line says the opposite.
            if source[..offset(n.end())].strip_suffix(';').is_some_and(|s| !s.ends_with('\n')) { with += 1 } else { without += 1 }
        }
        with + without < 200
    });
    if without > with { "" } else { ";" }
}

/// Runs `f` on a file in its project, with the types at hand.
pub fn with_file<R>(e: &Engine, uri: &str, f: impl FnOnce(&mut File) -> R) -> Result<R, Value> {
    with_checker(e, uri, &Context::background(), f)
}

/// tsrs has several checkers, and each has to find out the types of all it meets. The context says
/// which one it is.
pub fn with_checker<R>(e: &Engine, uri: &str, context: &Context, f: impl FnOnce(&mut File) -> R) -> Result<R, Value> {
    // Answered in order, so tsrs has seen every edit sent before, and has loaded the project.
    e.ask("custom/projectInfo", json!({"textDocument": {"uri": uri}}))?;
    let server = e.tsrs.get().ok_or_else(|| failure("not started"))?;
    // Without a lease the checker and all it knows would stay until the project changes.
    let context = with_checker_data_lease(context);
    let uri = tsrs_lsproto::DocumentUri::from(uri);
    let service = server.session().get_language_service(&context, &uri).map_err(|e| failure(format!("{e:?}")))?;
    with_checker_of(&service, &uri, &context, f)
}

/// The same in a project that is known. The context has a lease.
pub fn with_checker_of<R>(service: &tsrs_ls::LanguageService, uri: &tsrs_lsproto::DocumentUri, context: &Context, f: impl FnOnce(&mut File) -> R) -> Result<R, Value> {
    let program = service.get_program();
    let file = program.get_source_file(&uri.file_name()).ok_or_else(|| failure("the file is in no project"))?;
    let mut checker = program.get_type_checker_for_file(context, file);
    let source = file.text();
    let mut file = File { file, text: source, js: file.is_js(), checker: &mut checker, program, unit: indentation(source), semi: semicolon(file, source) };
    Ok(f(&mut file))
}

/// The edit that makes a class of the function whose name is at a place.
pub fn to_class(e: &Engine, uri: &str, at: &Value) -> Answer {
    let usages = project::usages(e, uri, at)?;
    let edits: serde_json::Map<String, Value> = prototype::convert(e, uri, at, &usages)?.into_iter().collect();
    Ok(json!({"changes": edits}))
}

fn all(f: &mut File, range: Range<usize>, name: Option<&str>) -> Vec<Refactoring> {
    // The type of `x => [x]` as an argument is another one until the call around it was checked.
    f.checker.get_diagnostics_exported(&Context::background(), f.file);
    if let Some(out) = types::offered(f, &range, name) {
        return out;
    }
    let mut out = Vec::new();
    // One that fails takes nothing from the others.
    let mut add = |more: &mut dyn FnMut() -> Vec<Refactoring>| out.extend(catch_unwind(AssertUnwindSafe(more)).unwrap_or_default());
    add(&mut || inline::offered(f, &range).into_iter().collect());
    add(&mut || moving::offered(f, &range).into_iter().collect());
    add(&mut || project::offered(f, &range, name));
    add(&mut || convert::offered(f, &range, name));
    add(&mut || overloads::offered(f, &range).into_iter().collect());
    add(&mut || exports::offered(f, &range, name).into_iter().collect());
    add(&mut || rewrite::offered(f, &range));
    add(&mut || members::of_name(f, &range, name));
    add(&mut || hierarchy::offered(f, &range, name));
    add(&mut || lower::offered(f, &range).into_iter().collect());
    match Selection::of(f, range.clone()) {
        Ok(Some(s)) => {
            add(&mut || extract::offered(f, &s, name));
            add(&mut || members::of_value(f, &s, name));
        }
        Ok(None) => {}
        Err(reason) => out.push(Refactoring {
            title: "Extract".into(),
            kind: "refactor.extract",
            id: String::new(),
            new_name: None,
            outcome: Err(reason),
        }),
    }
    out
}

/// Warnings beyond the compiler's.
pub fn warnings(e: &Engine, f: &mut File) -> Vec<Value> {
    // One that fails takes nothing from the others.
    let mut out = catch_unwind(AssertUnwindSafe(|| plain::errors(e, f))).unwrap_or_default();
    out.extend(catch_unwind(AssertUnwindSafe(|| lint::warnings(f, e.root()))).unwrap_or_default());
    out.extend(catch_unwind(AssertUnwindSafe(|| suspect::warnings(f, e.root()))).unwrap_or_default());
    out
}

/// Those of a file that is asked for on its own, from the checker that found its errors.
pub fn warnings_of(e: &Engine, uri: &str) -> Vec<Value> {
    let context = with_checker_lifetime(&Context::background(), CheckerLifetime::Diagnostics);
    with_checker(e, uri, &context, |f| warnings(e, f)).unwrap_or_default()
}

/// What tsrs offers, and the refactorings possible in the range.
pub fn offer(e: &Engine, p: &Value) -> Answer {
    let mut out = match e.ask("textDocument/codeAction", p.clone())? {
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    let only = p["context"]["only"].as_array();
    let wanted = |kind: &str| only.is_none_or(|w| w.iter().filter_map(Value::as_str).any(|k| k.starts_with(kind)));
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let importing = |a: &Value| a["edit"].is_object() && (a["kind"].as_str().is_some_and(|k| k.starts_with("source.")) || a["title"].as_str().is_some_and(|t| t.contains("import")));
    if out.iter().any(importing) {
        with_file(e, uri, |f| imports::as_written_here(f, uri, &mut out))?;
    }
    if wanted("quickfix") && p["context"]["diagnostics"].as_array().is_some_and(|d| !d.is_empty()) {
        // The name is there. It is what is done with it that is wrong.
        let known = |d: &Value| matches!(d["code"].as_i64(), Some(2689 | 2693));
        if p["context"]["diagnostics"].as_array().is_some_and(|d| d.iter().all(known)) {
            out.retain(|a| !a["title"].as_str().is_some_and(|t| t.contains(" import from ") || t.contains(" missing imports")));
        }
        // A keyword with a slip in it looks like a name, and so does what stands around it.
        let broken = with_file(e, uri, |f| {
            let lines: Vec<usize> = f.file.diagnostics().iter().map(|d| f.line(d.pos().unwrap_or(0) as usize)).collect();
            let asked = bytes(f.text, &p["range"]).start;
            // The parser starts a new statement where it gives up on one, so the line next to it counts too.
            let around = f.statements().iter().map(|s| f.start(*s)..f.end(*s)).find(|r| r.contains(&asked)).unwrap_or(asked..asked);
            let near = f.line(around.start).saturating_sub(1)..=f.line(around.end) + 1;
            // `type <S> = ..`, whose name is gone.
            let word = f.text[asked..].starts_with("type ") || f.text[asked..].starts_with("as ") || f.text[asked..].starts_with("declare ");
            (!lines.is_empty(), word || lines.iter().any(|l| near.contains(l)))
        })?;
        let more = with_file(e, uri, |f| {
            imports::right(f, uri, &p["context"]["diagnostics"], &mut out);
            imports::first(f, uri, &p["context"]["diagnostics"], &mut out);
            let found = fixes::offered(f, e.root(), &p["context"]["diagnostics"]);
            let edit = |f: &File, edits, other: Option<(String, &str)>| match other {
                Some((path, text)) => json!({"changes": {text::uri(std::path::Path::new(&path)): text_edits(text, edits)}}),
                None => changes(f, uri, edits),
            };
            found.into_iter().map(|x| json!({"title": x.title, "kind": "quickfix", "diagnostics": x.problem, "edit": edit(f, x.edits, x.other)})).collect::<Vec<_>>()
        })?;
        out.extend(more);
        out.retain(|a| {
            let title = a["title"].as_str().unwrap_or("");
            let guess = [" import from ", "Add annotation of type ", "Rename unused ", "Remove unused ", "Declare function ", "Remove the unused label", "Remove what never runs"].iter().any(|g| title.contains(g));
            // Any name that is near, unless the error itself says which.
            let near = title.strip_prefix("Change to `").and_then(|t| t.strip_suffix('`'));
            let said = |n: &str| a["diagnostics"].as_array().or(p["context"]["diagnostics"].as_array()).is_some_and(|l| l.iter().any(|d| d["message"].as_str().is_some_and(|m| m.contains(&format!("'{n}'")))));
            let guess = guess || near.is_some_and(|n| !said(n));
            !(broken.0 && title.starts_with("Add all missing ") || broken.1 && guess)
        });
    }
    let file = text::path_of(uri).unwrap_or_default();
    let refused = |a: &Value| {
        let from = a["title"].as_str().and_then(|t| t.strip_prefix("Add import from \"")?.strip_suffix('"'));
        from.is_some_and(|m| !pnp::may_import(&file, m))
    };
    if out.iter().any(refused) {
        // The one for all imports could choose a refused one.
        out.retain(|a| !refused(a) && a["title"] != "Add all missing imports");
    }
    if !wanted("refactor") {
        return Ok(out.into());
    }
    let found = with_file(e, uri, |f| all(f, bytes(f.text, &p["range"]), None))?;
    for r in found {
        let mut action = json!({"title": r.title, "kind": r.kind});
        match r.outcome {
            Ok(_) => {
                action["data"] = json!({"refactoring": r.id, "uri": uri, "range": p["range"]});
                if let Some(n) = r.new_name {
                    action["data"]["newName"] = json!(n);
                }
            }
            Err(reason) => action["disabled"] = json!({"reason": reason}),
        }
        out.push(action);
    }
    Ok(out.into())
}

/// The edit of a refactoring offered before. `None` when the action is one of tsrs.
pub fn resolve(e: &Engine, action: &Value) -> Option<Answer> {
    let answer = resolved(e, action)?;
    Some(answer.and_then(|a| match loading::new_circle(e, &a["edit"]) {
        Some(why) => Err(failure(why)),
        None => Ok(a),
    }))
}

fn resolved(e: &Engine, action: &Value) -> Option<Answer> {
    let data = &action["data"];
    let (id, uri) = (data["refactoring"].as_str()?, data["uri"].as_str()?);
    if id == moving::ID {
        return Some(moving::resolve(e, action));
    }
    if id == members::PARAMETER {
        return Some(members::resolve(e, action));
    }
    if id == hierarchy::UP {
        return Some(hierarchy::resolve(e, action));
    }
    if id == lower::ID {
        return Some(lower::resolve(e, action));
    }
    if id == exports::ID {
        return Some(exports::resolve(e, action));
    }
    if matches!(id, project::DELETE | project::SIGNATURE | project::INLINE | project::OBJECT | project::CLASS | invert::ID | statics::STATIC | statics::FUNCTION) {
        return Some(project::resolve(e, action));
    }
    Some(with_file(e, uri, |f| {
        let name = data["newName"].as_str();
        if let Some(n) = name.filter(|n| !is_identifier(n)) {
            return Err(failure(format!("`{n}` can't be a name")));
        }
        let r = all(f, bytes(f.text, &data["range"]), name).into_iter().find(|r| r.id == id);
        let edits = r.ok_or_else(|| failure("the code has changed since this was offered"))?.outcome.map_err(failure)?;
        let mut action = action.clone();
        action["edit"] = changes(f, uri, edits);
        Ok(action)
    })
    .and_then(|r| r))
}

fn changes(f: &File, uri: &str, edits: Vec<Edit>) -> Value {
    json!({"changes": {uri: text_edits(f.text, edits)}})
}

fn text_edits(source: &str, edits: Vec<Edit>) -> Vec<Value> {
    let crlf = source.contains("\r\n");
    let lines = |t: String| if crlf { t.replace("\r\n", "\n").replace('\n', "\r\n") } else { t };
    let index = text::Index::new(source);
    edits.into_iter().map(|e| json!({"range": index.range(e.at.start, e.at.end), "newText": lines(e.text)})).collect()
}

fn bytes(source: &str, range: &Value) -> Range<usize> {
    text::offset(source, &range["start"])..text::offset(source, &range["end"])
}

fn is_identifier(n: &str) -> bool {
    !n.is_empty()
        && n.chars().all(text::is_name_char)
        && !n.starts_with(|c: char| c.is_numeric())
        && !tsrs_ast::is_non_contextual_keyword(tsrs_scanner::string_to_token(n))
}

pub type Tsrs = Arc<tsrs_lsp::Server>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indentation_is_read_from_the_file() {
        assert_eq!(indentation("a {\n    b {\n        c\n"), "    ");
        assert_eq!(indentation("/**\n * x\n */\na {\n  b\n}"), "  ");
        assert_eq!(indentation("a {\n\tb\n}"), "\t");
        assert_eq!(indentation("a"), "    ");
    }

    #[test]
    fn keywords_are_no_names() {
        assert!(is_identifier("total") && is_identifier("$a1") && is_identifier("type"));
        for n in ["", "1a", "a-b", "return", "class"] {
            assert!(!is_identifier(n), "{n}");
        }
    }
}
