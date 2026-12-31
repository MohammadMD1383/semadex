//! `workspace/symbol`. tsrs gives the 256 best of all it has read, libraries included, so in a large
//! project the name asked for could be missing. It also matches loosely (`postId` finds
//! `inspectorPortId`), but only in what happens to be loaded.

use crate::refactor::offset;
use crate::{Answer, Engine, failure, outline, text};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use tsrs_ast::{self as ast, Kind, Node, SourceFile};
use tsrs_core::{Context, P};

/// More than anyone reads. The best come first.
const MOST: usize = 2000;
const MOST_OF_LIBRARIES: usize = 256;

struct Hit {
    name: String,
    declaration: P<Node>,
    file: P<SourceFile>,
}

/// How well a name fits: 0 is the name itself.
fn rank(name: &str, query: &str, small: &str) -> Option<usize> {
    if name == query {
        return Some(0);
    }
    let name = name.to_lowercase();
    name.find(small).map(|at| if name.len() == small.len() { 1 } else { 2 + usize::from(at > 0) })
}

/// The words of a name: `get`, `user` and `name` for `getUserName` and `get_user_name`.
fn words(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut before = '_';
    let mut rest = name.chars().peekable();
    while let Some(c) = rest.next() {
        if !c.is_alphanumeric() {
            before = '_';
            continue;
        }
        if before == '_' || c.is_uppercase() && (!before.is_uppercase() || rest.peek().is_some_and(|n| n.is_lowercase())) {
            out.push(String::new());
        }
        out.last_mut().expect("just made").extend(c.to_lowercase());
        before = c;
    }
    out
}

/// Whether `name` has the words of `query` in their order, with others between them.
pub fn has_words(name: &str, query: &[String]) -> bool {
    let mut rest = words(name).into_iter();
    query.iter().all(|q| rest.any(|w| w.starts_with(q.as_str())))
}

/// The query as words, if there is more than one.
pub fn query_words(query: &str) -> Option<Vec<String>> {
    Some(words(query)).filter(|w| w.len() > 1)
}

pub fn answer(e: &Engine, p: &Value) -> Answer {
    let query = p["query"].as_str().unwrap_or("");
    if query.is_empty() {
        return Ok(json!([]));
    }
    e.load_projects_with(query, false);
    // A library may have it.
    e.load_any();
    // Answered in order, so tsrs has seen every edit sent before.
    e.ask("workspace/symbol", json!({"query": "\u{0}"}))?;
    let small = query.to_lowercase();
    let found = matching(e, &|name| rank(name, query, &small))?;
    let own = |l: &Value| l.as_array().is_some_and(|l| l.iter().any(|s| s["location"]["uri"].as_str().and_then(text::path_of).is_some_and(|p| is_own(e.root(), &p))));
    if own(&found) {
        return Ok(found);
    }
    let Some(asked) = query_words(query) else { return Ok(found) };
    let near = e.names_like(&asked);
    if near.is_empty() {
        return Ok(found);
    }
    near.iter().for_each(|n| e.load_projects_with(n, true));
    let mut more = matching(e, &|name| near.iter().any(|n| n == name).then_some(4))?;
    if let (Some(more), Value::Array(found)) = (more.as_array_mut(), found) {
        more.extend(found);
    }
    Ok(more)
}

fn is_own(root: &Path, file: &Path) -> bool {
    file.strip_prefix(root).is_ok_and(|p| !p.components().any(|c| c.as_os_str() == "node_modules" || c.as_os_str() == ".cache"))
}

