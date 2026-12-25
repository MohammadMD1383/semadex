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
        let heads = heads(f);
        add(&mut found, &|start| heads.get(&text::offset(f.text, start)).cloned());
    });
    Ok(found)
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
