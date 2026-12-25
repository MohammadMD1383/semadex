//! Parameters and return types for the declarations in a file, so that overloads can be told apart
//! and a call can be written without opening the file.

use crate::refactor::{File, with_file};
use crate::{Answer, Engine, text};
use serde_json::{Value, json};
use std::collections::HashMap;
use tsrs_ast::{self as ast, Kind};

/// Longer ones are cut.
const LONGEST: usize = 160;

pub fn symbols(e: &Engine, p: &Value) -> Answer {
    let mut found = e.ask("textDocument/documentSymbol", p.clone())?;
    let _ = with_file(e, p["textDocument"]["uri"].as_str().unwrap_or(""), |f| {
        if f.js() {
            by_member(&mut found, &assigned(f));
        }
        let (heads, kinds) = (heads(f), kinds(f));
        add(&mut found, &|start| heads.get(&text::offset(f.text, start)).cloned());
        correct(&mut found, &|s| kinds.get(&text::offset(f.text, &s["selectionRange"]["start"])).copied());
    });
    Ok(found)
}

/// Functions that are values of a member, as in `app.use = function use(fn) {}`: by the position
/// tsrs gives them, that of the member's name, of the whole, and what is in the parentheses.
fn assigned(f: &File) -> HashMap<String, (Value, Value, String)> {
    let mut out = HashMap::new();
    crate::refactor::walk(f.file.as_node(), &mut |n| {
        if ast::is_function_like(n)
            && let Some(whole) = n.parent().filter(|p| p.kind() == Kind::BinaryExpression && ast::is_assignment_expression(*p, true))
            && let Some(member) = whole.as_binary_expression().left.name()
            && let Some(body) = n.body()
        {
            let at = n.name().unwrap_or(n);
            let start = f.text[f.start(n)..].find('(').map_or(f.start(n), |i| f.start(n) + i);
            let head = f.text[start..f.start(body)].trim_end().trim_end_matches("=>");
            let head = head.split_whitespace().collect::<Vec<_>>().join(" ");
            let place = |start: usize, end: usize| text::range(f.text, start, end);
            out.insert(place(f.start(at), 0)["start"].to_string(), (place(f.start(member), f.end(member)), place(f.start(whole), f.end(whole)), head));
        }
        true
    });
    out
}

fn by_member(v: &mut Value, assigned: &HashMap<String, (Value, Value, String)>) {
    for s in v.as_array_mut().into_iter().flatten() {
        if let Some((name, whole, head)) = assigned.get(&s["selectionRange"]["start"].to_string()) {
            s["selectionRange"] = name.clone();
            s["range"] = whole.clone();
            if s["detail"].as_str().is_none_or(str::is_empty) {
                s["detail"] = json!(head);
            }
        }
        by_member(&mut s["children"], assigned);
    }
}

/// `workspace/symbol`, with the kinds an outline shows.
pub fn search(e: &Engine, p: &Value) -> Answer {
    let mut found = e.ask("workspace/symbol", p.clone())?;
    // The only ones tsrs may have wrong.
    let doubtful = |s: &Value| s["kind"] == CLASS || s["kind"] == VARIABLE;
    let mut files: HashMap<String, Vec<&mut Value>> = HashMap::new();
    for s in found.as_array_mut().into_iter().flatten().filter(|s| doubtful(s)) {
        files.entry(s["location"]["uri"].as_str().unwrap_or("").to_owned()).or_default().push(s);
    }
    for (uri, all) in files {
        let _ = with_file(e, &uri, |f| {
            let kinds = kinds(f);
            for s in all {
                if let Some(k) = kinds.get(&text::offset(f.text, &s["location"]["range"]["start"])) {
                    s["kind"] = json!(k);
                }
            }
        });
    }
    one_of_two(e, &mut found);
    Ok(found)
}

/// `app.use = function use() {}` is one function, by the name others use.
fn one_of_two(e: &Engine, found: &mut Value) {
    let Some(all) = found.as_array_mut() else { return };
    let mut files: Vec<String> = all.iter().filter(|s| s["kind"] == FUNCTION).filter_map(|s| s["location"]["uri"].as_str().map(str::to_owned)).collect();
    files.sort_unstable();
    files.dedup();
    for uri in files.iter().filter(|u| crate::commonjs::is_js(u)) {
        let source = e.text(uri).unwrap_or_default();
        for (member, name) in crate::untyped::pairs(uri, &source, None) {
            let is = |s: &Value, at: usize| s["location"]["uri"] == **uri && s["location"]["range"]["start"] == text::position(&source, at);
            if let Some(function) = all.iter().position(|s| is(s, name))
                && let Some(other) = all.iter().position(|s| is(s, member))
            {
                all[other]["kind"] = json!(FUNCTION);
                all.remove(function);
            }
        }
    }
}