fn matching(e: &Engine, rank: &dyn Fn(&str) -> Option<usize>) -> Answer {
    let server = e.tsrs.get().ok_or_else(|| failure("not started"))?;
    let mut out = Vec::new();
    server.session().with_snapshot_loading_project_tree(&Context::background(), None, |snapshot| {
        let mut files: HashMap<&str, P<SourceFile>> = HashMap::new();
        for project in snapshot.project_collection.language_service_projects().iter() {
            let Some(program) = project.get_program() else { continue };
            files.extend(program.source_files().iter().filter(|f| program.has_ts_file() || !f.is_declaration_file()).map(|f| (f.file_name(), *f)));
        }
        let (mut own, mut other) = (Vec::new(), Vec::new());
        for file in files.into_values() {
            let to = if is_own(e.root(), Path::new(file.file_name())) { &mut own } else { &mut other };
            for (name, declarations) in file.get_declaration_map() {
                if let Some(rank) = rank(name) {
                    to.extend(declarations.iter().map(|d| (rank, Hit { name: name.clone(), declaration: *d, file })));
                }
            }
        }
        for (list, most) in [(&mut own, MOST), (&mut other, MOST_OF_LIBRARIES)] {
            list.sort_by_cached_key(|(rank, h)| (*rank, h.name.len(), h.name.clone(), h.file.file_name().to_owned(), h.declaration.pos()));
            list.truncate(most);
            let mut lines: HashMap<&str, text::Index> = HashMap::new();
            for (_, h) in list {
                let lines = lines.entry(h.file.file_name()).or_insert_with(|| text::Index::new(h.file.text()));
                out.extend(symbol(h, lines));
            }
        }
    });
    let mut out = Value::Array(out);
    outline::one_of_two(e, &mut out);
    Ok(out)
}

fn symbol(h: &Hit, lines: &text::Index) -> Option<Value> {
    let name = ast::get_name_of_declaration(h.declaration)?;
    let start = tsrs_astnav::get_start_of_node(name, h.file, false) as usize;
    let around = std::iter::successors(h.declaration.parent(), |p| p.parent()).find(|p| {
        use Kind::*;
        matches!(p.kind(), SourceFile | MethodDeclaration | MethodSignature | FunctionDeclaration | FunctionExpression | GetAccessor | SetAccessor | ClassDeclaration | InterfaceDeclaration | EnumDeclaration | ModuleDeclaration)
    });
    let raw_uri = tsrs_ls::lsconv::file_name_to_document_uri(h.file.file_name()).0;
    let uri = if cfg!(windows) { text::path_of(&raw_uri).map(|p| text::uri(&p)).unwrap_or(raw_uri) } else { raw_uri };
    let mut out = json!({
        "name": h.name,
        "kind": kind(h.declaration),
        "location": {"uri": uri, "range": lines.range(start, offset(name.end()))},
    });
    if let Some(around) = around {
        out["containerName"] = json!(ast::get_declaration_name(around));
    }
    Some(out)
}

/// The same kinds as in an outline.
fn kind(d: P<Node>) -> u32 {
    use tsrs_ast::JSDeclarationKind as Assigned;
    match d.kind() {
        Kind::ModuleDeclaration => 3,
        Kind::ClassDeclaration | Kind::ClassExpression => outline::CLASS,
        Kind::TypeAliasDeclaration | Kind::JSDocTypedefTag | Kind::JSDocCallbackTag => outline::TYPE,
        Kind::InterfaceDeclaration => 11,
        Kind::EnumDeclaration => 10,
        Kind::EnumMember => 22,
        Kind::TypeParameter => 26,
        Kind::ArrowFunction | Kind::FunctionDeclaration | Kind::FunctionExpression => outline::FUNCTION,
        Kind::VariableDeclaration if d.initializer().is_some_and(|i| matches!(i.kind(), Kind::ArrowFunction | Kind::FunctionExpression)) => outline::FUNCTION,
        Kind::MethodDeclaration | Kind::MethodSignature | Kind::CallSignature => 6,
        Kind::Constructor | Kind::ConstructSignature | Kind::ClassStaticBlockDeclaration => 9,
        Kind::GetAccessor | Kind::SetAccessor | Kind::PropertyDeclaration | Kind::PropertySignature | Kind::PropertyAssignment | Kind::ShorthandPropertyAssignment | Kind::SpreadAssignment | Kind::IndexSignature => 7,
        Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral | Kind::NumericLiteral => 7,
        Kind::Parameter if ast::has_syntactic_modifier(d, ast::ModifierFlags::ParameterPropertyModifier) => 7,
        Kind::BinaryExpression | Kind::CallExpression if matches!(ast::get_assignment_declaration_kind(d), Assigned::ThisProperty | Assigned::Property | Assigned::ObjectDefinePropertyValue) => 7,
        _ => outline::VARIABLE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_have_words() {
        let has = |name: &str, query: &str| has_words(name, &query_words(query).unwrap());
        assert!(has("getUserName", "getName") && has("get_user_name", "getName") && has("GET_ALL", "getAll") && has("parseHTMLText", "parseText"));
        assert!(!has("nameGet", "getName") && !has("inspectorPortId", "postId"));
        assert!(query_words("name").is_none());
    }
}