/// `<Card>..</Card>` uses `Card` once. A rename still needs both.
pub fn without_closing_tags(e: &Engine, found: &mut Vec<Value>) {
    let mut files: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, l) in found.iter().enumerate() {
        files.entry(l["uri"].as_str().unwrap_or("").to_owned()).or_default().push(i);
    }
    let mut closing = Vec::new();
    for (uri, all) in files {
        // Plain TypeScript has no tags.
        if [".ts", ".mts", ".cts"].iter().any(|x| uri.ends_with(x)) {
            continue;
        }
        let _ = with_file(e, &uri, |f| {
            closing.extend(all.into_iter().filter(|i| {
                let before = &f.text[..text::offset(f.text, &found[*i]["range"]["start"])];
                // `</Menu.Item>` closes with both names.
                before.trim_end_matches(|c: char| text::is_name_char(c) || c == '.').ends_with("</")
            }));
        });
    }
    let mut i = 0;
    found.retain(|_| {
        i += 1;
        !closing.contains(&(i - 1))
    });
}

const CLASS: u32 = 5;
const FUNCTION: u32 = 12;
const VARIABLE: u32 = 13;
/// The core's own number for a type alias, which LSP has none for.
const TYPE: u32 = 101;

/// What tsrs calls a class or a variable and is not, by where its name begins: type aliases,
/// and constants that hold a function.
pub fn kinds(f: &File) -> HashMap<usize, u32> {
    let mut out = HashMap::new();
    crate::refactor::walk(f.file.as_node(), &mut |n| {
        let kind = match n.kind() {
            Kind::TypeAliasDeclaration => TYPE,
            Kind::VariableDeclaration if n.initializer().is_some_and(|i| matches!(i.kind(), Kind::ArrowFunction | Kind::FunctionExpression)) => FUNCTION,
            _ => return true,
        };
        out.extend(n.name().map(|name| (f.start(name), kind)));
        true
    });
    out
}

fn correct(v: &mut Value, kind: &impl Fn(&Value) -> Option<u32>) {
    for s in v.as_array_mut().into_iter().flatten() {
        if let Some(k) = kind(s) {
            s["kind"] = json!(k);
        }
        correct(&mut s["children"], kind);
    }
}

/// The text between the name and the body of each function, by where its name begins.
fn heads(f: &File) -> HashMap<usize, String> {
    let mut out = HashMap::new();
    crate::refactor::walk(f.file.as_node(), &mut |n| {
        let named = n.parent().filter(|p| matches!(p.kind(), Kind::VariableDeclaration | Kind::PropertyDeclaration) && p.initializer() == Some(n)).unwrap_or(n);
        if let Some(name) = named.name().filter(|_| ast::is_function_like(n) && !matches!(n.kind(), Kind::GetAccessor | Kind::SetAccessor)) {
            let own = n.name().filter(|_| n == named).map_or(f.start(n), |n| f.end(n));
            let mut end = n.body().map_or(f.end(n), |b| f.start(b));
            if n.kind() == Kind::ArrowFunction {
                end = n.as_arrow_function().equals_greater_than_token.map_or(end, |t| f.start(t));
            }
            let head = f.text[own..end].split_whitespace().collect::<Vec<_>>().join(" ");
            let head = head.trim_start_matches("async ").trim_start_matches("function").trim_end_matches(';').replace("( ", "(").replace(", )", ")");
            let short: String = head.chars().take(LONGEST).collect();
            out.insert(f.start(name), if short.len() < head.len() { format!("{short}...") } else { head });
        }
        true
    });
    out
}

fn add(v: &mut Value, head: &impl Fn(&Value) -> Option<String>) {
    for s in v.as_array_mut().into_iter().flatten() {
        if s["detail"].as_str().is_none_or(str::is_empty)
            && let Some(h) = head(&s["selectionRange"]["start"])
        {
            s["detail"] = json!(h.trim());
        }
        add(&mut s["children"], head);
    }
}
